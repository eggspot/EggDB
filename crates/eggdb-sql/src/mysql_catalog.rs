//! MySQL's `information_schema` for the MySQL dialect, as DBeaver, MySQL Workbench and
//! Connector/J read it: the tables, columns, keys and constraints of the database, built from the
//! same catalog snapshot as PostgreSQL's `information_schema`, in MySQL's shapes and words
//! (`BASE TABLE`, `int`, `varchar(40)`, `PRI`, `auto_increment`, the constraint `PRIMARY`), plus
//! the fixed answers about engines, character sets, collations and the process list.

use crate::information_schema::{self, InformationRelation};
use crate::pg_catalog::{CatalogColumn, CatalogSnapshot};
use crate::types::{SqlType, Value};
use std::collections::{HashMap, HashSet};

const NAME: SqlType = SqlType::Varchar(Some(64));
const TEXT: SqlType = SqlType::Text;
const NUMBER: SqlType = SqlType::BigInt;
const STAMP: SqlType = SqlType::Timestamp(None);
const CATALOG: &str = "def";
const ENGINE: &str = "InnoDB";
const CHARACTER_SET: &str = "utf8mb4";
const COLLATION: &str = "utf8mb4_0900_ai_ci";
const FIRST_OID: u32 = 13_400;
const POSTGRESQL_DEFAULT_SCHEMA: &str = "public";

const fn column(name: &'static str, sql_type: SqlType) -> CatalogColumn {
    CatalogColumn { name, sql_type }
}

/// A view of MySQL's `information_schema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MySqlRelation {
    Schemata,
    Tables,
    Columns,
    Statistics,
    KeyColumnUsage,
    TableConstraints,
    ReferentialConstraints,
    Views,
    Routines,
    Parameters,
    Triggers,
    Events,
    Partitions,
    Engines,
    CharacterSets,
    Collations,
    Plugins,
    ProcessList,
    StatementDigests,
}

const PERFORMANCE_SCHEMA: &str = "performance_schema";
const PICOSECONDS_PER_MILLISECOND: f64 = 1e9;

const STATEMENT_DIGESTS: &[CatalogColumn] = &[
    column("schema_name", NAME),
    column("digest", SqlType::Varchar(Some(64))),
    column("digest_text", TEXT),
    column("count_star", NUMBER),
    column("sum_timer_wait", NUMBER),
    column("min_timer_wait", NUMBER),
    column("avg_timer_wait", NUMBER),
    column("max_timer_wait", NUMBER),
    column("sum_rows_affected", NUMBER),
    column("sum_rows_sent", NUMBER),
    column("first_seen", STAMP),
    column("last_seen", STAMP),
];

const SCHEMATA: &[CatalogColumn] = &[
    column("catalog_name", NAME),
    column("schema_name", NAME),
    column("default_character_set_name", NAME),
    column("default_collation_name", NAME),
    column("sql_path", TEXT),
    column("default_encryption", NAME),
];

const TABLES: &[CatalogColumn] = &[
    column("table_catalog", NAME),
    column("table_schema", NAME),
    column("table_name", NAME),
    column("table_type", NAME),
    column("engine", NAME),
    column("version", NUMBER),
    column("row_format", NAME),
    column("table_rows", NUMBER),
    column("avg_row_length", NUMBER),
    column("data_length", NUMBER),
    column("max_data_length", NUMBER),
    column("index_length", NUMBER),
    column("data_free", NUMBER),
    column("auto_increment", NUMBER),
    column("create_time", STAMP),
    column("update_time", STAMP),
    column("check_time", STAMP),
    column("table_collation", NAME),
    column("checksum", NUMBER),
    column("create_options", TEXT),
    column("table_comment", TEXT),
];

const COLUMNS: &[CatalogColumn] = &[
    column("table_catalog", NAME),
    column("table_schema", NAME),
    column("table_name", NAME),
    column("column_name", NAME),
    column("ordinal_position", NUMBER),
    column("column_default", TEXT),
    column("is_nullable", NAME),
    column("data_type", NAME),
    column("character_maximum_length", NUMBER),
    column("character_octet_length", NUMBER),
    column("numeric_precision", NUMBER),
    column("numeric_scale", NUMBER),
    column("datetime_precision", NUMBER),
    column("character_set_name", NAME),
    column("collation_name", NAME),
    column("column_type", TEXT),
    column("column_key", NAME),
    column("extra", NAME),
    column("privileges", NAME),
    column("column_comment", TEXT),
    column("generation_expression", TEXT),
    column("srs_id", NUMBER),
];

const STATISTICS: &[CatalogColumn] = &[
    column("table_catalog", NAME),
    column("table_schema", NAME),
    column("table_name", NAME),
    column("non_unique", NUMBER),
    column("index_schema", NAME),
    column("index_name", NAME),
    column("seq_in_index", NUMBER),
    column("column_name", NAME),
    column("collation", NAME),
    column("cardinality", NUMBER),
    column("sub_part", NUMBER),
    column("packed", NAME),
    column("nullable", NAME),
    column("index_type", NAME),
    column("comment", NAME),
    column("index_comment", NAME),
    column("is_visible", NAME),
    column("expression", TEXT),
];

const KEY_COLUMN_USAGE: &[CatalogColumn] = &[
    column("constraint_catalog", NAME),
    column("constraint_schema", NAME),
    column("constraint_name", NAME),
    column("table_catalog", NAME),
    column("table_schema", NAME),
    column("table_name", NAME),
    column("column_name", NAME),
    column("ordinal_position", NUMBER),
    column("position_in_unique_constraint", NUMBER),
    column("referenced_table_schema", NAME),
    column("referenced_table_name", NAME),
    column("referenced_column_name", NAME),
];

const TABLE_CONSTRAINTS: &[CatalogColumn] = &[
    column("constraint_catalog", NAME),
    column("constraint_schema", NAME),
    column("constraint_name", NAME),
    column("table_schema", NAME),
    column("table_name", NAME),
    column("constraint_type", NAME),
    column("enforced", NAME),
];

const REFERENTIAL_CONSTRAINTS: &[CatalogColumn] = &[
    column("constraint_catalog", NAME),
    column("constraint_schema", NAME),
    column("constraint_name", NAME),
    column("unique_constraint_catalog", NAME),
    column("unique_constraint_schema", NAME),
    column("unique_constraint_name", NAME),
    column("match_option", NAME),
    column("update_rule", NAME),
    column("delete_rule", NAME),
    column("table_name", NAME),
    column("referenced_table_name", NAME),
];

