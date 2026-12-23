//! PostgreSQL's functions about the objects of the catalog that have no module of their own
//! (#360): definitions, visibility, index and access method properties, sequences, whether a
//! relation can be updated, foreign keys between catalogs, and the maintenance functions of index
//! methods. The behaviour follows PostgreSQL's documentation of its system information and
//! administration functions.

use super::object_identity::{self, PG_CLASS, PG_PROC, Record, identifier, record, records};
use super::snapshot::{CatalogSnapshot, RelationEntry, RelationSource, reg_from_oid, require};
use super::{CatalogRelation, RegKind, oids};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::extended_statistics::{EVERY_KIND, KIND_DEPENDENCIES, KIND_MCV, KIND_NDISTINCT};
use crate::pg_keywords::{KEYWORDS, KeywordCategory, quote_ident};
use crate::types::Value;

const CATALOG_REFERENCES: &str = include_str!("catalog_references.txt");
const PG_COLLATION: u32 = 3456;
const PG_CONVERSION: u32 = 2607;
const PG_OPCLASS: u32 = 2616;
const PG_OPERATOR: u32 = 2617;
const PG_OPFAMILY: u32 = 2753;
const PG_STATISTIC_EXT: u32 = 3381;
const PG_TS_CONFIG: u32 = 3602;
const PG_TS_DICT: u32 = 3600;
const PG_TS_PARSER: u32 = 3601;
const PG_TS_TEMPLATE: u32 = 3764;
const PG_FOREIGN_SERVER: u32 = 1417;
const PG_USER_MAPPING: u32 = 1418;
const UPDATES: i32 = 1 << 2;
const INSERTS: i32 = 1 << 3;
const DELETES: i32 = 1 << 4;
const EVERY_CHANGE: i32 = UPDATES | INSERTS | DELETES;
const MOST_VIEW_LEVELS: usize = 32;
const DESCENDING: i64 = 1;
const NULLS_FIRST: i64 = 2;

/// The words that can name a column only after `AS`.
const NEEDS_AS: [&str; 39] = [
    "array", "as", "char", "character", "create", "day", "except", "fetch", "filter", "for", "from", "grant",
    "group", "having", "hour", "intersect", "into", "isnull", "limit", "minute", "month", "notnull", "offset", "on",
    "order", "over", "overlaps", "precision", "returning", "second", "to", "union", "varying", "where", "window",
    "with", "within", "without", "year",
];

/// The kinds of record PostgreSQL's write-ahead log has, by their numbers.
const LOG_RECORD_KINDS: [&str; 22] = [
    "XLOG", "Transaction", "Storage", "CLOG", "Database", "Tablespace", "MultiXact", "RelMap", "Standby", "Heap2",
    "Heap", "Btree", "Hash", "Gin", "Gist", "Sequence", "SPGist", "BRIN", "CommitTs", "ReplicationOrigin",
    "Generic", "LogicalMessage",
];

const BTREE_BUILD_STEPS: [&str; 5] = [
    "initializing",
    "scanning table",
    "sorting live tuples",
    "sorting dead tuples",
    "loading tuples in tree",
];

const CONNECTION_OPTIONS: [&str; 19] = [
    "authtype", "service", "connect_timeout", "dbname", "host", "hostaddr", "port", "tty", "options", "requiressl",
    "sslmode", "gsslib", "gssdelegation", "sslcert", "sslkey", "sslrootcert", "sslcrl", "krbsrvname",
    "application_name",
];

/// The class whose objects a visibility function is about.
fn visibility_class(name: &str) -> Option<u32> {
    Some(match name {
        "pg_collation_is_visible" => PG_COLLATION,
        "pg_conversion_is_visible" => PG_CONVERSION,
        "pg_operator_is_visible" => PG_OPERATOR,
        "pg_opclass_is_visible" => PG_OPCLASS,
        "pg_opfamily_is_visible" => PG_OPFAMILY,
        "pg_statistics_obj_is_visible" => PG_STATISTIC_EXT,
        "pg_ts_config_is_visible" => PG_TS_CONFIG,
        "pg_ts_dict_is_visible" => PG_TS_DICT,
        "pg_ts_parser_is_visible" => PG_TS_PARSER,
        "pg_ts_template_is_visible" => PG_TS_TEMPLATE,
        _ => return None,
    })
}

