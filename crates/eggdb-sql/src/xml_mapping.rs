//! How PostgreSQL maps tables and query results to XML and to XML Schema: the names, values and
//! type definitions of the SQL/XML standard (ISO/IEC 9075-14) that `table_to_xml`,
//! `query_to_xmlschema` and their like write.

use crate::arrays::ArrayElement;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::session::OutputColumn;
use crate::types::{DefinedKind, SqlType, Value};

const INSTANCE_NAMESPACE: &str = "http://www.w3.org/2001/XMLSchema-instance";
const SCHEMA_NAMESPACE: &str = "http://www.w3.org/2001/XMLSchema";
const DATE_PATTERN: &str = "\\p{Nd}{4}-\\p{Nd}{2}-\\p{Nd}{2}";
const TIME_PATTERN: &str = "\\p{Nd}{2}:\\p{Nd}{2}:\\p{Nd}{2}";
const ZONE_PATTERN: &str = "(\\+|-)\\p{Nd}{2}:\\p{Nd}{2}";

/// A column of a mapped result, and whether its values are XML already.
pub(crate) struct MappedColumn {
    pub(crate) name: String,
    pub(crate) sql_type: Option<SqlType>,
    pub(crate) is_xml: bool,
}

/// Rows to map, with their columns.
pub(crate) struct MappedRows {
    pub(crate) columns: Vec<MappedColumn>,
    pub(crate) rows: Vec<Vec<Value>>,
}

impl MappedRows {
    pub(crate) fn new(columns: Vec<OutputColumn>, xml: &[bool], rows: Vec<Vec<Value>>) -> Self {
        let columns = columns
            .into_iter()
            .enumerate()
            .map(|(at, column)| MappedColumn {
                name: column.name,
                sql_type: column.sql_type,
                is_xml: xml.get(at).copied().unwrap_or(false),
            })
            .collect();
        Self { columns, rows }
    }
}

/// The choices every mapping function takes.
#[derive(Debug, Clone)]
pub(crate) struct Layout {
    /// NULL columns are written with `xsi:nil` instead of being left out.
    pub(crate) nulls: bool,
    /// Each row is an element of its own, with none around them all.
    pub(crate) forest: bool,
    pub(crate) namespace: String,
}

/// The place of a mapped table: its database, schema and name.
#[derive(Debug, Clone)]
pub(crate) struct Place {
    pub(crate) database: String,
    pub(crate) schema: String,
    pub(crate) table: String,
}

impl Place {
    fn joined(&self, kind: &str) -> String {
        dotted(&[kind, &self.database, &self.schema, &self.table])
    }
}

fn dotted(parts: &[&str]) -> String {
    let (first, rest) = parts.split_first().unwrap_or((&"", &[]));
    let mut out = (*first).to_owned();
    for part in rest {
        out.push('.');
        out.push_str(&xml_name(part, true, true));
    }
    out
}

fn may_start_name(character: char) -> bool {
    character.is_alphabetic() || character == '_'
}

fn may_continue_name(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '_' | '-' | '.' | '\u{b7}' | '\u{300}'..='\u{36f}' | '\u{203f}'..='\u{2040}')
}

/// The XML name of the SQL identifier `name`: characters a name may not hold are written as
/// `_xHHHH_`. `fully` also escapes every colon and a leading `xml`.
pub(crate) fn xml_name(name: &str, fully: bool, periods: bool) -> String {
    let mut out = String::with_capacity(name.len());
    let starts_with_xml = name.get(..3).is_some_and(|start| start.eq_ignore_ascii_case("xml"));
    let mut characters = name.char_indices().peekable();
    while let Some((at, character)) = characters.next() {
        let next_is_x = characters.peek().is_some_and(|(_, next)| *next == 'x');
        let escaped = match character {
            ':' => at == 0 || fully,
            '_' => next_is_x,
            '.' if periods => true,
            _ if at == 0 && fully && starts_with_xml => true,
            _ if at == 0 => !may_start_name(character),
            _ => character != ':' && !may_continue_name(character),
        };
        if escaped {
            out.push_str(&format!("_x{:04X}_", u32::from(character)));
        } else {
            out.push(character);
        }
    }
    out
}

fn infinite(what: &str, plural: &str) -> SqlError {
    SqlError::new(SqlState::DATETIME_FIELD_OVERFLOW, format!("{what} out of range"))
        .with_detail(format!("XML does not support infinite {plural} values."))
}

fn with_full_offset(text: String) -> String {
    let short_offset = text
        .rfind(['+', '-'])
        .is_some_and(|at| text.contains('T') && text.len() - at == 3);
    if short_offset { text + ":00" } else { text }
}

