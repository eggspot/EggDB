use std::cell::RefCell;
use std::collections::HashSet;

use crate::ast::{BinaryOperator, Expr, ExprKind, Literal, Query, Select, SelectItem, SetExpr, Statement, TableReference, WithTable};
use crate::encoding::TableDefinition;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::{Relation, TableCache};
use crate::pg_catalog::CatalogType;
use crate::session::QueryResult;
use crate::store::KeyValueRead;
use crate::system_columns::{ROW_ADDRESS_TYPE, row_address_of};
use crate::types::{SqlType, Value};

const CURRENT_OF: &str = "\u{2}current of";
const MARK: &str = "\u{2}cursor row";
const TABLE_ROLE: &str = "table";
const KEY_ROLE: &str = "key";
const ADDRESS_ROLE: &str = "address";
const LOCKED: &str = "locked";
const READ: &str = "read";

thread_local! {
    static LENT: RefCell<Vec<(String, CurrentRow)>> = const { RefCell::new(Vec::new()) };
}

/// Which rows a cursor's query is asked to name. A table without a primary key names its rows by
/// their addresses, which its query then has to show for every row it scans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NamedRows {
    ByKey,
    ByKeyOrAddress,
}

impl NamedRows {
    /// What the cursors of a routine need: addresses only when its text changes a row through a
    /// cursor.
    pub(crate) fn of_routine(body: &str) -> Self {
        let mut words = body
            .split(|letter: char| !(letter.is_alphanumeric() || letter == '_'))
            .filter(|word| !word.is_empty());
        let mut after_current = false;
        let changes_current_row = words.any(|word| {
            let found = after_current && word.eq_ignore_ascii_case("of");
            after_current = word.eq_ignore_ascii_case("current");
            found
        });
        if changes_current_row {
            Self::ByKeyOrAddress
        } else {
            Self::ByKey
        }
    }

    fn mark(self) -> String {
        match self {
            Self::ByKey => format!("{MARK} by key"),
            Self::ByKeyOrAddress => MARK.to_owned(),
        }
    }

    fn of_mark(alias: &str) -> Option<Self> {
        [Self::ByKey, Self::ByKeyOrAddress]
            .into_iter()
            .find(|named| named.mark() == alias)
    }
}

#[derive(Debug, Clone, PartialEq)]
enum RowName {
    Key(Vec<Value>),
    Address(String),
}

#[derive(Debug, Clone, PartialEq)]
struct RowIdentity {
    table: String,
    name: RowName,
}

/// The table rows behind each row a cursor returns.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RowIdentities {
    locks: bool,
    rows: Vec<Vec<RowIdentity>>,
}

/// Where a cursor stands: the table rows behind the row it returned last.
#[derive(Debug, Clone)]
pub(crate) struct CurrentRow {
    cursor: String,
    held: bool,
    locks: bool,
    names_rows: bool,
    row: Option<Vec<RowIdentity>>,
}

impl CurrentRow {
    /// Where the cursor `cursor` stands at `position`, which counts its rows from 1; `held` when
    /// the transaction that opened it is over.
    pub(crate) fn of(cursor: &str, held: bool, identities: Option<&RowIdentities>, position: usize) -> Self {
        Self {
            cursor: cursor.to_owned(),
            held,
            locks: identities.is_some_and(|found| found.locks),
            names_rows: identities.is_some(),
            row: identities
                .zip(position.checked_sub(1))
                .and_then(|(found, at)| found.rows.get(at).cloned()),
        }
    }
}

/// Lends the rows of a routine's own cursors, under the names its statement writes, to the
/// statement it runs, until dropped.
pub(crate) struct Lent {
    before: usize,
}

impl Drop for Lent {
    fn drop(&mut self) {
        LENT.with(|lent| lent.borrow_mut().truncate(self.before));
    }
}