/// Whether the name of the object `oid` alone finds it, for the visibility function `name`.
pub(super) fn visibility(name: &str, oid: u32) -> Option<SqlResult<Value>> {
    let class = visibility_class(name)?;
    Some(require().and_then(|snapshot| {
        Ok(object_identity::is_visible(&snapshot, class, oid)?.map_or(Value::Null, Value::Boolean))
    }))
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn optional_text(value: Option<String>) -> Value {
    value.map_or(Value::Null, Value::Text)
}

fn oid_at(values: &[Value], at: usize) -> u32 {
    values.get(at).and_then(identifier).unwrap_or(0)
}

fn number_at(values: &[Value], at: usize) -> i64 {
    values.get(at).and_then(Value::as_integer).unwrap_or(0)
}

fn text_at(values: &[Value], at: usize) -> String {
    values.get(at).and_then(Value::to_text).unwrap_or_default()
}

fn invalid(message: impl Into<String>) -> SqlError {
    SqlError::new(SqlState::INVALID_PARAMETER_VALUE, message.into())
}

/// The columns and expressions a statistics object is over, split by whether they are columns.
fn statistics_expressions(snapshot: &CatalogSnapshot, oid: u32) -> Option<Vec<String>> {
    let (table, object) = snapshot
        .extended_statistics
        .iter()
        .flat_map(|(table, objects)| objects.iter().map(move |object| (table, object)))
        .find(|(_, object)| super::relations::statistics_object_oid(&object.name) == oid)?;
    let entry = snapshot.relations.get(snapshot.table_named(table)?)?;
    let columns = entry.table()?;
    let expressions: Vec<String> =
        object.columns.iter().filter(|column| columns.column_index(column).is_none()).cloned().collect();
    (!expressions.is_empty()).then_some(expressions)
}

fn statistics_definition(snapshot: &CatalogSnapshot, oid: u32) -> Option<String> {
    let (table, object) = snapshot
        .extended_statistics
        .iter()
        .flat_map(|(table, objects)| objects.iter().map(move |object| (table, object)))
        .find(|(_, object)| super::relations::statistics_object_oid(&object.name) == oid)?;
    let at = snapshot.table_named(table)?;
    let entry = snapshot.relations.get(at)?;
    let kinds: Vec<&str> = [
        (KIND_NDISTINCT, "ndistinct"),
        (KIND_DEPENDENCIES, "dependencies"),
        (KIND_MCV, "mcv"),
    ]
    .into_iter()
    .filter(|(kind, _)| object.kinds & kind != 0)
    .map(|(_, name)| name)
    .collect();
    let kinds = if object.kinds & EVERY_KIND == EVERY_KIND {
        String::new()
    } else {
        format!(" ({})", kinds.join(", "))
    };
    let columns: Vec<String> = object
        .columns
        .iter()
        .map(|column| match entry.table().and_then(|table| table.column_index(column)) {
            Some(_) => quote_ident(column),
            None => format!("({column})"),
        })
        .collect();
    Some(format!(
        "CREATE STATISTICS {}.{}{kinds} ON {} FROM {}",
        quote_ident(&entry.schema),
        quote_ident(crate::schemas::base_name(&object.name)),
        columns.join(", "),
        snapshot.display_name(at)
    ))
}

/// The default of a function's input argument, counted from 1.
fn argument_default(snapshot: &CatalogSnapshot, oid: u32, argument: i64) -> Option<String> {
    let at = usize::try_from(argument).ok()?.checked_sub(1)?;
    snapshot
        .routine(oid)?
        .definition
        .parameters
        .iter()
        .filter(|parameter| parameter.mode.is_input())
        .nth(at)?
        .default
        .as_deref()
        .map(|default| default.trim().to_owned())
}

/// The condition the rows of a partition meet, with those of the tables above it.
fn partition_constraint(snapshot: &CatalogSnapshot, oid: u32) -> Option<String> {
    let mut entry = snapshot.relation(oid)?;
    let mut conditions = Vec::new();
    while let Some((parent, _)) = snapshot.partitions.parent_of(&entry.internal) {
        if conditions.len() >= MOST_VIEW_LEVELS {
            break;
        }
        let parent = snapshot.relations.get(snapshot.table_named(parent)?)?;
        conditions.extend(crate::partitions::constraint_text(
            &snapshot.partitions,
            &entry.internal,
            parent.table()?,
            parent.oid,
        ));
        entry = parent;
    }
    conditions.reverse();
    match conditions.as_slice() {
        [] => None,
        [only] => Some(only.clone()),
        several => Some(format!("({})", several.join(" AND "))),
    }
}

/// The definition of the rule `oid`, as `CREATE RULE` writes it.
pub(super) fn rule_definition(snapshot: &CatalogSnapshot, oid: u32) -> SqlResult<Option<String>> {
    Ok(super::relations::rules_with_oids(snapshot)
        .into_iter()
        .find(|rule| rule.oid == oid)
        .map(|rule| rule.definition))
}

fn keyword_rows() -> Vec<Vec<Value>> {
    KEYWORDS
        .iter()
        .map(|(word, category)| {
            let (code, described) = match category {
                KeywordCategory::Unreserved => ("U", "unreserved"),
                KeywordCategory::ColumnName => ("C", "unreserved (cannot be function or type name)"),
                KeywordCategory::TypeOrFunctionName => ("T", "reserved (can be function or type name)"),
                KeywordCategory::Reserved => ("R", "reserved"),
            };
            let bare = !NEEDS_AS.contains(word);
            vec![
                text(word),
                text(code),
                Value::Boolean(bare),
                text(described),
                text(if bare { "can be bare label" } else { "requires AS" }),
            ]
        })
        .collect()
}

/// What an access method, an index or a column of an index can do; `None` for a property
/// PostgreSQL doesn't know at that level.
fn method_property(method: &str, property: &str) -> Option<bool> {
    let any = |methods: &[&str]| Some(methods.contains(&method));
    match property.to_ascii_lowercase().as_str() {
        "can_order" | "can_unique" => any(&["btree"]),
        "can_multi_col" => any(&["btree", "gist", "gin", "brin", "bloom"]),
        "can_exclude" => any(&["btree", "hash", "gist", "spgist"]),
        "can_include" => any(&["btree", "gist", "spgist"]),
        _ => None,
    }
}

fn index_property(method: &str, property: &str) -> Option<bool> {
    let any = |methods: &[&str]| Some(methods.contains(&method));
    match property.to_ascii_lowercase().as_str() {
        "clusterable" => any(&["btree", "gist"]),
        "index_scan" => any(&["btree", "hash", "gist", "spgist"]),
        "bitmap_scan" => any(&["btree", "hash", "gist", "gin", "spgist", "brin", "bloom"]),
        "backward_scan" => any(&["btree", "hash"]),
        _ => None,
    }
}

fn column_property(method: &str, property: &str, option: Option<i64>, column_type: u32) -> Option<bool> {
    let ordered = method == "btree";
    let any = |methods: &[&str]| methods.contains(&method);
    let has = |bit: i64| option.map(|option| option & bit != 0);
    match property.to_ascii_lowercase().as_str() {
        "asc" => has(DESCENDING).map(|descending| ordered && !descending),
        "desc" => has(DESCENDING).map(|descending| ordered && descending),
        "nulls_first" => has(NULLS_FIRST).map(|first| ordered && first),
        "nulls_last" => has(NULLS_FIRST).map(|first| ordered && !first),
        "orderable" => option.map(|_| ordered),
        "distance_orderable" => option.map(|_| any(&["gist", "spgist"]) && is_geometric(column_type)),
        "returnable" => Some(any(&["btree"]) || any(&["gist", "spgist"]) && is_geometric(column_type)),
        "search_array" => option.map(|_| ordered),
        "search_nulls" => option.map(|_| any(&["btree", "gist", "spgist", "brin"])),
        _ => None,
    }
}

fn is_geometric(type_oid: u32) -> bool {
    matches!(type_oid, 600 | 601 | 602 | 603 | 604 | 628 | 718)
}

fn method_of(snapshot: &CatalogSnapshot, index: &Record) -> SqlResult<String> {
    Ok(record(snapshot, CatalogRelation::Am.oid(), index.oid("relam"))?
        .map_or_else(String::new, |method| method.text("amname")))
}

/// Whether the index or one of its columns, counted from 1, has a property.
fn index_answer(
    snapshot: &CatalogSnapshot,
    index: u32,
    column: Option<i64>,
    property: &str,
) -> SqlResult<Option<bool>> {
    let Some(found) = record(snapshot, PG_CLASS, index)?.filter(|found| matches!(found.text("relkind").as_str(), "i" | "I"))
    else {
        return Ok(None);
    };
    let method = method_of(snapshot, &found)?;
    let Some(column) = column else {
        return Ok(index_property(&method, property));
    };
    let Some(described) =
        records(snapshot, CatalogRelation::Index.oid())?.find(|described| described.oid("indexrelid") == index)
    else {
        return Ok(None);
    };
    if column < 1 || column > described.number("indnatts") {
        return Ok(None);
    }
    let option = (column <= described.number("indnkeyatts"))
        .then(|| usize::try_from(column - 1).ok())
        .flatten()
        .map(|at| described.numbers("indoption").get(at).copied().unwrap_or(0));
    let column_type = records(snapshot, CatalogRelation::Attribute.oid())?
        .find(|attribute| attribute.oid("attrelid") == index && attribute.number("attnum") == column)
        .map_or(0, |attribute| attribute.oid("atttypid"));
    Ok(column_property(&method, property, option, column_type))
}

/// The columns of a view that a change can reach, by name, or `None` when the view can't be
/// changed without a trigger.
fn changeable_columns(snapshot: &CatalogSnapshot, entry: &RelationEntry, level: usize) -> Option<Vec<(String, bool)>> {
    if level > MOST_VIEW_LEVELS {
        return None;
    }
    match &entry.source {
        RelationSource::Table(table) => {
            if snapshot.materialized_query(entry).is_some() || snapshot.foreign_server_of(&entry.internal).is_some() {
                return None;
            }
            Some(
                table
                    .columns
                    .iter()
                    .filter(|column| !crate::temp_tables::is_hidden_column(&column.name))
                    .map(|column| (column.name.clone(), true))
                    .collect(),
            )
        }
        RelationSource::View(view) => {
            let base = |name: &str| base_of(snapshot, &view.search_path, name);
            let columns_of = |name: &str| {
                Some(match &base(name)?.source {
                    RelationSource::Table(table) => table
                        .columns
                        .iter()
                        .filter(|column| !crate::temp_tables::is_hidden_column(&column.name))
                        .map(|column| column.name.clone())
                        .collect(),
                    RelationSource::View(inner) => inner.columns.iter().map(|column| column.name.clone()).collect(),
                    _ => return None,
                })
            };
            let updatable = crate::updatable_views::updatable_shape(view, &columns_of)?;
            let below = changeable_columns(snapshot, base(&updatable.base)?, level + 1)?;
            Some(
                updatable
                    .columns
                    .into_iter()
                    .map(|(name, from)| {
                        let reaches = from.is_some_and(|from| below.iter().any(|(column, open)| *open && *column == from));
                        (name, reaches)
                    })
                    .collect(),
            )
        }
        _ => None,
    }
}

fn base_of<'s>(snapshot: &'s CatalogSnapshot, path: &[String], name: &str) -> Option<&'s RelationEntry> {
    let at = if crate::schemas::is_qualified(name) {
        snapshot.find_internal(name)
    } else {
        path.iter()
            .find_map(|schema| snapshot.find_relation(Some(schema), name))
            .or_else(|| snapshot.find_relation(None, name))
    };
    snapshot.relations.get(at?)
}

