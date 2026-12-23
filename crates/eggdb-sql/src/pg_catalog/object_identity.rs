//! What each object of the catalog is called and how it is addressed (#360):
//! `pg_describe_object`, `pg_identify_object`, `pg_identify_object_as_address`,
//! `pg_get_object_address`, `pg_get_acl` and the visibility of an object's name. The behaviour
//! follows PostgreSQL's documentation of its object information functions.

use super::snapshot::{CatalogSnapshot, reg_from_oid};
use super::types::{oid_number, regtype_oid};
use super::{CatalogRelation, RegKind, oids};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::pg_keywords::quote_ident;
use crate::types::Value;
use std::rc::Rc;

pub(super) const PG_CLASS: u32 = 1259;
pub(super) const PG_PROC: u32 = 1255;
pub(super) const PG_TYPE: u32 = 1247;
const PG_ATTRDEF: u32 = 2604;
const PG_AUTH_MEMBERS: u32 = 1261;
const PG_AUTHID: u32 = 1260;
const PG_CAST: u32 = 2605;
const PG_CONSTRAINT: u32 = 2606;
const PG_DEFAULT_ACL: u32 = 826;
const PG_LARGEOBJECT: u32 = 2613;
const PG_NAMESPACE: u32 = 2615;
const PG_AMOP: u32 = 2602;
const PG_AMPROC: u32 = 2603;
const PG_OPCLASS: u32 = 2616;
const PG_OPERATOR: u32 = 2617;
const PG_OPFAMILY: u32 = 2753;
const PG_POLICY: u32 = 3256;
const PG_PUBLICATION_NAMESPACE: u32 = 6237;
const PG_PUBLICATION_REL: u32 = 6106;
const PG_REWRITE: u32 = 2618;
const PG_TRANSFORM: u32 = 3576;
const PG_TRIGGER: u32 = 2620;
const PG_USER_MAPPING: u32 = 1418;
const NO_OPERAND: &str = "NONE";
const EVERY_ROLE: &str = "public";

/// The types SQL itself names, which are never written with a schema.
const NAMED_BY_SQL: [u32; 16] =
    [16, 20, 21, 23, 700, 701, 1042, 1043, 1083, 1114, 1184, 1186, 1266, 1560, 1562, 1700];

/// A kind of object that has a name of its own, in a schema or not.
struct Named {
    class: u32,
    noun: &'static str,
    name: &'static str,
    schema: Option<&'static str>,
}

const fn named(class: u32, noun: &'static str, name: &'static str, schema: Option<&'static str>) -> Named {
    Named { class, noun, name, schema }
}

const NAMED: [Named; 20] = [
    named(2601, "access method", "amname", None),
    named(2612, "language", "lanname", None),
    named(PG_NAMESPACE, "schema", "nspname", None),
    named(1262, "database", "datname", None),
    named(1213, "tablespace", "spcname", None),
    named(PG_AUTHID, "role", "rolname", None),
    named(2328, "foreign-data wrapper", "fdwname", None),
    named(1417, "server", "srvname", None),
    named(3079, "extension", "extname", None),
    named(3466, "event trigger", "evtname", None),
    named(6104, "publication", "pubname", None),
    named(6100, "subscription", "subname", None),
    named(6243, "parameter ACL", "parname", None),
    named(3456, "collation", "collname", Some("collnamespace")),
    named(2607, "conversion", "conname", Some("connamespace")),
    named(3381, "statistics object", "stxname", Some("stxnamespace")),
    named(3601, "text search parser", "prsname", Some("prsnamespace")),
    named(3600, "text search dictionary", "dictname", Some("dictnamespace")),
    named(3764, "text search template", "tmplname", Some("tmplnamespace")),
    named(3602, "text search configuration", "cfgname", Some("cfgnamespace")),
];

/// A kind of object that belongs to a table and is named within it.
struct Belonging {
    class: u32,
    noun: &'static str,
    name: &'static str,
    table: &'static str,
}

const BELONGING: [Belonging; 3] = [
    Belonging { class: PG_REWRITE, noun: "rule", name: "rulename", table: "ev_class" },
    Belonging { class: PG_TRIGGER, noun: "trigger", name: "tgname", table: "tgrelid" },
    Belonging { class: PG_POLICY, noun: "policy", name: "polname", table: "polrelid" },
];

/// What tells two objects of the same name and schema apart, for the kinds where that can be.
fn distinguishing(class: u32) -> &'static [&'static str] {
    match class {
        PG_OPERATOR => &["oprleft", "oprright"],
        PG_OPCLASS => &["opcmethod"],
        PG_OPFAMILY => &["opfmethod"],
        PG_PROC => &["proargtypes"],
        _ => &[],
    }
}

pub(super) fn identifier(value: &Value) -> Option<u32> {
    oid_number(value).and_then(|number| u32::try_from(number).ok())
}

/// One row of a catalog, read by its columns' names.
pub(super) struct Record {
    relation: CatalogRelation,
    rows: Rc<Vec<Vec<Value>>>,
    at: usize,
}

impl Record {
    pub(super) fn value(&self, column: &str) -> Option<&Value> {
        self.rows.get(self.at)?.get(self.relation.column_named(column)?)
    }

    pub(super) fn text(&self, column: &str) -> String {
        self.value(column).and_then(Value::to_text).unwrap_or_default()
    }

    pub(super) fn oid(&self, column: &str) -> u32 {
        self.value(column).and_then(identifier).unwrap_or(0)
    }

    pub(super) fn number(&self, column: &str) -> i64 {
        self.value(column).and_then(Value::as_integer).unwrap_or(0)
    }

    pub(super) fn numbers(&self, column: &str) -> Vec<i64> {
        match self.value(column) {
            Some(Value::Array(array)) => array
                .items
                .iter()
                .map(|item| item.as_integer().or_else(|| oid_number(item)).unwrap_or(0))
                .collect(),
            _ => Vec::new(),
        }
    }

