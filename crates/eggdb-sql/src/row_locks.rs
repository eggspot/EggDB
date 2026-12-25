use std::sync::Arc;

use crate::advisory_locks::{RowWait, lock_row};
use crate::ast::{
    BinaryOperator, DerivedTable, Expr, ExprKind, FromClause, GeneratedTable, JoinKind, Literal,
    Name, OrderItem, Query, RowLockWait, Select, SelectItem, SetExpr, SetOperation, SetOperator,
    TableReference,
};
use crate::encoding::TableDefinition;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::{self, Relation, TableCache};
use crate::session::QueryResult;
use crate::store::KeyValueRead;
use crate::system_columns::{ROW_ADDRESS_COLUMN, ROW_ADDRESS_TYPE};
use crate::temp_tables::HIDDEN_COLUMN_MARKER;
use crate::types::{SqlType, Value};

/// The rows a locking query reaches through one `FROM` item: rows of one table, or of one of
/// several when `discriminator` names the column holding the table's name, each named by the
/// values of `key_columns` (its primary key, or its row address when it has none), all visible
/// under `qualifier`.
#[derive(Debug, Clone)]
struct LockTarget {
    qualifier: String,
    tables: Vec<Arc<TableDefinition>>,
    discriminator: Option<String>,
    key_columns: Vec<String>,
    key_types: Vec<SqlType>,
    by_address: bool,
}

impl LockTarget {
    fn of_table(qualifier: String, table: Arc<TableDefinition>) -> Self {
        let (key_columns, key_types, by_address) = if table.primary_key.is_empty() {
            (
                vec![ROW_ADDRESS_COLUMN.to_owned()],
                vec![ROW_ADDRESS_TYPE],
                true,
            )
        } else {
            (
                table
                    .primary_key
                    .iter()
                    .map(|&index| table.columns[index].name.clone())
                    .collect(),
                table
                    .primary_key
                    .iter()
                    .map(|&index| table.columns[index].sql_type)
                    .collect(),
                false,
            )
        };
        Self {
            qualifier,
            tables: vec![table],
            discriminator: None,
            key_columns,
            key_types,
            by_address,
        }
    }

    fn lines_up_with(&self, other: &Self) -> bool {
        self.key_types == other.key_types && self.by_address == other.by_address
    }

    fn columns(&self) -> impl Iterator<Item = &String> {
        self.discriminator.iter().chain(&self.key_columns)
    }

    fn column_types(&self) -> impl Iterator<Item = SqlType> + '_ {
        self.discriminator
            .iter()
            .map(|_| SqlType::Text)
            .chain(self.key_types.iter().copied())
    }

    fn width(&self) -> usize {
        usize::from(self.discriminator.is_some()) + self.key_columns.len()
    }

    fn row_key(&self, values: &[Value]) -> Option<Vec<u8>> {
        let (table, keys) = match &self.discriminator {
            Some(_) => {
                let (Value::Text(name), keys) = values.split_first()? else {
                    return None;
                };
                (self.tables.iter().find(|table| &table.name == name)?, keys)
            }
            None => (self.tables.first()?, values),
        };
        if keys.iter().any(Value::is_null) {
            return None;
        }
        if self.by_address {
            let [Value::Text(address)] = keys else {
                return None;
            };
            return crate::system_columns::row_key_at_address(table, address);
        }
        let mut row = vec![Value::Null; table.columns.len()];
        for (&index, value) in table.primary_key.iter().zip(keys) {
            if let Some(slot) = row.get_mut(index) {
                *slot = value.clone();
            }
        }
        Some(execute::row_key(table, &row))
    }
}

fn column(qualifier: &str, name: &str) -> Expr {
    Expr {
        kind: ExprKind::Column {
            qualifier: Some(qualifier.to_owned()),
            name: name.to_owned(),
        },
        position: 0,
    }
}

fn constant(value: Value, sql_type: SqlType) -> Expr {
    Expr {
        kind: ExprKind::Constant {
            sql_type: Some(sql_type),
            value,
        },
        position: 0,
    }
}