const VIEWS: &[CatalogColumn] = &[
    column("table_catalog", NAME),
    column("table_schema", NAME),
    column("table_name", NAME),
    column("view_definition", TEXT),
    column("check_option", NAME),
    column("is_updatable", NAME),
    column("definer", NAME),
    column("security_type", NAME),
    column("character_set_client", NAME),
    column("collation_connection", NAME),
];

const ROUTINES: &[CatalogColumn] = &[
    column("specific_name", NAME),
    column("routine_catalog", NAME),
    column("routine_schema", NAME),
    column("routine_name", NAME),
    column("routine_type", NAME),
    column("data_type", NAME),
    column("dtd_identifier", TEXT),
    column("routine_body", NAME),
    column("routine_definition", TEXT),
    column("external_language", NAME),
    column("parameter_style", NAME),
    column("is_deterministic", NAME),
    column("sql_data_access", NAME),
    column("security_type", NAME),
    column("sql_mode", TEXT),
    column("definer", NAME),
    column("routine_comment", TEXT),
    column("character_set_client", NAME),
    column("collation_connection", NAME),
    column("database_collation", NAME),
];

const PARAMETERS: &[CatalogColumn] = &[
    column("specific_catalog", NAME),
    column("specific_schema", NAME),
    column("specific_name", NAME),
    column("ordinal_position", NUMBER),
    column("parameter_mode", NAME),
    column("parameter_name", NAME),
    column("data_type", NAME),
    column("dtd_identifier", TEXT),
    column("routine_type", NAME),
];

const TRIGGERS: &[CatalogColumn] = &[
    column("trigger_catalog", NAME),
    column("trigger_schema", NAME),
    column("trigger_name", NAME),
    column("event_manipulation", NAME),
    column("event_object_catalog", NAME),
    column("event_object_schema", NAME),
    column("event_object_table", NAME),
    column("action_order", NUMBER),
    column("action_condition", TEXT),
    column("action_statement", TEXT),
    column("action_orientation", NAME),
    column("action_timing", NAME),
    column("action_reference_old_table", NAME),
    column("action_reference_new_table", NAME),
    column("action_reference_old_row", NAME),
    column("action_reference_new_row", NAME),
    column("created", STAMP),
    column("sql_mode", TEXT),
    column("definer", NAME),
    column("character_set_client", NAME),
    column("collation_connection", NAME),
    column("database_collation", NAME),
];

fn trigger_body(text: &str) -> String {
    let lowered = text.to_ascii_lowercase();
    match lowered.find("for each row") {
        Some(at) => text[at + "for each row".len()..].trim().to_owned(),
        None => text.trim().to_owned(),
    }
}

fn trigger_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    let mut order: std::collections::HashMap<(usize, &'static str, &'static str), i64> =
        std::collections::HashMap::new();
    for entry in &snapshot.triggers {
        let definition = &entry.definition;
        if definition.dialect != crate::dialect::Dialect::MySql {
            continue;
        }
        let Some(relation) = snapshot.relations.get(entry.relation) else {
            continue;
        };
        let schema = mysql_schema(snapshot, Some(relation.schema.clone()));
        let timing = match definition.timing {
            crate::triggers::TriggerTiming::Before => "BEFORE",
            crate::triggers::TriggerTiming::After => "AFTER",
            crate::triggers::TriggerTiming::InsteadOf => "INSTEAD OF",
        };
        for event in definition.events.listed() {
            let manipulation = match event {
                crate::triggers::TriggerEvent::Insert => "INSERT",
                crate::triggers::TriggerEvent::Update => "UPDATE",
                crate::triggers::TriggerEvent::Delete => "DELETE",
                crate::triggers::TriggerEvent::Truncate => continue,
            };
            let position = order
                .entry((entry.relation, timing, manipulation))
                .or_insert(0);
            *position += 1;
            rows.push(build(
                TRIGGERS,
                vec![
                    ("trigger_catalog", text(CATALOG)),
                    ("trigger_schema", schema.clone()),
                    ("trigger_name", Value::Text(definition.name.clone())),
                    ("event_manipulation", text(manipulation)),
                    ("event_object_catalog", text(CATALOG)),
                    ("event_object_schema", schema.clone()),
                    ("event_object_table", Value::Text(relation.name.clone())),
                    ("action_order", Value::BigInt(*position)),
                    ("action_statement", Value::Text(trigger_body(&definition.text))),
                    ("action_orientation", text("ROW")),
                    ("action_timing", text(timing)),
                    ("action_reference_old_row", text("OLD")),
                    ("action_reference_new_row", text("NEW")),
                    ("sql_mode", text("ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION")),
                    ("definer", Value::Text(format!("{}@%", snapshot.user))),
                    ("character_set_client", text(CHARACTER_SET)),
                    ("collation_connection", text(COLLATION)),
                    ("database_collation", text(COLLATION)),
                ],
            ));
        }
    }
    rows
}

const EVENTS: &[CatalogColumn] = &[
    column("event_catalog", NAME),
    column("event_schema", NAME),
    column("event_name", NAME),
    column("definer", NAME),
    column("time_zone", NAME),
    column("event_body", NAME),
    column("event_definition", TEXT),
    column("event_type", NAME),
    column("execute_at", STAMP),
    column("interval_value", NAME),
    column("interval_field", NAME),
    column("sql_mode", TEXT),
    column("starts", STAMP),
    column("ends", STAMP),
    column("status", NAME),
    column("on_completion", NAME),
    column("created", STAMP),
    column("last_altered", STAMP),
    column("last_executed", STAMP),
    column("event_comment", TEXT),
    column("originator", NUMBER),
    column("character_set_client", NAME),
    column("collation_connection", NAME),
    column("database_collation", NAME),
];