    pub(super) fn oids(&self, column: &str) -> Vec<u32> {
        self.numbers(column).into_iter().filter_map(|number| u32::try_from(number).ok()).collect()
    }

    pub(super) fn is_true(&self, column: &str) -> bool {
        matches!(self.value(column), Some(Value::Boolean(true)))
    }
}

fn catalog_of(class: u32) -> Option<CatalogRelation> {
    match class {
        PG_AUTHID => Some(CatalogRelation::Roles),
        PG_LARGEOBJECT => Some(CatalogRelation::LargeObjectMetadata),
        _ => CatalogRelation::every().find(|relation| relation.oid() == class),
    }
}

/// Every row of the catalog whose own number is `class`; none for a catalog EggDB doesn't have.
pub(super) fn records(
    snapshot: &CatalogSnapshot,
    class: u32,
) -> SqlResult<impl Iterator<Item = Record> + use<>> {
    let found = match catalog_of(class) {
        Some(relation) => Some((relation, snapshot.rows(relation)?)),
        None => None,
    };
    Ok(found.into_iter().flat_map(|(relation, rows)| {
        (0..rows.len()).map(move |at| Record {
            relation,
            rows: Rc::clone(&rows),
            at,
        })
    }))
}

pub(super) fn record(snapshot: &CatalogSnapshot, class: u32, oid: u32) -> SqlResult<Option<Record>> {
    Ok(records(snapshot, class)?.find(|record| record.oid("oid") == oid))
}

/// The name and schema columns of a kind of object whose name can be hidden by the search path.
fn name_columns(class: u32) -> Option<(&'static str, &'static str)> {
    Some(match class {
        PG_CLASS => ("relname", "relnamespace"),
        PG_TYPE => ("typname", "typnamespace"),
        PG_PROC => ("proname", "pronamespace"),
        PG_OPERATOR => ("oprname", "oprnamespace"),
        PG_OPCLASS => ("opcname", "opcnamespace"),
        PG_OPFAMILY => ("opfname", "opfnamespace"),
        _ => {
            let kind = NAMED.iter().find(|kind| kind.class == class)?;
            (kind.name, kind.schema?)
        }
    })
}

/// Whether the object `oid` is the one its name alone finds along the search path; `None` when
/// there is no such object.
pub(super) fn is_visible(snapshot: &CatalogSnapshot, class: u32, oid: u32) -> SqlResult<Option<bool>> {
    let Some((name, schema)) = name_columns(class) else {
        return Ok(None);
    };
    let Some(found) = record(snapshot, class, oid)? else {
        return Ok(None);
    };
    shown_alone(snapshot, class, &found, name, schema).map(Some)
}

fn shown_alone(
    snapshot: &CatalogSnapshot,
    class: u32,
    found: &Record,
    name: &str,
    schema: &str,
) -> SqlResult<bool> {
    let same = |other: &Record| {
        other.text(name) == found.text(name)
            && distinguishing(class)
                .iter()
                .all(|column| other.value(column) == found.value(column))
    };
    let homes: Vec<u32> = records(snapshot, class)?.filter(same).map(|other| other.oid(schema)).collect();
    let first = snapshot
        .search_order()
        .filter_map(|schema| snapshot.schema_named(schema))
        .map(|schema| schema.oid)
        .find(|schema| homes.contains(schema));
    Ok(first == Some(found.oid(schema)))
}

fn schema_name(snapshot: &CatalogSnapshot, oid: u32) -> String {
    snapshot.schema(oid).map(|schema| schema.name.clone()).unwrap_or_default()
}

fn dotted(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

/// A type with its schema, except the ones SQL itself names.
fn qualified_type(snapshot: &CatalogSnapshot, oid: u32) -> SqlResult<String> {
    if oid == 0 {
        return Ok("-".to_owned());
    }
    if oids::builtin_type(oid).is_some() {
        let shown = oids::format_type(oid, None);
        let base = match oids::element_of(oid) {
            0 => oid,
            element => element,
        };
        return Ok(if NAMED_BY_SQL.contains(&base) {
            shown
        } else {
            format!("{}.{shown}", crate::schemas::CATALOG_SCHEMA)
        });
    }
    let Some(found) = record(snapshot, PG_TYPE, oid)? else {
        return Ok(oids::format_type(oid, None));
    };
    let element = found.oid("typelem");
    if element != 0 && found.text("typname").starts_with('_') {
        return Ok(format!("{}[]", qualified_type(snapshot, element)?));
    }
    Ok(dotted(&schema_name(snapshot, found.oid("typnamespace")), &found.text("typname")))
}

fn qualified_types(snapshot: &CatalogSnapshot, types: &[u32]) -> SqlResult<Vec<String>> {
    types.iter().map(|oid| qualified_type(snapshot, *oid)).collect()
}

fn role_name(snapshot: &CatalogSnapshot, oid: u32) -> String {
    match oid {
        0 => EVERY_ROLE.to_owned(),
        oid => snapshot.role_name(oid).unwrap_or_else(|| oid.to_string()),
    }
}

/// A table, index, view, sequence or row type by its number.
struct RelationName {
    noun: &'static str,
    schema: String,
    name: String,
    shown: String,
}

impl RelationName {
    fn qualified(&self) -> String {
        dotted(&self.schema, &self.name)
    }

    fn address(&self) -> Vec<String> {
        vec![self.schema.clone(), self.name.clone()]
    }
}

fn relation_noun(kind: &str) -> &'static str {
    match kind {
        "i" | "I" => "index",
        "S" => "sequence",
        "t" => "toast table",
        "v" => "view",
        "m" => "materialized view",
        "c" => "composite type",
        "f" => "foreign table",
        _ => "table",
    }
}