fn literal_count(expr: Option<&Expr>) -> Option<usize> {
    match &expr?.kind {
        ExprKind::Literal(Literal::Integer(count)) => usize::try_from(*count).ok(),
        _ => None,
    }
}

fn label_of(reference: &TableReference) -> String {
    reference
        .alias
        .clone()
        .unwrap_or_else(|| crate::schemas::base_name(&reference.name.text).to_owned())
}

fn union_all_branches<'q>(body: &'q mut SetExpr, branches: &mut Vec<&'q mut Select>) -> bool {
    match body {
        SetExpr::Select(select) => {
            branches.push(select);
            true
        }
        SetExpr::Operation(operation)
            if operation.operator == SetOperator::Union && operation.all =>
        {
            let SetOperation { left, right, .. } = &mut **operation;
            union_all_branches(left, branches) && union_all_branches(right, branches)
        }
        SetExpr::Operation(_) | SetExpr::Query(_) => false,
    }
}

/// Finds the rows a locking clause reaches, as PostgreSQL does: every table of the `FROM` list
/// (or the items `OF` names), through joins, and into views and subqueries, whose tables are all
/// locked. A view or subquery shows the columns naming its rows as hidden output columns, which
/// `*` leaves out; a table without a primary key is read with its system columns, so its row
/// addresses name its rows.
struct TargetFinder<'r> {
    reader: &'r dyn KeyValueRead,
    clause: &'static str,
    named: Vec<String>,
    found_named: Vec<String>,
    hidden_columns: usize,
    named_inside: bool,
    purpose: Purpose,
}

/// Why the rows a query reaches are looked for: to lock them, which leaves out temporary tables,
/// or to tell where a cursor stands, whose tables without a primary key show the addresses of
/// their rows only when `shows_addresses`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Lock,
    Cursor { shows_addresses: bool },
}