/// Which changes an `INSTEAD OF` trigger or an unconditional `INSTEAD` rule takes over.
fn redirected_changes(snapshot: &CatalogSnapshot, entry: &RelationEntry, triggers: bool) -> i32 {
    use crate::triggers::{TriggerEvent, TriggerTiming};
    let events = [
        (TriggerEvent::Update, "UPDATE", UPDATES),
        (TriggerEvent::Insert, "INSERT", INSERTS),
        (TriggerEvent::Delete, "DELETE", DELETES),
    ];
    let by_trigger = |event: TriggerEvent| {
        triggers
            && snapshot.triggers.iter().any(|trigger| {
                trigger.table == entry.internal
                    && trigger.definition.timing == TriggerTiming::InsteadOf
                    && trigger.definition.events.contains(event)
            })
    };
    let rules: Vec<_> = super::relations::rules_with_oids(snapshot)
        .into_iter()
        .filter(|rule| rule.table == entry.oid && rule.instead && !rule.conditional)
        .collect();
    events
        .into_iter()
        .filter(|(event, word, _)| by_trigger(*event) || rules.iter().any(|rule| rule.event == *word))
        .fold(0, |found, (_, _, bit)| found | bit)
}

/// The changes a relation takes, as the bits `pg_relation_is_updatable` answers with.
pub(crate) fn changes_taken(snapshot: &CatalogSnapshot, entry: &RelationEntry, triggers: bool) -> i32 {
    if matches!(entry.source, RelationSource::Table(_)) {
        return changeable_columns(snapshot, entry, 0).map_or(0, |_| EVERY_CHANGE);
    }
    if !matches!(entry.source, RelationSource::View(_)) {
        return 0;
    }
    let own = match changeable_columns(snapshot, entry, 0) {
        Some(columns) if columns.iter().any(|(_, open)| *open) => EVERY_CHANGE,
        Some(_) => DELETES,
        None => 0,
    };
    own | redirected_changes(snapshot, entry, triggers)
}