fn relation_name(snapshot: &CatalogSnapshot, oid: u32) -> SqlResult<Option<RelationName>> {
    let Some(found) = record(snapshot, PG_CLASS, oid)? else {
        return Ok(None);
    };
    let schema = schema_name(snapshot, found.oid("relnamespace"));
    let name = found.text("relname");
    let shown = if shown_alone(snapshot, PG_CLASS, &found, "relname", "relnamespace")? {
        quote_ident(&name)
    } else {
        dotted(&schema, &name)
    };
    Ok(Some(RelationName {
        noun: relation_noun(&found.text("relkind")),
        schema,
        name,
        shown,
    }))
}

fn column_name(snapshot: &CatalogSnapshot, table: u32, number: i64) -> SqlResult<Option<String>> {
    Ok(records(snapshot, CatalogRelation::Attribute.oid())?
        .find(|column| column.oid("attrelid") == table && column.number("attnum") == number)
        .map(|column| column.text("attname")))
}

/// Everything there is to say about one object.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Identity {
    kind: String,
    schema: Option<String>,
    name: Option<String>,
    identity: String,
    description: String,
    names: Vec<String>,
    arguments: Vec<String>,
}

fn method_name(snapshot: &CatalogSnapshot, oid: u32) -> SqlResult<String> {
    Ok(record(snapshot, CatalogRelation::Am.oid(), oid)?.map_or_else(|| oid.to_string(), |found| found.text("amname")))
}

fn relation_identity(snapshot: &CatalogSnapshot, oid: u32, column: i64) -> SqlResult<Option<Identity>> {
    let Some(relation) = relation_name(snapshot, oid)? else {
        return Ok(None);
    };
    let whole = Identity {
        kind: relation.noun.to_owned(),
        schema: Some(quote_ident(&relation.schema)),
        name: Some(quote_ident(&relation.name)),
        identity: relation.qualified(),
        description: format!("{} {}", relation.noun, relation.shown),
        names: relation.address(),
        arguments: Vec::new(),
    };
    if column == 0 {
        return Ok(Some(whole));
    }
    let Some(column) = column_name(snapshot, oid, column)? else {
        return Ok(None);
    };
    let mut names = whole.names;
    names.push(column.clone());
    Ok(Some(Identity {
        kind: format!("{} column", relation.noun),
        identity: format!("{}.{}", whole.identity, quote_ident(&column)),
        description: format!("column {} of {}", quote_ident(&column), whole.description),
        names,
        ..whole
    }))
}

fn belonging_identity(snapshot: &CatalogSnapshot, kind: &Belonging, found: &Record) -> SqlResult<Option<Identity>> {
    let Some(relation) = relation_name(snapshot, found.oid(kind.table))? else {
        return Ok(None);
    };
    let name = found.text(kind.name);
    let mut names = relation.address();
    names.push(name.clone());
    Ok(Some(Identity {
        kind: kind.noun.to_owned(),
        identity: format!("{} on {}", quote_ident(&name), relation.qualified()),
        description: format!("{} {} on {} {}", kind.noun, quote_ident(&name), relation.noun, relation.shown),
        names,
        ..Identity::default()
    }))
}

fn constraint_identity(snapshot: &CatalogSnapshot, found: &Record) -> SqlResult<Option<Identity>> {
    let name = found.text("conname");
    let schema = Some(quote_ident(&schema_name(snapshot, found.oid("connamespace"))));
    if let Some(relation) = relation_name(snapshot, found.oid("conrelid"))? {
        let mut names = relation.address();
        names.push(name.clone());
        return Ok(Some(Identity {
            kind: "table constraint".to_owned(),
            schema,
            identity: format!("{} on {}", quote_ident(&name), relation.qualified()),
            description: format!("constraint {} on {} {}", quote_ident(&name), relation.noun, relation.shown),
            names,
            ..Identity::default()
        }));
    }
    let domain = qualified_type(snapshot, found.oid("contypid"))?;
    Ok(Some(Identity {
        kind: "domain constraint".to_owned(),
        schema,
        identity: format!("{} on {domain}", quote_ident(&name)),
        description: format!("constraint {}", quote_ident(&name)),
        names: vec![domain],
        arguments: vec![name],
        ..Identity::default()
    }))
}

fn operator_identity(snapshot: &CatalogSnapshot, oid: u32, found: &Record) -> SqlResult<Identity> {
    let schema = schema_name(snapshot, found.oid("oprnamespace"));
    let name = found.text("oprname");
    let operands = [found.oid("oprleft"), found.oid("oprright")];
    let mut shown = Vec::with_capacity(operands.len());
    for operand in operands {
        shown.push(match operand {
            0 => NO_OPERAND.to_owned(),
            operand => qualified_type(snapshot, operand)?,
        });
    }
    let described = reg_from_oid(RegKind::Operator, oid).name;
    let described = if shown_alone(snapshot, PG_OPERATOR, found, "oprname", "oprnamespace")? {
        described
    } else {
        format!("{}.{described}", quote_ident(&schema))
    };
    Ok(Identity {
        kind: "operator".to_owned(),
        schema: Some(quote_ident(&schema)),
        name: None,
        identity: format!("{}.{name}({})", quote_ident(&schema), shown.join(",")),
        description: format!("operator {described}"),
        names: vec![schema, name],
        arguments: shown.into_iter().filter(|operand| operand != NO_OPERAND).collect(),
    })
}

/// An operator class or family: `prefix` is what its columns' names start with.
fn method_member_identity(snapshot: &CatalogSnapshot, class: u32, found: &Record) -> SqlResult<Identity> {
    let (noun, prefix) = match class {
        PG_OPCLASS => ("operator class", "opc"),
        _ => ("operator family", "opf"),
    };
    let schema = schema_name(snapshot, found.oid(&format!("{prefix}namespace")));
    let name = found.text(&format!("{prefix}name"));
    let method = method_name(snapshot, found.oid(&format!("{prefix}method")))?;
    let (name_column, schema_column) = (format!("{prefix}name"), format!("{prefix}namespace"));
    let shown = if shown_alone(snapshot, class, found, &name_column, &schema_column)? {
        quote_ident(&name)
    } else {
        dotted(&schema, &name)
    };
    Ok(Identity {
        kind: noun.to_owned(),
        schema: Some(quote_ident(&schema)),
        name: None,
        identity: format!("{} USING {}", dotted(&schema, &name), quote_ident(&method)),
        description: format!("{noun} {shown} for access method {method}"),
        names: vec![method, schema, name],
        arguments: Vec::new(),
    })
}