fn event_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let stamp = |seconds: Option<i64>| {
        seconds
            .and_then(crate::mysql_date_functions::micros_of_epoch_seconds)
            .and_then(|utc| crate::datetime::utc_to_local(utc).ok())
            .map_or(Value::Null, Value::Timestamp)
    };
    let mut rows: Vec<Vec<Value>> = snapshot
        .mysql_events
        .iter()
        .map(|event| {
            let field = |name: &str| {
                event
                    .iter()
                    .find(|(column, _)| column == name)
                    .map_or(Value::Null, |(_, value)| value.clone())
            };
            let number = |name: &str| match field(name) {
                Value::BigInt(number) => Some(number),
                Value::Integer(number) => Some(i64::from(number)),
                _ => None,
            };
            let flag = |name: &str| matches!(field(name), Value::Boolean(true));
            let recurring = !matches!(field("interval_value"), Value::Null);
            build(
                EVENTS,
                vec![
                    ("event_catalog", text(CATALOG)),
                    ("event_schema", field("db")),
                    ("event_name", field("name")),
                    ("definer", text("root@localhost")),
                    ("time_zone", text("SYSTEM")),
                    ("event_body", text("SQL")),
                    ("event_definition", field("body")),
                    (
                        "event_type",
                        text(if recurring { "RECURRING" } else { "ONE TIME" }),
                    ),
                    ("execute_at", stamp(number("execute_at"))),
                    ("interval_value", field("interval_value")),
                    ("interval_field", field("interval_unit")),
                    ("sql_mode", text("")),
                    ("starts", stamp(number("starts"))),
                    ("ends", stamp(number("ends"))),
                    (
                        "status",
                        text(if flag("enabled") {
                            "ENABLED"
                        } else {
                            "DISABLED"
                        }),
                    ),
                    (
                        "on_completion",
                        text(if flag("preserve") {
                            "PRESERVE"
                        } else {
                            "NOT PRESERVE"
                        }),
                    ),
                    ("created", stamp(number("created"))),
                    ("last_altered", stamp(number("last_altered"))),
                    ("last_executed", stamp(number("last_executed"))),
                    ("event_comment", field("comment")),
                    ("originator", Value::BigInt(1)),
                    ("character_set_client", text(CHARACTER_SET)),
                    ("collation_connection", text(COLLATION)),
                    ("database_collation", text(COLLATION)),
                ],
            )
        })
        .collect();
    rows.sort_by(|left, right| {
        (left[1].to_text(), left[2].to_text()).cmp(&(right[1].to_text(), right[2].to_text()))
    });
    rows
}

const PARTITIONS: &[CatalogColumn] = &[
    column("table_catalog", NAME),
    column("table_schema", NAME),
    column("table_name", NAME),
    column("partition_name", NAME),
    column("partition_method", NAME),
    column("table_rows", NUMBER),
];

const ENGINES: &[CatalogColumn] = &[
    column("engine", NAME),
    column("support", NAME),
    column("comment", TEXT),
    column("transactions", NAME),
    column("xa", NAME),
    column("savepoints", NAME),
];

const CHARACTER_SETS: &[CatalogColumn] = &[
    column("character_set_name", NAME),
    column("default_collate_name", NAME),
    column("description", NAME),
    column("maxlen", NUMBER),
];

const COLLATIONS: &[CatalogColumn] = &[
    column("collation_name", NAME),
    column("character_set_name", NAME),
    column("id", NUMBER),
    column("is_default", NAME),
    column("is_compiled", NAME),
    column("sortlen", NUMBER),
    column("pad_attribute", NAME),
];

const PLUGINS: &[CatalogColumn] = &[
    column("plugin_name", NAME),
    column("plugin_version", NAME),
    column("plugin_status", NAME),
    column("plugin_type", NAME),
    column("plugin_library", NAME),
];

const PROCESS_LIST: &[CatalogColumn] = &[
    column("id", NUMBER),
    column("user", NAME),
    column("host", NAME),
    column("db", NAME),
    column("command", NAME),
    column("time", NUMBER),
    column("state", NAME),
    column("info", TEXT),
];

impl MySqlRelation {
    pub(crate) const ALL: [Self; 18] = [
        Self::Schemata,
        Self::Tables,
        Self::Columns,
        Self::Statistics,
        Self::KeyColumnUsage,
        Self::TableConstraints,
        Self::ReferentialConstraints,
        Self::Views,
        Self::Routines,
        Self::Parameters,
        Self::Triggers,
        Self::Events,
        Self::Partitions,
        Self::Engines,
        Self::CharacterSets,
        Self::Collations,
        Self::Plugins,
        Self::ProcessList,
        Self::StatementDigests,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Schemata => "schemata",
            Self::Tables => "tables",
            Self::Columns => "columns",
            Self::Statistics => "statistics",
            Self::KeyColumnUsage => "key_column_usage",
            Self::TableConstraints => "table_constraints",
            Self::ReferentialConstraints => "referential_constraints",
            Self::Views => "views",
            Self::Routines => "routines",
            Self::Parameters => "parameters",
            Self::Triggers => "triggers",
            Self::Events => "events",
            Self::Partitions => "partitions",
            Self::Engines => "engines",
            Self::CharacterSets => "character_sets",
            Self::Collations => "collations",
            Self::Plugins => "plugins",
            Self::ProcessList => "processlist",
            Self::StatementDigests => "events_statements_summary_by_digest",
        }
    }

    /// The view `name` refers to, written `information_schema.<view>` in any case.
    pub(crate) fn referenced(name: &str) -> Option<Self> {
        let (schema, base) = name.split_once(crate::schemas::QUALIFIER)?;
        Self::ALL
            .into_iter()
            .filter(|relation| relation.schema().eq_ignore_ascii_case(schema))
            .find(|relation| relation.name().eq_ignore_ascii_case(base))
    }

    /// The schema the view is in: `information_schema`, or `performance_schema` for the
    /// statement digests.
    pub(crate) fn schema(self) -> &'static str {
        match self {
            Self::StatementDigests => PERFORMANCE_SCHEMA,
            _ => crate::schemas::INFORMATION_SCHEMA,
        }
    }

    pub(crate) fn oid(self) -> u32 {
        FIRST_OID
            + Self::ALL
                .iter()
                .position(|relation| *relation == self)
                .unwrap_or(0) as u32
    }

    pub(crate) fn columns(self) -> &'static [CatalogColumn] {
        match self {
            Self::Schemata => SCHEMATA,
            Self::Tables => TABLES,
            Self::Columns => COLUMNS,
            Self::Statistics => STATISTICS,
            Self::KeyColumnUsage => KEY_COLUMN_USAGE,
            Self::TableConstraints => TABLE_CONSTRAINTS,
            Self::ReferentialConstraints => REFERENTIAL_CONSTRAINTS,
            Self::Views => VIEWS,
            Self::Routines => ROUTINES,
            Self::Parameters => PARAMETERS,
            Self::Triggers => TRIGGERS,
            Self::Events => EVENTS,
            Self::Partitions => PARTITIONS,
            Self::Engines => ENGINES,
            Self::CharacterSets => CHARACTER_SETS,
            Self::Collations => COLLATIONS,
            Self::Plugins => PLUGINS,
            Self::ProcessList => PROCESS_LIST,
            Self::StatementDigests => STATEMENT_DIGESTS,
        }
    }
}

type NamedRow = HashMap<&'static str, Value>;