impl TargetFinder<'_> {
    fn hidden_name(&mut self) -> String {
        self.hidden_columns += 1;
        let purpose = match self.purpose {
            Purpose::Lock => "locked",
            Purpose::Cursor { .. } => "read",
        };
        format!(
            "{HIDDEN_COLUMN_MARKER}{purpose} row {}",
            self.hidden_columns
        )
    }

    fn not_allowed_with(&self, what: &str) -> SqlError {
        SqlError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("{} is not allowed with {what}", self.clause),
        )
    }

    fn cannot_apply_to(&self, what: &str) -> SqlError {
        SqlError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("{} cannot be applied to {what}", self.clause),
        )
    }

    fn check_shape(&self, select: &Select, top: bool) -> SqlResult<()> {
        if !select.group_by.is_empty() || select.grouping_sets.is_some() {
            return Err(self.not_allowed_with("GROUP BY clause"));
        }
        if select.removes_duplicates() {
            return Err(self.not_allowed_with("DISTINCT clause"));
        }
        if select.having.is_some() {
            return Err(self.not_allowed_with("HAVING clause"));
        }
        let aggregates_allowed =
            top && crate::constraints::current_dialect() == crate::Dialect::MySql;
        if !aggregates_allowed && crate::aggregate::is_aggregate_query(select) {
            return Err(self.not_allowed_with("aggregate functions"));
        }
        Ok(())
    }

    fn from_targets(
        &mut self,
        tables: &mut TableCache,
        from: &mut FromClause,
        ctes: &[String],
        outer_nullable: bool,
        top: bool,
    ) -> SqlResult<Vec<LockTarget>> {
        let mut nullable = vec![outer_nullable; from.joins.len() + 1];
        for (at, join) in from.joins.iter().enumerate() {
            let place = at + 1;
            if matches!(join.kind, JoinKind::Left | JoinKind::Full) {
                nullable[place] = true;
            }
            if matches!(join.kind, JoinKind::Right | JoinKind::Full) {
                for earlier in &mut nullable[..place] {
                    *earlier = true;
                }
            }
        }
        let chosen_by_name = top && !self.named.is_empty();
        let references = std::iter::once(&mut from.first)
            .chain(from.joins.iter_mut().map(|join| &mut join.table));
        let mut targets = Vec::new();
        for (reference, nullable) in references.zip(nullable) {
            let inside = chosen_by_name && crate::join_groups::members(reference).is_some();
            if inside {
                if !crate::join_groups::labels_of(reference)
                    .iter()
                    .any(|label| self.named.contains(label))
                {
                    continue;
                }
                self.named_inside = true;
            } else if chosen_by_name {
                let label = label_of(reference);
                if !self.named.contains(&label) {
                    continue;
                }
                self.found_named.push(label);
            }
            targets.extend(self.reference_targets(
                tables,
                reference,
                ctes,
                nullable,
                chosen_by_name && !inside,
            )?);
        }
        Ok(targets)
    }

    fn reference_targets(
        &mut self,
        tables: &mut TableCache,
        reference: &mut TableReference,
        ctes: &[String],
        nullable: bool,
        named: bool,
    ) -> SqlResult<Vec<LockTarget>> {
        let label = label_of(reference);
        if let Some(derived) = reference.derived.as_deref_mut() {
            if derived.hierarchy.is_some() {
                return Err(self.not_allowed_with("CONNECT BY"));
            }
            let DerivedTable {
                query,
                column_names,
                ..
            } = derived;
            let mut targets = self.query_targets(tables, query, ctes, nullable)?;
            if !column_names.is_empty() {
                for target in &targets {
                    column_names.extend(target.columns().map(|name| Name {
                        text: name.clone(),
                        position: 0,
                    }));
                }
            }
            for target in &mut targets {
                target.qualifier = label.clone();
            }
            return Ok(targets);
        }
        let name = match reference.generated.as_deref() {
            None => reference.name.text.clone(),
            Some(
                GeneratedTable::SystemColumns(name) | GeneratedTable::SystemColumnsAt(name, _),
            ) => name.clone(),
            Some(GeneratedTable::Values(_)) if named => return Err(self.cannot_apply_to("VALUES")),
            Some(_) if named => return Err(self.cannot_apply_to("a function")),
            Some(_) => return Ok(Vec::new()),
        };
        if reference.generated.is_none() && ctes.contains(&name) {
            return if named {
                Err(self.cannot_apply_to("a WITH query"))
            } else {
                Ok(Vec::new())
            };
        }
        let Some(Relation::Table(table)) = tables.relation(self.reader, &name)? else {
            return Ok(Vec::new());
        };
        if nullable {
            return Err(self.cannot_apply_to("the nullable side of an outer join"));
        }
        if crate::temp_tables::is_temp_table(&table.name) {
            return Ok(Vec::new());
        }
        if table.primary_key.is_empty()
            && self.purpose
                == (Purpose::Cursor {
                    shows_addresses: false,
                })
        {
            return Err(self.cannot_apply_to("a table without a primary key"));
        }
        if table.primary_key.is_empty() && reference.generated.is_none() {
            if !crate::system_columns::wanted_for(&table) {
                return Err(SqlError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!(
                        "{} needs a primary key on table \"{}\", whose own columns hide its row addresses",
                        self.clause,
                        crate::schemas::display(&table.name)
                    ),
                )
                .with_hint("Add a primary key to the table."));
            }
            reference.alias = Some(label.clone());
            reference.generated = Some(Box::new(GeneratedTable::SystemColumns(name)));
        }
        Ok(vec![LockTarget::of_table(label, table)])
    }

    fn query_targets(
        &mut self,
        tables: &mut TableCache,
        query: &mut Query,
        ctes: &[String],
        nullable: bool,
    ) -> SqlResult<Vec<LockTarget>> {
        let named_inside = std::mem::take(&mut self.named_inside);
        let mut inner_ctes = ctes.to_vec();
        inner_ctes.extend(query.with.iter().map(|table| table.name.text.clone()));
        if let SetExpr::Query(inner) = &mut query.body {
            return self.query_targets(tables, inner, &inner_ctes, nullable);
        }
        let mut branches = Vec::new();
        if !union_all_branches(&mut query.body, &mut branches) {
            return Err(self.not_allowed_with("UNION/INTERSECT/EXCEPT"));
        }
        let mut scoped = Vec::with_capacity(branches.len());
        for select in &mut branches {
            self.check_shape(select, false)?;
            scoped.push(match select.from.as_mut() {
                Some(from) => {
                    self.from_targets(tables, from, &inner_ctes, nullable, named_inside)?
                }
                None => Vec::new(),
            });
        }
        let Some((first, rest)) = scoped.split_first() else {
            return Ok(Vec::new());
        };
        let lines_up = rest.iter().all(|other| {
            other.len() == first.len()
                && other
                    .iter()
                    .zip(first)
                    .all(|(one, two)| one.lines_up_with(two))
        });
        if !lines_up {
            return Err(self.not_allowed_with("UNION/INTERSECT/EXCEPT"));
        }
        let several = branches.len() > 1;
        let mut shown = Vec::with_capacity(first.len());
        for (place, model) in first.iter().enumerate() {
            let discriminator =
                (several || model.discriminator.is_some()).then(|| self.hidden_name());
            let key_columns: Vec<String> = model
                .key_columns
                .iter()
                .map(|_| self.hidden_name())
                .collect();
            let mut reached: Vec<Arc<TableDefinition>> = Vec::new();
            for (select, targets) in branches.iter_mut().zip(&scoped) {
                let Some(target) = targets.get(place) else {
                    continue;
                };
                if let Some(shown_as) = &discriminator {
                    let table_name = match (&target.discriminator, target.tables.first()) {
                        (Some(inner), _) => column(&target.qualifier, inner),
                        (None, Some(table)) => {
                            constant(Value::Text(table.name.clone()), SqlType::Text)
                        }
                        (None, None) => continue,
                    };
                    select.items.push(SelectItem::Expr {
                        expr: table_name,
                        alias: Some(shown_as.clone()),
                    });
                }
                for (inner, shown_as) in target.key_columns.iter().zip(&key_columns) {
                    select.items.push(SelectItem::Expr {
                        expr: column(&target.qualifier, inner),
                        alias: Some(shown_as.clone()),
                    });
                }
                for table in &target.tables {
                    if !reached.iter().any(|known| known.name == table.name) {
                        reached.push(Arc::clone(table));
                    }
                }
            }
            shown.push(LockTarget {
                qualifier: String::new(),
                tables: reached,
                discriminator,
                key_columns,
                key_types: model.key_types.clone(),
                by_address: model.by_address,
            });
        }
        Ok(shown)
    }
}