/// Whether `UPDATE` can set a column of the relation.
pub(crate) fn column_takes_updates(
    snapshot: &CatalogSnapshot,
    entry: &RelationEntry,
    column: &str,
    triggers: bool,
) -> bool {
    const UPDATES_AND_DELETES: i32 = UPDATES | DELETES;
    if redirected_changes(snapshot, entry, triggers) & UPDATES_AND_DELETES == UPDATES_AND_DELETES {
        return true;
    }
    changeable_columns(snapshot, entry, 0)
        .is_some_and(|columns| columns.iter().any(|(name, open)| *open && name == column))
}

/// The columns of a view that `UPDATE` can set without a trigger's help.
pub(crate) fn updatable_columns(snapshot: &CatalogSnapshot, entry: &RelationEntry) -> Vec<String> {
    let by_rule = redirected_changes(snapshot, entry, false) & (UPDATES | DELETES) == UPDATES | DELETES;
    if let (true, RelationSource::View(view)) = (by_rule, &entry.source) {
        return view.columns.iter().map(|column| column.name.clone()).collect();
    }
    changeable_columns(snapshot, entry, 0)
        .into_iter()
        .flatten()
        .filter(|(_, open)| *open)
        .map(|(name, _)| name)
        .collect()
}

/// Whether the relation takes updates and deletes, and whether it takes inserts, without a
/// trigger's help, as `information_schema` shows it.
pub(crate) fn updatable_and_insertable(snapshot: &CatalogSnapshot, entry: &RelationEntry) -> (bool, bool) {
    let taken = changes_taken(snapshot, entry, false);
    (taken & (UPDATES | DELETES) == UPDATES | DELETES, taken & INSERTS != 0)
}

/// Whether `INSTEAD OF` triggers take the relation's updates, deletes and inserts.
pub(crate) fn changed_by_triggers(snapshot: &CatalogSnapshot, entry: &RelationEntry) -> [bool; 3] {
    use crate::triggers::{TriggerEvent, TriggerTiming};
    [TriggerEvent::Update, TriggerEvent::Delete, TriggerEvent::Insert].map(|event| {
        snapshot.triggers.iter().any(|trigger| {
            trigger.table == entry.internal
                && trigger.definition.timing == TriggerTiming::InsteadOf
                && trigger.definition.events.contains(event)
        })
    })
}