fn statement_digest_rows(columns: &'static [CatalogColumn]) -> Vec<Vec<Value>> {
    let picoseconds = |ms: f64| {
        Value::BigInt(
            (ms * PICOSECONDS_PER_MILLISECOND)
                .round()
                .min(i64::MAX as f64) as i64,
        )
    };
    let count = |value: u64| Value::BigInt(i64::try_from(value).unwrap_or(i64::MAX));
    crate::statement_statistics::statistics()
        .into_iter()
        .map(|statistics| {
            let reads = statistics
                .query
                .trim_start()
                .get(..6)
                .is_some_and(|word| word.eq_ignore_ascii_case("select"));
            build(
                columns,
                vec![
                    ("schema_name", Value::Text(statistics.database.clone())),
                    (
                        "digest",
                        Value::Text(format!("{:016x}", statistics.query_id)),
                    ),
                    ("digest_text", Value::Text(statistics.query.clone())),
                    ("count_star", count(statistics.calls)),
                    ("sum_timer_wait", picoseconds(statistics.total_ms)),
                    ("min_timer_wait", picoseconds(statistics.min_ms)),
                    ("avg_timer_wait", picoseconds(statistics.mean_ms)),
                    ("max_timer_wait", picoseconds(statistics.max_ms)),
                    (
                        "sum_rows_affected",
                        count(if reads { 0 } else { statistics.rows }),
                    ),
                    (
                        "sum_rows_sent",
                        count(if reads { statistics.rows } else { 0 }),
                    ),
                ],
            )
        })
        .collect()
}

/// The schema, table and name of every `NOT NULL` constraint, which MySQL doesn't list.
fn not_null_names(snapshot: &CatalogSnapshot) -> HashSet<[String; 3]> {
    snapshot
        .constraints
        .iter()
        .filter(|constraint| {
            matches!(
                constraint.source,
                crate::pg_catalog::ConstraintSource::NotNull(_)
            )
        })
        .filter_map(|constraint| {
            let entry = snapshot.relations.get(constraint.table)?;
            Some([
                entry.schema.clone(),
                entry.name.clone(),
                constraint.name.clone(),
            ])
        })
        .collect()
}

fn standard_rows(snapshot: &CatalogSnapshot, relation: InformationRelation) -> Vec<NamedRow> {
    let names: Vec<&'static str> = relation
        .columns()
        .iter()
        .map(|column| column.name)
        .collect();
    information_schema::rows(snapshot, relation)
        .into_iter()
        .map(|values| names.iter().copied().zip(values).collect())
        .filter(|row: &NamedRow| {
            !matches!(
                text_of(row, "table_schema")
                    .or_else(|| text_of(row, "constraint_schema"))
                    .as_deref(),
                Some("pg_catalog" | "information_schema")
            )
        })
        .collect()
}

fn text_of(row: &NamedRow, name: &str) -> Option<String> {
    row.get(name).and_then(Value::to_text)
}

fn number_of(row: &NamedRow, name: &str) -> Value {
    row.get(name)
        .and_then(Value::as_integer)
        .map_or(Value::Null, Value::BigInt)
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn optional(value: Option<String>) -> Value {
    value.map_or(Value::Null, Value::Text)
}

fn mysql_schema(snapshot: &CatalogSnapshot, schema: Option<String>) -> Value {
    match schema.as_deref() {
        None | Some(POSTGRESQL_DEFAULT_SCHEMA) => Value::Text(snapshot.database.clone()),
        Some(other) => Value::Text(other.to_owned()),
    }
}

fn build(columns: &'static [CatalogColumn], values: Vec<(&str, Value)>) -> Vec<Value> {
    let mut row = vec![Value::Null; columns.len()];
    for (name, value) in values {
        if let Some(at) = columns.iter().position(|column| column.name == name) {
            row[at] = value;
        }
    }
    row
}

fn mysql_type_of(sql_type: SqlType) -> &'static str {
    let name = sql_type.name();
    let base = name.split('(').next().unwrap_or_default().trim().to_owned();
    mysql_data_type(&base)
}

fn mysql_data_type(standard: &str) -> &'static str {
    match standard {
        "integer" => "int",
        "smallint" => "smallint",
        "bigint" => "bigint",
        "character varying" => "varchar",
        "character" => "char",
        "text" => "longtext",
        "numeric" => "decimal",
        "real" => "float",
        "double precision" => "double",
        "boolean" => "tinyint",
        "date" => "date",
        "time without time zone" | "time with time zone" => "time",
        "timestamp without time zone" => "datetime",
        "timestamp with time zone" => "timestamp",
        "bytea" => "longblob",
        "json" | "jsonb" => "json",
        "uuid" => "char",
        _ => "varchar",
    }
}

fn mysql_column_type(data_type: &str, row: &NamedRow) -> String {
    let length = row
        .get("character_maximum_length")
        .and_then(Value::as_integer);
    let precision = row.get("numeric_precision").and_then(Value::as_integer);
    let scale = row.get("numeric_scale").and_then(Value::as_integer);
    match data_type {
        "varchar" | "char" => format!("{data_type}({})", length.unwrap_or(255)),
        "decimal" => format!(
            "decimal({},{})",
            precision.unwrap_or(65),
            scale.unwrap_or(0)
        ),
        "tinyint" => "tinyint(1)".to_owned(),
        other => other.to_owned(),
    }
}

struct Keys {
    primary: HashMap<(String, String), Vec<String>>,
    unique: Vec<(String, String, String)>,
    constraint_types: HashMap<String, String>,
}

fn generation_extra(
    snapshot: &CatalogSnapshot,
    schema: &str,
    table: &str,
    column: &str,
) -> Option<&'static str> {
    let definition = snapshot
        .relations
        .iter()
        .find(|entry| entry.schema == schema && entry.name == table)?
        .table()?;
    let index = definition.column_index(column)?;
    if definition.stamps_on_update(index) {
        return Some(if definition.columns[index].default.is_some() {
            "DEFAULT_GENERATED on update CURRENT_TIMESTAMP"
        } else {
            "on update CURRENT_TIMESTAMP"
        });
    }
    let entry = definition.generation_of(index)?;
    Some(if entry.stored {
        "STORED GENERATED"
    } else {
        "VIRTUAL GENERATED"
    })
}

fn keys(snapshot: &CatalogSnapshot) -> Keys {
    let constraint_types: HashMap<String, String> =
        standard_rows(snapshot, InformationRelation::TableConstraints)
            .iter()
            .filter_map(|row| {
                Some((
                    text_of(row, "constraint_name")?,
                    text_of(row, "constraint_type")?,
                ))
            })
            .collect();
    let mut primary: HashMap<(String, String), Vec<String>> = HashMap::new();
    let mut unique = Vec::new();
    for row in standard_rows(snapshot, InformationRelation::KeyColumnUsage) {
        let (Some(constraint), Some(table), Some(column)) = (
            text_of(&row, "constraint_name"),
            text_of(&row, "table_name"),
            text_of(&row, "column_name"),
        ) else {
            continue;
        };
        let schema = text_of(&row, "table_schema").unwrap_or_default();
        match constraint_types.get(&constraint).map(String::as_str) {
            Some("PRIMARY KEY") => primary.entry((schema, table)).or_default().push(column),
            Some("UNIQUE") => unique.push((schema, table, column)),
            _ => {}
        }
    }
    Keys {
        primary,
        unique,
        constraint_types,
    }
}

