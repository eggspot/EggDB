//! The PostgreSQL dump: every object of the database as the statement that makes it, in an order
//! that loads. What another dialect made is written as that dialect's own statement inside
//! `DO LANGUAGE <dialect>`, and its expressions inside `eggdb_expression`, so a database that
//! mixes dialects comes back as it was.

use super::{DumpReport, ROWS_PER_INSERT, io_error, literal, name_in, sql_string};
use crate::ast::ReferentialAction;
use crate::dialect::Dialect;
use crate::encoding::{
    CheckConstraint, CheckOption, CommentKind, IdentityGeneration, TableDefinition, ViewDefinition,
};
use crate::error::SqlResult;
use crate::event_triggers::EventTrigger;
use crate::foreign_expressions::carried;
use crate::incremental_views::INTERNAL_SCHEMA;
use crate::inheritance::InheritanceCatalog;
use crate::materialized_views::MaterializedView;
use crate::partitions::{KeyPart, PartitionCatalog, PartitionKey};
use crate::pg_catalog::{dollar_quote_tag, routine_definition_text, setting_value};
use crate::pg_keywords::quote_ident;
use crate::pg_objects::{self, AccessMethodKind};
use crate::relations::Relation;
use crate::roles::{self, ObjectKind, Privilege};
use crate::routines::{ReturnType, RoutineDefinition, RoutineReturns};
use crate::row_security::OraclePolicy;
use crate::schemas::{self, DEFAULT_SCHEMA, base_name, is_qualified, schema_of, sql_name};
use crate::session::Session;
use crate::store::{KeyValueRead, ScanDirection};
use crate::triggers::TriggerAction;
use crate::types::{SqlType, Value};
use crate::user_types::{Registry, TypeBody, UserType};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::sync::Arc;

const BOOKKEEPING_TABLES: [&str; 7] = [
    crate::materialized_views::REGISTRY,
    crate::materialized_views::PATHS,
    crate::materialized_views::UNPOPULATED,
    "incremental_views",
    "incremental_view_triggers",
    "incremental_view_changes",
    "pg_event_triggers",
];

/// Whether `table` only records objects the dump writes as statements of their own.
fn is_bookkeeping(table: &str) -> bool {
    schema_of(table) == INTERNAL_SCHEMA
        && (BOOKKEEPING_TABLES.contains(&base_name(table))
            || base_name(table).starts_with("ivm_rows_"))
}

fn idents<'n>(names: impl IntoIterator<Item = &'n str>) -> String {
    names
        .into_iter()
        .map(quote_ident)
        .collect::<Vec<_>>()
        .join(", ")
}

fn dotted(name: &str) -> String {
    name.split('.')
        .map(quote_ident)
        .collect::<Vec<_>>()
        .join(".")
}

fn function_name(name: &str) -> String {
    if is_qualified(name) {
        sql_name(name)
    } else {
        dotted(name)
    }
}

/// `grants` in an order that runs: a role's own grants on an object come after what gave it the
/// right to make them. `parts` tells an object, its grantor and its grantee.
fn owners_first<T>(grants: Vec<T>, parts: impl Fn(&T) -> (String, String, String)) -> Vec<T> {
    let mut waiting = grants;
    let mut ordered: Vec<T> = Vec::with_capacity(waiting.len());
    let mut reached: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    while !waiting.is_empty() {
        let before = waiting.len();
        let mut left = Vec::new();
        for grant in waiting {
            let (object, grantor, grantee) = parts(&grant);
            let base = object.split('\u{1}').next().unwrap_or_default().to_owned();
            let is_ready = grantor.is_empty()
                || reached.contains(&(object.clone(), grantor.clone()))
                || reached.contains(&(base, grantor));
            match is_ready {
                true => {
                    reached.insert((object, grantee));
                    ordered.push(grant);
                }
                false => left.push(grant),
            }
        }
        waiting = left;
        if waiting.len() == before {
            ordered.append(&mut waiting);
        }
    }
    ordered
}

/// The `DBMS_REDACT` calls that make `policy` again.
fn redaction_calls(policy: &crate::redaction::RedactionPolicy) -> Vec<String> {
    use crate::redaction::Redaction;
    let shown = |name: &str| sql_string(&crate::lexer::swap_uniform_case(name));
    let target = format!(
        "object_schema => {}, object_name => {}, policy_name => {}",
        shown(schema_of(&policy.table)),
        shown(base_name(&policy.table)),
        sql_string(&policy.name)
    );
    let columns = policy.columns.iter().map(|column| {
        let function = match &column.redaction {
            Redaction::None => "function_type => DBMS_REDACT.NONE".to_owned(),
            Redaction::Full(_) => "function_type => DBMS_REDACT.FULL".to_owned(),
            Redaction::Partial(parameters) => format!(
                "function_type => DBMS_REDACT.PARTIAL, function_parameters => {}",
                sql_string(parameters)
            ),
            Redaction::Random => "function_type => DBMS_REDACT.RANDOM".to_owned(),
            Redaction::Regexp {
                pattern,
                replacement,
                position,
                occurrence,
                options,
            } => format!(
                "function_type => DBMS_REDACT.REGEXP, regexp_pattern => {}, regexp_replace_string => {}, regexp_position => {position}, regexp_occurrence => {occurrence}, regexp_match_parameter => {}",
                sql_string(pattern),
                sql_string(replacement),
                sql_string(options)
            ),
            Redaction::Nullify => "function_type => DBMS_REDACT.NULLIFY".to_owned(),
        };
        format!(
            "column_name => {}, {function}, column_description => {}",
            shown(&column.name),
            sql_string(&column.description)
        )
    });
    let mut calls = vec![format!(
        "BEGIN DBMS_REDACT.ADD_POLICY({target}, expression => {}, policy_description => {}, enable => {}); END;",
        sql_string(&policy.expression),
        sql_string(&policy.description),
        if policy.enabled { "TRUE" } else { "FALSE" }
    )];
    calls.extend(columns.map(|column| {
        format!("BEGIN DBMS_REDACT.ALTER_POLICY({target}, action => DBMS_REDACT.ADD_COLUMN, {column}); END;")
    }));
    calls
}

fn statement(text: &str) -> String {
    format!("{};", text.trim().trim_end_matches(';').trim_end())
}

fn sqlserver_name(table: &str) -> String {
    let name = name_in(Dialect::SqlServer, base_name(table));
    match schema_of(table) {
        DEFAULT_SCHEMA => name,
        schema => format!("{}.{name}", name_in(Dialect::SqlServer, schema)),
    }
}

fn referential_action(action: ReferentialAction) -> Option<&'static str> {
    match action {
        ReferentialAction::NoAction => None,
        ReferentialAction::Restrict => Some("RESTRICT"),
        ReferentialAction::Cascade => Some("CASCADE"),
        ReferentialAction::SetNull => Some("SET NULL"),
        ReferentialAction::SetDefault => Some("SET DEFAULT"),
    }
}

fn generation_words(generation: IdentityGeneration) -> &'static str {
    match generation {
        IdentityGeneration::Always => "always",
        IdentityGeneration::ByDefault => "by default",
        IdentityGeneration::ByDefaultOnNull => "by default on null",
    }
}

/// `items` with each after the ones it depends on, otherwise in their own order. Items that
/// depend on each other in a circle come last, in their own order.
fn in_dependency_order<T>(items: Vec<(String, Vec<String>, T)>) -> Vec<T> {
    let positions: BTreeMap<String, usize> = items
        .iter()
        .enumerate()
        .map(|(at, (name, _, _))| (name.clone(), at))
        .collect();
    let mut waiting: Vec<usize> = vec![0; items.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); items.len()];
    for (at, (_, needs, _)) in items.iter().enumerate() {
        let needed: BTreeSet<usize> = needs
            .iter()
            .filter_map(|name| positions.get(name).copied())
            .filter(|needed| *needed != at)
            .collect();
        waiting[at] = needed.len();
        for needed in needed {
            dependents[needed].push(at);
        }
    }
    let mut ready: BTreeSet<usize> = (0..items.len()).filter(|at| waiting[*at] == 0).collect();
    let mut order = Vec::with_capacity(items.len());
    while let Some(at) = ready.pop_first() {
        order.push(at);
        for &dependent in &dependents[at] {
            waiting[dependent] -= 1;
            if waiting[dependent] == 0 {
                ready.insert(dependent);
            }
        }
    }
    let placed: BTreeSet<usize> = order.iter().copied().collect();
    order.extend((0..items.len()).filter(|at| !placed.contains(at)));
    let mut values: Vec<Option<T>> = items.into_iter().map(|(_, _, value)| Some(value)).collect();
    order
        .into_iter()
        .filter_map(|at| values[at].take())
        .collect()
}

#[derive(Default)]
struct Script {
    sql: String,
    report: DumpReport,
    base_path: Vec<String>,
    path: String,
    lines: u64,
}

impl Script {
    fn line(&mut self, text: &str) {
        self.sql.push_str(text);
        self.sql.push('\n');
        self.lines += 1;
    }

    /// What no statement can say, as an SQL comment the report counts.
    fn note(&mut self, text: &str) {
        let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        self.line(&format!("-- not written: {one_line}"));
        self.report.notes += 1;
    }

    fn under_path(&mut self, path: String) {
        if path != self.path {
            self.line(&format!("SET search_path = {path};"));
            self.path = path;
        }
    }

    fn under_base_path(&mut self) {
        self.under_path(idents(self.base_path.iter().map(String::as_str)));
    }

    fn under_schema_first(&mut self, schema: &str) {
        let rest = self
            .base_path
            .iter()
            .map(String::as_str)
            .filter(|other| *other != schema);
        self.under_path(idents(std::iter::once(schema).chain(rest)));
    }

    fn foreign(&mut self, dialect: Dialect, schema: &str, text: &str) {
        self.under_schema_first(schema);
        let tag = dollar_quote_tag(text, "eggdb");
        self.line(&format!(
            "DO LANGUAGE {} ${tag}${text}${tag}$;",
            dialect.name()
        ));
    }
}

struct Plan {
    before_rows: Script,
    rows: Vec<TableDefinition>,
    after_rows: Script,
}

enum ViewKind {
    Plain(ViewDefinition),
    Materialized(MaterializedView),
}

struct Catalog<'r> {
    reader: &'r dyn KeyValueRead,
    tables: BTreeMap<String, TableDefinition>,
    materialized: BTreeSet<String>,
    views: BTreeSet<String>,
    partitions: PartitionCatalog,
    inheritance: InheritanceCatalog,
    unlogged: std::collections::HashSet<String>,
    identity_defaults: BTreeSet<String>,
    roles: Vec<roles::StoredRole>,
    schemas: Vec<String>,
}

fn stamp_on_update(table: &TableDefinition, index: usize) -> String {
    format!(
        "ALTER TABLE {} ALTER COLUMN {} SET (eggdb.on_update_current_timestamp = true);",
        sql_name(&table.name),
        quote_ident(&table.columns[index].name)
    )
}

fn encryption_option(table: &TableDefinition, index: usize) -> Option<String> {
    use crate::column_encryption::ColumnEncryption;
    let asked = match table.encryption_asked(index)? {
        ColumnEncryption::Randomized => "on".to_owned(),
        ColumnEncryption::Deterministic => "deterministic".to_owned(),
        ColumnEncryption::PerTenant(tenant) => format!("per {tenant}"),
    };
    Some(format!(
        "ALTER TABLE {} ALTER COLUMN {} SET (eggdb.encrypted = '{}');",
        sql_name(&table.name),
        quote_ident(&table.columns[index].name),
        asked.replace('\'', "''")
    ))
}