fn order_by_inputs(select: &Select) -> Vec<OrderItem> {
    let positional = select
        .items
        .iter()
        .all(|item| matches!(item, SelectItem::Expr { .. }));
    select
        .order_by
        .iter()
        .map(|item| {
            let output = match &item.expr.kind {
                ExprKind::Literal(Literal::Integer(place)) if positional => usize::try_from(*place)
                    .ok()
                    .and_then(|place| place.checked_sub(1))
                    .and_then(|place| select.items.get(place)),
                ExprKind::Column { qualifier: None, name } => select.items.iter().find(|output| {
                    matches!(output, SelectItem::Expr { alias: Some(alias), .. } if alias == name)
                }),
                _ => None,
            };
            match output {
                Some(SelectItem::Expr { expr, .. }) => OrderItem {
                    expr: expr.clone(),
                    ..item.clone()
                },
                _ => item.clone(),
            }
        })
        .collect()
}

fn key_query(select: &Select, targets: &[LockTarget], aggregate: bool) -> Select {
    let mut keys = select.clone();
    keys.order_by = if aggregate {
        Vec::new()
    } else {
        order_by_inputs(select)
    };
    keys.items = targets
        .iter()
        .flat_map(|target| {
            target.columns().map(|name| SelectItem::Expr {
                expr: column(&target.qualifier, name),
                alias: None,
            })
        })
        .collect();
    keys.limit = None;
    keys.offset = None;
    keys.locking = None;
    keys
}

