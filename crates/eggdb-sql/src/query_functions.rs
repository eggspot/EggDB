//! PostgreSQL's functions that run a query of their own while a statement runs: the ones that
//! map tables, queries, cursors, schemas and the database to XML, and `ts_rewrite` over a query.

use crate::ast::Expr;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::Evaluator;
use crate::string_functions::quote_literal;
use crate::types::{DefinedType, SqlType, Value};
use crate::xml_mapping::{self, Layout, MappedRows, MappedSchema, Place};

const REWRITE: &str = "ts_rewrite";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Table,
    Query,
    Cursor,
    Schema,
    Database,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Output {
    Rows,
    Schema,
    Both,
}

fn mapping(name: &str) -> Option<(Source, Output)> {
    let (source, output) = name.split_once("_to_xml")?;
    let source = match source {
        "table" => Source::Table,
        "query" => Source::Query,
        "cursor" => Source::Cursor,
        "schema" => Source::Schema,
        "database" => Source::Database,
        _ => return None,
    };
    let output = match output {
        "" => Output::Rows,
        "schema" => Output::Schema,
        "_and_xmlschema" if source != Source::Cursor => Output::Both,
        _ => return None,
    };
    Some((source, output))
}

/// Whether `name` is one of these functions, which only PostgreSQL's dialect has.
pub(crate) fn is_function(name: &str) -> bool {
    (name == REWRITE || mapping(name).is_some())
        && crate::constraints::current_dialect() == crate::Dialect::PostgreSql
}

pub(crate) fn result_type(name: &str) -> Option<SqlType> {
    match name {
        _ if !is_function(name) => None,
        REWRITE => Some(SqlType::Defined(DefinedType::TSQUERY)),
        _ => Some(SqlType::Text),
    }
}

/// The names of the function's parameters, for a call that names its arguments.
pub(crate) fn parameter_names(name: &str) -> Option<Vec<&'static str>> {
    let (source, output) = mapping(name).filter(|_| is_function(name))?;
    let mut names = match (source, output) {
        (Source::Table, _) => vec!["tbl"],
        (Source::Query, _) => vec!["query"],
        (Source::Cursor, Output::Rows) => vec!["cursor", "count"],
        (Source::Cursor, _) => vec!["cursor"],
        (Source::Schema, _) => vec!["schema"],
        (Source::Database, _) => Vec::new(),
    };
    names.extend(["nulls", "tableforest", "targetns"]);
    Some(names)
}

fn undefined(name: &str) -> SqlError {
    SqlError::new(SqlState::UNDEFINED_FUNCTION, format!("function {name} does not take these arguments")).with_hint(
        "No function matches the given name and argument types. You might need to add explicit type casts.",
    )
}

struct Runner<'e, 'a> {
    name: &'e str,
    evaluator: &'e Evaluator<'a>,
}