/// An operator or support function of an operator family.
fn family_entry_identity(snapshot: &CatalogSnapshot, class: u32, found: &Record) -> SqlResult<Option<Identity>> {
    let (noun, kind, prefix, number) = match class {
        PG_AMOP => ("operator", "operator of access method", "amop", "amopstrategy"),
        _ => ("function", "function of access method", "amproc", "amprocnum"),
    };
    let Some(family) = identity_of(snapshot, PG_OPFAMILY, found.oid(&format!("{prefix}family")), 0)? else {
        return Ok(None);
    };
    let types = [
        found.oid(&format!("{prefix}lefttype")),
        found.oid(&format!("{prefix}righttype")),
    ];
    let number = found.number(number);
    let member = match class {
        PG_AMOP => reg_from_oid(RegKind::Operator, found.oid("amopopr")).name,
        _ => reg_from_oid(RegKind::Procedure, found.oid("amproc")).name,
    };
    let short: Vec<String> = types.iter().map(|oid| oids::format_type(*oid, None)).collect();
    let full = qualified_types(snapshot, &types)?;
    let mut names = family.names;
    names.push(number.to_string());
    Ok(Some(Identity {
        kind: kind.to_owned(),
        identity: format!("{noun} {number} ({}) of {}", full.join(", "), family.identity),
        description: format!("{noun} {number} ({}) of {}: {member}", short.join(", "), family.description),
        names,
        arguments: full,
        ..Identity::default()
    }))
}

fn routine_noun(kind: &str) -> &'static str {
    match kind {
        "a" => "aggregate",
        "p" => "procedure",
        _ => "function",
    }
}

fn routine_identity(snapshot: &CatalogSnapshot, oid: u32, found: &Record) -> SqlResult<Identity> {
    let schema = schema_name(snapshot, found.oid("pronamespace"));
    let name = found.text("proname");
    let arguments = qualified_types(snapshot, &found.oids("proargtypes"))?;
    Ok(Identity {
        kind: routine_noun(&found.text("prokind")).to_owned(),
        schema: Some(quote_ident(&schema)),
        name: None,
        identity: format!("{}({})", dotted(&schema, &name), arguments.join(",")),
        description: format!("function {}", reg_from_oid(RegKind::Procedure, oid).name),
        names: vec![schema, name],
        arguments,
    })
}

fn default_privileges_identity(snapshot: &CatalogSnapshot, found: &Record) -> Identity {
    let role = role_name(snapshot, found.oid("defaclrole"));
    let kind = found.text("defaclobjtype");
    let objects = match kind.as_str() {
        "r" => "tables",
        "S" => "sequences",
        "f" => "functions",
        "T" => "types",
        "n" => "schemas",
        _ => "large objects",
    };
    let within = match found.oid("defaclnamespace") {
        0 => None,
        oid => Some(schema_name(snapshot, oid)),
    };
    let place = |schema: &Option<String>| {
        schema.as_ref().map_or_else(String::new, |schema| format!(" in schema {}", quote_ident(schema)))
    };
    let described = match objects {
        "tables" => "relations",
        other => other,
    };
    Identity {
        kind: "default acl".to_owned(),
        identity: format!("for role {}{} on {objects}", quote_ident(&role), place(&within)),
        description: format!(
            "default privileges on new {described} belonging to role {}{}",
            quote_ident(&role),
            place(&within)
        ),
        names: std::iter::once(role).chain(within).collect(),
        arguments: vec![kind],
        ..Identity::default()
    }
}

fn named_identity(snapshot: &CatalogSnapshot, kind: &Named, found: &Record) -> SqlResult<Identity> {
    let name = found.text(kind.name);
    let described = match kind.class {
        6243 => "parameter",
        _ => kind.noun,
    };
    let Some(schema_column) = kind.schema else {
        let shown = quote_ident(&name);
        return Ok(Identity {
            kind: kind.noun.to_owned(),
            schema: None,
            name: Some(shown.clone()),
            identity: shown.clone(),
            description: format!("{described} {shown}"),
            names: vec![name],
            arguments: Vec::new(),
        });
    };
    let schema = schema_name(snapshot, found.oid(schema_column));
    let shown = if shown_alone(snapshot, kind.class, found, kind.name, schema_column)? {
        quote_ident(&name)
    } else {
        dotted(&schema, &name)
    };
    Ok(Identity {
        kind: kind.noun.to_owned(),
        schema: Some(quote_ident(&schema)),
        name: Some(quote_ident(&name)),
        identity: dotted(&schema, &name),
        description: format!("{described} {shown}"),
        names: vec![schema, name],
        arguments: Vec::new(),
    })
}

fn unknown_class(class: u32) -> SqlError {
    SqlError::new(SqlState::INVALID_PARAMETER_VALUE, format!("unsupported object class: {class}"))
}