fn locked_rows_filter(targets: &[LockTarget], locked: &[Vec<Value>]) -> Expr {
    if locked.is_empty() {
        return Expr {
            kind: ExprKind::Literal(Literal::Boolean(false)),
            position: 0,
        };
    }
    if let [target] = targets
        && let ([only], [sql_type]) = (target.key_columns.as_slice(), target.key_types.as_slice())
        && target.discriminator.is_none()
    {
        return Expr {
            kind: ExprKind::InList {
                expr: Box::new(column(&target.qualifier, only)),
                list: locked
                    .iter()
                    .filter_map(|values| {
                        values
                            .first()
                            .cloned()
                            .map(|value| constant(value, *sql_type))
                    })
                    .collect(),
                negated: false,
            },
            position: 0,
        };
    }
    let names: Vec<(&str, &String, SqlType)> = targets
        .iter()
        .flat_map(|target| {
            target
                .columns()
                .zip(target.column_types())
                .map(|(name, sql_type)| (target.qualifier.as_str(), name, sql_type))
        })
        .collect();
    let matches = locked
        .iter()
        .map(|values| Expr {
            kind: ExprKind::And(
                names
                    .iter()
                    .zip(values)
                    .map(|(&(qualifier, name, sql_type), value)| Expr {
                        kind: ExprKind::Binary(
                            BinaryOperator::Equal,
                            Box::new(column(qualifier, name)),
                            Box::new(constant(value.clone(), sql_type)),
                        ),
                        position: 0,
                    })
                    .collect(),
            ),
            position: 0,
        })
        .collect();
    Expr {
        kind: ExprKind::Or(matches),
        position: 0,
    }
}

fn lock_rows(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    select: &mut Select,
    ctes: &[String],
    run: impl FnOnce(&dyn KeyValueRead, &mut TableCache, Select) -> SqlResult<QueryResult>,
) -> SqlResult<()> {
    let Some(locking) = select.locking.take() else {
        return Ok(());
    };
    let exclusive = locking.exclusive();
    let mut finder = TargetFinder {
        reader,
        clause: if exclusive { "FOR UPDATE" } else { "FOR SHARE" },
        named: locking.of,
        found_named: Vec::new(),
        hidden_columns: 0,
        named_inside: false,
        purpose: Purpose::Lock,
    };
    finder.check_shape(select, true)?;
    let targets = match select.from.as_mut() {
        Some(from) => finder.from_targets(tables, from, ctes, false, true)?,
        None => Vec::new(),
    };
    if let Some(missing) = finder
        .named
        .iter()
        .find(|&name| !finder.found_named.contains(name))
    {
        return Err(SqlError::new(
            SqlState::UNDEFINED_TABLE,
            format!(
                "relation \"{missing}\" in {} clause not found in FROM clause",
                finder.clause
            ),
        ));
    }
    if targets.is_empty() {
        return Ok(());
    }
    let aggregate = crate::aggregate::is_aggregate_query(select);
    let found = run(reader, tables, key_query(select, &targets, aggregate))?;
    let wanted = match (
        literal_count(select.limit.as_ref()),
        literal_count(select.offset.as_ref()),
    ) {
        (Some(limit), offset) if !aggregate => Some(limit.saturating_add(offset.unwrap_or(0))),
        _ => None,
    };
    let wait = match locking.wait {
        RowLockWait::Wait => RowWait::Wait,
        RowLockWait::NoWait => RowWait::NoWait,
        RowLockWait::SkipLocked => RowWait::SkipLocked,
    };
    let mut locked = Vec::new();
    for values in found.rows {
        if wanted.is_some_and(|wanted| locked.len() >= wanted) {
            break;
        }
        let mut rest = values.as_slice();
        let mut every_row_locked = true;
        for target in &targets {
            let Some((part, after)) = rest.split_at_checked(target.width()) else {
                return Err(SqlError::new(
                    SqlState::INTERNAL_ERROR,
                    "the rows a locking clause reaches came back in the wrong shape",
                ));
            };
            rest = after;
            let locked_now = match target.row_key(part) {
                Some(key) => lock_row(&key, exclusive, wait)?,
                None => false,
            };
            if !locked_now {
                every_row_locked = false;
                break;
            }
        }
        if every_row_locked {
            locked.push(values);
        }
    }
    if locking.wait == RowLockWait::SkipLocked {
        let narrowed = locked_rows_filter(&targets, &locked);
        select.filter = Some(match select.filter.take() {
            Some(filter) => Expr {
                position: filter.position,
                kind: ExprKind::And(vec![filter, narrowed]),
            },
            None => narrowed,
        });
    }
    Ok(())
}

