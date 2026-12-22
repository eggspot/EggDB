//! Incremental materialized views over several tables (#320): `FROM` joins its tables with
//! commas, `[INNER] JOIN`, `CROSS JOIN`, `NATURAL JOIN` and `LEFT JOIN`. Each base table gets a
//! row trigger that recomputes only what the changed row touches. Without an outer join that is
//! every joined row holding the changed row's key; with a `LEFT JOIN`, whose unmatched rows hold
//! no key of the changed table, it is every joined row of the first table's rows it is or was
//! joined to. A view with a `GROUP BY` or a `LEFT JOIN` keeps a table of the joined rows' keys
//! and groups beside it, because the other tables' rows an old row was joined to may already be
//! gone when its trigger runs.

use crate::dialect::Dialect;
use crate::error::SqlResult;
use crate::incremental_views::{bare_column, not_incremental, output_name, quoted, split_top_level, word_of};
use crate::lexer::{Token, TokenKind, tokenize_in};

const REFUSED_WORDS: [&str; 12] =
    ["union", "intersect", "except", "distinct", "having", "order", "limit", "offset", "over", "window", "fetch", "lateral"];
const AFTER_SOURCE_WORDS: [&str; 9] = ["on", "using", "join", "inner", "cross", "natural", "left", "right", "full"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JoinedTable {
    pub(crate) table: String,
    pub(crate) alias: String,
    pub(crate) keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Grouping {
    text: String,
    expressions: Vec<String>,
    view_keys: Vec<String>,
}

/// What keeps an incremental view over several tables up to date.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JoinPlan {
    pub(crate) tables: Vec<JoinedTable>,
    from_text: String,
    select_list: String,
    filter: Option<String>,
    has_outer_join: bool,
    grouping: Option<Grouping>,
    view_keys: Vec<Vec<String>>,
}

struct Clauses {
    select_list: String,
    from: std::ops::Range<usize>,
    filter: Option<String>,
    group_by: Option<String>,
}

fn is_word(token: Option<&Token<'_>>, word: &str) -> bool {
    matches!(token.map(|token| &token.kind), Some(TokenKind::Word(found)) if found.eq_ignore_ascii_case(word))
}

fn clauses(query: &str, tokens: &[Token<'_>]) -> SqlResult<Clauses> {
    let at = |word: &str| tokens.iter().position(|token| is_word(Some(token), word));
    let select_at = at("select").ok_or_else(|| not_incremental("no SELECT"))?;
    let from_at = at("from").ok_or_else(|| not_incremental("no FROM"))?;
    let where_at = at("where");
    let group_at = at("group");
    let end_at = tokens
        .iter()
        .position(|token| matches!(token.kind, TokenKind::Semicolon | TokenKind::End))
        .unwrap_or(tokens.len());
    if from_at < select_at || where_at.is_some_and(|at| at < from_at) || group_at.is_some_and(|at| at < from_at) {
        return Err(not_incremental("subqueries are not supported"));
    }
    let text = |from: usize, to: usize| -> String {
        let start = tokens.get(from).map_or(query.len(), |token| token.start);
        let end = tokens.get(to).map_or(query.len(), |token| token.start);
        query.get(start..end).unwrap_or_default().trim().trim_end_matches(';').trim().to_owned()
    };
    if group_at.is_some_and(|at| !is_word(tokens.get(at + 1), "by")) {
        return Err(not_incremental("GROUP must be GROUP BY"));
    }
    Ok(Clauses {
        select_list: text(select_at + 1, from_at),
        from: from_at + 1..where_at.or(group_at).unwrap_or(end_at),
        filter: where_at.map(|at| text(at + 1, group_at.unwrap_or(end_at))),
        group_by: group_at.map(|at| text(at + 2, end_at)),
    })
}

/// Whether `query` joins several tables in its `FROM`.
pub(crate) fn joins_tables(query: &str) -> SqlResult<bool> {
    let tokens = tokenize_in(query, Dialect::PostgreSql)?;
    let Ok(clauses) = clauses(query, &tokens) else {
        return Ok(false);
    };
    let from = tokens.get(clauses.from).unwrap_or_default();
    Ok(from.iter().any(|token| token.kind == TokenKind::Comma || is_word(Some(token), "join")))
}

struct FromReader<'q, 't> {
    query: &'q str,
    tokens: &'t [Token<'q>],
    at: usize,
}

impl FromReader<'_, '_> {
    fn take(&mut self, word: &str) -> bool {
        let found = is_word(self.tokens.get(self.at), word);
        self.at += usize::from(found);
        found
    }

    fn name(&mut self) -> SqlResult<String> {
        let token = self.tokens.get(self.at).ok_or_else(|| not_incremental("FROM ends early"))?;
        if !matches!(token.kind, TokenKind::Word(_) | TokenKind::QuotedIdentifier(_)) {
            return Err(not_incremental("FROM names tables, not subqueries or functions"));
        }
        self.at += 1;
        Ok(self.query.get(token.start..token.end).unwrap_or_default().to_owned())
    }

    fn table(&mut self) -> SqlResult<(String, String)> {
        let mut table = self.name()?;
        let mut last = table.clone();
        while matches!(self.tokens.get(self.at).map(|token| &token.kind), Some(TokenKind::Dot)) {
            self.at += 1;
            last = self.name()?;
            table.push('.');
            table.push_str(&last);
        }
        let named = self.take("as");
        let alias_follows = match self.tokens.get(self.at).map(|token| &token.kind) {
            Some(TokenKind::Word(word)) => !AFTER_SOURCE_WORDS.iter().any(|known| word.eq_ignore_ascii_case(known)),
            Some(TokenKind::QuotedIdentifier(_)) => true,
            _ => false,
        };
        if named || alias_follows {
            return Ok((table, self.name()?));
        }
        Ok((table, last))
    }

    /// Moves past the join condition to the next join, and says whether it is an outer one;
    /// `None` at the end of `FROM`.
    fn next_join(&mut self) -> SqlResult<Option<bool>> {
        let mut depth = 0usize;
        while let Some(token) = self.tokens.get(self.at) {
            match token.kind {
                TokenKind::LeftParen => depth += 1,
                TokenKind::RightParen => depth = depth.saturating_sub(1),
                TokenKind::Comma if depth == 0 => {
                    self.at += 1;
                    return Ok(Some(false));
                }
                _ if depth == 0 => {
                    let joins = |offset: usize| is_word(self.tokens.get(self.at + offset), "join");
                    let outer = is_word(self.tokens.get(self.at + 1), "outer") && joins(2);
                    if (is_word(Some(token), "right") || is_word(Some(token), "full")) && (joins(1) || outer) {
                        return Err(not_incremental("write RIGHT and FULL joins as LEFT joins from the first table"));
                    }
                    if is_word(Some(token), "natural") {
                        self.at += 1;
                        continue;
                    }
                    if is_word(Some(token), "left") && (joins(1) || outer) {
                        self.at += if outer { 3 } else { 2 };
                        return Ok(Some(true));
                    }
                    if (is_word(Some(token), "inner") || is_word(Some(token), "cross")) && joins(1) {
                        self.at += 2;
                        return Ok(Some(false));
                    }
                    if joins(0) {
                        self.at += 1;
                        return Ok(Some(false));
                    }
                }
                _ => {}
            }
            self.at += 1;
        }
        Ok(None)
    }
}

fn expression_of(item: &str) -> String {
    let lowered = item.to_ascii_lowercase();
    lowered.rfind(" as ").map_or(lowered.as_str(), |at| &lowered[..at]).trim().to_owned()
}

fn key_in_view(items: &[String], tables: &[JoinedTable], table: &JoinedTable, key: &str) -> SqlResult<String> {
    let only_here = tables.iter().filter(|other| other.keys.iter().any(|known| known == key)).count() == 1;
    items
        .iter()
        .find(|item| {
            let expression = item.split_whitespace().next().unwrap_or_default();
            (expression.contains('.') || only_here) && bare_column(expression, &table.alias).as_deref() == Some(key)
        })
        .map(|item| output_name(item))
        .ok_or_else(|| not_incremental(&format!("the key column {}.{key} is in the select list", table.alias)))
}

/// The plan of an incremental view over the joined tables of `query`, given each table's key
/// columns, or why the query cannot be maintained incrementally.
pub(crate) fn plan_join(query: &str, key_columns_of: &mut dyn FnMut(&str) -> SqlResult<Vec<String>>) -> SqlResult<JoinPlan> {
    let tokens = tokenize_in(query, Dialect::PostgreSql)?;
    if let Some(found) = tokens.iter().filter_map(word_of).find(|word| REFUSED_WORDS.contains(&word.as_str())) {
        return Err(not_incremental(&format!("{} is not supported", found.to_ascii_uppercase())));
    }
    if tokens.iter().filter(|token| is_word(Some(token), "select")).count() != 1 {
        return Err(not_incremental("subqueries are not supported"));
    }
    let clauses = clauses(query, &tokens)?;
    let from_tokens = tokens.get(clauses.from.clone()).unwrap_or_default();
    let mut reader = FromReader { query, tokens: from_tokens, at: 0 };
    let mut tables: Vec<JoinedTable> = Vec::new();
    let mut has_outer_join = false;
    loop {
        let (table, alias) = reader.table()?;
        let keys = key_columns_of(&table)?;
        if keys.is_empty() {
            return Err(not_incremental(&format!("the table {table} needs a primary key")));
        }
        if tables.iter().any(|known| known.alias.eq_ignore_ascii_case(&alias)) {
            return Err(not_incremental(&format!("the table name {alias} is used twice; give one an alias")));
        }
        tables.push(JoinedTable { table, alias, keys });
        match reader.next_join()? {
            Some(outer) => has_outer_join |= outer,
            None => break,
        }
    }
    let items = split_top_level(&clauses.select_list);
    if items.iter().any(|item| item.trim() == "*" || item.trim().ends_with(".*")) {
        return Err(not_incremental("name the view's columns instead of *"));
    }
    let grouping = clauses
        .group_by
        .map(|text| {
            let expressions = split_top_level(&text);
            let view_keys = expressions
                .iter()
                .map(|group| {
                    items
                        .iter()
                        .find(|item| expression_of(item) == group.to_ascii_lowercase())
                        .map(|item| output_name(item))
                        .ok_or_else(|| not_incremental(&format!("the group expression {group} is in the select list")))
                })
                .collect::<SqlResult<Vec<_>>>()?;
            Ok(Grouping { text, expressions, view_keys })
        })
        .transpose()?;
    let named = match (&grouping, has_outer_join) {
        (Some(_), _) => 0,
        (None, true) => 1,
        (None, false) => tables.len(),
    };
    let view_keys = tables
        .iter()
        .take(named)
        .map(|table| table.keys.iter().map(|key| key_in_view(&items, &tables, table, key)).collect())
        .collect::<SqlResult<Vec<Vec<String>>>>()?;
    let from_text = match (from_tokens.first(), from_tokens.last()) {
        (Some(first), Some(last)) => query.get(first.start..last.end).unwrap_or_default().to_owned(),
        _ => return Err(not_incremental("no FROM")),
    };
    Ok(JoinPlan {
        tables,
        from_text,
        select_list: clauses.select_list,
        filter: clauses.filter,
        has_outer_join,
        grouping,
        view_keys,
    })
}

fn all_of(conditions: impl Iterator<Item = String>) -> String {
    conditions.collect::<Vec<_>>().join(" AND ")
}

fn key_column(table: usize, key: usize) -> String {
    format!("k{table}_{key}")
}

impl JoinPlan {
    /// Whether the view needs the table of its joined rows' keys and groups.
    pub(crate) fn keeps_joined_rows(&self) -> bool {
        self.has_outer_join || self.grouping.is_some()
    }

    fn filtered(&self, condition: &str) -> String {
        match &self.filter {
            Some(filter) => format!("({filter}) AND {condition}"),
            None => condition.to_owned(),
        }
    }

    fn joined_rows_query(&self, condition: Option<&str>) -> String {
        let keys = self.tables.iter().enumerate().flat_map(|(at, table)| {
            table
                .keys
                .iter()
                .enumerate()
                .map(move |(key_at, key)| format!("{}.{} AS {}", table.alias, quoted(key), key_column(at, key_at)))
        });
        let groups = self
            .grouping
            .iter()
            .flat_map(|grouping| grouping.expressions.iter().enumerate())
            .map(|(at, group)| format!("{group} AS g{at}"));
        let columns = keys.chain(groups).collect::<Vec<_>>().join(", ");
        let filter = self.filter.as_deref().filter(|_| !self.has_outer_join).map(|filter| format!("({filter})"));
        let conditions: Vec<String> = filter.into_iter().chain(condition.map(str::to_owned)).collect();
        let restricted = if conditions.is_empty() { String::new() } else { format!(" WHERE {}", conditions.join(" AND ")) };
        format!("SELECT {columns} FROM {}{restricted}", self.from_text)
    }

    /// The statements that make the table `joined_rows` of the joined rows' keys and groups, with
    /// an index per base table.
    pub(crate) fn joined_rows_statements(&self, joined_rows: &str) -> Vec<String> {
        let mut statements = vec![format!("CREATE TABLE {joined_rows} AS {}", self.joined_rows_query(None))];
        let name = joined_rows.rsplit('.').next().unwrap_or(joined_rows);
        for (at, table) in self.tables.iter().enumerate() {
            let columns: Vec<String> = (0..table.keys.len()).map(|key_at| key_column(at, key_at)).collect();
            statements.push(format!("CREATE INDEX {name}_{at} ON {joined_rows} ({})", columns.join(", ")));
        }
        statements
    }

    /// The statements that index `view` by each base table's key it shows, so a changed row
    /// finds its view rows without reading the whole view.
    pub(crate) fn view_index_statements(&self, view: &str, suffix: &str) -> Vec<String> {
        self.view_keys
            .iter()
            .enumerate()
            .map(|(at, keys)| {
                let columns: Vec<String> = keys.iter().map(|key| quoted(key)).collect();
                format!("CREATE INDEX eggdb_ivm_{suffix}_{at}_keys ON {view} ({})", columns.join(", "))
            })
            .collect()
    }

    fn recomputed_groups(&self, view: &str, joined_rows: &str, held: &str) -> String {
        let Some(grouping) = &self.grouping else {
            return String::new();
        };
        let groups: Vec<String> = (0..grouping.expressions.len()).map(|at| format!("g{at}")).collect();
        let shown = all_of(
            grouping
                .view_keys
                .iter()
                .enumerate()
                .map(|(at, key)| format!("{} IS NOT DISTINCT FROM eggdb_touched.g{at}", quoted(key))),
        );
        let computed = all_of(
            grouping
                .expressions
                .iter()
                .enumerate()
                .map(|(at, group)| format!("({group}) IS NOT DISTINCT FROM eggdb_touched.g{at}")),
        );
        format!(
            "FOR eggdb_touched IN SELECT DISTINCT {} FROM {joined_rows} WHERE {held} LOOP DELETE FROM {view} WHERE {shown}; INSERT INTO {view} SELECT {} FROM {} WHERE {} GROUP BY {}; END LOOP; ",
            groups.join(", "),
            self.select_list,
            self.from_text,
            self.filtered(&computed),
            grouping.text
        )
    }

    fn refreshed(&self, view: &str, joined_rows: &str, table_at: usize, key_value: &dyn Fn(usize, &str) -> String) -> String {
        let table = &self.tables[table_at];
        let keys = || table.keys.iter().enumerate();
        let joined = all_of(keys().map(|(at, key)| format!("{}.{} = {}", table.alias, quoted(key), key_value(at, key))));
        let held = all_of(keys().map(|(at, key)| format!("{} = {}", key_column(table_at, at), key_value(at, key))));
        let mut body = String::new();
        if self.keeps_joined_rows() {
            body.push_str(&self.recomputed_groups(view, joined_rows, &held));
            body.push_str(&format!(
                "DELETE FROM {joined_rows} WHERE {held}; INSERT INTO {joined_rows} {}; ",
                self.joined_rows_query(Some(&joined))
            ));
            body.push_str(&self.recomputed_groups(view, joined_rows, &held));
        }
        if let (None, Some(view_keys)) = (&self.grouping, self.view_keys.get(table_at)) {
            let shown = all_of(keys().zip(view_keys).map(|((at, key), view_key)| format!("{} = {}", quoted(view_key), key_value(at, key))));
            body.push_str(&format!(
                "DELETE FROM {view} WHERE {shown}; INSERT INTO {view} SELECT {} FROM {} WHERE {}; ",
                self.select_list,
                self.from_text,
                self.filtered(&joined)
            ));
        }
        body
    }

    fn refreshed_through_first(&self, view: &str, joined_rows: &str, table_at: usize, record: &str) -> String {
        let table = &self.tables[table_at];
        let first = &self.tables[0];
        let refresh = self.refreshed(view, joined_rows, 0, &|at, _| format!("eggdb_changed.{}", key_column(0, at)));
        let source = if record == "OLD" {
            let columns: Vec<String> = (0..first.keys.len()).map(|at| key_column(0, at)).collect();
            let held = all_of(
                table
                    .keys
                    .iter()
                    .enumerate()
                    .map(|(at, key)| format!("{} = OLD.{}", key_column(table_at, at), quoted(key))),
            );
            format!("SELECT DISTINCT {} FROM {joined_rows} WHERE {held}", columns.join(", "))
        } else {
            let columns: Vec<String> = first
                .keys
                .iter()
                .enumerate()
                .map(|(at, key)| format!("{}.{} AS {}", first.alias, quoted(key), key_column(0, at)))
                .collect();
            let joined = all_of(table.keys.iter().map(|key| format!("{}.{} = {record}.{}", table.alias, quoted(key), quoted(key))));
            format!("SELECT DISTINCT {} FROM {} WHERE {joined}", columns.join(", "), self.from_text)
        };
        format!("FOR eggdb_changed IN {source} LOOP {refresh}END LOOP; ")
    }

    /// The body of the row trigger on the table at `table_at` that keeps `view`, and the table
    /// `joined_rows` when the view has one, up to date.
    pub(crate) fn trigger_body(&self, view: &str, joined_rows: &str, table_at: usize) -> String {
        let refresh = |record: &str| {
            if self.has_outer_join && table_at > 0 {
                self.refreshed_through_first(view, joined_rows, table_at, record)
            } else {
                self.refreshed(view, joined_rows, table_at, &|_, key| format!("{record}.{}", quoted(key)))
            }
        };
        format!(
            "DECLARE eggdb_changed record; eggdb_touched record; BEGIN {}IF TG_OP <> 'INSERT' THEN {}END IF; IF TG_OP <> 'DELETE' THEN {}END IF; PERFORM pg_notify({}, TG_OP); RETURN NULL; END",
            crate::incremental_views::take_turn(view),
            refresh("OLD"),
            refresh("NEW"),
            crate::incremental_views::changes_channel(view)
        )
    }

    /// The statements that compute the table `joined_rows` again, for a truncated base table.
    pub(crate) fn recomputed_joined_rows(&self, joined_rows: &str) -> String {
        if !self.keeps_joined_rows() {
            return String::new();
        }
        format!("DELETE FROM {joined_rows}; INSERT INTO {joined_rows} {}; ", self.joined_rows_query(None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_store::MemoryStore;
    use crate::session::Session;

    fn keys(_: &str) -> SqlResult<Vec<String>> {
        Ok(vec!["id".to_owned()])
    }

    #[test]
    fn joined_tables_and_their_aliases_are_read_from_the_query() {
        let plan = plan_join(
            "SELECT o.id, c.id AS customer, l.id AS line FROM public.orders AS o JOIN customers c ON left(c.name, 1) = o.initial, lines l WHERE l.order_id = o.id",
            &mut keys,
        )
        .unwrap();
        let named: Vec<(&str, &str)> = plan.tables.iter().map(|table| (table.table.as_str(), table.alias.as_str())).collect();
        assert_eq!(named, [("public.orders", "o"), ("customers", "c"), ("lines", "l")]);
        assert_eq!(plan.view_keys, [["id"], ["customer"], ["line"]]);
        assert!(!plan.keeps_joined_rows());
        let outer = plan_join("SELECT o.id, c.name FROM orders o LEFT OUTER JOIN customers c ON c.id = o.customer_id", &mut keys).unwrap();
        assert!(outer.keeps_joined_rows());
        assert_eq!(outer.view_keys, [["id"]]);
        for refused in [
            "SELECT o.id, c.id AS c FROM orders o RIGHT JOIN customers c ON c.id = o.customer_id",
            "SELECT o.id FROM orders o JOIN customers c ON c.id = o.customer_id",
            "SELECT o.id, c.id AS c FROM orders o JOIN (SELECT 1 AS id) c ON c.id = o.customer_id",
            "SELECT a.id, b.id AS b FROM orders a JOIN orders b ON a.id = b.id ORDER BY 1",
        ] {
            assert!(plan_join(refused, &mut keys).is_err(), "{refused}");
        }
        assert!(joins_tables("SELECT a.id FROM a, b").unwrap());
        assert!(!joins_tables("SELECT coalesce(id, 1) FROM a").unwrap());
    }

    fn rows(session: &mut Session<'_>, query: &str) -> Vec<String> {
        let mut found = Vec::new();
        session
            .execute(query, &mut |result| {
                found.extend(result.rows.iter().map(|row| {
                    row.iter().map(|value| value.to_text().unwrap_or_else(|| "-".to_owned())).collect::<Vec<_>>().join("|")
                }));
            })
            .unwrap_or_else(|error| panic!("{query}: {error}"));
        found.sort();
        found
    }

    #[test]
    fn joined_views_follow_every_base_table() {
        let views = [
            ("order_lines", "SELECT o.id, l.id AS line, c.id AS customer, c.name, l.amount FROM orders o JOIN customers c ON c.id = o.customer_id JOIN lines l ON l.order_id = o.id WHERE l.amount > 0"),
            ("order_customers", "SELECT o.id, c.name FROM orders o LEFT JOIN customers c ON c.id = o.customer_id"),
            ("unlined_orders", "SELECT o.id FROM orders o LEFT JOIN lines l ON l.order_id = o.id WHERE l.id IS NULL"),
            ("spending", "SELECT c.name, count(*) AS lines, sum(l.amount) AS spent FROM orders o, customers c, lines l WHERE c.id = o.customer_id AND l.order_id = o.id GROUP BY c.name"),
        ];
        let store = MemoryStore::default();
        let mut session = Session::new(&store);
        rows(
            &mut session,
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER);
             CREATE TABLE lines (id INTEGER PRIMARY KEY, order_id INTEGER REFERENCES orders ON DELETE CASCADE ON UPDATE CASCADE, amount INTEGER);
             INSERT INTO customers VALUES (1, 'Ada'), (2, 'Grace');
             INSERT INTO orders VALUES (10, 1), (11, 3);
             INSERT INTO lines VALUES (100, 10, 5)",
        );
        for (name, query) in views {
            rows(&mut session, &format!("CREATE INCREMENTAL MATERIALIZED VIEW {name} AS {query}"));
        }
        for change in [
            "INSERT INTO lines VALUES (101, 10, 7), (102, 11, 9), (103, 11, 0)",
            "INSERT INTO customers VALUES (3, 'Edsger')",
            "UPDATE customers SET name = 'Lovelace' WHERE id = 1",
            "UPDATE orders SET customer_id = 2 WHERE id = 10",
            "UPDATE lines SET amount = amount + 1, order_id = 10 WHERE id = 102",
            "DELETE FROM customers WHERE id = 3",
            "INSERT INTO orders VALUES (12, 2)",
            "DELETE FROM orders WHERE id = 10",
            "INSERT INTO lines VALUES (104, 12, 4)",
            "UPDATE orders SET id = 13 WHERE id = 11",
            "TRUNCATE lines",
        ] {
            rows(&mut session, change);
            for (name, query) in views {
                assert_eq!(rows(&mut session, &format!("SELECT * FROM {name}")), rows(&mut session, query), "{name} after {change}");
            }
        }
        for (name, _) in views {
            rows(&mut session, &format!("DROP MATERIALIZED VIEW {name}"));
        }
        rows(&mut session, "INSERT INTO lines VALUES (105, 12, 4)");
        assert!(rows(&mut session, "SELECT view FROM eggdb_internal.incremental_view_triggers").is_empty());
    }
}