impl Runner<'_, '_> {
    fn query(&self, text: &str) -> SqlResult<MappedRows> {
        let Some(correlation) = self.evaluator.correlation else {
            return Err(SqlError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("{} runs a query, which an expression here cannot do", self.name),
            ));
        };
        crate::plpgsql::read_query(correlation.reader(), text)
    }

    fn texts(&self, text: &str) -> SqlResult<Vec<Vec<String>>> {
        let result = self.query(text)?;
        Ok(result
            .rows
            .iter()
            .map(|row| row.iter().map(|value| value.to_text().unwrap_or_default()).collect())
            .collect())
    }

    fn database(&self) -> SqlResult<String> {
        Ok(self.texts("SELECT current_database()")?.into_iter().flatten().next().unwrap_or_default())
    }

    fn place(&self, table: &Value) -> SqlResult<Place> {
        let written = table.to_text().unwrap_or_default();
        let found = self.texts(&format!(
            "SELECT current_database(), n.nspname, c.relname FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = {}::pg_catalog.regclass",
            quote_literal(&written)
        ))?;
        match found.into_iter().next().map(<[String; 3]>::try_from) {
            Some(Ok([database, schema, table])) => Ok(Place { database, schema, table }),
            _ => Err(SqlError::new(
                SqlState::UNDEFINED_TABLE,
                format!("relation \"{written}\" does not exist"),
            )),
        }
    }

    fn rows_of(&self, place: &Place, with_rows: bool) -> SqlResult<MappedRows> {
        let quoted = crate::pg_keywords::quote_ident;
        self.query(&format!(
            "SELECT * FROM {}.{}{}",
            quoted(&place.schema),
            quoted(&place.table),
            if with_rows { "" } else { " LIMIT 0" }
        ))
    }

    fn schema(&self, database: &str, name: &str, with_rows: bool) -> SqlResult<MappedSchema> {
        let tables = self.texts(&format!(
            "SELECT c.relname FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = {} AND c.relkind IN ('r', 'm', 'v') \
             AND pg_catalog.has_table_privilege(c.oid, 'SELECT') ORDER BY c.relname",
            quote_literal(name)
        ))?;
        let tables = tables
            .into_iter()
            .flatten()
            .map(|table| {
                let place = Place {
                    database: database.to_owned(),
                    schema: name.to_owned(),
                    table,
                };
                self.rows_of(&place, with_rows).map(|rows| (place, rows))
            })
            .collect::<SqlResult<Vec<_>>>()?;
        Ok(MappedSchema {
            name: name.to_owned(),
            tables,
        })
    }

    fn known_schema(&self, name: &str) -> SqlResult<()> {
        let found = self.texts(&format!(
            "SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = {}",
            quote_literal(name)
        ))?;
        match found.is_empty() {
            true => Err(SqlError::new(
                SqlState::INVALID_SCHEMA_NAME,
                format!("schema \"{name}\" does not exist"),
            )),
            false => Ok(()),
        }
    }

    fn schemas(&self) -> SqlResult<Vec<String>> {
        let found = self.texts(
            "SELECT n.nspname FROM pg_catalog.pg_namespace n WHERE n.nspname !~ '^pg_' \
             AND n.nspname <> 'information_schema' AND pg_catalog.has_schema_privilege(n.oid, 'USAGE') \
             AND EXISTS (SELECT 1 FROM pg_catalog.pg_class c WHERE c.relnamespace = n.oid AND c.relkind IN ('r', 'm', 'v')) \
             ORDER BY n.nspname",
        )?;
        Ok(found.into_iter().flatten().collect())
    }
}

fn of_rows(result: &MappedRows, place: Option<&Place>, layout: &Layout, output: Output, database: &str) -> SqlResult<String> {
    let schema = (output != Output::Rows).then(|| xml_mapping::schema_of_rows(result, place, layout, database));
    match (output, schema) {
        (Output::Schema, Some(schema)) => Ok(schema),
        (_, schema) => xml_mapping::document(
            result,
            place.map(|place| place.table.as_str()),
            layout,
            true,
            schema.as_deref(),
        ),
    }
}

fn of_schema(schema: &MappedSchema, layout: &Layout, outermost: bool, described: Option<&str>) -> SqlResult<String> {
    let parts = schema
        .tables
        .iter()
        .map(|(place, rows)| xml_mapping::document(rows, Some(&place.table), layout, false, None))
        .collect::<SqlResult<Vec<String>>>()?;
    Ok(xml_mapping::enclosing(&schema.name, layout, outermost, described, &parts))
}