pub(crate) fn lend(rows: Vec<(String, CurrentRow)>) -> Lent {
    LENT.with(|lent| {
        let mut lent = lent.borrow_mut();
        let before = lent.len();
        lent.extend(rows);
        Lent { before }
    })
}

fn current_row(name: &str) -> SqlResult<CurrentRow> {
    let lent = LENT.with(|lent| {
        lent.borrow()
            .iter()
            .rev()
            .find(|(written, _)| written == name)
            .map(|(_, row)| row.clone())
    });
    lent.or_else(|| crate::portals::current_row(name))
        .ok_or_else(|| crate::portals::missing(name))
}

/// The condition `WHERE CURRENT OF cursor` stands for until [`resolve`] knows the row.
pub(crate) fn current_of(cursor: String, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Function {
            name: CURRENT_OF.to_owned(),
            arguments: vec![Expr {
                kind: ExprKind::Literal(Literal::String(cursor)),
                position,
            }],
        },
        position,
    }
}

fn cursor_of(filter: Option<&Expr>) -> Option<&str> {
    let ExprKind::Function { name, arguments } = &filter?.kind else {
        return None;
    };
    match arguments.as_slice() {
        [
            Expr {
                kind: ExprKind::Literal(Literal::String(cursor)),
                ..
            },
        ] if name == CURRENT_OF => Some(cursor),
        _ => None,
    }
}

/// Whether `filter` is `WHERE CURRENT OF`.
pub(crate) fn names_cursor(filter: Option<&Expr>) -> bool {
    cursor_of(filter).is_some()
}

/// The cursors whose rows `statement` changes.
pub(crate) fn cursors_named(statement: &Statement) -> Vec<&str> {
    match statement {
        Statement::Update(update) => cursor_of(update.filter.as_ref()).into_iter().collect(),
        Statement::Delete(delete) => cursor_of(delete.filter.as_ref()).into_iter().collect(),
        Statement::Explain(explain) => cursors_named(&explain.statement),
        Statement::With(with) => with
            .tables
            .iter()
            .filter_map(|table| match table {
                WithTable::Modifying { statement, .. } => Some(&**statement),
                WithTable::Query(_) => None,
            })
            .chain(std::iter::once(&with.body))
            .flat_map(cursors_named)
            .collect(),
        _ => Vec::new(),
    }
}

fn no_row(position: usize) -> Expr {
    Expr {
        kind: ExprKind::Literal(Literal::Boolean(false)),
        position,
    }
}

/// Lets `statement` be described before its cursors are open: it changes no row then.
pub(crate) fn forget_cursors(statement: &mut Statement) {
    let filter = match statement {
        Statement::Update(update) => &mut update.filter,
        Statement::Delete(delete) => &mut delete.filter,
        Statement::With(with) => {
            for table in &mut with.tables {
                if let WithTable::Modifying { statement, .. } = table {
                    forget_cursors(statement);
                }
            }
            return forget_cursors(&mut with.body);
        }
        _ => return,
    };
    if let Some(written) = filter
        && names_cursor(Some(&*written))
    {
        *written = no_row(written.position);
    }
}

fn selected(statement: &mut Statement) -> Option<&mut Select> {
    match statement {
        Statement::Select(select) => Some(select),
        Statement::Query(query) => match &mut query.body {
            SetExpr::Select(select) => Some(select),
            SetExpr::Operation(_) | SetExpr::Query(_) => None,
        },
        _ => None,
    }
}

/// Asks the query a cursor opens to name the table rows behind its rows, which [`identify`] does
/// once its names are resolved and [`split_off`] takes from its result.
pub(crate) fn ask_for_rows(statement: &mut Statement, named: NamedRows) {
    if let Some(select) = selected(statement)
        && select.from.is_some()
    {
        select.items.push(SelectItem::Expr {
            expr: Expr {
                kind: ExprKind::Literal(Literal::Null),
                position: 0,
            },
            alias: Some(named.mark()),
        });
    }
}