fn stored_schemas(reader: &dyn KeyValueRead) -> SqlResult<Vec<String>> {
    let prefix = crate::encoding::schema_key("");
    let mut names = Vec::new();
    reader.scan(
        &prefix,
        &crate::encoding::prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, _| {
            let name = String::from_utf8_lossy(&key[prefix.len()..]).into_owned();
            if name != DEFAULT_SCHEMA && name != crate::temporary::SCHEMA {
                names.push(name);
            }
            Ok(true)
        },
    )?;
    Ok(names)
}

fn user_type_oid(sql_type: SqlType) -> Option<u32> {
    let element = match sql_type {
        SqlType::Array(element) => element.sql_type(),
        other => other,
    };
    element.defined().map(|defined| defined.oid)
}

fn names_a_relation_type(sql_type: SqlType) -> bool {
    user_type_oid(sql_type).is_some_and(|oid| crate::user_types::formatted_type(oid).is_none())
}

fn returned_relation(definition: &RoutineDefinition) -> Option<&str> {
    match &definition.returns {
        RoutineReturns::One(ReturnType::Relation(name))
        | RoutineReturns::Set(ReturnType::Relation(name)) => Some(name),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RoutineStage {
    BeforeTables,
    AfterTables,
    AfterViews,
}

struct NamedRoutine {
    name: String,
    definition: Arc<RoutineDefinition>,
    stage: RoutineStage,
}

/// The defaults of the identity columns of `table` that draw from a sequence: the sequence exists
/// only once the dump has made the column an identity again.
fn identity_defaults(table: &TableDefinition) -> Vec<String> {
    table
        .columns
        .iter()
        .enumerate()
        .filter(|(index, column)| table.identity_of(*index).is_some() && !column.auto_increment)
        .filter_map(|(_, column)| column.default.clone())
        .collect()
}

/// What a child's column has as its default when the child says nothing about it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum InheritedDefault {
    Nothing,
    Expression(String),
    SharedCounter,
}

/// What a child says about a column its parents have too.
struct InheritedColumn {
    must_be_written: bool,
    default: InheritedDefault,
    generation: Option<String>,
    not_null: bool,
}

impl Catalog<'_> {
    fn parents(&self, table: &str) -> Vec<&TableDefinition> {
        self.partitions
            .parent_of(table)
            .map(|(parent, _)| parent)
            .into_iter()
            .chain(
                self.inheritance
                    .parents_of(table)
                    .iter()
                    .map(String::as_str),
            )
            .filter_map(|parent| self.tables.get(parent))
            .collect()
    }

    /// The tables, each after the ones it inherits from or is a partition of.
    fn parents_first(&self) -> Vec<&TableDefinition> {
        in_dependency_order(
            self.dumped_tables()
                .map(|table| {
                    let parents = self
                        .parents(&table.name)
                        .iter()
                        .map(|parent| parent.name.clone())
                        .collect();
                    (table.name.clone(), parents, table)
                })
                .collect(),
        )
    }

    fn draws_from_an_identity(&self, table: &TableDefinition, index: usize) -> bool {
        table.identity_of(index).is_none()
            && table.columns[index]
                .default
                .as_ref()
                .is_some_and(|default| self.identity_defaults.contains(default))
    }

    fn early_default(&self, table: &TableDefinition, index: usize) -> Option<String> {
        let default = table.columns[index].default.as_ref()?;
        let waits = table.identity_of(index).is_some()
            || table.is_generated(index)
            || self.draws_from_an_identity(table, index);
        (!waits).then(|| carried(table.default_dialect(index), default))
    }

    fn generation_text(table: &TableDefinition, index: usize) -> Option<String> {
        table
            .generation_of(index)
            .map(|generated| carried(generated.dialect, &generated.expression))
    }

    fn passed_on_default(&self, parent: &TableDefinition, index: usize) -> InheritedDefault {
        if parent.columns[index].auto_increment {
            return if parent.identity_of(index) == Some(IdentityGeneration::Always) {
                InheritedDefault::Nothing
            } else {
                InheritedDefault::SharedCounter
            };
        }
        self.early_default(parent, index)
            .map_or(InheritedDefault::Nothing, InheritedDefault::Expression)
    }

    fn inherited_column(&self, table: &TableDefinition, column: &str) -> Option<InheritedColumn> {
        let record = self.inheritance.record(&table.name)?;
        let mut found: Option<InheritedColumn> = None;
        for parent in record
            .parents
            .iter()
            .filter_map(|parent| self.tables.get(parent))
        {
            let Some(index) = parent.column_index(column) else {
                continue;
            };
            let default = self.passed_on_default(parent, index);
            let generation = Self::generation_text(parent, index);
            let not_null = parent.passes_on_not_null(index) && parent.never_null(index);
            let Some(known) = &mut found else {
                found = Some(InheritedColumn {
                    must_be_written: record.local_columns.iter().any(|name| name == column),
                    default,
                    generation,
                    not_null,
                });
                continue;
            };
            known.not_null |= not_null;
            known.must_be_written |= known.generation != generation;
            if known.default == InheritedDefault::Nothing {
                known.default = default;
            } else if default != InheritedDefault::Nothing && default != known.default {
                known.must_be_written = true;
            }
        }
        found
    }

    /// The statements that give a column of a child what its `CREATE TABLE` did not: the child's
    /// own default, expression or `NOT NULL` where its parents have another.
    fn inherited_differences(
        &self,
        table: &TableDefinition,
        index: usize,
        inherited: &InheritedColumn,
        written: bool,
    ) -> Vec<String> {
        let column = &table.columns[index];
        let head = format!(
            "ALTER TABLE ONLY {} ALTER COLUMN {}",
            sql_name(&table.name),
            quote_ident(&column.name)
        );
        let mut statements = Vec::new();
        let default = self.early_default(table, index);
        let numbered = column.auto_increment || table.identity_of(index).is_some();
        match (&default, &inherited.default) {
            _ if table.is_generated(index) || (numbered && written) => {}
            (None, InheritedDefault::Nothing) => {}
            (None, _) => statements.push(format!("{head} DROP DEFAULT;")),
            (Some(text), InheritedDefault::Expression(known)) if text == known => {}
            (Some(_), _) if written => {}
            (Some(text), _) => statements.push(format!("{head} SET DEFAULT {text};")),
        }
        if let Some(expression) = Self::generation_text(table, index)
            && !written
            && inherited.generation.as_ref() != Some(&expression)
        {
            statements.push(format!("{head} SET EXPRESSION AS ({expression});"));
        }
        if inherited.not_null && !column.not_null {
            statements.push(format!("{head} DROP NOT NULL;"));
        } else if column.not_null
            && !inherited.not_null
            && !written
            && !table.primary_key.contains(&index)
        {
            statements.push(format!("{head} SET NOT NULL;"));
        }
        statements
    }

    /// Whether a parent of `table` gives it `check`, so that the parent's own statement makes it.
    fn comes_with_a_parent(&self, table: &TableDefinition, check: &CheckConstraint) -> bool {
        let kept = self
            .inheritance
            .record(&table.name)
            .is_some_and(|record| record.local_checks.contains(&check.name));
        !kept
            && self.parents(&table.name).into_iter().any(|parent| {
                self.inheritance.passes_on_check(&parent.name, &check.name)
                    && parent.checks.iter().any(|known| {
                        known.name == check.name && crate::inheritance::same_check(known, check)
                    })
            })
    }

    fn check_text(&self, table: &TableDefinition, check: &CheckConstraint) -> String {
        format!(
            "CONSTRAINT {} CHECK ({}){}",
            quote_ident(&check.name),
            carried(check.dialect, &check.expression),
            if self.inheritance.passes_on_check(&table.name, &check.name) {
                ""
            } else {
                " NO INHERIT"
            }
        )
    }

    fn write_shared_defaults(&self, script: &mut Script) {
        for table in self.parents_first() {
            for (index, column) in table.columns.iter().enumerate() {
                if let Some(default) = column
                    .default
                    .as_ref()
                    .filter(|_| self.draws_from_an_identity(table, index))
                {
                    script.line(&format!(
                        "ALTER TABLE ONLY {} ALTER COLUMN {} SET DEFAULT {};",
                        sql_name(&table.name),
                        quote_ident(&column.name),
                        carried(table.default_dialect(index), default)
                    ));
                }
            }
        }
    }

    fn is_dumped_table(&self, name: &str) -> bool {
        self.tables.contains_key(name) && !self.materialized.contains(name)
    }

    fn is_dumped(&self, name: &str) -> bool {
        self.tables.contains_key(name) || self.views.contains(name)
    }

    fn is_role(&self, name: &str) -> bool {
        self.roles.iter().any(|role| role.name == name)
    }

    fn grantee(&self, name: &str) -> Option<String> {
        if name == roles::PUBLIC {
            Some("PUBLIC".to_owned())
        } else {
            self.is_role(name).then(|| quote_ident(name))
        }
    }

    fn relation_keyword(&self, name: &str) -> &'static str {
        if self.materialized.contains(name) {
            "MATERIALIZED VIEW"
        } else if self.views.contains(name) {
            "VIEW"
        } else {
            "TABLE"
        }
    }

    fn write_roles(&self, script: &mut Script) -> SqlResult<()> {
        for role in &self.roles {
            let limits = roles::role_limits(self.reader, &role.name)?;
            let mut options = Vec::new();
            for (held, word) in [
                (role.superuser, "SUPERUSER"),
                (role.create_database, "CREATEDB"),
                (role.bypass_row_security, "BYPASSRLS"),
            ] {
                if held {
                    options.push(word.to_owned());
                }
            }
            options.push(if role.login { "LOGIN" } else { "NOLOGIN" }.to_owned());
            let account = crate::roles::accounts::of(self.reader, &role.name)?;
            for (set, word) in [
                (account.creates_roles, "CREATEROLE"),
                (account.keeps_apart, "NOINHERIT"),
                (account.replicates, "REPLICATION"),
            ] {
                if set {
                    options.push(word.to_owned());
                }
            }
            if let Some(until) = account.valid_until
                && let Some(text) = crate::types::Value::TimestampTz(until).to_text()
            {
                options.push(format!("VALID UNTIL {}", sql_string(&text)));
            }
            if limits.connections > 0 {
                options.push(format!("CONNECTION LIMIT {}", limits.connections));
            }
            if let Some(verifier) = &role.scram_verifier {
                options.push(format!("PASSWORD {}", sql_string(verifier)));
            }
            script.line(&format!(
                "CREATE ROLE {} {};",
                quote_ident(&role.name),
                options.join(" ")
            ));
            script.report.roles += 1;
            let hourly: Vec<String> = [
                ("MAX_QUERIES_PER_HOUR", limits.queries_per_hour),
                ("MAX_UPDATES_PER_HOUR", limits.updates_per_hour),
                ("MAX_CONNECTIONS_PER_HOUR", limits.connections_per_hour),
            ]
            .into_iter()
            .filter(|(_, limit)| *limit > 0)
            .map(|(word, limit)| format!("{word} {limit}"))
            .collect();
            if !hourly.is_empty() {
                let user = super::quoted_text(Dialect::MySql, &role.name);
                script.foreign(
                    Dialect::MySql,
                    DEFAULT_SCHEMA,
                    &format!("ALTER USER {user} WITH {};", hourly.join(" ")),
                );
            }
        }
        for role in &self.roles {
            for parent in &role.member_of {
                let administers = crate::roles::accounts::of(self.reader, &role.name)?
                    .administers
                    .contains(parent);
                script.line(&format!(
                    "GRANT {} TO {}{};",
                    quote_ident(parent),
                    quote_ident(&role.name),
                    if administers {
                        " WITH ADMIN OPTION"
                    } else {
                        ""
                    }
                ));
            }
        }
        for (role, database, settings) in roles::every_role_setting(self.reader)? {
            let who = if role.is_empty() {
                "ALL".to_owned()
            } else {
                quote_ident(&role)
            };
            let within = if database.is_empty() {
                String::new()
            } else {
                format!(" IN DATABASE {}", quote_ident(&database))
            };
            for (name, value) in settings {
                script.line(&format!(
                    "ALTER ROLE {who}{within} SET {name} TO {};",
                    setting_value(&name, &value)
                ));
            }
        }
        for extension in pg_objects::every_extension(self.reader)? {
            script.line(&format!(
                "CREATE EXTENSION IF NOT EXISTS {};",
                quote_ident(&extension)
            ));
            script.report.objects += 1;
        }
        for extension in crate::wasm_extensions::every(self.reader)? {
            let module = crate::wasm_extensions::module_bytes(self.reader, &extension.name)?;
            script.line(&format!(
                "CREATE EXTENSION {} FROM MODULE {} SCHEMA {} OBJECTS {};",
                quote_ident(&extension.name),
                sql_string(&crate::bytea::format_hex(&module)),
                quote_ident(&extension.schema),
                sql_string(&extension.objects.join("\n"))
            ));
            script.report.objects += 1;
        }
        for tablespace in pg_objects::every_tablespace(self.reader)? {
            let name = quote_ident(&tablespace.name);
            script.line(&format!(
                "CREATE TABLESPACE {name} LOCATION {};",
                sql_string(&tablespace.location)
            ));
            if self.is_role(&tablespace.owner) {
                script.line(&format!(
                    "ALTER TABLESPACE {name} OWNER TO {};",
                    quote_ident(&tablespace.owner)
                ));
            }
            script.report.objects += 1;
        }
        Ok(())
    }

    fn write_types(&self, script: &mut Script, registry: &Registry) {
        let needs = |body: &TypeBody| -> Vec<String> {
            let used: Vec<SqlType> = match body {
                TypeBody::Enum(_) => Vec::new(),
                TypeBody::Composite(attributes) => attributes
                    .iter()
                    .map(|attribute| attribute.sql_type)
                    .collect(),
                TypeBody::Range { subtype } => vec![*subtype],
                TypeBody::Domain(domain) => vec![domain.base],
                TypeBody::Base(_) => Vec::new(),
            };
            used.into_iter()
                .filter_map(user_type_oid)
                .map(|oid| oid.to_string())
                .collect()
        };
        let types: Vec<(String, Vec<String>, &UserType)> = registry
            .types()
            .iter()
            .filter(|user_type| schema_of(&user_type.name) != crate::temporary::SCHEMA)
            .map(|user_type| (user_type.oid.to_string(), needs(&user_type.body), user_type))
            .collect();
        for user_type in in_dependency_order(types) {
            let name = sql_name(&user_type.name);
            let text = match &user_type.body {
                TypeBody::Enum(labels) => {
                    let mut labels: Vec<_> = labels.iter().collect();
                    labels.sort_by(|a, b| a.sort_order.total_cmp(&b.sort_order));
                    let labels: Vec<String> = labels
                        .iter()
                        .map(|label| sql_string(&label.label))
                        .collect();
                    format!("CREATE TYPE {name} AS ENUM ({});", labels.join(", "))
                }
                TypeBody::Composite(attributes) => {
                    let attributes: Vec<String> = attributes
                        .iter()
                        .map(|attribute| {
                            format!(
                                "{} {}",
                                quote_ident(&attribute.name),
                                attribute.sql_type.name()
                            )
                        })
                        .collect();
                    format!("CREATE TYPE {name} AS ({});", attributes.join(", "))
                }
                TypeBody::Range { subtype } => {
                    format!(
                        "CREATE TYPE {name} AS RANGE (SUBTYPE = {});",
                        subtype.name()
                    )
                }
                TypeBody::Domain(domain) => {
                    let default = domain
                        .default
                        .as_ref()
                        .map_or_else(String::new, |text| format!(" DEFAULT {text}"));
                    let not_null = if domain.not_null { " NOT NULL" } else { "" };
                    format!(
                        "CREATE DOMAIN {name} AS {}{default}{not_null};",
                        domain.base.name()
                    )
                }
                TypeBody::Base(_) => format!("CREATE TYPE {name};"),
            };
            script.line(&text);
            script.report.types += 1;
        }
    }

    /// The input and output functions of an extension's types, which come after the functions.
    fn write_base_types(&self, script: &mut Script, registry: &Registry) {
        for user_type in registry.types() {
            let TypeBody::Base(base) = &user_type.body else {
                continue;
            };
            let (Some(input), Some(output)) = (&base.input, &base.output) else {
                continue;
            };
            let mut options = vec![
                format!("INPUT = {}", function_name(&input.name)),
                format!("OUTPUT = {}", function_name(&output.name)),
                format!(
                    "CATEGORY = {}",
                    sql_string(&char::from(base.category).to_string())
                ),
            ];
            if base.preferred {
                options.push("PREFERRED = true".to_owned());
            }
            if let Some(default) = &base.default {
                options.push(format!("DEFAULT = {}", sql_string(default)));
            }
            script.line(&format!(
                "CREATE TYPE {} ({});",
                sql_name(&user_type.name),
                options.join(", ")
            ));
        }
    }

    fn write_domain_checks(&self, script: &mut Script, registry: &Registry) {
        for user_type in registry.types() {
            let Some(domain) = user_type.domain() else {
                continue;
            };
            for check in &domain.checks {
                script.line(&format!(
                    "ALTER DOMAIN {} ADD CONSTRAINT {} CHECK ({}){};",
                    sql_name(&user_type.name),
                    quote_ident(&check.name),
                    check.expression,
                    if check.validated { "" } else { " NOT VALID" }
                ));
            }
        }
    }

    fn routines(&self, rule_routines: &BTreeSet<String>) -> SqlResult<Vec<NamedRoutine>> {
        let mut found = Vec::new();
        for named in crate::routines::every_routine(self.reader)? {
            if rule_routines.contains(base_name(&named.name))
                || schema_of(&named.name) == crate::temporary::SCHEMA
            {
                continue;
            }
            for definition in named.routines {
                if crate::incremental_views::keeps_a_view(&definition) {
                    continue;
                }
                let stage = if returned_relation(&definition).is_some_and(|name| {
                    let internal = schemas::normalized(name);
                    self.views.contains(internal) || self.materialized.contains(internal)
                }) {
                    RoutineStage::AfterViews
                } else if definition.dialect != Dialect::PostgreSql
                    || returned_relation(&definition).is_some()
                    || matches!(&definition.returns, RoutineReturns::One(ReturnType::Type(sql_type)) | RoutineReturns::Set(ReturnType::Type(sql_type)) if names_a_relation_type(*sql_type))
                    || definition
                        .parameters
                        .iter()
                        .any(|parameter| names_a_relation_type(parameter.sql_type))
                {
                    RoutineStage::AfterTables
                } else {
                    RoutineStage::BeforeTables
                };
                found.push(NamedRoutine {
                    name: named.name.clone(),
                    definition,
                    stage,
                });
            }
        }
        Ok(found)
    }

    fn write_routines(&self, script: &mut Script, routines: &[NamedRoutine], stage: RoutineStage) {
        for routine in routines.iter().filter(|routine| routine.stage == stage) {
            let schema = schema_of(&routine.name);
            if routine.definition.dialect == Dialect::PostgreSql {
                script.under_schema_first(schema);
                let text =
                    routine_definition_text(&routine.definition, schema, base_name(&routine.name));
                script.line(&format!("\n{}", statement(&text)));
            } else {
                script.foreign(routine.definition.dialect, schema, &routine.definition.text);
            }
            script.report.routines += 1;
        }
        script.under_base_path();
    }

    fn write_operators(&self, script: &mut Script) -> SqlResult<()> {
        let before = script.lines;
        for method in pg_objects::every_access_method(self.reader)? {
            let kind = match method.kind {
                AccessMethodKind::Table => "TABLE",
                AccessMethodKind::Index => "INDEX",
            };
            script.line(&format!(
                "CREATE ACCESS METHOD {} TYPE {kind} HANDLER {};",
                quote_ident(&method.name),
                function_name(&method.handler)
            ));
        }
        for operator in pg_objects::every_operator(self.reader)? {
            let mut parts = vec![format!("FUNCTION = {}", function_name(&operator.function))];
            for (word, value) in [
                ("LEFTARG", &operator.left),
                ("RIGHTARG", &operator.right),
                ("COMMUTATOR", &operator.commutator),
                ("NEGATOR", &operator.negator),
            ] {
                if let Some(value) = value {
                    parts.push(format!("{word} = {value}"));
                }
            }
            script.line(&format!(
                "CREATE OPERATOR {} ({});",
                operator.symbol,
                parts.join(", ")
            ));
        }
        let families: BTreeSet<(String, String)> = pg_objects::every_operator_family(self.reader)?
            .into_iter()
            .collect();
        for (name, method) in &families {
            script.line(&format!(
                "CREATE OPERATOR FAMILY {} USING {};",
                dotted(name),
                quote_ident(method)
            ));
        }
        for class in pg_objects::every_operator_class(self.reader)? {
            let family = if families.contains(&(class.family.clone(), class.method.clone())) {
                format!(" FAMILY {}", dotted(&class.family))
            } else {
                String::new()
            };
            script.line(&format!(
                "CREATE OPERATOR CLASS {}{} FOR TYPE {} USING {}{family} AS {};",
                dotted(&class.name),
                if class.default { " DEFAULT" } else { "" },
                class.type_name,
                quote_ident(&class.method),
                class.items
            ));
        }
        let shown = |oid: &str| {
            oid.parse().map_or_else(
                |_| oid.to_owned(),
                |oid| crate::pg_catalog::format_type(oid, None),
            )
        };
        for cast in pg_objects::every_cast(self.reader)? {
            let source = shown(&cast.source);
            let how = match cast.method.as_str() {
                "i" => "WITH INOUT".to_owned(),
                "b" => "WITHOUT FUNCTION".to_owned(),
                _ => format!("WITH FUNCTION {}({source})", function_name(&cast.function)),
            };
            let context = match cast.context.as_str() {
                "a" => " AS ASSIGNMENT",
                "i" => " AS IMPLICIT",
                _ => "",
            };
            script.line(&format!(
                "CREATE CAST ({source} AS {}) {how}{context};",
                shown(&cast.target)
            ));
        }
        for conversion in pg_objects::every_conversion(self.reader)? {
            script.line(&format!(
                "CREATE {}CONVERSION {} FOR {} TO {} FROM {};",
                if conversion.default { "DEFAULT " } else { "" },
                dotted(&conversion.name),
                sql_string(&conversion.source),
                sql_string(&conversion.target),
                function_name(&conversion.function)
            ));
        }
        for transform in pg_objects::every_transform(self.reader)? {
            let functions: Vec<String> = [("FROM", &transform.from_sql), ("TO", &transform.to_sql)]
                .into_iter()
                .filter_map(|(way, function)| {
                    Some(format!("{way} SQL WITH FUNCTION {}", function.as_ref()?))
                })
                .collect();
            script.line(&format!(
                "CREATE TRANSFORM FOR {} LANGUAGE {} ({});",
                transform.type_name,
                quote_ident(&transform.language),
                functions.join(", ")
            ));
        }
        script.report.objects += script.lines - before;
        Ok(())
    }

    fn write_collations(&self, script: &mut Script) -> SqlResult<()> {
        for collation in pg_objects::every_collation(self.reader)? {
            script.line(&format!(
                "CREATE COLLATION {} (PROVIDER = {}, LOCALE = {}, DETERMINISTIC = {});",
                dotted(&collation.name),
                quote_ident(&collation.provider),
                sql_string(&collation.target),
                collation.deterministic
            ));
            script.report.objects += 1;
        }
        Ok(())
    }

    fn write_aggregates(&self, script: &mut Script) -> SqlResult<()> {
        for aggregate in crate::user_aggregates::every(self.reader)? {
            let direct = aggregate
                .direct_arguments
                .min(aggregate.argument_types.len());
            let (direct, aggregated) = aggregate.argument_types.split_at(direct);
            let arguments = if aggregate.argument_types.is_empty() {
                "*".to_owned()
            } else if direct.is_empty() {
                aggregated.join(", ")
            } else {
                format!("{} ORDER BY {}", direct.join(", "), aggregated.join(", "))
            };
            let options: Vec<String> = aggregate
                .options
                .iter()
                .map(|(name, value)| match name.as_str() {
                    "initcond" | "minitcond" => format!("{name} = {}", sql_string(value)),
                    _ if value.is_empty() => name.clone(),
                    _ if is_qualified(value) => format!("{name} = {}", sql_name(value)),
                    _ => format!("{name} = {value}"),
                })
                .collect();
            script.line(&format!(
                "CREATE AGGREGATE {}({arguments}) ({});",
                function_name(&aggregate.name),
                options.join(", ")
            ));
            script.report.objects += 1;
        }
        Ok(())
    }

    fn is_identity_sequence(&self, sequence: &crate::encoding::SequenceDefinition) -> bool {
        let Some((table, column)) = &sequence.owned_by else {
            return false;
        };
        let Some(table) = self.tables.get(table) else {
            return false;
        };
        table.column_index(column).is_some_and(|index| {
            table.identity_of(index).is_some() && !table.columns[index].auto_increment
        })
    }

    fn write_sequences(&self, script: &mut Script) -> SqlResult<()> {
        for (name, sequence) in crate::sequences::every_sequence(self.reader)? {
            if schema_of(&name) == crate::temporary::SCHEMA || self.is_identity_sequence(&sequence)
            {
                continue;
            }
            script.line(&format!(
                "CREATE SEQUENCE {} AS {} INCREMENT BY {} MINVALUE {} MAXVALUE {} START WITH {} CACHE {}{};",
                sql_name(&name),
                sequence.sql_type.name(),
                sequence.increment,
                sequence.min,
                sequence.max,
                sequence.start,
                sequence.cache.max(1),
                if sequence.cycle { " CYCLE" } else { "" }
            ));
            self.write_position(script, &name, sequence.last_value, sequence.is_called);
            script.report.sequences += 1;
        }
        Ok(())
    }

    fn write_position(&self, script: &mut Script, sequence: &str, value: i64, called: bool) {
        script.line(&format!(
            "SELECT pg_catalog.setval({}, {value}, {called});",
            sql_string(&sql_name(sequence))
        ));
    }

    fn write_sequence_owners(&self, script: &mut Script) -> SqlResult<()> {
        for (name, sequence) in crate::sequences::every_sequence(self.reader)? {
            let Some((table, column)) = &sequence.owned_by else {
                continue;
            };
            let Some(definition) = self.tables.get(table) else {
                continue;
            };
            if !self.is_identity_sequence(&sequence) {
                script.line(&format!(
                    "ALTER SEQUENCE {} OWNED BY {}.{};",
                    sql_name(&name),
                    sql_name(table),
                    quote_ident(column)
                ));
                continue;
            }
            let generation = definition
                .column_index(column)
                .and_then(|index| definition.identity_of(index))
                .unwrap_or(IdentityGeneration::ByDefault);
            script.line(&format!(
                "ALTER TABLE {} ALTER COLUMN {} ADD GENERATED {} AS IDENTITY (SEQUENCE NAME {} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} CACHE {}{});",
                sql_name(table),
                quote_ident(column),
                if generation == IdentityGeneration::Always { "ALWAYS" } else { "BY DEFAULT" },
                sql_name(&name),
                sequence.start,
                sequence.increment,
                sequence.min,
                sequence.max,
                sequence.cache.max(1),
                if sequence.cycle { " CYCLE" } else { "" }
            ));
            self.write_position(script, &name, sequence.last_value, sequence.is_called);
            script.report.sequences += 1;
        }
        Ok(())
    }

    fn key_clause(&self, table: &str) -> String {
        let Some(key) = self.partitions.key_of(table) else {
            return String::new();
        };
        let written = PartitionKey {
            strategy: key.strategy,
            parts: key
                .parts
                .iter()
                .map(|part| match part {
                    KeyPart::Expression { text, dialect } if *dialect != Dialect::PostgreSql => {
                        KeyPart::Expression {
                            text: carried(*dialect, text),
                            dialect: Dialect::PostgreSql,
                        }
                    }
                    other => other.clone(),
                })
                .collect(),
        };
        format!(
            " PARTITION BY {}",
            crate::partitions::key_definition(&written)
        )
    }

    fn write_table(&self, script: &mut Script, table: &TableDefinition) {
        let mut parts = Vec::new();
        let mut options = Vec::new();
        for (index, column) in table.columns.iter().enumerate() {
            let inherited = self.inherited_column(table, &column.name);
            if let Some(inherited) = &inherited {
                let written = inherited.must_be_written || column.auto_increment;
                options.extend(self.inherited_differences(table, index, inherited, written));
                if !written {
                    if table.stamps_on_update(index) {
                        options.push(stamp_on_update(table, index));
                    }
                    options.extend(encryption_option(table, index));
                    continue;
                }
            }
            let sql_type = table
                .domain_of(index)
                .and_then(crate::user_types::formatted_type)
                .unwrap_or_else(|| column.sql_type.name());
            let mut text = format!("{} {sql_type}", quote_ident(&column.name));
            let identity = table.identity_of(index);
            if let Some(generated) = table.generation_of(index) {
                text.push_str(&format!(
                    " GENERATED ALWAYS AS ({}) {}",
                    carried(generated.dialect, &generated.expression),
                    if generated.stored {
                        "STORED"
                    } else {
                        "VIRTUAL"
                    }
                ));
            } else if let Some(default) = self.early_default(table, index) {
                text.push_str(&format!(" DEFAULT {default}"));
            }
            if table.never_null(index) {
                if let Some(name) = table.given_not_null_name(index) {
                    text.push_str(&format!(" CONSTRAINT {}", quote_ident(name)));
                }
                text.push_str(" NOT NULL");
                if !table.passes_on_not_null(index) {
                    text.push_str(" NO INHERIT");
                }
            }
            if column.auto_increment {
                let seed = table.identity_seed();
                let integer = matches!(
                    column.sql_type,
                    SqlType::SmallInt | SqlType::Integer | SqlType::BigInt
                );
                match identity {
                    Some(generation)
                        if integer && generation != IdentityGeneration::ByDefaultOnNull =>
                    {
                        text.push_str(&format!(
                            " GENERATED {} AS IDENTITY (START WITH {} INCREMENT BY {})",
                            if generation == IdentityGeneration::Always {
                                "ALWAYS"
                            } else {
                                "BY DEFAULT"
                            },
                            seed.seed,
                            seed.increment
                        ));
                    }
                    _ => {
                        let generation = identity.map_or_else(String::new, |generation| {
                            format!(" {}", generation_words(generation))
                        });
                        options.push(format!(
                            "ALTER TABLE {} ALTER COLUMN {} SET (eggdb.auto_increment = '{} {}{generation}');",
                            sql_name(&table.name),
                            quote_ident(&column.name),
                            seed.seed,
                            seed.increment
                        ));
                    }
                }
            }
            if table.stamps_on_update(index) {
                options.push(stamp_on_update(table, index));
            }
            options.extend(encryption_option(table, index));
            parts.push(text);
        }
        if !table.primary_key.is_empty() {
            parts.push(format!(
                "CONSTRAINT {} PRIMARY KEY ({})",
                quote_ident(&table.primary_key_constraint_name()),
                self.column_list(table, &table.primary_key)
            ));
            script.report.constraints += 1;
        }
        let inherits = self.inheritance.parents_of(&table.name);
        for check in table
            .checks
            .iter()
            .filter(|check| table.is_validated(&check.name))
        {
            if !inherits.is_empty() && self.comes_with_a_parent(table, check) {
                continue;
            }
            parts.push(self.check_text(table, check));
            script.report.constraints += 1;
        }
        let body = if parts.is_empty() {
            "()".to_owned()
        } else {
            format!("(\n  {}\n)", parts.join(",\n  "))
        };
        let from = if inherits.is_empty() {
            String::new()
        } else {
            let parents: Vec<String> = inherits.iter().map(|parent| sql_name(parent)).collect();
            format!(" INHERITS ({})", parents.join(", "))
        };
        let of_type = self
            .inheritance
            .record(&table.name)
            .and_then(|record| record.of_type)
            .and_then(crate::user_types::formatted_type);
        if let Some(of_type) = of_type {
            options.push(format!(
                "ALTER TABLE {} OF {of_type};",
                sql_name(&table.name)
            ));
        }
        let kind = if self.unlogged.contains(&table.name) {
            "UNLOGGED TABLE"
        } else {
            "TABLE"
        };
        script.line(&format!(
            "\nCREATE {kind} {} {body}{from}{};",
            sql_name(&table.name),
            self.key_clause(&table.name)
        ));
        for option in options {
            script.line(&option);
        }
        script.report.tables += 1;
    }

    fn column_list(&self, table: &TableDefinition, columns: &[usize]) -> String {
        idents(
            columns
                .iter()
                .filter_map(|&at| table.columns.get(at))
                .map(|column| column.name.as_str()),
        )
    }

    /// The secondary indexes and unique constraints of `table`; `known` says some may exist
    /// already, made with the table.
    fn write_indexes(&self, script: &mut Script, table: &TableDefinition, known: bool) {
        let shown = crate::schema::schema_of(table);
        for (index, shown) in table.indexes.iter().zip(&shown.indexes) {
            if index.building {
                continue;
            }
            if index.backs_unique_constraint && index.is_immediate() && !index.computed.primary {
                let nulls = if index.nulls_not_distinct {
                    " NULLS NOT DISTINCT"
                } else {
                    ""
                };
                let included = if index.computed.included.is_empty() {
                    String::new()
                } else {
                    format!(
                        " INCLUDE ({})",
                        self.column_list(table, &index.computed.included)
                    )
                };
                script.line(&format!(
                    "ALTER TABLE {} ADD CONSTRAINT {} UNIQUE{nulls} ({}{}){included};",
                    sql_name(&table.name),
                    quote_ident(&index.name),
                    self.column_list(table, &index.columns),
                    if index.computed.without_overlaps {
                        " WITHOUT OVERLAPS"
                    } else {
                        ""
                    }
                ));
                script.report.constraints += 1;
                continue;
            }
            script.line(&shown.statement(
                &sql_name(&table.name),
                Dialect::PostgreSql,
                &|name| quote_ident(name),
                known,
            ));
            if index.is_constraint() {
                script.report.constraints += 1;
            } else {
                script.report.indexes += 1;
            }
        }
    }

    fn in_partition_tree(&self, table: &str) -> bool {
        self.partitions.key_of(table).is_some() || self.partitions.parent_of(table).is_some()
    }

    fn dumped_tables(&self) -> impl Iterator<Item = &TableDefinition> {
        self.tables
            .values()
            .filter(|table| !self.materialized.contains(&table.name))
    }

    fn write_tables(&self, script: &mut Script) {
        let ordered = self.parents_first();
        for table in &ordered {
            self.write_table(script, table);
        }
        for table in ordered
            .iter()
            .filter(|table| self.in_partition_tree(&table.name))
        {
            self.write_indexes(script, table, false);
        }
        for table in &ordered {
            if let Some((parent, bound)) = self.partitions.parent_of(&table.name)
                && let (Some(definition), Some(key)) =
                    (self.tables.get(parent), self.partitions.key_of(parent))
            {
                script.line(&format!(
                    "ALTER TABLE {} ATTACH PARTITION {} {};",
                    sql_name(parent),
                    sql_name(&table.name),
                    crate::partitions::bound_definition(
                        bound,
                        &crate::partitions::numeric_key_columns(definition, key)
                    )
                ));
            }
        }
        for (name, record) in self
            .partitions
            .every()
            .filter(|(name, _)| self.is_dumped_table(name))
        {
            if record.row_movement_disabled {
                script.foreign(
                    Dialect::Oracle,
                    schema_of(name),
                    &format!(
                        "ALTER TABLE {} DISABLE ROW MOVEMENT;",
                        name_in(Dialect::Oracle, base_name(name))
                    ),
                );
            }
            if let Some(interval) = &record.interval {
                script.foreign(
                    Dialect::Oracle,
                    schema_of(name),
                    &format!(
                        "ALTER TABLE {} SET INTERVAL ({});",
                        name_in(Dialect::Oracle, base_name(name)),
                        interval.text
                    ),
                );
            }
        }
        script.under_base_path();
    }

    fn write_identity_positions(&self, script: &mut Script) -> SqlResult<()> {
        for table in self.dumped_tables() {
            let Some(index) = table.auto_increment_column() else {
                continue;
            };
            let seed = table.identity_seed();
            if table.identity_of(index).is_some()
                && let Some(next) =
                    crate::partition_dml::next_identity_value(self.reader, &self.partitions, table)?
                && next != seed.seed
                && let Some(last) = next.checked_sub(seed.increment)
            {
                let sequence = crate::sequences::implicit_sequence_name(
                    &table.name,
                    &table.columns[index].name,
                );
                self.write_position(script, &sequence, last, true);
            }
        }
        Ok(())
    }

    /// The `NOT NULL ... NOT VALID` constraints of `table` that no parent passes on to it.
    fn write_unchecked_not_nulls(&self, script: &mut Script, table: &TableDefinition) {
        let inherited = self
            .inheritance
            .parents_of(&table.name)
            .iter()
            .map(String::as_str);
        let partitioned = self
            .partitions
            .parent_of(&table.name)
            .map(|(parent, _)| parent);
        let parents: Vec<&TableDefinition> = inherited
            .chain(partitioned)
            .filter_map(|parent| self.tables.get(parent))
            .collect();
        for (at, column) in table.columns.iter().enumerate() {
            let Some(name) = table.not_null_name(at).filter(|_| !table.never_null(at)) else {
                continue;
            };
            let comes_with_a_parent = parents.iter().any(|parent| {
                parent
                    .column_index(&column.name)
                    .is_some_and(|at| parent.passes_on_not_null(at))
            });
            if comes_with_a_parent {
                continue;
            }
            script.line(&format!(
                "ALTER TABLE {} ADD CONSTRAINT {} NOT NULL {}{} NOT VALID;",
                sql_name(&table.name),
                quote_ident(&name),
                quote_ident(&column.name),
                if table.passes_on_not_null(at) {
                    ""
                } else {
                    " NO INHERIT"
                }
            ));
            script.report.constraints += 1;
        }
    }

    fn write_constraints(&self, script: &mut Script) {
        for table in self
            .dumped_tables()
            .filter(|table| !self.in_partition_tree(&table.name))
        {
            self.write_indexes(script, table, false);
        }
        for table in self.parents_first().into_iter().rev() {
            for check in table
                .checks
                .iter()
                .filter(|check| !table.is_validated(&check.name))
            {
                if self.comes_with_a_parent(table, check) {
                    continue;
                }
                let state = if table.is_enforced(&check.name) {
                    "NOT VALID"
                } else {
                    "NOT ENFORCED"
                };
                script.line(&format!(
                    "ALTER TABLE {} ADD {} {state};",
                    sql_name(&table.name),
                    self.check_text(table, check)
                ));
                script.report.constraints += 1;
            }
            self.write_unchecked_not_nulls(script, table);
        }
        for table in self.dumped_tables() {
            let partitioned = self
                .partitions
                .parent_of(&table.name)
                .and_then(|(parent, _)| self.tables.get(parent));
            for key in &table.foreign_keys {
                let comes_with_its_parent = partitioned.is_some_and(|parent| {
                    parent.foreign_keys.iter().any(|known| {
                        crate::alter::family::same_foreign_key(parent, known, table, key)
                    })
                });
                if comes_with_its_parent {
                    continue;
                }
                let period = table.has_period(&key.name);
                let mut text = format!(
                    "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
                    sql_name(&table.name),
                    quote_ident(&key.name),
                    crate::pg_catalog::foreign_key_columns(
                        key.columns
                            .iter()
                            .filter_map(|&at| table.columns.get(at))
                            .map(|column| column.name.as_str()),
                        period
                    ),
                    sql_name(&key.parent),
                    crate::pg_catalog::foreign_key_columns(
                        key.parent_columns.iter().map(String::as_str),
                        period
                    )
                );
                if table.is_match_full(&key.name) {
                    text.push_str(" MATCH FULL");
                }
                for (event, action) in [("UPDATE", key.on_update), ("DELETE", key.on_delete)] {
                    if let Some(action) = referential_action(action) {
                        text.push_str(&format!(" ON {event} {action}"));
                        let set = table.delete_columns(key);
                        if event == "DELETE" && !set.is_empty() {
                            text.push_str(&format!(" ({})", self.column_list(table, &set)));
                        }
                    }
                }
                if key.deferrable {
                    text.push_str(" DEFERRABLE");
                    if table.is_initially_deferred(&key.name) {
                        text.push_str(" INITIALLY DEFERRED");
                    }
                }
                if !table.is_enforced(&key.name) {
                    text.push_str(" NOT ENFORCED");
                } else if !table.is_validated(&key.name) {
                    text.push_str(" NOT VALID");
                }
                script.line(&format!("{text};"));
                script.report.constraints += 1;
            }
        }
    }

    fn write_view(&self, script: &mut Script, view: &ViewDefinition) {
        let Some(query) = view.shown_query() else {
            script.note(&format!(
                "the query of the view {}, which this role may not read",
                sql_name(&view.name)
            ));
            return;
        };
        let query = query.trim().trim_end_matches(';');
        let check = match (view.check_option, view.dialect) {
            (None, _) => "",
            (Some(_), Dialect::SqlServer | Dialect::Oracle) => "\nWITH CHECK OPTION",
            (Some(CheckOption::Local), _) => "\nWITH LOCAL CHECK OPTION",
            (Some(CheckOption::Cascaded), _) => "\nWITH CASCADED CHECK OPTION",
        };
        let columns = |write: &dyn Fn(&str) -> String| {
            if view.has_column_list {
                let names: Vec<String> = view
                    .columns
                    .iter()
                    .map(|column| write(&column.name))
                    .collect();
                format!(" ({})", names.join(", "))
            } else {
                String::new()
            }
        };
        if view.dialect == Dialect::PostgreSql {
            let path: Vec<&str> = view
                .search_path
                .iter()
                .map(String::as_str)
                .filter(|schema| *schema != crate::temporary::SCHEMA)
                .collect();
            script.under_path(if path.is_empty() {
                schemas::CATALOG_SCHEMA.to_owned()
            } else {
                idents(path)
            });
            let options: Vec<String> = view
                .written_options()
                .into_iter()
                .filter(|option| !option.starts_with("check_option"))
                .collect();
            let options = if options.is_empty() {
                String::new()
            } else {
                format!(" WITH ({})", options.join(", "))
            };
            script.line(&format!(
                "\nCREATE VIEW {}{}{options} AS\n{query}{check};",
                sql_name(&view.name),
                columns(&quote_ident)
            ));
            for (at, default) in &view.column_defaults {
                if let Some(column) = view.columns.get(*at) {
                    script.line(&format!(
                        "ALTER TABLE ONLY {} ALTER COLUMN {} SET DEFAULT {default};",
                        sql_name(&view.name),
                        quote_ident(&column.name)
                    ));
                }
            }
        } else {
            let dialect = view.dialect;
            let text = format!(
                "CREATE VIEW {}{} AS {query}{check};",
                name_in(dialect, base_name(&view.name)),
                columns(&|name| name_in(dialect, name))
            );
            script.foreign(dialect, schema_of(&view.name), &text);
        }
        script.report.views += 1;
    }

    fn write_materialized_view(
        &self,
        script: &mut Script,
        view: &MaterializedView,
    ) -> SqlResult<()> {
        let Some(table) = self.tables.get(&view.internal) else {
            return Ok(());
        };
        match crate::materialized_views::creation_path(self.reader, &view.key)? {
            Some(path) if !path.trim().is_empty() => script.under_path(path),
            _ => script.under_base_path(),
        }
        let name = sql_name(&view.internal);
        let query = view.query.trim().trim_end_matches(';');
        if crate::materialized_views::is_incremental(self.reader, &view.internal)? {
            script.line(&format!(
                "\nCREATE INCREMENTAL MATERIALIZED VIEW {name} AS\n{query};"
            ));
        } else {
            script.line(&format!(
                "\nCREATE MATERIALIZED VIEW {name} ({}) AS\n{query}\nWITH {}DATA;",
                idents(table.columns.iter().map(|column| column.name.as_str())),
                if crate::materialized_views::is_populated(self.reader, view)? {
                    ""
                } else {
                    "NO "
                }
            ));
        }
        self.write_indexes(script, table, true);
        script.report.materialized_views += 1;
        Ok(())
    }

    fn write_views(
        &self,
        script: &mut Script,
        views: Vec<(String, Vec<String>, ViewKind)>,
    ) -> SqlResult<()> {
        for view in in_dependency_order(views) {
            match view {
                ViewKind::Plain(view) => self.write_view(script, &view),
                ViewKind::Materialized(view) => self.write_materialized_view(script, &view)?,
            }
        }
        script.under_base_path();
        Ok(())
    }

    fn write_oracle_objects(&self, script: &mut Script) -> SqlResult<()> {
        for (name, package) in crate::plsql::every_package(self.reader)? {
            script.foreign(Dialect::Oracle, schema_of(&name), &package.specification);
            if let Some(body) = &package.body {
                script.foreign(Dialect::Oracle, schema_of(&name), body);
            }
            script.report.routines += 1;
        }
        let written = |name: &str| {
            name.split(['.', schemas::QUALIFIER])
                .map(|part| name_in(Dialect::Oracle, part))
                .collect::<Vec<_>>()
                .join(".")
        };
        for synonym in crate::synonyms::every_synonym(self.reader)? {
            let text = format!(
                "CREATE {}SYNONYM {} FOR {};",
                if synonym.public { "PUBLIC " } else { "" },
                written(&synonym.name),
                written(&synonym.target)
            );
            script.foreign(Dialect::Oracle, DEFAULT_SCHEMA, &text);
            script.report.objects += 1;
        }
        script.under_base_path();
        Ok(())
    }

    fn write_statistics(&self, script: &mut Script) -> SqlResult<()> {
        use crate::extended_statistics::{KIND_DEPENDENCIES, KIND_MCV, KIND_NDISTINCT, every};
        let mut objects: Vec<_> = every(self.reader)?.into_values().flatten().collect();
        objects.sort_by(|a, b| a.name.cmp(&b.name));
        for object in objects
            .iter()
            .filter(|object| self.is_dumped(&object.table))
        {
            let kinds: Vec<&str> = [
                (KIND_NDISTINCT, "ndistinct"),
                (KIND_DEPENDENCIES, "dependencies"),
                (KIND_MCV, "mcv"),
            ]
            .into_iter()
            .filter(|(bit, _)| object.kinds & bit != 0)
            .map(|(_, word)| word)
            .collect();
            script.line(&format!(
                "CREATE STATISTICS {} ({}) ON {} FROM {};",
                function_name(&object.name),
                kinds.join(", "),
                idents(object.columns.iter().map(String::as_str)),
                sql_name(&object.table)
            ));
            script.report.objects += 1;
        }
        Ok(())
    }

    fn write_triggers(
        &self,
        script: &mut Script,
        rule_routines: &BTreeSet<String>,
    ) -> SqlResult<()> {
        for table in crate::triggers::every_trigger(self.reader)? {
            if !self.is_dumped(&table.table) {
                continue;
            }
            for trigger in &table.triggers {
                let made_with_another_object = trigger.name.starts_with("eggdb_ivm_")
                    || matches!(&trigger.action, TriggerAction::Function { name, .. } if rule_routines.contains(base_name(name)));
                if made_with_another_object {
                    continue;
                }
                if trigger.dialect == Dialect::PostgreSql {
                    script.under_base_path();
                    script.line(&statement(&trigger.statement(&table.table)));
                } else {
                    script.foreign(trigger.dialect, schema_of(&table.table), &trigger.text);
                }
                if !trigger.enabled {
                    script.line(&format!(
                        "ALTER TABLE {} DISABLE TRIGGER {};",
                        sql_name(&table.table),
                        quote_ident(&trigger.name)
                    ));
                }
                script.report.triggers += 1;
            }
        }
        script.under_base_path();
        Ok(())
    }

    fn write_row_security(
        &self,
        script: &mut Script,
        oracle_policies: &[OraclePolicy],
    ) -> SqlResult<()> {
        use crate::row_security::{
            ORACLE_DYNAMIC_PREDICATE, ORACLE_PREDICATE, PolicyCommand, policies, switch_state,
        };
        for table in self.dumped_tables() {
            let name = sql_name(&table.name);
            for policy in policies(self.reader, &table.name)? {
                let conditions = [&policy.using, &policy.check];
                let made_by_oracle = conditions.into_iter().flatten().any(|text| {
                    text.contains(ORACLE_PREDICATE) || text.contains(ORACLE_DYNAMIC_PREDICATE)
                });
                if made_by_oracle {
                    continue;
                }
                let command = match policy.command {
                    PolicyCommand::All => "ALL",
                    PolicyCommand::Select => "SELECT",
                    PolicyCommand::Insert => "INSERT",
                    PolicyCommand::Update => "UPDATE",
                    PolicyCommand::Delete => "DELETE",
                };
                let holders: Vec<String> = policy
                    .roles
                    .iter()
                    .filter_map(|role| self.grantee(role))
                    .collect();
                if holders.is_empty() && !policy.roles.is_empty() {
                    script.note(&format!(
                        "the policy {} on {name}, whose roles are gone",
                        quote_ident(&policy.name)
                    ));
                    continue;
                }
                let to = if holders.is_empty() {
                    "PUBLIC".to_owned()
                } else {
                    holders.join(", ")
                };
                let using = policy
                    .using
                    .as_ref()
                    .map_or_else(String::new, |text| format!(" USING ({text})"));
                let check = policy
                    .check
                    .as_ref()
                    .map_or_else(String::new, |text| format!(" WITH CHECK ({text})"));
                let quoted_list = |columns: &[String]| {
                    columns
                        .iter()
                        .map(|column| quote_ident(column))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let columns = match &policy.columns {
                    crate::row_security::PolicyColumns::Every => String::new(),
                    crate::row_security::PolicyColumns::WhenReading(columns) => {
                        format!(" WHEN READING ({})", quoted_list(columns))
                    }
                    crate::row_security::PolicyColumns::Hiding(columns) => {
                        format!(" HIDING ({})", quoted_list(columns))
                    }
                };
                script.line(&format!(
                    "CREATE POLICY {} ON {name}{} FOR {command} TO {to}{using}{check}{columns};",
                    quote_ident(&policy.name),
                    if policy.permissive {
                        ""
                    } else {
                        " AS RESTRICTIVE"
                    }
                ));
                script.report.policies += 1;
            }
            let switch = switch_state(self.reader, &table.name)?;
            for (on, words) in [(switch.enabled, "ENABLE"), (switch.forced, "FORCE")] {
                if on {
                    script.line(&format!("ALTER TABLE {name} {words} ROW LEVEL SECURITY;"));
                }
            }
        }
        for policy in oracle_policies {
            script.foreign(
                Dialect::Oracle,
                DEFAULT_SCHEMA,
                &format!(
                    "BEGIN DBMS_RLS.ENABLE_POLICY({}, {}, {}, TRUE); END;",
                    sql_string(&policy.schema),
                    sql_string(&policy.object),
                    sql_string(&policy.name)
                ),
            );
            script.report.policies += 1;
        }
        for policy in crate::redaction::every_policy(self.reader)? {
            if !self.is_dumped_table(&policy.table) {
                continue;
            }
            for text in redaction_calls(&policy) {
                script.foreign(Dialect::Oracle, DEFAULT_SCHEMA, &text);
            }
            script.report.policies += 1;
        }
        script.under_base_path();
        Ok(())
    }

    fn write_publications(&self, script: &mut Script) -> SqlResult<()> {
        for publication in crate::publications::every_publication(self.reader)? {
            let mut listed: Vec<String> = publication
                .tables
                .iter()
                .filter(|table| self.is_dumped_table(table))
                .map(|table| {
                    let columns = publication
                        .column_lists
                        .iter()
                        .find(|(name, _)| name == table)
                        .map_or_else(String::new, |(_, columns)| {
                            format!(" ({})", idents(columns.iter().map(String::as_str)))
                        });
                    let filter = publication
                        .row_filters
                        .iter()
                        .find(|(name, _)| name == table)
                        .map_or_else(String::new, |(_, filter)| format!(" WHERE ({filter})"));
                    format!("TABLE {}{columns}{filter}", sql_name(table))
                })
                .collect();
            listed.extend(
                publication
                    .schemas
                    .iter()
                    .map(|schema| format!("TABLES IN SCHEMA {}", quote_ident(schema))),
            );
            let from = if publication.all_tables {
                " FOR ALL TABLES".to_owned()
            } else if listed.is_empty() {
                String::new()
            } else {
                format!(" FOR {}", listed.join(", "))
            };
            let actions: Vec<&str> = [
                (publication.publishes_insert(), "insert"),
                (publication.publishes_update(), "update"),
                (publication.publishes_delete(), "delete"),
                (publication.publishes_truncate(), "truncate"),
            ]
            .into_iter()
            .filter(|(sent, _)| *sent)
            .map(|(_, word)| word)
            .collect();
            let mut options = format!("publish = {}", sql_string(&actions.join(", ")));
            if publication.publishes_via_partition_root() {
                options.push_str(", publish_via_partition_root = true");
            }
            if publication.publishes_generated_columns() {
                options.push_str(", publish_generated_columns = stored");
            }
            script.line(&format!(
                "CREATE PUBLICATION {}{from} WITH ({options});",
                quote_ident(&publication.name)
            ));
            script.report.objects += 1;
        }
        Ok(())
    }

    fn write_subscriptions(&self, script: &mut Script) -> SqlResult<()> {
        for subscription in crate::subscriptions::every(self.reader)? {
            let mut options = vec![
                "connect = false".to_owned(),
                match &subscription.slot {
                    Some(slot) => format!("slot_name = {}", sql_string(slot)),
                    None => "slot_name = NONE".to_owned(),
                },
                format!("streaming = {}", subscription.streaming.option()),
                format!(
                    "synchronous_commit = {}",
                    sql_string(&subscription.synchronous_commit)
                ),
            ];
            for (set, usual, name) in [
                (subscription.binary, false, "binary"),
                (subscription.two_phase, false, "two_phase"),
                (subscription.disables_on_error, false, "disable_on_error"),
                (subscription.needs_password, true, "password_required"),
                (subscription.runs_as_owner, false, "run_as_owner"),
                (subscription.failover, false, "failover"),
            ] {
                if set != usual {
                    options.push(format!("{name} = {set}"));
                }
            }
            if subscription.skips_foreign_changes {
                options.push("origin = none".to_owned());
            }
            script.line(&format!(
                "CREATE SUBSCRIPTION {} CONNECTION {} PUBLICATION {} WITH ({});",
                quote_ident(&subscription.name),
                sql_string(&subscription.connection),
                idents(subscription.publications.iter().map(String::as_str)),
                options.join(", ")
            ));
            script.report.objects += 1;
            if self.is_role(&subscription.owner) {
                script.line(&format!(
                    "ALTER SUBSCRIPTION {} OWNER TO {};",
                    quote_ident(&subscription.name),
                    quote_ident(&subscription.owner)
                ));
            }
        }
        Ok(())
    }

    fn write_comments(&self, script: &mut Script) -> SqlResult<()> {
        for comment in crate::comments::every_comment(self.reader)? {
            let owner = sql_name(&comment.owner);
            let target = match comment.kind {
                CommentKind::Schema => {
                    let schema = if comment.part.is_empty() {
                        &comment.owner
                    } else {
                        &comment.part
                    };
                    if schema != DEFAULT_SCHEMA && !self.schemas.contains(schema) {
                        continue;
                    }
                    format!("SCHEMA {}", quote_ident(schema))
                }
                _ if !self.is_dumped(&comment.owner) => continue,
                CommentKind::Relation => {
                    format!("{} {owner}", self.relation_keyword(&comment.owner))
                }
                CommentKind::Column => format!("COLUMN {owner}.{}", quote_ident(&comment.part)),
                CommentKind::Index => {
                    format!(
                        "INDEX {}.{}",
                        quote_ident(schema_of(&comment.owner)),
                        quote_ident(&comment.part)
                    )
                }
                CommentKind::Constraint => {
                    format!("CONSTRAINT {} ON {owner}", quote_ident(&comment.part))
                }
            };
            script.line(&format!(
                "COMMENT ON {target} IS {};",
                sql_string(&comment.text)
            ));
        }
        for label in pg_objects::every_label(self.reader)? {
            script.line(&format!(
                "SECURITY LABEL FOR {} ON {} {} IS {};",
                pg_objects::LABEL_PROVIDER,
                label.object_kind.to_uppercase(),
                label.object_name,
                sql_string(&label.label)
            ));
        }
        Ok(())
    }

    fn write_owners(&self, script: &mut Script) -> SqlResult<()> {
        let sequences: Vec<String> = crate::sequences::every_sequence(self.reader)?
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let relations = self
            .tables
            .keys()
            .chain(&self.views)
            .map(|name| (self.relation_keyword(name), name));
        for (keyword, name) in relations.chain(sequences.iter().map(|name| ("SEQUENCE", name))) {
            if let Some(owner) = roles::owner_of(self.reader, name)?
                && self.is_role(&owner)
            {
                script.line(&format!(
                    "ALTER {keyword} {} OWNER TO {};",
                    sql_name(name),
                    quote_ident(&owner)
                ));
            }
        }
        for (kind, object, owner) in roles::every_object_owner(self.reader)? {
            if !self.is_role(&owner) {
                continue;
            }
            let target = match kind {
                ObjectKind::Schema => format!("SCHEMA {}", quote_ident(&object)),
                ObjectKind::Type => format!("TYPE {}", sql_name(&object)),
                ObjectKind::Routine => format!("ROUTINE {}", function_name(&object)),
                _ => continue,
            };
            script.line(&format!("ALTER {target} OWNER TO {};", quote_ident(&owner)));
        }
        Ok(())
    }

    /// `GRANT` statements run as the role that granted, so that its grants stay its own.
    fn write_grant(&self, script: &mut Script, grantor: &str, statement: &str) {
        let acts_as = Some(grantor).filter(|grantor| !grantor.is_empty() && self.is_role(grantor));
        if let Some(grantor) = acts_as {
            script.line(&format!("SET ROLE {};", quote_ident(grantor)));
        }
        script.line(statement);
        if acts_as.is_some() {
            script.line("RESET ROLE;");
        }
    }

    fn write_default_privileges(&self, script: &mut Script) -> SqlResult<()> {
        for default in roles::every_default_privilege(self.reader)? {
            let Some(grantee) = self.grantee(&default.grantee) else {
                continue;
            };
            let objects = match default.kind {
                ObjectKind::Relation => "TABLES",
                ObjectKind::Sequence => "SEQUENCES",
                ObjectKind::Routine => "ROUTINES",
                ObjectKind::Type => "TYPES",
                ObjectKind::Schema => "SCHEMAS",
                _ => continue,
            };
            let mut begins = "ALTER DEFAULT PRIVILEGES".to_owned();
            if self.is_role(&default.creator) {
                begins.push_str(&format!(" FOR ROLE {}", quote_ident(&default.creator)));
            }
            if !default.schema.is_empty() {
                begins.push_str(&format!(" IN SCHEMA {}", quote_ident(&default.schema)));
            }
            if default.held == 0 {
                script.line(&format!(
                    "{begins} REVOKE EXECUTE ON {objects} FROM {grantee};"
                ));
                continue;
            }
            for (bits, option) in [
                (default.held & !default.grantable, ""),
                (default.grantable, " WITH GRANT OPTION"),
            ] {
                let words: Vec<String> = match default.kind {
                    ObjectKind::Relation => Privilege::ALL
                        .into_iter()
                        .filter(|privilege| bits & privilege.bit() != 0)
                        .map(|privilege| privilege.keyword().to_uppercase())
                        .collect(),
                    kind => kind
                        .privileges()
                        .iter()
                        .filter(|privilege| bits & privilege.bit() != 0)
                        .map(|privilege| privilege.name().to_owned())
                        .collect(),
                };
                if !words.is_empty() {
                    script.line(&format!(
                        "{begins} GRANT {} ON {objects} TO {grantee}{option};",
                        words.join(", ")
                    ));
                    script.report.grants += words.len() as u64;
                }
            }
        }
        Ok(())
    }

    fn write_table_grants(&self, script: &mut Script) -> SqlResult<()> {
        for grant in owners_first(roles::every_grant(self.reader)?, |grant| {
            (
                grant.table.clone(),
                grant.grantor.clone(),
                grant.grantee.clone(),
            )
        }) {
            let Some(grantee) = self
                .grantee(&grant.grantee)
                .filter(|_| self.is_dumped(&grant.table))
            else {
                continue;
            };
            for (grantable, option) in [(false, ""), (true, " WITH GRANT OPTION")] {
                let words: Vec<String> = Privilege::ALL
                    .into_iter()
                    .filter(|privilege| grant.privileges & privilege.bit() != 0)
                    .filter(|privilege| (grant.grantable & privilege.bit() != 0) == grantable)
                    .map(|privilege| privilege.keyword().to_uppercase())
                    .collect();
                if !words.is_empty() {
                    let statement = format!(
                        "GRANT {} ON {} TO {grantee}{option};",
                        words.join(", "),
                        sql_name(&grant.table)
                    );
                    self.write_grant(script, &grant.grantor, &statement);
                    script.report.grants += words.len() as u64;
                }
            }
        }
        let column_grants = owners_first(roles::every_column_grant(self.reader)?, |grant| {
            (
                format!("{}\u{1}{}", grant.table, grant.column),
                grant.grantor.clone(),
                grant.grantee.clone(),
            )
        });
        for grant in column_grants {
            let Some(grantee) = self
                .grantee(&grant.grantee)
                .filter(|_| self.is_dumped(&grant.table))
            else {
                continue;
            };
            let column = quote_ident(&grant.column);
            for (grantable, option) in [(false, ""), (true, " WITH GRANT OPTION")] {
                let words: Vec<String> = roles::COLUMN_PRIVILEGES
                    .into_iter()
                    .filter(|privilege| grant.holds(*privilege))
                    .filter(|privilege| (grant.grantable & privilege.bit() != 0) == grantable)
                    .map(|privilege| format!("{} ({column})", privilege.keyword().to_uppercase()))
                    .collect();
                if !words.is_empty() {
                    let statement = format!(
                        "GRANT {} ON {} TO {grantee}{option};",
                        words.join(", "),
                        sql_name(&grant.table)
                    );
                    self.write_grant(script, &grant.grantor, &statement);
                    script.report.grants += words.len() as u64;
                }
            }
        }
        Ok(())
    }

    fn write_object_grants(&self, script: &mut Script) -> SqlResult<()> {
        let grants = owners_first(
            roles::every_object_grant(self.reader)?,
            |(kind, object, grant)| {
                (
                    format!("{}\u{1}{object}", kind.keyword()),
                    grant.grantor.clone(),
                    grant.grantee.clone(),
                )
            },
        );
        for (kind, object, grant) in grants {
            if roles::wide_schema(&object).is_some() {
                continue;
            }
            let Some(grantee) = self.grantee(&grant.grantee) else {
                continue;
            };
            let target = match kind {
                ObjectKind::Relation => continue,
                ObjectKind::Database => format!("DATABASE {}", quote_ident(&object)),
                ObjectKind::Schema => format!("SCHEMA {}", quote_ident(&object)),
                ObjectKind::Type => format!("TYPE {}", function_name(&object)),
                ObjectKind::Parameter => format!("PARAMETER {object}"),
                ObjectKind::Tablespace => format!("TABLESPACE {}", quote_ident(&object)),
                ObjectKind::Routine => format!("ROUTINE {}", function_name(&object)),
                ObjectKind::Sequence if object.contains('.') => {
                    format!("SEQUENCE {}", dotted(&object))
                }
                ObjectKind::Sequence => format!("SEQUENCE {}", sql_name(&object)),
            };
            if grant.privileges == 0 {
                script.line(&format!("REVOKE ALL ON {target} FROM {grantee};"));
                continue;
            }
            for (grantable, option) in [(false, ""), (true, " WITH GRANT OPTION")] {
                let words: Vec<String> = kind
                    .privileges()
                    .iter()
                    .filter(|privilege| grant.privileges & privilege.bit() != 0)
                    .filter(|privilege| (grant.grantable & privilege.bit() != 0) == grantable)
                    .map(|privilege| privilege.name().to_uppercase())
                    .collect();
                if !words.is_empty() {
                    let statement = format!(
                        "GRANT {} ON {target} TO {grantee}{option};",
                        words.join(", ")
                    );
                    self.write_grant(script, &grant.grantor, &statement);
                    script.report.grants += words.len() as u64;
                }
            }
        }
        Ok(())
    }

    fn write_sqlserver_access(&self, script: &mut Script) -> SqlResult<()> {
        let role_name = |name: &str| {
            if name == roles::PUBLIC {
                Some("public".to_owned())
            } else {
                self.is_role(name)
                    .then(|| name_in(Dialect::SqlServer, name))
            }
        };
        let mut statements = Vec::new();
        let whole = |schema: &str| match schema {
            "" => String::new(),
            DEFAULT_SCHEMA => " ON SCHEMA::dbo".to_owned(),
            schema => format!(" ON SCHEMA::{}", name_in(Dialect::SqlServer, schema)),
        };
        let wide_grants = roles::every_grant(self.reader)?
            .into_iter()
            .map(|grant| ("GRANT", grant));
        let wide_denials = roles::every_denial(self.reader)?
            .into_iter()
            .map(|grant| ("DENY", grant));
        for (verb, grant) in wide_grants.chain(wide_denials) {
            let (Some(schema), Some(role)) =
                (roles::wide_schema(&grant.table), role_name(&grant.grantee))
            else {
                continue;
            };
            let words: Vec<String> = Privilege::ALL
                .into_iter()
                .filter(|privilege| grant.privileges & privilege.bit() != 0)
                .map(|privilege| privilege.keyword().to_uppercase())
                .collect();
            statements.push(format!(
                "{verb} {}{} TO {role};",
                words.join(", "),
                whole(schema)
            ));
        }
        for (kind, object, grant) in roles::every_object_grant(self.reader)? {
            if let (ObjectKind::Routine, Some(schema), Some(role)) =
                (kind, roles::wide_schema(&object), role_name(&grant.grantee))
            {
                statements.push(format!("GRANT EXECUTE{} TO {role};", whole(schema)));
            }
        }
        for denial in roles::every_denial(self.reader)? {
            let Some(role) = role_name(&denial.grantee).filter(|_| self.is_dumped(&denial.table))
            else {
                continue;
            };
            let words: Vec<String> = Privilege::ALL
                .into_iter()
                .filter(|privilege| denial.privileges & privilege.bit() != 0)
                .map(|privilege| privilege.keyword().to_uppercase())
                .collect();
            if !words.is_empty() {
                statements.push(format!(
                    "DENY {} ON {} TO {role};",
                    words.join(", "),
                    sqlserver_name(&denial.table)
                ));
            }
        }
        for denial in roles::every_column_denial(self.reader)? {
            let Some(role) = role_name(&denial.grantee).filter(|_| self.is_dumped(&denial.table))
            else {
                continue;
            };
            let column = name_in(Dialect::SqlServer, &denial.column);
            for privilege in roles::COLUMN_PRIVILEGES
                .into_iter()
                .filter(|privilege| denial.holds(*privilege))
            {
                statements.push(format!(
                    "DENY {} ({column}) ON {} TO {role};",
                    privilege.keyword().to_uppercase(),
                    sqlserver_name(&denial.table)
                ));
            }
        }
        for mask in crate::masking::every_mask(self.reader)? {
            if self.is_dumped_table(&mask.table) {
                statements.push(format!(
                    "ALTER TABLE {} ALTER COLUMN {} ADD MASKED WITH (FUNCTION = {});",
                    sqlserver_name(&mask.table),
                    name_in(Dialect::SqlServer, &mask.column),
                    sql_string(&mask.function.text())
                ));
            }
        }
        for (role, scope) in crate::masking::every_unmask_grant(self.reader)? {
            use crate::masking::UnmaskScope;
            let Some(role) = role_name(&role) else {
                continue;
            };
            let reach = match &scope {
                UnmaskScope::Database => String::new(),
                UnmaskScope::Schema(schema) => whole(schema),
                UnmaskScope::Table(table) => format!(" ON {}", sqlserver_name(table)),
                UnmaskScope::Column(table, column) => format!(
                    " ON {}({})",
                    sqlserver_name(table),
                    name_in(Dialect::SqlServer, column)
                ),
            };
            statements.push(format!("GRANT UNMASK{reach} TO {role};"));
        }
        script.report.grants += statements.len() as u64;
        for text in statements {
            script.foreign(Dialect::SqlServer, DEFAULT_SCHEMA, &text);
        }
        script.under_base_path();
        for endpoint in pg_objects::every_endpoint(self.reader)? {
            let named = |name: &str| name_in(Dialect::SqlServer, name);
            let owner = if endpoint.owner.is_empty() {
                String::new()
            } else {
                format!(" AUTHORIZATION {}", named(&endpoint.owner))
            };
            let mut listener = Vec::new();
            if let Some(port) = endpoint.port {
                listener.push(format!("LISTENER_PORT = {port}"));
            }
            if let Some(address) = &endpoint.address {
                listener.push(format!("LISTENER_IP = ('{address}')"));
            }
            script.foreign(
                Dialect::SqlServer,
                DEFAULT_SCHEMA,
                &format!(
                    "CREATE ENDPOINT {}{owner} STATE = {} AS {} ({}) FOR {} ();",
                    named(&endpoint.name),
                    endpoint.state,
                    endpoint.protocol,
                    listener.join(", "),
                    endpoint.payload
                ),
            );
            script.report.objects += 1;
        }
        script.under_base_path();
        Ok(())
    }

    fn write_table_settings(&self, script: &mut Script) -> SqlResult<()> {
        for table in self.dumped_tables() {
            let settings = crate::table_settings::settings_of(self.reader, &table.name)?;
            for (name, value) in settings.into_iter().filter(|(_, value)| !value.is_empty()) {
                script.line(&format!(
                    "ALTER TABLE {} SET ({name} = {});",
                    sql_name(&table.name),
                    sql_string(&value)
                ));
            }
        }
        Ok(())
    }
}