pub(crate) fn rows(snapshot: &CatalogSnapshot, relation: MySqlRelation) -> Vec<Vec<Value>> {
    let columns = relation.columns();
    match relation {
        MySqlRelation::Schemata => [snapshot.database.clone(), "information_schema".to_owned()]
            .into_iter()
            .map(|schema| {
                build(
                    columns,
                    vec![
                        ("catalog_name", text(CATALOG)),
                        ("schema_name", Value::Text(schema)),
                        ("default_character_set_name", text(CHARACTER_SET)),
                        ("default_collation_name", text(COLLATION)),
                        (
                            "default_encryption",
                            text(if crate::encryption_commands::current().encrypted {
                                "YES"
                            } else {
                                "NO"
                            }),
                        ),
                    ],
                )
            })
            .collect(),
        MySqlRelation::Tables => standard_rows(snapshot, InformationRelation::Tables)
            .iter()
            .map(|row| {
                let is_view = text_of(row, "table_type").as_deref() == Some("VIEW");
                build(
                    columns,
                    vec![
                        ("table_catalog", text(CATALOG)),
                        (
                            "table_schema",
                            mysql_schema(snapshot, text_of(row, "table_schema")),
                        ),
                        ("table_name", optional(text_of(row, "table_name"))),
                        (
                            "table_type",
                            text(if is_view { "VIEW" } else { "BASE TABLE" }),
                        ),
                        ("engine", if is_view { Value::Null } else { text(ENGINE) }),
                        (
                            "version",
                            if is_view {
                                Value::Null
                            } else {
                                Value::BigInt(10)
                            },
                        ),
                        (
                            "row_format",
                            if is_view {
                                Value::Null
                            } else {
                                text("Dynamic")
                            },
                        ),
                        ("table_rows", Value::BigInt(0)),
                        ("avg_row_length", Value::BigInt(0)),
                        ("data_length", Value::BigInt(0)),
                        ("max_data_length", Value::BigInt(0)),
                        ("index_length", Value::BigInt(0)),
                        ("data_free", Value::BigInt(0)),
                        (
                            "table_collation",
                            if is_view {
                                Value::Null
                            } else {
                                text(COLLATION)
                            },
                        ),
                        ("create_options", text("")),
                        ("table_comment", text(if is_view { "VIEW" } else { "" })),
                    ],
                )
            })
            .collect(),
        MySqlRelation::Columns => {
            let keys = keys(snapshot);
            standard_rows(snapshot, InformationRelation::Columns)
                .iter()
                .map(|row| {
                    let standard = text_of(row, "data_type").unwrap_or_default();
                    let data_type = mysql_data_type(&standard);
                    let schema = text_of(row, "table_schema").unwrap_or_default();
                    let table = text_of(row, "table_name").unwrap_or_default();
                    let name = text_of(row, "column_name").unwrap_or_default();
                    let key = if keys
                        .primary
                        .get(&(schema.clone(), table.clone()))
                        .is_some_and(|key| key.contains(&name))
                    {
                        "PRI"
                    } else if keys
                        .unique
                        .contains(&(schema.clone(), table.clone(), name.clone()))
                    {
                        "UNI"
                    } else {
                        ""
                    };
                    let default = text_of(row, "column_default");
                    let generated = text_of(row, "is_identity").as_deref() == Some("YES")
                        || default
                            .as_deref()
                            .is_some_and(|value| value.starts_with("nextval("));
                    let textual = matches!(data_type, "varchar" | "char" | "longtext");
                    let generation = generation_extra(snapshot, &schema, &table, &name);
                    let extra = match generation {
                        Some(kind) => kind,
                        None if generated => "auto_increment",
                        None => "",
                    };
                    let expression = text_of(row, "generation_expression").unwrap_or_default();
                    build(
                        columns,
                        vec![
                            ("table_catalog", text(CATALOG)),
                            ("table_schema", mysql_schema(snapshot, Some(schema))),
                            ("table_name", Value::Text(table)),
                            ("column_name", Value::Text(name)),
                            ("ordinal_position", number_of(row, "ordinal_position")),
                            (
                                "column_default",
                                if generated {
                                    Value::Null
                                } else {
                                    optional(default)
                                },
                            ),
                            ("is_nullable", optional(text_of(row, "is_nullable"))),
                            ("data_type", text(data_type)),
                            (
                                "character_maximum_length",
                                number_of(row, "character_maximum_length"),
                            ),
                            (
                                "character_octet_length",
                                number_of(row, "character_octet_length"),
                            ),
                            ("numeric_precision", number_of(row, "numeric_precision")),
                            ("numeric_scale", number_of(row, "numeric_scale")),
                            ("datetime_precision", number_of(row, "datetime_precision")),
                            (
                                "character_set_name",
                                if textual {
                                    text(CHARACTER_SET)
                                } else {
                                    Value::Null
                                },
                            ),
                            (
                                "collation_name",
                                if textual {
                                    text(COLLATION)
                                } else {
                                    Value::Null
                                },
                            ),
                            (
                                "column_type",
                                Value::Text(mysql_column_type(data_type, row)),
                            ),
                            ("column_key", text(key)),
                            ("extra", text(extra)),
                            ("privileges", text("select,insert,update,references")),
                            ("column_comment", text("")),
                            ("generation_expression", Value::Text(expression)),
                        ],
                    )
                })
                .collect()
        }
        MySqlRelation::Statistics => {
            let keys = keys(snapshot);
            let mut built = Vec::new();
            let mut primaries: Vec<_> = keys.primary.iter().collect();
            primaries.sort();
            for ((schema, table), key) in primaries {
                for (position, column) in key.iter().enumerate() {
                    built.push(build(
                        columns,
                        vec![
                            ("table_catalog", text(CATALOG)),
                            ("table_schema", mysql_schema(snapshot, Some(schema.clone()))),
                            ("table_name", Value::Text(table.clone())),
                            ("non_unique", Value::BigInt(0)),
                            ("index_schema", mysql_schema(snapshot, Some(schema.clone()))),
                            ("index_name", text("PRIMARY")),
                            ("seq_in_index", Value::BigInt(position as i64 + 1)),
                            ("column_name", Value::Text(column.clone())),
                            ("collation", text("A")),
                            ("cardinality", Value::BigInt(0)),
                            ("nullable", text("")),
                            ("index_type", text("BTREE")),
                            ("comment", text("")),
                            ("index_comment", text("")),
                            ("is_visible", text("YES")),
                        ],
                    ));
                }
            }
            built
        }
        MySqlRelation::KeyColumnUsage => {
            let keys = keys(snapshot);
            let references: HashMap<String, String> =
                standard_rows(snapshot, InformationRelation::ReferentialConstraints)
                    .iter()
                    .filter_map(|row| {
                        Some((
                            text_of(row, "constraint_name")?,
                            text_of(row, "unique_constraint_name")?,
                        ))
                    })
                    .collect();
            let usage = standard_rows(snapshot, InformationRelation::KeyColumnUsage);
            let unique_columns: HashMap<(String, i64), (String, String, String)> = usage
                .iter()
                .filter_map(|row| {
                    Some((
                        (
                            text_of(row, "constraint_name")?,
                            row.get("ordinal_position")?.as_integer()?,
                        ),
                        (
                            text_of(row, "table_schema")?,
                            text_of(row, "table_name")?,
                            text_of(row, "column_name")?,
                        ),
                    ))
                })
                .collect();
            usage
                .iter()
                .map(|row| {
                    let constraint = text_of(row, "constraint_name").unwrap_or_default();
                    let is_primary = keys.constraint_types.get(&constraint).map(String::as_str)
                        == Some("PRIMARY KEY");
                    let referenced = references.get(&constraint).and_then(|unique| {
                        let position = row
                            .get("position_in_unique_constraint")
                            .and_then(Value::as_integer)?;
                        unique_columns.get(&(unique.clone(), position))
                    });
                    build(
                        columns,
                        vec![
                            ("constraint_catalog", text(CATALOG)),
                            (
                                "constraint_schema",
                                mysql_schema(snapshot, text_of(row, "constraint_schema")),
                            ),
                            (
                                "constraint_name",
                                Value::Text(if is_primary {
                                    "PRIMARY".to_owned()
                                } else {
                                    constraint
                                }),
                            ),
                            ("table_catalog", text(CATALOG)),
                            (
                                "table_schema",
                                mysql_schema(snapshot, text_of(row, "table_schema")),
                            ),
                            ("table_name", optional(text_of(row, "table_name"))),
                            ("column_name", optional(text_of(row, "column_name"))),
                            ("ordinal_position", number_of(row, "ordinal_position")),
                            (
                                "position_in_unique_constraint",
                                number_of(row, "position_in_unique_constraint"),
                            ),
                            (
                                "referenced_table_schema",
                                referenced.map_or(Value::Null, |(schema, _, _)| {
                                    mysql_schema(snapshot, Some(schema.clone()))
                                }),
                            ),
                            (
                                "referenced_table_name",
                                referenced.map_or(Value::Null, |(_, table, _)| {
                                    Value::Text(table.clone())
                                }),
                            ),
                            (
                                "referenced_column_name",
                                referenced.map_or(Value::Null, |(_, _, column)| {
                                    Value::Text(column.clone())
                                }),
                            ),
                        ],
                    )
                })
                .collect()
        }
        MySqlRelation::TableConstraints => {
            let not_nulls = not_null_names(snapshot);
            standard_rows(snapshot, InformationRelation::TableConstraints)
                .iter()
                .filter(|row| {
                    let written = ["constraint_schema", "table_name", "constraint_name"]
                        .map(|column| text_of(row, column).unwrap_or_default());
                    !not_nulls.contains(&written)
                })
                .map(|row| {
                    let kind = text_of(row, "constraint_type").unwrap_or_default();
                    let name = if kind == "PRIMARY KEY" {
                        "PRIMARY".to_owned()
                    } else {
                        text_of(row, "constraint_name").unwrap_or_default()
                    };
                    build(
                        columns,
                        vec![
                            ("constraint_catalog", text(CATALOG)),
                            (
                                "constraint_schema",
                                mysql_schema(snapshot, text_of(row, "constraint_schema")),
                            ),
                            ("constraint_name", Value::Text(name)),
                            (
                                "table_schema",
                                mysql_schema(snapshot, text_of(row, "table_schema")),
                            ),
                            ("table_name", optional(text_of(row, "table_name"))),
                            ("constraint_type", Value::Text(kind)),
                            ("enforced", optional(text_of(row, "enforced"))),
                        ],
                    )
                })
                .collect()
        }
        MySqlRelation::ReferentialConstraints => {
            let tables: HashMap<String, String> =
                standard_rows(snapshot, InformationRelation::TableConstraints)
                    .iter()
                    .filter_map(|row| {
                        Some((
                            text_of(row, "constraint_name")?,
                            text_of(row, "table_name")?,
                        ))
                    })
                    .collect();
            standard_rows(snapshot, InformationRelation::ReferentialConstraints)
                .iter()
                .map(|row| {
                    let name = text_of(row, "constraint_name").unwrap_or_default();
                    let unique = text_of(row, "unique_constraint_name").unwrap_or_default();
                    build(
                        columns,
                        vec![
                            ("constraint_catalog", text(CATALOG)),
                            (
                                "constraint_schema",
                                mysql_schema(snapshot, text_of(row, "constraint_schema")),
                            ),
                            ("constraint_name", Value::Text(name.clone())),
                            ("unique_constraint_catalog", text(CATALOG)),
                            (
                                "unique_constraint_schema",
                                mysql_schema(snapshot, text_of(row, "unique_constraint_schema")),
                            ),
                            ("unique_constraint_name", Value::Text(unique.clone())),
                            ("match_option", text("NONE")),
                            ("update_rule", optional(text_of(row, "update_rule"))),
                            ("delete_rule", optional(text_of(row, "delete_rule"))),
                            ("table_name", optional(tables.get(&name).cloned())),
                            (
                                "referenced_table_name",
                                optional(tables.get(&unique).cloned()),
                            ),
                        ],
                    )
                })
                .collect()
        }
        MySqlRelation::Views => standard_rows(snapshot, InformationRelation::Views)
            .iter()
            .map(|row| {
                build(
                    columns,
                    vec![
                        ("table_catalog", text(CATALOG)),
                        (
                            "table_schema",
                            mysql_schema(snapshot, text_of(row, "table_schema")),
                        ),
                        ("table_name", optional(text_of(row, "table_name"))),
                        (
                            "view_definition",
                            text(&text_of(row, "view_definition").unwrap_or_default()),
                        ),
                        ("check_option", text("NONE")),
                        ("is_updatable", optional(text_of(row, "is_updatable"))),
                        ("definer", text("eggdb@%")),
                        ("security_type", text("DEFINER")),
                        ("character_set_client", text(CHARACTER_SET)),
                        ("collation_connection", text(COLLATION)),
                    ],
                )
            })
            .collect(),
        MySqlRelation::Engines => vec![build(
            columns,
            vec![
                ("engine", text(ENGINE)),
                ("support", text("DEFAULT")),
                (
                    "comment",
                    text(
                        "EggDB's storage engine, shown as InnoDB: transactions, row-level consistency and foreign keys",
                    ),
                ),
                ("transactions", text("YES")),
                ("xa", text("NO")),
                ("savepoints", text("NO")),
            ],
        )],
        MySqlRelation::CharacterSets => vec![
            build(
                columns,
                vec![
                    ("character_set_name", text(CHARACTER_SET)),
                    ("default_collate_name", text(COLLATION)),
                    ("description", text("UTF-8 Unicode")),
                    ("maxlen", Value::BigInt(4)),
                ],
            ),
            build(
                columns,
                vec![
                    ("character_set_name", text("binary")),
                    ("default_collate_name", text("binary")),
                    ("description", text("Binary pseudo charset")),
                    ("maxlen", Value::BigInt(1)),
                ],
            ),
        ],
        MySqlRelation::Collations => vec![
            build(
                columns,
                vec![
                    ("collation_name", text(COLLATION)),
                    ("character_set_name", text(CHARACTER_SET)),
                    ("id", Value::BigInt(255)),
                    ("is_default", text("Yes")),
                    ("is_compiled", text("Yes")),
                    ("sortlen", Value::BigInt(0)),
                    ("pad_attribute", text("NO PAD")),
                ],
            ),
            build(
                columns,
                vec![
                    ("collation_name", text("binary")),
                    ("character_set_name", text("binary")),
                    ("id", Value::BigInt(63)),
                    ("is_default", text("Yes")),
                    ("is_compiled", text("Yes")),
                    ("sortlen", Value::BigInt(1)),
                    ("pad_attribute", text("NO PAD")),
                ],
            ),
        ],
        MySqlRelation::ProcessList if !crate::session_activity::sessions().is_empty() => {
            crate::session_activity::sessions()
                .into_iter()
                .map(|session| {
                    let active = session.state == "active";
                    build(
                        columns,
                        vec![
                            ("id", Value::BigInt(i64::from(session.pid))),
                            ("user", Value::Text(session.user)),
                            ("host", Value::Text(session.client)),
                            ("db", Value::Text(session.database)),
                            ("command", text(if active { "Query" } else { "Sleep" })),
                            (
                                "time",
                                Value::BigInt(crate::session_activity::seconds_since(
                                    session.state_change,
                                )),
                            ),
                            ("state", text(if active { "executing" } else { "" })),
                            (
                                "info",
                                if active {
                                    Value::Text(session.query)
                                } else {
                                    Value::Null
                                },
                            ),
                        ],
                    )
                })
                .collect()
        }
        MySqlRelation::ProcessList => vec![build(
            columns,
            vec![
                ("id", Value::BigInt(i64::from(std::process::id()))),
                (
                    "user",
                    Value::Text(
                        crate::pg_catalog::session_user().unwrap_or_else(|| "eggdb".to_owned()),
                    ),
                ),
                ("host", text("localhost")),
                ("db", Value::Text(snapshot.database.clone())),
                ("command", text("Query")),
                ("time", Value::BigInt(0)),
                ("state", text("executing")),
            ],
        )],
        MySqlRelation::Routines => snapshot
            .routines
            .iter()
            .filter(|routine| routine.definition.dialect == crate::dialect::Dialect::MySql)
            .map(|routine| {
                let definition = &routine.definition;
                let returned = match &definition.returns {
                    crate::routines::RoutineReturns::One(crate::routines::ReturnType::Type(
                        sql_type,
                    )) => Some(*sql_type),
                    _ => None,
                };
                build(
                    columns,
                    vec![
                        ("specific_name", Value::Text(routine.name.clone())),
                        ("routine_catalog", text(CATALOG)),
                        (
                            "routine_schema",
                            mysql_schema(snapshot, Some(routine.schema.clone())),
                        ),
                        ("routine_name", Value::Text(routine.name.clone())),
                        ("routine_type", text(definition.kind.keyword())),
                        (
                            "data_type",
                            returned
                                .map_or_else(|| text(""), |sql_type| text(mysql_type_of(sql_type))),
                        ),
                        (
                            "dtd_identifier",
                            returned.map_or(Value::Null, |sql_type| {
                                Value::Text(mysql_type_of(sql_type).to_owned())
                            }),
                        ),
                        ("routine_body", text("SQL")),
                        ("routine_definition", Value::Text(definition.body.clone())),
                        ("external_language", text("SQL")),
                        ("parameter_style", text("SQL")),
                        (
                            "is_deterministic",
                            text(
                                if definition.volatility == crate::routines::Volatility::Immutable {
                                    "YES"
                                } else {
                                    "NO"
                                },
                            ),
                        ),
                        ("sql_data_access", text("CONTAINS SQL")),
                        (
                            "security_type",
                            text(if definition.security_definer {
                                "DEFINER"
                            } else {
                                "INVOKER"
                            }),
                        ),
                        ("sql_mode", text("")),
                        ("definer", text("root@localhost")),
                        ("routine_comment", text("")),
                        ("character_set_client", text(CHARACTER_SET)),
                        ("collation_connection", text(COLLATION)),
                        ("database_collation", text(COLLATION)),
                    ],
                )
            })
            .collect(),
        MySqlRelation::Parameters => snapshot
            .routines
            .iter()
            .filter(|routine| routine.definition.dialect == crate::dialect::Dialect::MySql)
            .flat_map(|routine| {
                let definition = &routine.definition;
                let schema = mysql_schema(snapshot, Some(routine.schema.clone()));
                let returned = match &definition.returns {
                    crate::routines::RoutineReturns::One(crate::routines::ReturnType::Type(
                        sql_type,
                    )) => Some(*sql_type),
                    _ => None,
                };
                let result_row = returned.map(|sql_type| {
                    build(
                        columns,
                        vec![
                            ("specific_catalog", text(CATALOG)),
                            ("specific_schema", schema.clone()),
                            ("specific_name", Value::Text(routine.name.clone())),
                            ("ordinal_position", Value::BigInt(0)),
                            ("data_type", text(mysql_type_of(sql_type))),
                            (
                                "dtd_identifier",
                                Value::Text(mysql_type_of(sql_type).to_owned()),
                            ),
                            ("routine_type", text(definition.kind.keyword())),
                        ],
                    )
                });
                let parameter_rows =
                    definition
                        .parameters
                        .iter()
                        .enumerate()
                        .map(|(at, parameter)| {
                            let mode = match parameter.mode {
                                crate::routines::ParameterMode::In => "IN",
                                crate::routines::ParameterMode::Out => "OUT",
                                crate::routines::ParameterMode::InOut => "INOUT",
                                _ => "IN",
                            };
                            build(
                                columns,
                                vec![
                                    ("specific_catalog", text(CATALOG)),
                                    ("specific_schema", schema.clone()),
                                    ("specific_name", Value::Text(routine.name.clone())),
                                    ("ordinal_position", Value::BigInt(at as i64 + 1)),
                                    (
                                        "parameter_mode",
                                        if definition.kind == crate::routines::RoutineKind::Function
                                        {
                                            Value::Null
                                        } else {
                                            text(mode)
                                        },
                                    ),
                                    (
                                        "parameter_name",
                                        parameter.name.clone().map_or(Value::Null, Value::Text),
                                    ),
                                    ("data_type", text(mysql_type_of(parameter.sql_type))),
                                    (
                                        "dtd_identifier",
                                        Value::Text(mysql_type_of(parameter.sql_type).to_owned()),
                                    ),
                                    ("routine_type", text(definition.kind.keyword())),
                                ],
                            )
                        });
                result_row
                    .into_iter()
                    .chain(parameter_rows)
                    .collect::<Vec<_>>()
            })
            .collect(),
        MySqlRelation::Events => event_rows(snapshot),
        MySqlRelation::StatementDigests => statement_digest_rows(columns),
        MySqlRelation::Triggers => trigger_rows(snapshot),
        MySqlRelation::Partitions | MySqlRelation::Plugins => Vec::new(),
    }
}