fn asked_for(select: &Select) -> Option<NamedRows> {
    match select.items.last()? {
        SelectItem::Expr {
            alias: Some(alias), ..
        } => NamedRows::of_mark(alias),
        _ => None,
    }
}

fn joins_tables(select: &Select) -> bool {
    select.from.as_ref().is_some_and(|from| {
        !from.joins.is_empty() || crate::join_groups::members(&from.first).is_some()
    })
}

/// Adds what names the rows behind `select`'s rows to the query of a cursor, when
/// [`ask_for_rows`] asked and PostgreSQL would let `WHERE CURRENT OF` use the cursor: a query of
/// one table, or of any join with `FOR UPDATE` or `FOR SHARE`.
pub(crate) fn identify(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    select: &mut Select,
    ctes: &[String],
) -> SqlResult<()> {
    let Some(named) = asked_for(select) else {
        return Ok(());
    };
    if select.locking.is_none() && joins_tables(select) {
        return Ok(());
    }
    let mut naming = select.clone();
    naming.items.pop();
    let addresses = named == NamedRows::ByKeyOrAddress;
    let sources = match crate::row_locks::rows_of_cursor(reader, tables, &mut naming, ctes, addresses) {
        Ok(sources) if !sources.is_empty() => sources,
        Ok(_) => return Ok(()),
        Err(error) if error.state() == SqlState::FEATURE_NOT_SUPPORTED => return Ok(()),
        Err(error) => return Err(error),
    };
    let lock = if select.locking.is_some() { LOCKED } else { READ };
    let mut show = |expr: Expr, role: &str| {
        naming.items.push(SelectItem::Expr {
            expr,
            alias: Some(format!("{MARK} {role} {lock}")),
        });
    };
    for source in sources {
        show(source.table, TABLE_ROLE);
        for key in source.key {
            show(key, if source.by_address { ADDRESS_ROLE } else { KEY_ROLE });
        }
    }
    *select = naming;
    Ok(())
}

/// [`identify`] for a query with a `WITH` list.
pub(crate) fn identify_query(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    query: &mut Query,
) -> SqlResult<()> {
    let ctes: Vec<String> = query.with.iter().map(|table| table.name.text.clone()).collect();
    match &mut query.body {
        SetExpr::Select(select) => identify(reader, tables, select, &ctes),
        SetExpr::Operation(_) | SetExpr::Query(_) => Ok(()),
    }
}

/// Takes the columns [`identify`] added off a cursor's result; `None` when its query cannot name
/// its rows.
pub(crate) fn split_off(result: &mut QueryResult) -> Option<RowIdentities> {
    let columns = result.columns.as_mut()?;
    let start = columns.iter().position(|column| column.name.starts_with(MARK))?;
    let roles: Vec<(String, bool)> = columns
        .drain(start..)
        .filter_map(|column| {
            let (role, lock) = column.name.strip_prefix(MARK)?.trim_start().split_once(' ')?;
            Some((role.to_owned(), lock == LOCKED))
        })
        .collect();
    let mut rows = Vec::with_capacity(result.rows.len());
    for row in &mut result.rows {
        let values = row.split_off(start.min(row.len()));
        rows.push(identities_in(values, &roles));
    }
    let locks = roles.first().is_some_and(|(_, locked)| *locked);
    roles
        .iter()
        .any(|(role, _)| role == TABLE_ROLE)
        .then_some(RowIdentities { locks, rows })
}