/// The XML text of one value; `None` for NULL.
fn value_text(value: &Value, is_xml: bool) -> SqlResult<Option<String>> {
    Ok(Some(match value {
        Value::Null => return Ok(None),
        Value::Boolean(flag) => flag.to_string(),
        Value::Date(days) if crate::datetime::is_infinite_date(*days) => return Err(infinite("date", "date")),
        Value::Timestamp(micros) | Value::TimestampTz(micros) if crate::datetime::is_infinite_timestamp(*micros) => {
            return Err(infinite("timestamp", "timestamp"));
        }
        Value::Date(days) => crate::datetime::format_date(*days),
        Value::Timestamp(micros) => crate::datetime::format_timestamp(*micros).replacen(' ', "T", 1),
        Value::TimestampTz(micros) => {
            with_full_offset(crate::datetime::format_timestamptz(*micros).replacen(' ', "T", 1))
        }
        Value::Bytea(bytes) if crate::postgresql_settings::xml_writes_hexadecimal() => {
            bytes.iter().map(|byte| format!("{byte:02X}")).collect()
        }
        Value::Bytea(bytes) => eggdb_crypto::base64_encode(bytes),
        Value::Array(array) => {
            let mut out = String::new();
            for item in crate::array_dimensions::leaves(array) {
                if let Some(text) = value_text(item, false)? {
                    out.push_str(&format!("<element>{text}</element>"));
                }
            }
            out
        }
        other => {
            let text = other.to_text().unwrap_or_default();
            if is_xml { text } else { crate::xml_functions::escaped(&text, false) }
        }
    }))
}

fn namespace_attribute(namespace: &str) -> String {
    match namespace {
        "" => String::new(),
        namespace => format!(" xmlns=\"{}\"", crate::xml_functions::escaped(namespace, true)),
    }
}

/// The start tag of a mapped table, row, schema or database. `outermost` ones declare the
/// namespaces; `described` ones point at the schema that comes with them.
fn start_tag(out: &mut String, name: &str, layout: &Layout, outermost: bool, described: bool) {
    out.push_str(&format!("<{name}"));
    if outermost {
        out.push_str(&format!(" xmlns:xsi=\"{INSTANCE_NAMESPACE}\""));
        out.push_str(&namespace_attribute(&layout.namespace));
    }
    if described {
        out.push_str(&match layout.namespace.as_str() {
            "" => " xsi:noNamespaceSchemaLocation=\"#\"".to_owned(),
            namespace => format!(
                " xsi:schemaLocation=\"{} #\"",
                crate::xml_functions::escaped(namespace, true)
            ),
        });
    }
    out.push_str(">\n");
}

/// A mapped table or query result. `name` is the table's, `None` for a query. `schema` is an
/// XML Schema to put inside it, before the rows.
pub(crate) fn document(
    result: &MappedRows,
    name: Option<&str>,
    layout: &Layout,
    outermost: bool,
    schema: Option<&str>,
) -> SqlResult<String> {
    let element = match name {
        Some(name) => xml_name(name, true, false),
        None => if layout.forest { "row" } else { "table" }.to_owned(),
    };
    let names: Vec<String> = result.columns.iter().map(|column| xml_name(&column.name, true, false)).collect();
    let mut out = String::new();
    if !layout.forest {
        start_tag(&mut out, &element, layout, outermost, schema.is_some());
        out.push('\n');
    }
    if let Some(schema) = schema {
        out.push_str(schema);
        out.push_str("\n\n");
    }
    for row in &result.rows {
        crate::cancel::check()?;
        if layout.forest {
            start_tag(&mut out, &element, layout, outermost, schema.is_some());
        } else {
            out.push_str("<row>\n");
        }
        for ((name, column), value) in names.iter().zip(&result.columns).zip(row) {
            match value_text(value, column.is_xml)? {
                Some(text) => out.push_str(&format!("  <{name}>{text}</{name}>\n")),
                None if layout.nulls => out.push_str(&format!("  <{name} xsi:nil=\"true\"/>\n")),
                None => {}
            }
        }
        out.push_str(&if layout.forest { format!("</{element}>\n\n") } else { "</row>\n\n".to_owned() });
        crate::memory::check_value_bytes(out.len())?;
    }
    if !layout.forest {
        out.push_str(&format!("</{element}>\n"));
    }
    Ok(out)
}