fn mapped(runner: &Runner<'_, '_>, source: Source, output: Output, values: &[Value]) -> SqlResult<String> {
    let expected = parameter_names(runner.name).map_or(0, |names| names.len());
    let Some((named, [nulls, forest, namespace])) = values
        .split_last_chunk::<3>()
        .filter(|_| values.len() == expected)
    else {
        return Err(undefined(runner.name));
    };
    let flag = |value: &Value| match value {
        Value::Boolean(flag) => Ok(*flag),
        other => match crate::types::convert(other.clone(), SqlType::Boolean, crate::types::Conversion::Explicit)? {
            Value::Boolean(flag) => Ok(flag),
            _ => Err(undefined(runner.name)),
        },
    };
    let layout = Layout {
        nulls: flag(nulls)?,
        forest: flag(forest)?,
        namespace: namespace.to_text().unwrap_or_default(),
    };
    let with_rows = output != Output::Schema;
    let text = |at: usize| named.get(at).and_then(Value::to_text).unwrap_or_default();
    match source {
        Source::Table => {
            let place = runner.place(named.first().unwrap_or(&Value::Null))?;
            let rows = runner.rows_of(&place, with_rows)?;
            of_rows(&rows, Some(&place), &layout, output, &place.database)
        }
        Source::Query => of_rows(&runner.query(&text(0))?, None, &layout, output, &runner.database()?),
        Source::Cursor if output == Output::Schema => {
            let name = text(0);
            let columns = crate::portals::columns_of(&name).ok_or_else(|| crate::portals::missing(&name))?;
            of_rows(&MappedRows::new(columns, &[], Vec::new()), None, &layout, output, &runner.database()?)
        }
        Source::Cursor => {
            let count = named.get(1).and_then(Value::as_integer).unwrap_or(0);
            let result = crate::portals::fetch(&text(0), crate::portals::PortalDirection::Forward(count), false)?;
            of_rows(
                &MappedRows::new(result.columns.unwrap_or_default(), &[], result.rows),
                None,
                &layout,
                output,
                "",
            )
        }
        Source::Schema => {
            let name = text(0);
            runner.known_schema(&name)?;
            let database = runner.database()?;
            let schemas = [runner.schema(&database, &name, with_rows)?];
            let described = (output != Output::Rows)
                .then(|| xml_mapping::schema_of_schemas(&schemas, &layout, &database, false));
            match (output, described) {
                (Output::Schema, Some(described)) => Ok(described),
                (_, described) => of_schema(&schemas[0], &layout, true, described.as_deref()),
            }
        }
        Source::Database => {
            let database = runner.database()?;
            let schemas = runner
                .schemas()?
                .iter()
                .map(|name| runner.schema(&database, name, with_rows))
                .collect::<SqlResult<Vec<_>>>()?;
            let described = (output != Output::Rows)
                .then(|| xml_mapping::schema_of_schemas(&schemas, &layout, &database, true));
            match (output, described) {
                (Output::Schema, Some(described)) => Ok(described),
                (_, described) => {
                    let parts = schemas
                        .iter()
                        .map(|schema| of_schema(schema, &layout, false, None))
                        .collect::<SqlResult<Vec<String>>>()?;
                    Ok(xml_mapping::enclosing(&database, &layout, true, described.as_deref(), &parts))
                }
            }
        }
    }
}

fn rewritten(runner: &Runner<'_, '_>, values: &[Value]) -> SqlResult<Value> {
    match values {
        [query, target, substitute] => crate::text_search::rewritten(query, &[(target.clone(), substitute.clone())]),
        [query, statement] => {
            let result = runner.query(&statement.to_text().unwrap_or_default())?;
            let tsquery = Some(SqlType::Defined(DefinedType::TSQUERY));
            if result.columns.len() != 2 || result.columns.iter().any(|column| column.sql_type != tsquery) {
                return Err(SqlError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "ts_rewrite query must return two tsquery columns",
                ));
            }
            let pairs: Vec<(Value, Value)> = result
                .rows
                .into_iter()
                .filter_map(|row| <[Value; 2]>::try_from(row).ok())
                .filter(|[target, substitute]| !target.is_null() && !substitute.is_null())
                .map(|[target, substitute]| (target, substitute))
                .collect();
            crate::text_search::rewritten(query, &pairs)
        }
        _ => Err(undefined(REWRITE)),
    }
}

/// The value of a call of one of these functions.
pub(crate) fn evaluate(evaluator: &Evaluator<'_>, name: &str, arguments: &[Expr]) -> SqlResult<Value> {
    let mut values = Vec::with_capacity(arguments.len());
    for argument in arguments {
        values.push(evaluator.eval(argument, None)?);
    }
    if values.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let runner = Runner { name, evaluator };
    match mapping(name) {
        Some((source, output)) => mapped(&runner, source, output, &values).map(Value::Text),
        None => rewritten(&runner, &values),
    }
}

#[cfg(test)]
mod tests {
    use crate::memory_store::MemoryStore;
    use crate::server_view_tests::{farm, one, rows, run, state};

    const START: &str = "<hens xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">";