fn write_event_triggers(script: &mut Script, triggers: &[EventTrigger]) {
    for trigger in triggers {
        let name = quote_ident(&trigger.name);
        let tags: Vec<String> = trigger.tags.iter().map(|tag| sql_string(tag)).collect();
        let when = if tags.is_empty() {
            String::new()
        } else {
            format!(" WHEN TAG IN ({})", tags.join(", "))
        };
        script.line(&format!(
            "CREATE EVENT TRIGGER {name} ON {}{when} EXECUTE FUNCTION {}();",
            quote_ident(&trigger.event),
            function_name(&trigger.function)
        ));
        let state = match trigger.enabled {
            'D' => "DISABLE",
            'R' => "ENABLE REPLICA",
            'A' => "ENABLE ALWAYS",
            _ => "",
        };
        if !state.is_empty() {
            script.line(&format!("ALTER EVENT TRIGGER {name} {state};"));
        }
        script.report.triggers += 1;
    }
}

fn plan(
    reader: &dyn KeyValueRead,
    cache: &mut crate::execute::TableCache,
    event_triggers: &[EventTrigger],
    oracle_policies: &[OraclePolicy],
) -> SqlResult<Plan> {
    let registry = Arc::new(Registry::load(reader)?.always_qualified());
    let _types = crate::user_types::enter(Some(Arc::clone(&registry)));
    let temporary = |name: &str| schema_of(name) == crate::temporary::SCHEMA;
    let materialized: Vec<(MaterializedView, Vec<String>)> =
        crate::materialized_views::every_with_references(reader, cache)?
            .into_iter()
            .filter(|(view, _)| !temporary(&view.internal))
            .collect();
    let plain: Vec<ViewDefinition> = crate::views::every_view(reader)?
        .into_iter()
        .filter(|view| !temporary(&view.name))
        .collect();
    let tables: BTreeMap<String, TableDefinition> = crate::schema::every_definition(reader)?
        .into_iter()
        .filter(|table| !temporary(&table.name) && !is_bookkeeping(&table.name))
        .map(|table| (table.name.clone(), table))
        .collect();
    let identity_defaults = tables.values().flat_map(identity_defaults).collect();
    let keeps_internal_tables = tables
        .keys()
        .any(|table| schema_of(table) == INTERNAL_SCHEMA);
    let mut schemas = stored_schemas(reader)?;
    schemas.retain(|name| name != INTERNAL_SCHEMA || keeps_internal_tables);
    let catalog = Catalog {
        reader,
        tables,
        materialized: materialized
            .iter()
            .map(|(view, _)| view.internal.clone())
            .collect(),
        views: plain.iter().map(|view| view.name.clone()).collect(),
        partitions: crate::partitions::load(reader)?,
        inheritance: crate::inheritance::load(reader)?,
        unlogged: crate::table_settings::unlogged_tables(reader)?,
        identity_defaults,
        roles: roles::stored_roles(reader)?,
        schemas,
    };
    let rules = pg_objects::every_rule(reader)?;
    let rule_routines: BTreeSet<String> = rules
        .iter()
        .map(|rule| pg_objects::rule_routine_name(&rule.table, &rule.name))
        .collect();
    let routines = catalog.routines(&rule_routines)?;
    let base_path: Vec<String> = std::iter::once(DEFAULT_SCHEMA.to_owned())
        .chain(
            catalog
                .schemas
                .iter()
                .filter(|name| *name != INTERNAL_SCHEMA)
                .cloned(),
        )
        .collect();

    let mut before = Script {
        base_path: base_path.clone(),
        ..Script::default()
    };
    before.line("SET check_function_bodies = false;");
    for schema in &catalog.schemas {
        before.line(&format!(
            "CREATE SCHEMA IF NOT EXISTS {};",
            quote_ident(schema)
        ));
        before.report.schemas += 1;
    }
    before.under_base_path();
    catalog.write_roles(&mut before)?;
    before.under_base_path();
    catalog.write_collations(&mut before)?;
    catalog.write_types(&mut before, &registry);
    catalog.write_routines(&mut before, &routines, RoutineStage::BeforeTables);
    catalog.write_base_types(&mut before, &registry);
    catalog.write_domain_checks(&mut before, &registry);
    catalog.write_operators(&mut before)?;
    for text in crate::text_search_catalog::Catalog::load(reader)?.creation_statements() {
        before.line(&text);
        before.report.objects += u64::from(text.starts_with("CREATE"));
    }
    catalog.write_sequences(&mut before)?;
    catalog.write_tables(&mut before);
    catalog.write_sequence_owners(&mut before)?;
    catalog.write_shared_defaults(&mut before);

    let mut after = Script {
        base_path,
        path: before.path.clone(),
        ..Script::default()
    };
    catalog.write_identity_positions(&mut after)?;
    catalog.write_constraints(&mut after);
    catalog.write_routines(&mut after, &routines, RoutineStage::AfterTables);
    catalog.write_aggregates(&mut after)?;
    let views = plain
        .into_iter()
        .map(|view| {
            (
                view.name.clone(),
                view.references.clone(),
                ViewKind::Plain(view),
            )
        })
        .chain(materialized.into_iter().map(|(view, references)| {
            (
                view.internal.clone(),
                references,
                ViewKind::Materialized(view),
            )
        }))
        .collect();
    catalog.write_views(&mut after, views)?;
    catalog.write_routines(&mut after, &routines, RoutineStage::AfterViews);
    catalog.write_oracle_objects(&mut after)?;
    catalog.write_statistics(&mut after)?;
    for rule in &rules {
        after.line(&statement(&format!("CREATE {}", rule.definition)));
        after.report.objects += 1;
    }
    catalog.write_triggers(&mut after, &rule_routines)?;
    catalog.write_row_security(&mut after, oracle_policies)?;
    catalog.write_publications(&mut after)?;
    catalog.write_subscriptions(&mut after)?;
    catalog.write_comments(&mut after)?;
    catalog.write_owners(&mut after)?;
    catalog.write_table_grants(&mut after)?;
    catalog.write_object_grants(&mut after)?;
    catalog.write_default_privileges(&mut after)?;
    catalog.write_sqlserver_access(&mut after)?;
    catalog.write_table_settings(&mut after)?;
    write_event_triggers(&mut after, event_triggers);

    let rows = catalog
        .dumped_tables()
        .filter(|table| catalog.partitions.key_of(&table.name).is_none())
        .cloned()
        .collect();
    Ok(Plan {
        before_rows: before,
        rows,
        after_rows: after,
    })
}