fn sequence(snapshot: &CatalogSnapshot, oid: u32) -> SqlResult<Option<(i64, bool)>> {
    let Some(entry) = snapshot.relation(oid) else {
        return Ok(None);
    };
    match &entry.source {
        RelationSource::Sequence(found) => Ok(Some((found.last_value, found.is_called))),
        _ => Err(SqlError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("\"{}\" is not a sequence", entry.name),
        )),
    }
}

/// The index whose values tell a table's old rows apart for logical replication.
fn replica_identity_index(snapshot: &CatalogSnapshot, table: u32) -> SqlResult<Option<u32>> {
    let Some(found) = record(snapshot, PG_CLASS, table)? else {
        return Ok(None);
    };
    let wanted = match found.text("relreplident").as_str() {
        "d" => "indisprimary",
        "i" => "indisreplident",
        _ => return Ok(None),
    };
    Ok(records(snapshot, CatalogRelation::Index.oid())?
        .find(|index| index.oid("indrelid") == table && index.is_true(wanted))
        .map(|index| index.oid("indexrelid")))
}

/// The type under a domain, through every domain between; the type itself otherwise.
fn base_type(snapshot: &CatalogSnapshot, oid: u32) -> SqlResult<Option<u32>> {
    let mut at = oid;
    for _ in 0..MOST_VIEW_LEVELS {
        match record(snapshot, object_identity::PG_TYPE, at)? {
            Some(found) if found.text("typtype") == "d" && found.oid("typbasetype") != 0 => at = found.oid("typbasetype"),
            Some(_) => return Ok(Some(at)),
            None => return Ok(None),
        }
    }
    Ok(Some(at))
}

fn registered(kind: RegKind, written: &str) -> SqlResult<Value> {
    super::functions::registered(kind, &Value::Text(written.to_owned()))
}

/// The object a maintenance function of the index method `method` is called for.
fn check_index_of(snapshot: &CatalogSnapshot, index: u32, method: &str, shown: &str) -> SqlResult<()> {
    let found = record(snapshot, PG_CLASS, index)?;
    let right = match &found {
        Some(found) if found.text("relkind") == "i" => method_of(snapshot, found)? == method,
        _ => false,
    };
    if right {
        return Ok(());
    }
    let name = found.map_or_else(|| index.to_string(), |found| found.text("relname"));
    Err(SqlError::new(
        SqlState::WRONG_OBJECT_TYPE,
        format!("\"{name}\" is not a {shown} index"),
    ))
}

fn check_routine(snapshot: &CatalogSnapshot, oid: u32) -> SqlResult<Value> {
    match record(snapshot, PG_PROC, oid)? {
        Some(_) => Ok(text("")),
        None => Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("function with OID {oid} does not exist"),
        )),
    }
}

fn check_class(snapshot: &CatalogSnapshot, oid: u32) -> SqlResult<Value> {
    match record(snapshot, PG_OPCLASS, oid)? {
        Some(_) => Ok(Value::Boolean(true)),
        None => Err(SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("operator class with OID {oid} does not exist"),
        )),
    }
}

/// The strategy number PostgreSQL's `gist_translate_cmptype_common` gives a kind of comparison.
fn strategy_of_comparison(comparison: i64) -> i16 {
    match comparison {
        1 => 20,
        2 => 21,
        3 => 18,
        4 => 23,
        5 => 22,
        7 => 3,
        8 => 8,
        _ => 0,
    }
}

fn options_of(value: &Value) -> Vec<(String, Option<String>)> {
    let Value::Array(array) = value else {
        return Vec::new();
    };
    array
        .items
        .iter()
        .filter_map(Value::to_text)
        .map(|option| match option.split_once('=') {
            Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
            None => (option, None),
        })
        .collect()
}

fn checked_connection_options(options: &Value, catalog: u32) -> SqlResult<Value> {
    let known: &[&str] = match catalog {
        PG_USER_MAPPING => &["user", "password"],
        PG_FOREIGN_SERVER => &CONNECTION_OPTIONS,
        _ => &[],
    };
    for (name, _) in options_of(options) {
        if !known.contains(&name.as_str()) {
            let error = SqlError::new(SqlState::SYNTAX_ERROR, format!("invalid option \"{name}\""));
            return Err(if known.is_empty() {
                error.with_hint("There are no valid options in this context.")
            } else {
                error.with_hint(format!("Valid options in this context are: {}", known.join(", ")))
            });
        }
    }
    Ok(Value::Boolean(true))
}