/// What the object `oid` of the catalog `class` is; `None` when there is no such object.
pub(super) fn identity_of(
    snapshot: &CatalogSnapshot,
    class: u32,
    oid: u32,
    sub: i64,
) -> SqlResult<Option<Identity>> {
    if class == PG_CLASS {
        return relation_identity(snapshot, oid, sub);
    }
    if kind_when_missing(class).is_none() {
        return Err(unknown_class(class));
    }
    let Some(found) = record(snapshot, class, oid)? else {
        return Ok(None);
    };
    if let Some(kind) = NAMED.iter().find(|kind| kind.class == class) {
        return named_identity(snapshot, kind, &found).map(Some);
    }
    if let Some(kind) = BELONGING.iter().find(|kind| kind.class == class) {
        return belonging_identity(snapshot, kind, &found);
    }
    Ok(Some(match class {
        PG_PROC => routine_identity(snapshot, oid, &found)?,
        PG_OPERATOR => operator_identity(snapshot, oid, &found)?,
        PG_OPCLASS | PG_OPFAMILY => method_member_identity(snapshot, class, &found)?,
        PG_AMOP | PG_AMPROC => return family_entry_identity(snapshot, class, &found),
        PG_CONSTRAINT => return constraint_identity(snapshot, &found),
        PG_DEFAULT_ACL => default_privileges_identity(snapshot, &found),
        PG_TYPE => {
            let shown = qualified_type(snapshot, oid)?;
            Identity {
                kind: "type".to_owned(),
                schema: Some(quote_ident(&schema_name(snapshot, found.oid("typnamespace")))),
                name: Some(quote_ident(&found.text("typname"))),
                identity: shown.clone(),
                description: format!("type {}", oids::format_type(oid, None)),
                names: vec![shown],
                arguments: Vec::new(),
            }
        }
        PG_CAST => {
            let ends = [found.oid("castsource"), found.oid("casttarget")];
            let [from, to] = [qualified_type(snapshot, ends[0])?, qualified_type(snapshot, ends[1])?];
            Identity {
                kind: "cast".to_owned(),
                identity: format!("({from} AS {to})"),
                description: format!(
                    "cast from {} to {}",
                    oids::format_type(ends[0], None),
                    oids::format_type(ends[1], None)
                ),
                names: vec![from],
                arguments: vec![to],
                ..Identity::default()
            }
        }
        PG_ATTRDEF => {
            let Some(column) = relation_identity(snapshot, found.oid("adrelid"), found.number("adnum"))? else {
                return Ok(None);
            };
            Identity {
                kind: "default value".to_owned(),
                identity: format!("for {}", column.identity),
                description: format!("default value for {}", column.description),
                names: column.names,
                ..Identity::default()
            }
        }
        PG_LARGEOBJECT => Identity {
            kind: "large object".to_owned(),
            identity: oid.to_string(),
            description: format!("large object {oid}"),
            names: vec![oid.to_string()],
            ..Identity::default()
        },
        PG_USER_MAPPING => {
            let role = role_name(snapshot, found.oid("umuser"));
            let server = record(snapshot, 1417, found.oid("umserver"))?.map_or_else(String::new, |server| server.text("srvname"));
            Identity {
                kind: "user mapping".to_owned(),
                identity: format!("{} on server {}", quote_ident(&role), quote_ident(&server)),
                description: format!("user mapping for {} on server {}", quote_ident(&role), quote_ident(&server)),
                names: vec![role],
                arguments: vec![server],
                ..Identity::default()
            }
        }
        PG_PUBLICATION_REL | PG_PUBLICATION_NAMESPACE => return published_identity(snapshot, class, &found),
        PG_TRANSFORM => {
            let sql_type = found.oid("trftype");
            let language = record(snapshot, CatalogRelation::Language.oid(), found.oid("trflang"))?
                .map_or_else(String::new, |language| language.text("lanname"));
            let shown = qualified_type(snapshot, sql_type)?;
            Identity {
                kind: "transform".to_owned(),
                identity: format!("for {shown} language {}", quote_ident(&language)),
                description: format!(
                    "transform for {} language {}",
                    oids::format_type(sql_type, None),
                    quote_ident(&language)
                ),
                names: vec![shown],
                arguments: vec![language],
                ..Identity::default()
            }
        }
        PG_AUTH_MEMBERS => {
            let shown = format!(
                "membership of role {} in role {}",
                quote_ident(&role_name(snapshot, found.oid("member"))),
                quote_ident(&role_name(snapshot, found.oid("roleid")))
            );
            Identity {
                kind: "role membership".to_owned(),
                identity: shown.clone(),
                description: shown,
                ..Identity::default()
            }
        }
        _ => return Err(unknown_class(class)),
    }))
}

fn published_identity(snapshot: &CatalogSnapshot, class: u32, found: &Record) -> SqlResult<Option<Identity>> {
    let publication = |column: &str| {
        record(snapshot, CatalogRelation::Publication.oid(), found.oid(column))
            .map(|found| found.map_or_else(String::new, |found| found.text("pubname")))
    };
    if class == PG_PUBLICATION_NAMESPACE {
        let (schema, publication) = (schema_name(snapshot, found.oid("pnnspid")), publication("pnpubid")?);
        return Ok(Some(Identity {
            kind: "publication namespace".to_owned(),
            identity: format!("{} in publication {}", quote_ident(&schema), quote_ident(&publication)),
            description: format!("publication of schema {} in publication {}", quote_ident(&schema), quote_ident(&publication)),
            names: vec![schema],
            arguments: vec![publication],
            ..Identity::default()
        }));
    }
    let Some(relation) = relation_name(snapshot, found.oid("prrelid"))? else {
        return Ok(None);
    };
    let publication = publication("prpubid")?;
    Ok(Some(Identity {
        kind: "publication relation".to_owned(),
        identity: format!("{} in publication {}", relation.qualified(), quote_ident(&publication)),
        description: format!(
            "publication of {} {} in publication {}",
            relation.noun,
            relation.shown,
            quote_ident(&publication)
        ),
        names: relation.address(),
        arguments: vec![publication],
        ..Identity::default()
    }))
}