/// `value` as a literal PostgreSQL reads back exactly: floats are quoted, so `-0`, `NaN` and
/// `Infinity` keep their value.
fn row_literal(value: &Value) -> String {
    match value {
        Value::Real(_) | Value::Double(_) => sql_string(&value.to_text().unwrap_or_default()),
        other => literal(Dialect::PostgreSql, other),
    }
}

fn write_table_rows(
    session: &mut Session<'_>,
    out: &mut dyn Write,
    relation: &Relation,
    table: &TableDefinition,
) -> SqlResult<u64> {
    let insertable: Vec<usize> = (0..table.columns.len())
        .filter(|&index| !table.is_generated(index))
        .collect();
    let name = sql_name(&table.name);
    let columns = idents(
        insertable
            .iter()
            .map(|&index| table.columns[index].name.as_str()),
    );
    let overriding = if insertable
        .iter()
        .any(|&index| table.identity_of(index) == Some(IdentityGeneration::Always))
    {
        " OVERRIDING SYSTEM VALUE"
    } else {
        ""
    };
    let head = format!("INSERT INTO {name} ({columns}){overriding} VALUES");
    let mut written: u64 = 0;
    let mut in_statement = 0;
    session.read_stored_rows(relation, None, &mut |_, values| {
        written += 1;
        if insertable.is_empty() {
            writeln!(out, "INSERT INTO {name} DEFAULT VALUES;").map_err(io_error)?;
            return Ok(true);
        }
        let literals: Vec<String> = insertable
            .iter()
            .map(|&index| {
                values
                    .get(index)
                    .map_or_else(|| "NULL".to_owned(), row_literal)
            })
            .collect();
        let lead = if in_statement == 0 {
            format!("{head}\n  ")
        } else {
            ",\n  ".to_owned()
        };
        write!(out, "{lead}({})", literals.join(", ")).map_err(io_error)?;
        in_statement += 1;
        if in_statement == ROWS_PER_INSERT {
            writeln!(out, ";").map_err(io_error)?;
            in_statement = 0;
        }
        Ok(true)
    })?;
    if in_statement > 0 {
        writeln!(out, ";").map_err(io_error)?;
    }
    Ok(written)
}