/// The value of a function about catalog objects, for arguments of its declared types.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    if let Some(answer) = visibility(name, oid_at(values, 0)) {
        return Some(answer);
    }
    if name.starts_with("binary_upgrade_") {
        return Some(Err(SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "function can only be called when server is in binary upgrade mode",
        )));
    }
    let null_or = |value: Option<bool>| value.map_or(Value::Null, Value::Boolean);
    let class = |oid: Option<u32>| oid.map_or(Value::Null, |oid| Value::Reg(Box::new(reg_from_oid(RegKind::Class, oid))));
    let snapshot = || require();
    let first = oid_at(values, 0);
    let answered = || -> SqlResult<Option<Value>> {
        Ok(Some(match name {
            "pg_describe_object" => {
                object_identity::description(&*snapshot()?, first, oid_at(values, 1), number_at(values, 2))?
            }
            "pg_get_acl" => object_identity::privileges(&*snapshot()?, first, oid_at(values, 1), number_at(values, 2))?,
            "pg_get_function_sqlbody" => {
                optional_text(snapshot()?.routine(first).and_then(|routine| routine.definition.sql_body()))
            }
            "pg_get_function_arg_default" => {
                optional_text(argument_default(&*snapshot()?, first, number_at(values, 1)))
            }
            "pg_get_statisticsobjdef" => optional_text(statistics_definition(&*snapshot()?, first)),
            "pg_get_statisticsobjdef_expressions" => statistics_expressions(&*snapshot()?, first)
                .map_or(Value::Null, |found| super::text_array(found.iter().map(String::as_str))),
            "pg_get_partition_constraintdef" => optional_text(partition_constraint(&*snapshot()?, first)),
            "pg_index_has_property" => null_or(index_answer(&*snapshot()?, first, None, &text_at(values, 1))?),
            "pg_index_column_has_property" => {
                null_or(index_answer(&*snapshot()?, first, Some(number_at(values, 1)), &text_at(values, 2))?)
            }
            "pg_indexam_has_property" => null_or(
                record(&*snapshot()?, CatalogRelation::Am.oid(), first)?
                    .and_then(|method| method_property(&method.text("amname"), &text_at(values, 1))),
            ),
            "pg_relation_is_updatable" => {
                let (snapshot, triggers) = (snapshot()?, matches!(values.get(1), Some(Value::Boolean(true))));
                Value::Integer(snapshot.relation(first).map_or(0, |entry| changes_taken(&snapshot, entry, triggers)))
            }
            "pg_column_is_updatable" => {
                let (snapshot, triggers) = (snapshot()?, matches!(values.get(2), Some(Value::Boolean(true))));
                let number = number_at(values, 1);
                let column = records(&snapshot, CatalogRelation::Attribute.oid())?
                    .find(|column| column.oid("attrelid") == first && column.number("attnum") == number)
                    .map(|column| column.text("attname"));
                Value::Boolean(match (snapshot.relation(first), column) {
                    (Some(entry), Some(column)) if number > 0 => {
                        column_takes_updates(&snapshot, entry, &column, triggers)
                    }
                    _ => false,
                })
            }
            "pg_sequence_last_value" => match sequence(&*snapshot()?, first)? {
                Some((last, true)) => Value::BigInt(last),
                _ => Value::Null,
            },
            "pg_basetype" => base_type(&*snapshot()?, first)?
                .map_or(Value::Null, |oid| Value::Reg(Box::new(reg_from_oid(RegKind::Type, oid)))),
            "to_regoper" => registered(RegKind::Oper, &text_at(values, 0))?,
            "to_regoperator" => registered(RegKind::Operator, &text_at(values, 0))?,
            "to_regcollation" => registered(RegKind::Collation, &text_at(values, 0))?,
            "to_regtypemod" => match crate::type_functions::written_type(&text_at(values, 0)) {
                Ok(found) => Value::Integer(oids::type_modifier(found)),
                Err(_) => Value::Null,
            },
            "pg_get_replica_identity_index" => class(replica_identity_index(&*snapshot()?, first)?),
            "pg_filenode_relation" => {
                let (space, file) = (first, oid_at(values, 1));
                class(
                    records(&*snapshot()?, PG_CLASS)?
                        .find(|found| {
                            let home = found.oid("reltablespace");
                            found.oid("relfilenode") == file
                                && file != 0
                                && (home == space || home == 0 && (space == 0 || space == oids::DEFAULT_TABLESPACE))
                        })
                        .map(|found| found.oid("oid")),
                )
            }
            "oidvectortypes" => match values.first() {
                Some(Value::Array(list)) => Value::Text(
                    list.items
                        .iter()
                        .filter_map(identifier)
                        .map(|oid| oids::format_type(oid, None))
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
                _ => Value::Null,
            },
            "pg_column_toast_chunk_id" => Value::Null,
            "pg_import_system_collations" => Value::Integer(0),
            "pg_numa_available" | "pg_log_backend_memory_contexts" => Value::Boolean(false),
            "pg_isolation_test_session_is_blocked" => Value::Boolean(false),
            "pg_indexam_progress_phasename" => {
                let step = usize::try_from(number_at(values, 1)).ok().and_then(|step| step.checked_sub(1));
                match step.filter(|_| first == oids::BTREE).and_then(|step| BTREE_BUILD_STEPS.get(step)) {
                    Some(step) => text(step),
                    None => Value::Null,
                }
            }
            "pg_extension_config_dump" => {
                return Err(SqlError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "pg_extension_config_dump() can only be called from an SQL script executed by CREATE EXTENSION",
                ));
            }
            "pg_stop_making_pinned_objects" | "pg_nextoid" => {
                return Err(SqlError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("{name}() is only for creating PostgreSQL's own catalogs"),
                ));
            }
            "postgresql_fdw_validator" => {
                checked_connection_options(values.first().unwrap_or(&Value::Null), oid_at(values, 1))?
            }
            "fmgr_c_validator" | "fmgr_internal_validator" | "fmgr_sql_validator" => check_routine(&*snapshot()?, first)?,
            "pg_collation_actual_version" => record(&*snapshot()?, PG_COLLATION, first)?
                .and_then(|found| found.value("collversion").cloned())
                .unwrap_or(Value::Null),
            "pg_database_collation_actual_version" => record(&*snapshot()?, CatalogRelation::Database.oid(), first)?
                .and_then(|found| found.value("datcollversion").cloned())
                .unwrap_or(Value::Null),
            "amvalidate" => check_class(&*snapshot()?, first)?,
            "btequalimage" | "btvarstrequalimage" => Value::Boolean(true),
            "brin_summarize_new_values" => {
                check_index_of(&*snapshot()?, first, "brin", "BRIN")?;
                Value::Integer(0)
            }
            "brin_summarize_range" => {
                check_index_of(&*snapshot()?, first, "brin", "BRIN")?;
                block_number(number_at(values, 1))?;
                Value::Integer(0)
            }
            "brin_desummarize_range" => {
                check_index_of(&*snapshot()?, first, "brin", "BRIN")?;
                block_number(number_at(values, 1))?;
                text("")
            }
            "gin_clean_pending_list" => {
                check_index_of(&*snapshot()?, first, "gin", "GIN")?;
                Value::BigInt(0)
            }
            "gist_translate_cmptype_common" => Value::SmallInt(strategy_of_comparison(number_at(values, 0))),
            "row_security_active" => row_security_active(&*snapshot()?, values.first().unwrap_or(&Value::Null))?,
            "satisfies_hash_partition" => satisfies_hash_partition(&*snapshot()?, values)?,
            "pg_collation_for" => collation_of(values.first().unwrap_or(&Value::Null))?,
            _ => return Ok(None),
        }))
    };
    answered().transpose()
}