/// What a kind of object is called when the object itself is gone; `None` for a class that
/// holds no objects.
fn kind_when_missing(class: u32) -> Option<&'static str> {
    if let Some(kind) = NAMED.iter().find(|kind| kind.class == class) {
        return Some(kind.noun);
    }
    if let Some(kind) = BELONGING.iter().find(|kind| kind.class == class) {
        return Some(kind.noun);
    }
    Some(match class {
        PG_CLASS => "relation",
        PG_PROC => "routine",
        PG_TYPE => "type",
        PG_OPERATOR => "operator",
        PG_OPCLASS => "operator class",
        PG_OPFAMILY => "operator family",
        PG_AMOP => "operator of access method",
        PG_AMPROC => "function of access method",
        PG_CONSTRAINT => "constraint",
        PG_CAST => "cast",
        PG_ATTRDEF => "default value",
        PG_LARGEOBJECT => "large object",
        PG_USER_MAPPING => "user mapping",
        PG_PUBLICATION_REL => "publication relation",
        PG_PUBLICATION_NAMESPACE => "publication namespace",
        PG_TRANSFORM => "transform",
        PG_AUTH_MEMBERS => "role membership",
        PG_DEFAULT_ACL => "default acl",
        _ => return None,
    })
}

fn text(value: Option<String>) -> Value {
    value.map_or(Value::Null, Value::Text)
}

fn texts(values: &[String]) -> Value {
    super::text_array(values.iter().map(String::as_str))
}

/// `pg_describe_object`: what the object is, in words; NULL for no object.
pub(super) fn description(snapshot: &CatalogSnapshot, class: u32, oid: u32, sub: i64) -> SqlResult<Value> {
    if class == 0 && oid == 0 {
        return Ok(Value::Null);
    }
    Ok(text(identity_of(snapshot, class, oid, sub)?.map(|found| found.description)))
}

/// The row of `pg_identify_object`.
pub(super) fn identified(snapshot: &CatalogSnapshot, class: u32, oid: u32, sub: i64) -> SqlResult<Vec<Value>> {
    Ok(match identity_of(snapshot, class, oid, sub)? {
        Some(found) => vec![
            Value::Text(found.kind),
            text(found.schema),
            text(found.name),
            Value::Text(found.identity),
        ],
        None => vec![
            text(kind_when_missing(class).map(str::to_owned)),
            Value::Null,
            Value::Null,
            Value::Null,
        ],
    })
}

/// The row of `pg_identify_object_as_address`.
pub(super) fn addressed(snapshot: &CatalogSnapshot, class: u32, oid: u32, sub: i64) -> SqlResult<Vec<Value>> {
    Ok(match identity_of(snapshot, class, oid, sub)? {
        Some(found) => vec![Value::Text(found.kind), texts(&found.names), texts(&found.arguments)],
        None => vec![text(kind_when_missing(class).map(str::to_owned)), Value::Null, Value::Null],
    })
}

/// The privileges granted on the object, or on one column of it.
pub(super) fn privileges(snapshot: &CatalogSnapshot, class: u32, oid: u32, sub: i64) -> SqlResult<Value> {
    if class == PG_CLASS && sub != 0 {
        return Ok(records(snapshot, CatalogRelation::Attribute.oid())?
            .find(|column| column.oid("attrelid") == oid && column.number("attnum") == sub)
            .and_then(|column| column.value("attacl").cloned())
            .unwrap_or(Value::Null));
    }
    let column = match class {
        PG_CLASS => "relacl",
        PG_PROC => "proacl",
        PG_TYPE => "typacl",
        PG_NAMESPACE => "nspacl",
        1262 => "datacl",
        2612 => "lanacl",
        1213 => "spcacl",
        2328 => "fdwacl",
        1417 => "srvacl",
        6243 => "paracl",
        PG_LARGEOBJECT => "lomacl",
        _ => return Ok(Value::Null),
    };
    Ok(record(snapshot, class, oid)?
        .and_then(|found| found.value(column).cloned())
        .unwrap_or(Value::Null))
}

fn missing(kind: &str, names: &[String]) -> SqlError {
    let state = match kind {
        "function" | "procedure" | "aggregate" | "routine" | "operator" => SqlState::UNDEFINED_FUNCTION,
        "schema" => SqlState::INVALID_SCHEMA_NAME,
        _ => SqlState::UNDEFINED_OBJECT,
    };
    SqlError::new(state, format!("{kind} \"{}\" does not exist", names.join(".")))
}

fn wrong_length(what: &str, exactly: usize) -> SqlError {
    SqlError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        format!("{what} list length must be exactly {exactly}"),
    )
}

/// The parts of the address `pg_get_object_address` is given.
struct Address<'a> {
    snapshot: &'a CatalogSnapshot,
    kind: &'a str,
    names: &'a [String],
    arguments: &'a [String],
}

type Found = (u32, u32, i32);