fn write_large_objects(session: &mut Session<'_>, out: &mut dyn Write) -> SqlResult<u64> {
    session.read(|reader, _| {
        let objects = crate::large_objects::every_large_object(reader)?;
        for object in &objects {
            writeln!(out, "SELECT pg_catalog.lo_create({});", object.oid).map_err(io_error)?;
        }
        crate::large_objects::visit_pages(reader, &mut |oid, page, bytes| {
            let offset = u64::from(page) * crate::large_objects::PAGE_BYTES as u64;
            writeln!(
                out,
                "SELECT pg_catalog.lo_put({oid}, {offset}, '\\x{}');",
                super::hex(bytes)
            )
            .map_err(io_error)
        })?;
        Ok(objects.len() as u64)
    })
}

fn write_planner_statistics(
    session: &mut Session<'_>,
    out: &mut dyn Write,
    tables: &[TableDefinition],
) -> SqlResult<()> {
    session.read(|reader, _| {
        let counts = crate::statistics::every_row_count(reader)?;
        let columns = crate::statistics::every_column_statistics(reader)?;
        for table in tables {
            let known = columns
                .get(&table.name)
                .map(Vec::as_slice)
                .unwrap_or_default();
            for statement in crate::statistics_functions::restoring_statements(
                &table.name,
                counts.get(&table.name).copied(),
                known,
            ) {
                writeln!(out, "{statement}").map_err(io_error)?;
            }
        }
        Ok(())
    })
}