/// The element of a schema or a database around what it holds.
pub(crate) fn enclosing(name: &str, layout: &Layout, outermost: bool, schema: Option<&str>, parts: &[String]) -> String {
    let element = xml_name(name, true, false);
    let mut out = String::new();
    start_tag(&mut out, &element, layout, outermost, schema.is_some());
    out.push('\n');
    if let Some(schema) = schema {
        out.push_str(schema);
        out.push_str("\n\n");
    }
    for part in parts {
        out.push_str(part);
        out.push('\n');
    }
    out.push_str(&format!("</{element}>\n"));
    out
}

fn sized(name: &str, size: Option<impl std::fmt::Display>) -> String {
    size.map_or_else(|| name.to_owned(), |size| format!("{name}_{size}"))
}

/// The name of a SQL type in an XML Schema.
fn type_name(column: &MappedColumn, database: &str) -> String {
    let Some(sql_type) = column.sql_type else {
        return dotted(&["UDT", database, "pg_catalog", "text"]);
    };
    if column.is_xml {
        return "XML".to_owned();
    }
    match sql_type {
        SqlType::Bpchar(size) => sized("CHAR", size),
        SqlType::Varchar(size) => sized("VARCHAR", size),
        SqlType::Numeric(None) => "NUMERIC".to_owned(),
        SqlType::Numeric(Some(size)) => format!("NUMERIC_{}_{}", size.precision, size.scale),
        SqlType::SmallInt => "SMALLINT".to_owned(),
        SqlType::Integer => "INTEGER".to_owned(),
        SqlType::BigInt => "BIGINT".to_owned(),
        SqlType::Real => "REAL".to_owned(),
        SqlType::Double => "DOUBLE".to_owned(),
        SqlType::Boolean => "BOOLEAN".to_owned(),
        SqlType::Time(size) => sized("TIME", size),
        SqlType::TimeTz(size) => sized("TIME_WTZ", size),
        SqlType::Timestamp(size) => sized("TIMESTAMP", size),
        SqlType::TimestampTz(size) => sized("TIMESTAMP_WTZ", size),
        SqlType::Date => "DATE".to_owned(),
        SqlType::Defined(defined) => {
            let kind = if defined.kind == DefinedKind::Domain { "Domain" } else { "UDT" };
            let shown = crate::user_types::type_name(defined);
            let (schema, name) = shown.split_once('.').unwrap_or(("public", &shown));
            dotted(&[kind, database, schema, name])
        }
        other => dotted(&["UDT", database, "pg_catalog", other.internal_name()]),
    }
}

fn restriction(base: &str, facets: &[String]) -> String {
    let mut out = format!("  <xsd:restriction base=\"{base}\">\n");
    for facet in facets {
        out.push_str(&format!("    {facet}\n"));
    }
    out.push_str("  </xsd:restriction>\n");
    out
}

fn limits(least: i64, most: i64) -> Vec<String> {
    vec![format!("<xsd:maxInclusive value=\"{most}\"/>"), format!("<xsd:minInclusive value=\"{least}\"/>")]
}

fn pattern(parts: &[&str], precision: Option<u8>, zone: bool) -> Vec<String> {
    let fraction = match precision {
        None => "(.\\p{Nd}+)?".to_owned(),
        Some(0) => String::new(),
        Some(digits) => format!(".\\p{{Nd}}{{{digits}}}"),
    };
    let zone = if zone { ZONE_PATTERN } else { "" };
    vec![format!("<xsd:pattern value=\"{}{fraction}{zone}\"/>", parts.concat())]
}