    #[test]
    fn a_table_and_a_query_become_xml() {
        let store = MemoryStore::default();
        let mut session = farm(&store);
        run(&mut session, &["DELETE FROM hens WHERE id > 1", "INSERT INTO hens VALUES (2, NULL)"]);
        assert_eq!(
            one(&mut session, "SELECT table_to_xml('hens', false, false, '')"),
            format!("{START}\n\n<row>\n  <id>1</id>\n  <name>ada</name>\n</row>\n\n<row>\n  <id>2</id>\n</row>\n\n</hens>\n")
        );
        assert_eq!(
            one(&mut session, "SELECT query_to_xml('SELECT name FROM hens WHERE id = 2', true, true, '')"),
            "<row xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\n  <name xsi:nil=\"true\"/>\n</row>\n\n"
        );
        assert_eq!(
            rows(
                &mut session,
                "SELECT t.table_name, (xpath('/row/c/text()', query_to_xml(format('SELECT count(*) AS c FROM %I.%I', \
                 t.table_schema, t.table_name), false, true, '')))[1]::text::int \
                 FROM information_schema.tables t WHERE t.table_schema = 'public'"
            ),
            ["hens|2"]
        );
        assert_eq!(state(&mut session, "SELECT query_to_xml('DELETE FROM hens', false, false, '')"), "0A000");
        assert_eq!(state(&mut session, "SELECT table_to_xml('geese', false, false, '')"), "42P01");
    }

    #[test]
    fn schemas_describe_the_types_of_the_columns() {
        let store = MemoryStore::default();
        let mut session = farm(&store);
        let schema = one(&mut session, "SELECT table_to_xmlschema('hens', false, false, 'urn:eggs')");
        for part in [
            "<xsd:schema\n    xmlns:xsd=\"http://www.w3.org/2001/XMLSchema\"\n    targetNamespace=\"urn:eggs\"\n    elementFormDefault=\"qualified\">",
            "<xsd:simpleType name=\"INTEGER\">\n  <xsd:restriction base=\"xsd:int\">\n    <xsd:maxInclusive value=\"2147483647\"/>",
            "<xsd:element name=\"id\" type=\"INTEGER\" minOccurs=\"0\"></xsd:element>",
            "maxOccurs=\"unbounded\"/>",
        ] {
            assert!(schema.contains(part), "{schema}");
        }
        let whole = one(&mut session, "SELECT schema_to_xml_and_xmlschema('public', false, false, '')");
        assert!(whole.starts_with("<public xmlns:xsi="), "{whole}");
        assert!(whole.contains("<xsd:element name=\"public\" type=\"SchemaType."), "{whole}");
        assert!(whole.contains("<hens>\n\n<row>\n  <id>1</id>"), "{whole}");
        assert!(one(&mut session, "SELECT database_to_xml(false, true, '')").contains("<public>\n\n<hens>\n  <id>1</id>"));
        assert_eq!(state(&mut session, "SELECT schema_to_xml('barn', false, false, '')"), "3F000");
    }

    #[test]
    fn a_cursor_gives_its_next_rows_as_xml() {
        let store = MemoryStore::default();
        let mut session = farm(&store);
        run(&mut session, &["BEGIN", "DECLARE flock CURSOR FOR SELECT id FROM hens ORDER BY id"]);
        let next = "SELECT cursor_to_xml('flock', 2, false, true, '')";
        assert_eq!(one(&mut session, next).matches("<id>").count(), 2);
        assert!(one(&mut session, next).contains("<id>3</id>"));
        assert_eq!(state(&mut session, "SELECT cursor_to_xml('flight', 1, false, true, '')"), "34000");
    }

    #[test]
    fn a_text_search_query_is_rewritten_by_values_and_by_a_query() {
        let store = MemoryStore::default();
        let mut session = farm(&store);
        run(
            &mut session,
            &[
                "CREATE TABLE aliases (t tsquery, s tsquery)",
                "INSERT INTO aliases VALUES ('new & york', 'big & apple | nyc')",
            ],
        );
        for (call, answer) in [
            ("ts_rewrite('a & b'::tsquery, 'a'::tsquery, 'c'::tsquery)", "'b' & 'c'"),
            ("ts_rewrite('a & b'::tsquery, 'a'::tsquery, ''::tsquery)", "'b'"),
            (
                "ts_rewrite('foo & new & york'::tsquery, 'SELECT t, s FROM aliases')",
                "'foo' & ( 'big' & 'apple' | 'nyc' )",
            ),
        ] {
            assert_eq!(one(&mut session, &format!("SELECT {call}")), answer, "{call}");
        }
        assert_eq!(state(&mut session, "SELECT ts_rewrite('a'::tsquery, 'SELECT 1')"), "22023");
    }
}