/// The columns of a `SHOW` statement that reads one of the fixed views: each label and the view
/// column it shows.
pub(crate) fn show_columns(view: MySqlRelation) -> &'static [(&'static str, &'static str)] {
    match view {
        MySqlRelation::Engines => &[
            ("Engine", "engine"),
            ("Support", "support"),
            ("Comment", "comment"),
            ("Transactions", "transactions"),
            ("XA", "xa"),
            ("Savepoints", "savepoints"),
        ],
        MySqlRelation::CharacterSets => &[
            ("Charset", "character_set_name"),
            ("Description", "description"),
            ("Default collation", "default_collate_name"),
            ("Maxlen", "maxlen"),
        ],
        MySqlRelation::Collations => &[
            ("Collation", "collation_name"),
            ("Charset", "character_set_name"),
            ("Id", "id"),
            ("Default", "is_default"),
            ("Compiled", "is_compiled"),
            ("Sortlen", "sortlen"),
            ("Pad_attribute", "pad_attribute"),
        ],
        MySqlRelation::Plugins => &[
            ("Name", "plugin_name"),
            ("Status", "plugin_status"),
            ("Type", "plugin_type"),
            ("Library", "plugin_library"),
        ],
        MySqlRelation::ProcessList => &[
            ("Id", "id"),
            ("User", "user"),
            ("Host", "host"),
            ("db", "db"),
            ("Command", "command"),
            ("Time", "time"),
            ("State", "state"),
            ("Info", "info"),
        ],
        _ => &[],
    }
}