fn block_number(number: i64) -> SqlResult<()> {
    if (0..=i64::from(u32::MAX)).contains(&number) {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        format!("block number out of range: {number}"),
    ))
}

/// Whether the session's role sees only the rows of a table that its policies allow.
fn row_security_active(snapshot: &CatalogSnapshot, table: &Value) -> SqlResult<Value> {
    let oid = match table {
        Value::Text(name) => super::snapshot::reg_from_text(RegKind::Class, name)?.oid,
        other => identifier(other).unwrap_or(0),
    };
    let Some(entry) = snapshot.relation(oid) else {
        return Ok(Value::Null);
    };
    if entry.table().is_none() {
        return Ok(Value::Boolean(false));
    }
    crate::row_security::visible_rows(
        &snapshot.access,
        &snapshot.settings,
        &entry.internal,
        crate::row_security::PolicyCommand::Select,
    )
    .map(|condition| Value::Boolean(condition.is_some()))
}

/// Whether a key belongs in the hash partition with this modulus and remainder.
fn satisfies_hash_partition(snapshot: &CatalogSnapshot, values: &[Value]) -> SqlResult<Value> {
    let [parent, modulus, remainder, key @ ..] = values else {
        return Ok(Value::Null);
    };
    let (Some(parent), Some(modulus), Some(remainder)) =
        (identifier(parent), modulus.as_integer(), remainder.as_integer())
    else {
        return Ok(Value::Null);
    };
    let modulus = u32::try_from(modulus)
        .ok()
        .filter(|modulus| *modulus > 0)
        .ok_or_else(|| invalid("modulus for hash partition must be an integer value greater than zero"))?;
    let remainder = u32::try_from(remainder).map_err(|_| {
        invalid("remainder for hash partition must be an integer value greater than or equal to zero")
    })?;
    if remainder >= modulus {
        return Err(invalid("remainder for hash partition must be less than modulus"));
    }
    let entry = snapshot.relation(parent);
    let table = entry.and_then(RelationEntry::table).filter(|table| {
        snapshot
            .partitions
            .key_of(&table.name)
            .is_some_and(|key| key.strategy == crate::ast::PartitionStrategy::Hash)
    });
    let Some(table) = table else {
        let name = entry.map_or_else(|| parent.to_string(), |entry| entry.name.clone());
        return Err(invalid(format!("\"{name}\" is not a hash partitioned table")));
    };
    crate::partitions::hash_accepts(&snapshot.partitions, table, (modulus, remainder), key).map(Value::Boolean)
}

/// What `COLLATION FOR` shows for a value whose expression names no collation.
fn collation_of(value: &Value) -> SqlResult<Value> {
    match value {
        Value::Null => Ok(Value::Null),
        Value::Text(_) | Value::Bpchar(_) => Ok(text("\"default\"")),
        other => Err(SqlError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("collations are not supported by type {}", other.type_name()),
        )),
    }
}