fn identities_in(values: Vec<Value>, roles: &[(String, bool)]) -> Vec<RowIdentity> {
    let mut found: Vec<RowIdentity> = Vec::new();
    for (value, (role, _)) in values.into_iter().zip(roles) {
        match (role.as_str(), value) {
            (TABLE_ROLE, value) => found.push(RowIdentity {
                table: match value {
                    Value::Text(name) => name,
                    _ => String::new(),
                },
                name: RowName::Key(Vec::new()),
            }),
            (ADDRESS_ROLE, Value::Text(address)) => {
                if let Some(identity) = found.last_mut() {
                    identity.name = RowName::Address(address);
                }
            }
            (_, value) => {
                if let Some(RowIdentity {
                    name: RowName::Key(key),
                    ..
                }) = found.last_mut()
                {
                    key.push(value);
                }
            }
        }
    }
    found.retain(|identity| match &identity.name {
        RowName::Key(key) => !key.is_empty() && !key.iter().any(Value::is_null),
        RowName::Address(_) => true,
    });
    found
}

fn cursor_error(message: String, position: usize) -> SqlError {
    SqlError::new(SqlState::INVALID_CURSOR_STATE, message).at(position)
}

/// `name`, and every table it is a partition of or inherits from, however far up.
fn with_ancestors(reader: &dyn KeyValueRead, tables: &mut TableCache, name: &str) -> SqlResult<HashSet<String>> {
    let partitions = crate::partitions::catalog(reader, tables)?;
    let inheritance = crate::inheritance::catalog(reader, tables)?;
    let mut found = HashSet::new();
    let mut pending = vec![name.to_owned()];
    while let Some(next) = pending.pop() {
        if found.contains(&next) {
            continue;
        }
        pending.extend(partitions.parent_of(&next).map(|(parent, _)| parent.to_owned()));
        pending.extend(inheritance.parents_of(&next).iter().cloned());
        found.insert(next);
    }
    Ok(found)
}

/// The tables whose rows a statement that names `target` changes.
fn reached_tables(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
    table: &TableDefinition,
) -> SqlResult<Vec<String>> {
    let partitions = crate::partitions::catalog(reader, tables)?;
    if partitions.key_of(&table.name).is_some() {
        return Ok(if target.only {
            Vec::new()
        } else {
            partitions.descendants_of(&table.name)
        });
    }
    let mut reached = vec![table.name.clone()];
    if !target.only {
        reached.extend(crate::inheritance::members_below(reader, tables, &table.name)?);
    }
    Ok(reached)
}

fn equals(left: ExprKind, value: Value, sql_type: SqlType, position: usize) -> Expr {
    let part = |kind| {
        Box::new(Expr { kind, position })
    };
    Expr {
        kind: ExprKind::Binary(
            BinaryOperator::Equal,
            part(left),
            part(ExprKind::Constant {
                value,
                sql_type: Some(sql_type),
            }),
        ),
        position,
    }
}

struct Target<'t> {
    label: String,
    table: &'t TableDefinition,
    has_members: bool,
    joined: bool,
    position: usize,
}

impl Target<'_> {
    fn column(&self, name: &str) -> ExprKind {
        ExprKind::Column {
            qualifier: Some(self.label.clone()),
            name: name.to_owned(),
        }
    }

    fn address(&self) -> ExprKind {
        if self.joined || self.has_members {
            return self.column("ctid");
        }
        ExprKind::Slot {
            index: self.table.columns.len(),
            sql_type: Some(ROW_ADDRESS_TYPE),
        }
    }

    /// The condition only the row `identity` names meets.
    fn condition(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        identity: &RowIdentity,
    ) -> SqlResult<Expr> {
        let mut parts = Vec::new();
        if self.has_members && crate::constraints::current_dialect() == crate::Dialect::PostgreSql {
            let oid = crate::pg_catalog::snapshot_for(reader)?
                .table_oid(&identity.table)
                .unwrap_or(0);
            let oid_type = SqlType::Catalog(CatalogType::Oid);
            parts.push(equals(self.column("tableoid"), Value::Oid(oid), oid_type, self.position));
        }
        let by_address = |address: Value| equals(self.address(), address, ROW_ADDRESS_TYPE, self.position);
        match &identity.name {
            RowName::Address(address) => parts.push(by_address(Value::Text(address.clone()))),
            RowName::Key(values) => {
                let Some(owner) = tables.table(reader, &identity.table)? else {
                    return Ok(no_row(self.position));
                };
                let columns: Vec<_> = owner
                    .primary_key
                    .iter()
                    .filter_map(|&at| owner.columns.get(at))
                    .collect();
                if columns.len() != values.len() {
                    return Ok(no_row(self.position));
                }
                if columns.iter().all(|column| self.table.column_index(&column.name).is_some()) {
                    parts.extend(columns.iter().zip(values).map(|(column, value)| {
                        equals(self.column(&column.name), value.clone(), column.sql_type, self.position)
                    }));
                } else {
                    parts.push(by_address(row_address_of(values)));
                }
            }
        }
        Ok(match parts.len() {
            1 => parts.remove(0),
            _ => Expr {
                kind: ExprKind::And(parts),
                position: self.position,
            },
        })
    }
}