fn write_script(
    session: &mut Session<'_>,
    out: &mut dyn Write,
    with_statistics: bool,
) -> SqlResult<DumpReport> {
    let event_triggers = session.stored_event_triggers()?;
    let oracle_policies = session.enabled_oracle_policies()?;
    let Plan {
        before_rows,
        rows,
        after_rows,
    } = session.read(|reader, cache| plan(reader, cache, &event_triggers, &oracle_policies))?;
    let relations: BTreeMap<String, Relation> = session
        .relations()?
        .into_iter()
        .map(|relation| {
            (
                schemas::qualified(&relation.schema, &relation.name),
                relation,
            )
        })
        .collect();
    let mut report = before_rows.report.plus(after_rows.report);
    writeln!(out, "-- EggDB postgresql dump of {} tables", report.tables).map_err(io_error)?;
    out.write_all(before_rows.sql.as_bytes())
        .map_err(io_error)?;
    writeln!(out).map_err(io_error)?;
    for table in &rows {
        if let Some(relation) = relations.get(&table.name) {
            report.rows += write_table_rows(session, out, relation, table)?;
        }
    }
    report.objects += write_large_objects(session, out)?;
    writeln!(out).map_err(io_error)?;
    out.write_all(after_rows.sql.as_bytes()).map_err(io_error)?;
    if with_statistics {
        write_planner_statistics(session, out, &rows)?;
    }
    writeln!(out, "RESET search_path;").map_err(io_error)?;
    Ok(report)
}

/// Writes the whole database, read from one snapshot.
pub(super) fn write(
    session: &mut Session<'_>,
    out: &mut dyn Write,
    with_statistics: bool,
) -> SqlResult<DumpReport> {
    if session.dialect() != Dialect::PostgreSql || session.in_block() {
        return write_script(session, out, with_statistics);
    }
    session.execute(
        "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
        &mut |_| {},
    )?;
    let outcome = write_script(session, out, with_statistics);
    let ended = session.execute(
        if outcome.is_ok() {
            "COMMIT"
        } else {
            "ROLLBACK"
        },
        &mut |_| {},
    );
    let report = outcome?;
    ended.map(|()| report)
}