/// The definition of the type a column has.
fn type_definition(column: &MappedColumn, database: &str) -> String {
    let name = type_name(column, database);
    if column.is_xml {
        return format!(
            "<xsd:complexType name=\"{name}\" mixed=\"true\">\n  <xsd:sequence>\n    <xsd:any name=\"element\" \
             minOccurs=\"0\" maxOccurs=\"unbounded\" processContents=\"skip\"/>\n  </xsd:sequence>\n</xsd:complexType>\n"
        );
    }
    let body = match column.sql_type {
        Some(SqlType::Bpchar(size) | SqlType::Varchar(size)) => {
            let facets: Vec<String> = size.map(|size| format!("<xsd:maxLength value=\"{size}\"/>")).into_iter().collect();
            restriction("xsd:string", &facets)
        }
        Some(SqlType::Text) | None => restriction("xsd:string", &[]),
        Some(SqlType::Bytea) if crate::postgresql_settings::xml_writes_hexadecimal() => restriction("xsd:hexBinary", &[]),
        Some(SqlType::Bytea) => restriction("xsd:base64Binary", &[]),
        Some(SqlType::Numeric(Some(size))) => restriction(
            "xsd:decimal",
            &[
                format!("<xsd:totalDigits value=\"{}\"/>", size.precision),
                format!("<xsd:fractionDigits value=\"{}\"/>", size.scale),
            ],
        ),
        Some(SqlType::SmallInt) => restriction("xsd:short", &limits(i16::MIN.into(), i16::MAX.into())),
        Some(SqlType::Integer) => restriction("xsd:int", &limits(i32::MIN.into(), i32::MAX.into())),
        Some(SqlType::BigInt) => restriction("xsd:long", &limits(i64::MIN, i64::MAX)),
        Some(SqlType::Real) => restriction("xsd:float", &[]),
        Some(SqlType::Double) => restriction("xsd:double", &[]),
        Some(SqlType::Boolean) => restriction("xsd:boolean", &[]),
        Some(SqlType::Time(precision)) => restriction("xsd:time", &pattern(&[TIME_PATTERN], precision, false)),
        Some(SqlType::TimeTz(precision)) => restriction("xsd:time", &pattern(&[TIME_PATTERN], precision, true)),
        Some(SqlType::Timestamp(precision)) => {
            restriction("xsd:dateTime", &pattern(&[DATE_PATTERN, "T", TIME_PATTERN], precision, false))
        }
        Some(SqlType::TimestampTz(precision)) => {
            restriction("xsd:dateTime", &pattern(&[DATE_PATTERN, "T", TIME_PATTERN], precision, true))
        }
        Some(SqlType::Date) => restriction("xsd:date", &pattern(&[DATE_PATTERN], Some(0), false)),
        Some(SqlType::Defined(defined)) if defined.kind == DefinedKind::Domain => {
            let base = MappedColumn {
                name: String::new(),
                sql_type: crate::user_types::domain_base(defined.oid),
                is_xml: false,
            };
            restriction(&type_name(&base, database), &[])
        }
        _ => String::new(),
    };
    format!("<xsd:simpleType name=\"{name}\">\n{body}</xsd:simpleType>\n")
}

/// The definitions of the types the results use, each once, a domain's base before it.
fn type_definitions<'r>(results: impl Iterator<Item = &'r MappedRows>, database: &str) -> String {
    let mut named: Vec<String> = Vec::new();
    let mut out = String::new();
    let mut define = |column: &MappedColumn| {
        let name = type_name(column, database);
        if !named.contains(&name) {
            named.push(name);
            out.push_str(&type_definition(column, database));
            out.push('\n');
        }
    };
    for column in results.flat_map(|result| &result.columns) {
        if let Some(SqlType::Defined(defined)) = column.sql_type
            && defined.kind == DefinedKind::Domain
        {
            define(&MappedColumn {
                name: String::new(),
                sql_type: crate::user_types::domain_base(defined.oid),
                is_xml: false,
            });
        }
        define(column);
    }
    out
}

/// The definitions of a table's row and, unless rows stand alone, of the table.
fn table_definitions(result: &MappedRows, layout: &Layout, database: &str, row: &str, table: &str) -> String {
    let mut out = format!("<xsd:complexType name=\"{row}\">\n  <xsd:sequence>\n");
    for column in &result.columns {
        out.push_str(&format!(
            "    <xsd:element name=\"{}\" type=\"{}\"{}></xsd:element>\n",
            xml_name(&column.name, true, false),
            type_name(column, database),
            if layout.nulls { " nillable=\"true\"" } else { " minOccurs=\"0\"" }
        ));
    }
    out.push_str("  </xsd:sequence>\n</xsd:complexType>\n\n");
    if !layout.forest {
        out.push_str(&format!(
            "<xsd:complexType name=\"{table}\">\n  <xsd:sequence>\n    <xsd:element name=\"row\" type=\"{row}\" \
             minOccurs=\"0\" maxOccurs=\"unbounded\"/>\n  </xsd:sequence>\n</xsd:complexType>\n\n"
        ));
    }
    out
}

fn schema_document(layout: &Layout, body: &str) -> String {
    let target = match layout.namespace.as_str() {
        "" => String::new(),
        namespace => format!(
            "\n    targetNamespace=\"{}\"\n    elementFormDefault=\"qualified\"",
            crate::xml_functions::escaped(namespace, true)
        ),
    };
    format!("<xsd:schema\n    xmlns:xsd=\"{SCHEMA_NAMESPACE}\"{target}>\n\n{body}</xsd:schema>")
}