fn catalog_foreign_key_rows() -> Vec<Vec<Value>> {
    let class = |name: &str| {
        CatalogRelation::every()
            .find(|relation| relation.name() == name)
            .map(|relation| Value::Reg(Box::new(reg_from_oid(RegKind::Class, relation.oid()))))
    };
    let columns = |list: &str| super::text_array(list.split(','));
    CATALOG_REFERENCES
        .lines()
        .filter_map(|line| {
            let mut words = line.split(' ');
            let (from, from_columns, target) = (words.next()?, words.next()?, words.next()?);
            let flags = words.next().unwrap_or_default();
            let (to, to_columns) = target.split_once('.').unwrap_or((target, "oid"));
            Some(vec![
                class(from)?,
                columns(from_columns),
                class(to)?,
                columns(to_columns),
                Value::Boolean(flags.contains("array")),
                Value::Boolean(flags.contains("opt")),
            ])
        })
        .collect()
}

/// The rows of a function about catalog objects, for arguments of its declared types.
pub(super) fn rows(name: &str, values: &[Value]) -> Option<SqlResult<Vec<Vec<Value>>>> {
    let first = oid_at(values, 0);
    let object = |build: fn(&CatalogSnapshot, u32, u32, i64) -> SqlResult<Vec<Value>>| {
        require().and_then(|snapshot| build(&snapshot, first, oid_at(values, 1), number_at(values, 2)).map(|row| vec![row]))
    };
    Some(match name {
        "pg_identify_object" => object(object_identity::identified),
        "pg_identify_object_as_address" => object(object_identity::addressed),
        "pg_get_object_address" => match values {
            [kind, names, arguments] => require()
                .and_then(|snapshot| object_identity::resolved(&snapshot, kind, names, arguments))
                .map(|row| vec![row]),
            _ => return None,
        },
        "pg_get_keywords" => Ok(keyword_rows()),
        "pg_sequence_parameters" => require().and_then(|snapshot| {
            Ok(records(&snapshot, CatalogRelation::Sequence.oid())?
                .find(|found| found.oid("seqrelid") == first)
                .map(|found| {
                    ["seqstart", "seqmin", "seqmax", "seqincrement", "seqcycle", "seqcache", "seqtypid"]
                        .into_iter()
                        .map(|column| found.value(column).cloned().unwrap_or(Value::Null))
                        .collect()
                })
                .into_iter()
                .collect())
        }),
        "pg_get_sequence_data" => require().and_then(|snapshot| {
            Ok(vec![match sequence(&snapshot, first)? {
                Some((last, called)) => vec![Value::BigInt(last), Value::Boolean(called)],
                None => vec![Value::Null, Value::Null],
            }])
        }),
        "pg_get_catalog_foreign_keys" => Ok(catalog_foreign_key_rows()),
        "pg_tablespace_databases" => require().and_then(|snapshot| {
            Ok(records(&snapshot, CatalogRelation::Database.oid())?
                .filter(|database| database.oid("dattablespace") == first)
                .map(|database| vec![Value::Oid(database.oid("oid"))])
                .collect())
        }),
        "pg_options_to_table" => Ok(options_of(values.first().unwrap_or(&Value::Null))
            .into_iter()
            .map(|(name, value)| vec![Value::Text(name), optional_text(value)])
            .collect()),
        "pg_get_loaded_modules" => Ok(Vec::new()),
        "pg_get_wal_resource_managers" => Ok(LOG_RECORD_KINDS
            .iter()
            .zip(0i32..)
            .map(|(kind, number)| vec![Value::Integer(number), text(kind), Value::Boolean(true)])
            .collect()),
        "pg_timezone_abbrevs_abbrevs" => {
            require().and_then(|snapshot| Ok(snapshot.rows(CatalogRelation::TimezoneAbbrevs)?.to_vec()))
        }
        "pg_timezone_abbrevs_zone" => Ok(Vec::new()),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reference_names_columns_of_catalogs_that_exist() {
        for line in CATALOG_REFERENCES.lines() {
            let words: Vec<&str> = line.split(' ').collect();
            let (target, target_columns) = words[2].split_once('.').unwrap_or((words[2], "oid"));
            for (table, columns) in [(words[0], words[1]), (target, target_columns)] {
                let relation = CatalogRelation::every().find(|relation| relation.name() == table);
                let relation = relation.unwrap_or_else(|| panic!("{line}: no catalog {table}"));
                for column in columns.split(',') {
                    assert!(relation.column_named(column).is_some(), "{line}: no column {column} in {table}");
                }
            }
        }
    }

    #[test]
    fn words_that_need_as_are_keywords() {
        for word in NEEDS_AS {
            assert!(KEYWORDS.iter().any(|(keyword, _)| *keyword == word), "{word}");
        }
    }

    #[test]
    fn a_method_answers_only_for_the_properties_of_its_level() {
        assert_eq!(method_property("btree", "can_order"), Some(true));
        assert_eq!(method_property("hash", "can_unique"), Some(false));
        assert_eq!(method_property("btree", "clusterable"), None);
        assert_eq!(index_property("gin", "index_scan"), Some(false));
        assert_eq!(column_property("btree", "desc", Some(DESCENDING), 23), Some(true));
        assert_eq!(column_property("btree", "asc", None, 23), None);
        assert_eq!(column_property("btree", "returnable", None, 23), Some(true));
        assert_eq!(column_property("gist", "distance_orderable", Some(0), 600), Some(true));
    }
}