/// The rows of such a `SHOW` statement, each value as text.
pub(crate) fn show_rows(snapshot: &CatalogSnapshot, view: MySqlRelation) -> Vec<Vec<Value>> {
    let shown = show_columns(view);
    let positions: Vec<Option<usize>> = shown
        .iter()
        .map(|(_, source)| {
            view.columns()
                .iter()
                .position(|column| column.name == *source)
        })
        .collect();
    rows(snapshot, view)
        .into_iter()
        .map(|row| {
            positions
                .iter()
                .map(|position| {
                    position
                        .and_then(|at| row.get(at))
                        .and_then(Value::to_text)
                        .map_or(Value::Null, Value::Text)
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::memory_store::MemoryStore;
    use crate::tests::render;
    use crate::{Dialect, Session};

    fn run(session: &mut Session<'_>, sql: &str) -> String {
        let mut outputs = Vec::new();
        session
            .execute(sql, &mut |result| outputs.push(render(&result)))
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        outputs.join("\n")
    }

    #[test]
    fn database_tools_read_mysql_information_schema_and_show_statements() {
        let store = MemoryStore::default();
        let mut session = Session::with_dialect(&store, Dialect::MySql);
        session.identify("eggdb", "shop");
        run(
            &mut session,
            "CREATE TABLE customers (id int AUTO_INCREMENT PRIMARY KEY, email varchar(80) UNIQUE)",
        );
        run(
            &mut session,
            "CREATE TABLE orders (id int PRIMARY KEY, customer_id int, amount decimal(10,2), FOREIGN KEY (customer_id) REFERENCES customers (id))",
        );
        let tables = run(
            &mut session,
            "SELECT table_schema, table_name, table_type, engine FROM information_schema.tables ORDER BY table_name",
        );
        assert!(
            tables.contains("shop")
                && tables.contains("customers")
                && tables.contains("BASE TABLE")
                && tables.contains("InnoDB"),
            "{tables}"
        );
        let columns = run(
            &mut session,
            "SELECT column_name, column_type, column_key, extra FROM information_schema.columns WHERE table_name = 'customers' ORDER BY ordinal_position",
        );
        assert!(
            columns.contains("int")
                && columns.contains("PRI")
                && columns.contains("auto_increment"),
            "{columns}"
        );
        assert!(
            columns.contains("varchar(80)") && columns.contains("UNI"),
            "{columns}"
        );
        let keys = run(
            &mut session,
            "SELECT constraint_name, referenced_table_name FROM information_schema.key_column_usage WHERE table_name = 'orders' ORDER BY ordinal_position, constraint_name",
        );
        assert!(
            keys.contains("PRIMARY") && keys.contains("customers"),
            "{keys}"
        );
        let statistics = run(
            &mut session,
            "SELECT index_name, column_name FROM information_schema.statistics WHERE table_name = 'customers'",
        );
        assert!(statistics.contains("PRIMARY"), "{statistics}");
        assert!(run(&mut session, "SHOW ENGINES").contains("InnoDB"));
        assert!(run(&mut session, "SHOW CHARACTER SET LIKE 'utf8%'").contains("utf8mb4"));
        assert!(run(&mut session, "SHOW COLLATION").contains("utf8mb4_0900_ai_ci"));
        run(&mut session, "SHOW PLUGINS");
        assert!(run(&mut session, "SHOW FULL PROCESSLIST").contains("shop"));
        run(&mut session, "SHOW GLOBAL VARIABLES LIKE 'version%'");
        assert!(
            run(
                &mut session,
                "SELECT schema_name FROM information_schema.schemata"
            )
            .contains("shop")
        );
    }
}