impl Address<'_> {
    fn split_name<'n>(&self, names: &'n [String]) -> SqlResult<(Option<&'n str>, &'n str)> {
        match names {
            [name] => Ok((None, name)),
            [schema, name] => Ok((Some(schema), name)),
            [database, schema, name] if *database == self.snapshot.database => Ok((Some(schema), name)),
            _ => Err(SqlError::new(
                SqlState::SYNTAX_ERROR,
                format!("improper qualified name (too many dotted names): {}", names.join(".")),
            )),
        }
    }

    fn relation(&self, names: &[String]) -> SqlResult<u32> {
        let (schema, name) = self.split_name(names)?;
        self.snapshot
            .find_relation(schema, name)
            .and_then(|at| self.snapshot.relations.get(at))
            .map(|entry| entry.oid)
            .ok_or_else(|| {
                SqlError::new(
                    SqlState::UNDEFINED_TABLE,
                    format!("relation \"{}\" does not exist", names.join(".")),
                )
            })
    }

    fn relation_of_kind(&self, noun: &str, names: &[String]) -> SqlResult<u32> {
        let oid = self.relation(names)?;
        match relation_name(self.snapshot, oid)? {
            Some(found) if found.noun == noun => Ok(oid),
            _ => {
                let article = if noun.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" };
                Err(SqlError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("\"{}\" is not {article} {noun}", names.last().map_or("", String::as_str)),
                ))
            }
        }
    }

    fn within_table(&self) -> SqlResult<(u32, &str)> {
        match self.names.split_last() {
            Some((name, table)) if !table.is_empty() => Ok((self.relation(table)?, name)),
            _ => Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "name list length must be at least 2",
            )),
        }
    }

    fn column(&self, noun: Option<&str>) -> SqlResult<(u32, i64)> {
        let (table, column) = self.within_table()?;
        if let (Some(noun), Some((_, names))) = (noun, self.names.split_last()) {
            self.relation_of_kind(noun, names)?;
        }
        records(self.snapshot, CatalogRelation::Attribute.oid())?
            .find(|found| found.oid("attrelid") == table && found.text("attname") == column)
            .map(|found| (table, found.number("attnum")))
            .ok_or_else(|| {
                let shown = self.names.len().checked_sub(2).and_then(|at| self.names.get(at)).map_or("", String::as_str);
                SqlError::new(
                    SqlState::UNDEFINED_COLUMN,
                    format!("column \"{column}\" of relation \"{shown}\" does not exist"),
                )
            })
    }

    fn found(&self, class: u32, matches: impl Fn(&Record) -> bool) -> SqlResult<Found> {
        records(self.snapshot, class)?
            .find(|record| matches(record))
            .map(|record| (class, record.oid("oid"), 0))
            .ok_or_else(|| missing(self.kind, self.names))
    }

    /// The object `names` finds along the search path, or in the schema they give.
    fn found_by_name(
        &self,
        class: u32,
        names: &[String],
        matches: impl Fn(&Record) -> bool,
    ) -> SqlResult<Found> {
        let Some((name_column, schema_column)) = name_columns(class) else {
            return Err(unknown_class(class));
        };
        let (schema, name) = self.split_name(names)?;
        let candidates: Vec<(u32, u32)> = records(self.snapshot, class)?
            .filter(|record| record.text(name_column) == name && matches(record))
            .map(|record| (record.oid(schema_column), record.oid("oid")))
            .collect();
        let homes: Vec<&str> = match schema {
            Some(schema) => vec![schema],
            None => self.snapshot.search_order().collect(),
        };
        homes
            .into_iter()
            .filter_map(|schema| self.snapshot.schema_named(schema))
            .find_map(|schema| candidates.iter().find(|(home, _)| *home == schema.oid))
            .map(|(_, oid)| (class, *oid, 0))
            .ok_or_else(|| missing(self.kind, self.names))
    }

    fn argument_types(&self) -> SqlResult<Vec<u32>> {
        self.arguments
            .iter()
            .map(|written| match written.as_str() {
                "-" | NO_OPERAND => Ok(0),
                written => regtype_oid(written),
            })
            .collect()
    }

    fn only_name(&self) -> SqlResult<&str> {
        match self.names {
            [name] => Ok(name),
            _ => Err(wrong_length("name", 1)),
        }
    }

    fn only_argument(&self) -> SqlResult<&str> {
        match self.arguments {
            [argument] => Ok(argument),
            _ => Err(wrong_length("argument", 1)),
        }
    }

    fn role(&self, name: &str) -> SqlResult<u32> {
        if name == EVERY_ROLE {
            return Ok(0);
        }
        super::snapshot::reg_from_text(RegKind::Role, &quote_ident(name)).map(|found| found.oid)
    }

    fn method(&self, name: &str) -> SqlResult<u32> {
        records(self.snapshot, CatalogRelation::Am.oid())?
            .find(|method| method.text("amname") == name)
            .map(|method| method.oid("oid"))
            .ok_or_else(|| missing("access method", &[name.to_owned()]))
    }

    fn method_member(&self, class: u32, method_column: &str, names: &[String]) -> SqlResult<Found> {
        let Some((method, names)) = names.split_first().filter(|(_, rest)| !rest.is_empty()) else {
            return Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "name list length must be at least 2",
            ));
        };
        let method = self.method(method)?;
        self.found_by_name(class, names, |record| record.oid(method_column) == method)
    }

    fn family_entry(&self, class: u32, prefix: &str, number: &str) -> SqlResult<Found> {
        let Some((written, family)) = self.names.split_last().filter(|(_, rest)| rest.len() >= 2) else {
            return Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "name list length must be at least 3",
            ));
        };
        let types = self.argument_types()?;
        let [left, right] = types.as_slice() else {
            return Err(wrong_length("argument", 2));
        };
        let wanted: i64 = written.trim().parse().map_err(|_| {
            SqlError::new(
                SqlState::INVALID_TEXT_REPRESENTATION,
                format!("invalid input syntax for type integer: \"{written}\""),
            )
        })?;
        let (_, family, _) = self.method_member(PG_OPFAMILY, "opfmethod", family)?;
        self.found(class, |record| {
            record.oid(&format!("{prefix}family")) == family
                && record.oid(&format!("{prefix}lefttype")) == *left
                && record.oid(&format!("{prefix}righttype")) == *right
                && record.number(number) == wanted
        })
    }

    fn resolved(&self) -> SqlResult<Found> {
        let whole = |class: u32, oid: u32| Ok((class, oid, 0));
        if let Some(noun) = self.kind.strip_suffix(" column")
            && matches!(noun, "table" | "view" | "materialized view" | "index" | "sequence" | "foreign table" | "composite type" | "toast table")
        {
            let (table, number) = self.column(Some(noun))?;
            return Ok((PG_CLASS, table, i32::try_from(number).unwrap_or(0)));
        }
        if let Some(kind) = NAMED.iter().find(|kind| kind.noun == self.kind) {
            return match kind.schema {
                Some(_) => self.found_by_name(kind.class, self.names, |_| true),
                None => {
                    let name = self.only_name()?;
                    self.found(kind.class, |record| record.text(kind.name) == name)
                }
            };
        }
        if let Some(kind) = BELONGING.iter().find(|kind| kind.noun == self.kind) {
            let (table, name) = self.within_table()?;
            return self.found(kind.class, |record| record.oid(kind.table) == table && record.text(kind.name) == name);
        }
        match self.kind {
            "table" | "view" | "materialized view" | "index" | "sequence" | "foreign table" | "composite type"
            | "toast table" => whole(PG_CLASS, self.relation_of_kind(self.kind, self.names)?),
            "type" | "domain" => whole(PG_TYPE, regtype_oid(self.only_name()?)?),
            "function" | "procedure" | "aggregate" | "routine" => {
                let types = self.argument_types()?;
                self.found_by_name(PG_PROC, self.names, |record| {
                    record.oids("proargtypes") == types
                        && (self.kind == "routine" || routine_noun(&record.text("prokind")) == self.kind)
                })
            }
            "operator" => {
                let types = self.argument_types()?;
                let [left, right] = types.as_slice() else {
                    return Err(wrong_length("argument", 2));
                };
                self.found_by_name(PG_OPERATOR, self.names, |record| {
                    record.oid("oprleft") == *left && record.oid("oprright") == *right
                })
            }
            "operator class" => self.method_member(PG_OPCLASS, "opcmethod", self.names),
            "operator family" => self.method_member(PG_OPFAMILY, "opfmethod", self.names),
            "operator of access method" => self.family_entry(PG_AMOP, "amop", "amopstrategy"),
            "function of access method" => self.family_entry(PG_AMPROC, "amproc", "amprocnum"),
            "cast" => {
                let (from, to) = (regtype_oid(self.only_name()?)?, regtype_oid(self.only_argument()?)?);
                self.found(PG_CAST, |record| record.oid("castsource") == from && record.oid("casttarget") == to)
            }
            "table constraint" => {
                let (table, name) = self.within_table()?;
                self.found(PG_CONSTRAINT, |record| record.oid("conrelid") == table && record.text("conname") == name)
            }
            "domain constraint" => {
                let (domain, name) = (regtype_oid(self.only_name()?)?, self.only_argument()?);
                self.found(PG_CONSTRAINT, |record| record.oid("contypid") == domain && record.text("conname") == name)
            }
            "default value" => {
                let (table, number) = self.column(None)?;
                self.found(PG_ATTRDEF, |record| record.oid("adrelid") == table && record.number("adnum") == number)
            }
            "large object" => {
                let oid = super::types::parse_identifier(self.only_name()?, "oid")?;
                self.found(PG_LARGEOBJECT, |record| record.oid("oid") == oid)
            }
            "user mapping" => {
                let role = self.role(self.only_name()?)?;
                let server = self.only_argument()?;
                let server = records(self.snapshot, 1417)?
                    .find(|record| record.text("srvname") == server)
                    .map(|record| record.oid("oid"))
                    .ok_or_else(|| missing("server", self.arguments))?;
                self.found(PG_USER_MAPPING, |record| record.oid("umuser") == role && record.oid("umserver") == server)
            }
            "publication relation" | "publication namespace" => {
                let publication = self.only_argument()?;
                let publication = records(self.snapshot, CatalogRelation::Publication.oid())?
                    .find(|record| record.text("pubname") == publication)
                    .map(|record| record.oid("oid"))
                    .ok_or_else(|| missing("publication", self.arguments))?;
                if self.kind == "publication relation" {
                    let table = self.relation(self.names)?;
                    return self.found(PG_PUBLICATION_REL, |record| {
                        record.oid("prrelid") == table && record.oid("prpubid") == publication
                    });
                }
                let schema = self.only_name()?;
                let schema = self
                    .snapshot
                    .schema_named(schema)
                    .map(|schema| schema.oid)
                    .ok_or_else(|| missing("schema", self.names))?;
                self.found(PG_PUBLICATION_NAMESPACE, |record| {
                    record.oid("pnnspid") == schema && record.oid("pnpubid") == publication
                })
            }
            "transform" => {
                let (sql_type, language) = (regtype_oid(self.only_name()?)?, self.only_argument()?);
                let language = records(self.snapshot, CatalogRelation::Language.oid())?
                    .find(|record| record.text("lanname") == language)
                    .map(|record| record.oid("oid"))
                    .ok_or_else(|| missing("language", self.arguments))?;
                self.found(PG_TRANSFORM, |record| record.oid("trftype") == sql_type && record.oid("trflang") == language)
            }
            "default acl" => {
                let object = self.only_argument()?;
                let (role, schema) = match self.names {
                    [role] => (role, None),
                    [role, schema] => (role, Some(schema)),
                    _ => return Err(wrong_length("name", 1)),
                };
                let role = self.role(role)?;
                let schema = match schema {
                    None => 0,
                    Some(schema) => self
                        .snapshot
                        .schema_named(schema)
                        .map(|schema| schema.oid)
                        .ok_or_else(|| missing("schema", std::slice::from_ref(schema)))?,
                };
                self.found(PG_DEFAULT_ACL, |record| {
                    record.oid("defaclrole") == role
                        && record.oid("defaclnamespace") == schema
                        && record.text("defaclobjtype") == object
                })
            }
            other => Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("unrecognized object type \"{other}\""),
            )),
        }
    }
}

fn words(value: &Value) -> SqlResult<Vec<String>> {
    let items = match value {
        Value::Array(array) => array.items.as_slice(),
        _ => &[],
    };
    items
        .iter()
        .map(|item| {
            item.to_text().ok_or_else(|| {
                SqlError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "name or argument lists may not contain nulls",
                )
            })
        })
        .collect()
}

/// The row of `pg_get_object_address`: the catalog, the object and the column that a kind, a
/// list of names and a list of arguments mean.
pub(super) fn resolved(snapshot: &CatalogSnapshot, kind: &Value, names: &Value, arguments: &Value) -> SqlResult<Vec<Value>> {
    let kind = kind.to_text().unwrap_or_default();
    let (names, arguments) = (words(names)?, words(arguments)?);
    let (class, oid, sub) = Address {
        snapshot,
        kind: &kind,
        names: &names,
        arguments: &arguments,
    }
    .resolved()?;
    Ok(vec![Value::Oid(class), Value::Oid(oid), Value::Integer(sub)])
}