/// The XML Schema of a table, or of a query result when it has no place.
pub(crate) fn schema_of_rows(result: &MappedRows, place: Option<&Place>, layout: &Layout, database: &str) -> String {
    let (element, row, table) = match place {
        Some(place) => (xml_name(&place.table, true, false), place.joined("RowType"), place.joined("TableType")),
        None => (
            if layout.forest { "row" } else { "table" }.to_owned(),
            "RowType".to_owned(),
            "TableType".to_owned(),
        ),
    };
    let mut body = type_definitions(std::iter::once(result), database);
    body.push_str(&table_definitions(result, layout, database, &row, &table));
    let whole = if layout.forest { &row } else { &table };
    body.push_str(&format!("<xsd:element name=\"{element}\" type=\"{whole}\"/>\n\n"));
    schema_document(layout, &body)
}

/// A schema of the database with its tables, for their common XML Schema.
pub(crate) struct MappedSchema {
    pub(crate) name: String,
    pub(crate) tables: Vec<(Place, MappedRows)>,
}

fn schema_type(schema: &MappedSchema, layout: &Layout, database: &str) -> String {
    let group = if layout.forest { "sequence" } else { "all" };
    let mut out = format!(
        "<xsd:complexType name=\"{}\">\n  <xsd:{group}>\n",
        dotted(&["SchemaType", database, &schema.name])
    );
    for (place, _) in &schema.tables {
        let element = xml_name(&place.table, true, false);
        out.push_str(&if layout.forest {
            format!(
                "    <xsd:element name=\"{element}\" type=\"{}\" minOccurs=\"0\" maxOccurs=\"unbounded\"/>\n",
                place.joined("RowType")
            )
        } else {
            format!("    <xsd:element name=\"{element}\" type=\"{}\"/>\n", place.joined("TableType"))
        });
    }
    out.push_str(&format!("  </xsd:{group}>\n</xsd:complexType>\n\n"));
    out
}

/// The XML Schema of whole schemas: of one alone, or of a `whole_database`.
pub(crate) fn schema_of_schemas(schemas: &[MappedSchema], layout: &Layout, database: &str, whole_database: bool) -> String {
    let tables = || schemas.iter().flat_map(|schema| &schema.tables);
    let mut body = type_definitions(tables().map(|(_, result)| result), database);
    for (place, result) in tables() {
        body.push_str(&table_definitions(
            result,
            layout,
            database,
            &place.joined("RowType"),
            &place.joined("TableType"),
        ));
    }
    for schema in schemas {
        body.push_str(&schema_type(schema, layout, database));
    }
    let typed = |schema: &MappedSchema| {
        format!(
            "<xsd:element name=\"{}\" type=\"{}\"/>\n",
            xml_name(&schema.name, true, false),
            dotted(&["SchemaType", database, &schema.name])
        )
    };
    if whole_database {
        let catalog = dotted(&["CatalogType", database]);
        body.push_str(&format!("<xsd:complexType name=\"{catalog}\">\n  <xsd:all>\n"));
        for schema in schemas {
            body.push_str(&format!("    {}", typed(schema)));
        }
        body.push_str("  </xsd:all>\n</xsd:complexType>\n\n");
        body.push_str(&format!("<xsd:element name=\"{}\" type=\"{catalog}\"/>\n\n", xml_name(database, true, false)));
    } else {
        for schema in schemas {
            body.push_str(&typed(schema));
            body.push('\n');
        }
    }
    schema_document(layout, &body)
}

/// Whether arrays of `element` are written as a list of elements, as every array is.
#[cfg(test)]
fn shows_as_elements(element: ArrayElement, items: Vec<Value>) -> String {
    let array = Value::Array(Box::new(crate::arrays::ArrayValue::new(element, items)));
    value_text(&array, false).unwrap().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_become_names_that_xml_allows() {
        assert_eq!(xml_name("egg size", true, false), "egg_x0020_size");
        assert_eq!(xml_name("1st", true, false), "_x0031_st");
        assert_eq!(xml_name("xmlish", true, false), "_x0078_mlish");
        assert_eq!(xml_name("a_x", true, false), "a_x005F_x");
        assert_eq!(xml_name("a.b", true, true), "a_x002E_b");
        assert_eq!(xml_name("a:b", false, false), "a:b");
    }

    #[test]
    fn values_follow_xml_schema() {
        let text = |value: Value| value_text(&value, false).unwrap().unwrap();
        assert_eq!(text(Value::Boolean(true)), "true");
        assert_eq!(text(Value::Timestamp(0)), "2000-01-01T00:00:00");
        assert_eq!(text(Value::Text("a<b".to_owned())), "a&lt;b");
        assert_eq!(text(Value::Bytea(vec![1, 2])), "AQI=");
        assert_eq!(shows_as_elements(ArrayElement::Integer, vec![Value::Integer(1), Value::Null]), "<element>1</element>");
        assert_eq!(value_text(&Value::Date(i32::MAX), false).unwrap_err().state().code(), "22008");
    }
}