/// What names the rows of one table a cursor's query reads: the table's name and the values of its
/// primary key, or the row's address when `by_address`.
pub(crate) struct ReadRow {
    pub(crate) table: Expr,
    pub(crate) key: Vec<Expr>,
    pub(crate) by_address: bool,
}

/// What names the table rows behind the rows of `select`, a cursor's query, which is changed so
/// that its views and subqueries show it.
pub(crate) fn rows_of_cursor(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    select: &mut Select,
    ctes: &[String],
    shows_addresses: bool,
) -> SqlResult<Vec<ReadRow>> {
    let mut finder = TargetFinder {
        reader,
        clause: "WHERE CURRENT OF",
        named: select
            .locking
            .as_ref()
            .map(|locking| locking.of.clone())
            .unwrap_or_default(),
        found_named: Vec::new(),
        hidden_columns: 0,
        named_inside: false,
        purpose: Purpose::Cursor { shows_addresses },
    };
    finder.check_shape(select, true)?;
    let targets = match select.from.as_mut() {
        Some(from) => finder.from_targets(tables, from, ctes, false, true)?,
        None => Vec::new(),
    };
    Ok(targets
        .into_iter()
        .filter_map(|target| {
            let table = match (&target.discriminator, target.tables.first()) {
                (Some(shown), _) => column(&target.qualifier, shown),
                (None, Some(table)) => constant(Value::Text(table.name.clone()), SqlType::Text),
                (None, None) => return None,
            };
            let key = target
                .key_columns
                .iter()
                .map(|name| column(&target.qualifier, name))
                .collect();
            Some(ReadRow {
                table,
                key,
                by_address: target.by_address,
            })
        })
        .collect())
}

/// Locks the rows a `SELECT ... FOR UPDATE | FOR SHARE` returns, for the session's transaction
/// (D1126, #144): it finds the rows of every table the query reads (or of the `FROM` items `OF`
/// names), through joins, views and subqueries, by their primary keys, or by their row
/// addresses in tables without one, with the same `FROM` and `WHERE`; it locks them, and with
/// `SKIP LOCKED` narrows the query to the result rows whose rows it could all lock, in the
/// query's order, up to its `OFFSET` and `LIMIT`. Tables on the nullable side of an outer join,
/// and queries with `GROUP BY`, `DISTINCT`, `HAVING`, aggregates (except MySQL's, which lock the
/// rows they read) or set operations inside a view, are refused, as PostgreSQL refuses them.
/// Temporary tables, which no other session sees, `WITH` queries and functions lock nothing.
pub(crate) fn lock_selected_rows(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    select: &mut Select,
) -> SqlResult<()> {
    lock_rows(reader, tables, select, &[], |reader, tables, keys| {
        execute::select(reader, tables, &keys, false)
    })
}

/// [`lock_selected_rows`] for a query with a `WITH` list, whose `SELECT` carries the locking
/// clause; the `WITH` queries themselves lock nothing, as in PostgreSQL.
pub(crate) fn lock_query_rows(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    query: &mut Query,
) -> SqlResult<()> {
    let Query {
        with,
        recursive,
        body,
        position,
        ..
    } = query;
    let SetExpr::Select(select) = body else {
        return Ok(());
    };
    if select.locking.is_none() {
        return Ok(());
    }
    let ctes: Vec<String> = with.iter().map(|table| table.name.text.clone()).collect();
    lock_rows(reader, tables, select, &ctes, |reader, tables, keys| {
        let keys = Query {
            with: with.clone(),
            recursive: *recursive,
            body: SetExpr::Select(Box::new(keys)),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            position: *position,
        };
        execute::query(reader, tables, &keys, false)
    })
}