/// Puts the condition that finds the row a cursor stands on in the place of `WHERE CURRENT OF`,
/// in a statement that changes `target`, a resolved name; `joined` when it joins other tables.
pub(crate) fn resolve(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
    filter: &mut Option<Expr>,
    joined: bool,
) -> SqlResult<()> {
    let Some(written) = filter else {
        return Ok(());
    };
    let Some(cursor) = cursor_of(Some(&*written)).map(str::to_owned) else {
        return Ok(());
    };
    let position = written.position;
    let table = match tables.relation(reader, &target.name.text)? {
        Some(Relation::Table(table)) => table,
        Some(Relation::View(_)) => {
            return Err(SqlError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "WHERE CURRENT OF on a view is not implemented",
            )
            .at(position));
        }
        None => {
            *written = no_row(position);
            return Ok(());
        }
    };
    let current = current_row(&cursor).map_err(|error| error.at_if_unplaced(position))?;
    let cursor = &current.cursor;
    if current.held {
        return Err(cursor_error(
            format!("cursor \"{cursor}\" is held from a previous transaction"),
            position,
        ));
    }
    let shown = crate::schemas::base_name(&table.name);
    let not_simple =
        || cursor_error(format!("cursor \"{cursor}\" is not a simply updatable scan of table \"{shown}\""), position);
    if !current.names_rows {
        return Err(not_simple());
    }
    let Some(row) = &current.row else {
        return Err(cursor_error(
            format!("cursor \"{cursor}\" is not positioned on a row"),
            position,
        ));
    };
    let reached = reached_tables(reader, tables, target, &table)?;
    let mut matching = row.iter().filter(|identity| reached.contains(&identity.table));
    let resolved = match (matching.next(), matching.next()) {
        (Some(identity), None) => {
            let target = Target {
                label: target
                    .alias
                    .clone()
                    .unwrap_or_else(|| crate::schemas::base_name(&target.name.text).to_owned()),
                table: &table,
                has_members: crate::partition_dml::has_members(reader, tables, &table.name, target.only)?,
                joined,
                position,
            };
            target.condition(reader, tables, identity)?
        }
        (Some(_), Some(_)) if current.locks => {
            return Err(cursor_error(
                format!("cursor \"{cursor}\" has multiple FOR UPDATE/SHARE references to table \"{shown}\""),
                position,
            ));
        }
        (Some(_), Some(_)) => return Err(not_simple()),
        (None, _) => {
            let family = with_ancestors(reader, tables, &table.name)?;
            let mut is_related = false;
            for identity in row {
                is_related |= !family.is_disjoint(&with_ancestors(reader, tables, &identity.table)?);
            }
            if is_related {
                no_row(position)
            } else if current.locks {
                return Err(cursor_error(
                    format!("cursor \"{cursor}\" does not have a FOR UPDATE/SHARE reference to table \"{shown}\""),
                    position,
                ));
            } else {
                return Err(not_simple());
            }
        }
    };
    *written = resolved;
    Ok(())
}
