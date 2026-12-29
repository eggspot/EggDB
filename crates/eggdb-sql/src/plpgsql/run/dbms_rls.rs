use super::super::frame::RoutineFrame;
use super::dbms_scheduler::split_arguments;
use super::{Flow, Run, parsed};
use crate::dialect::Dialect;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::swap_uniform_case;
use crate::types::Value;

const PACKAGE: &str = "dbms_rls";
const OWNER: &str = "sys";
const POLICIES_TABLE: &str = "eggdb_internal.oracle_rls_policies";
const CREATE_SCHEMA: &str = "CREATE SCHEMA IF NOT EXISTS eggdb_internal";
const CREATE_TABLE: &str = "CREATE TABLE IF NOT EXISTS eggdb_internal.oracle_rls_policies (object_schema text NOT NULL, object_name text NOT NULL, policy_name text NOT NULL, statement_types text NOT NULL, update_check boolean NOT NULL, enabled boolean NOT NULL, predicate text, PRIMARY KEY (object_schema, object_name, policy_name))";
const CREATE_OPTIONS_TABLE: &str = "CREATE TABLE IF NOT EXISTS eggdb_internal.oracle_rls_options (object_schema text NOT NULL, object_name text NOT NULL, policy_name text NOT NULL, policy_group text NOT NULL, relevant_columns text NOT NULL, hides_values boolean NOT NULL, policy_function text NOT NULL, PRIMARY KEY (object_schema, object_name, policy_name))";
const OPTIONS_TABLE: &str = "eggdb_internal.oracle_rls_options";
const CREATE_GROUPS_TABLE: &str = "CREATE TABLE IF NOT EXISTS eggdb_internal.oracle_rls_groups (object_schema text NOT NULL, object_name text NOT NULL, policy_group text NOT NULL, PRIMARY KEY (object_schema, object_name, policy_group))";
const GROUPS_TABLE: &str = "eggdb_internal.oracle_rls_groups";
const CREATE_CONTEXTS_TABLE: &str = "CREATE TABLE IF NOT EXISTS eggdb_internal.oracle_rls_contexts (object_schema text NOT NULL, object_name text NOT NULL, namespace text NOT NULL, attribute text NOT NULL, PRIMARY KEY (object_schema, object_name, namespace, attribute))";
const CONTEXTS_TABLE: &str = "eggdb_internal.oracle_rls_contexts";
/// The group whose policies always apply.
const DEFAULT_GROUP: &str = "SYS_DEFAULT";
const BASE_POLICY: &str = "eggdb_oracle_base";
const STATIC_POLICY_TYPES: [&str; 2] = ["STATIC", "SHARED_STATIC"];
const DYNAMIC_POLICY_TYPES: [&str; 3] =
    ["DYNAMIC", "CONTEXT_SENSITIVE", "SHARED_CONTEXT_SENSITIVE"];
const CREATE_DYNAMIC_TABLE: &str = "CREATE TABLE IF NOT EXISTS eggdb_internal.oracle_rls_dynamic (object_schema text NOT NULL, object_name text NOT NULL, policy_name text NOT NULL, policy_function text NOT NULL, PRIMARY KEY (object_schema, object_name, policy_name))";
const ADD_POLICY: [&str; 15] = [
    "object_schema",
    "object_name",
    "policy_name",
    "function_schema",
    "policy_function",
    "statement_types",
    "update_check",
    "enable",
    "static_policy",
    "policy_type",
    "long_predicate",
    "sec_relevant_cols",
    "sec_relevant_cols_opt",
    "namespace",
    "attribute",
];
const DROP_POLICY: [&str; 3] = ["object_schema", "object_name", "policy_name"];
const ENABLE_POLICY: [&str; 4] = ["object_schema", "object_name", "policy_name", "enable"];
const ADD_GROUPED_POLICY: [&str; 16] = [
    "object_schema",
    "object_name",
    "policy_group",
    "policy_name",
    "function_schema",
    "policy_function",
    "statement_types",
    "update_check",
    "enable",
    "static_policy",
    "policy_type",
    "long_predicate",
    "sec_relevant_cols",
    "sec_relevant_cols_opt",
    "namespace",
    "attribute",
];
const GROUPED_POLICY: [&str; 4] = ["object_schema", "object_name", "group_name", "policy_name"];
const ENABLE_GROUPED_POLICY: [&str; 5] = [
    "object_schema",
    "object_name",
    "group_name",
    "policy_name",
    "enable",
];
const ALTER_POLICY: [&str; 6] = [
    "object_schema",
    "object_name",
    "policy_name",
    "alter_option",
    "namespace",
    "attribute",
];
const ALTER_GROUPED_POLICY: [&str; 7] = [
    "object_schema",
    "object_name",
    "policy_group",
    "policy_name",
    "alter_option",
    "namespace",
    "attribute",
];
const POLICY_GROUP: [&str; 3] = ["object_schema", "object_name", "policy_group"];
const POLICY_CONTEXT: [&str; 4] = ["object_schema", "object_name", "namespace", "attribute"];
const GROUP_MISSING: u16 = 28106;
const POLICY_EXISTS: u16 = 28101;
const POLICY_MISSING: u16 = 28102;
const INVALID_INPUT: u16 = 28104;
const PREDICATE_ERROR: u16 = 28113;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuardedStatement {
    Select,
    Insert,
    Update,
    Delete,
}

impl GuardedStatement {
    const ALL: [Self; 4] = [Self::Select, Self::Insert, Self::Update, Self::Delete];

    fn keyword(self) -> &'static str {
        match self {
            Self::Select => "select",
            Self::Insert => "insert",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }

    fn list(text: Option<&str>) -> SqlResult<Vec<Self>> {
        let Some(text) = text.filter(|text| !text.trim().is_empty()) else {
            return Ok(Self::ALL.to_vec());
        };
        let mut out = Vec::new();
        for part in text
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
        {
            if part.eq_ignore_ascii_case("index") {
                continue;
            }
            let kind = Self::ALL
                .into_iter()
                .find(|kind| kind.keyword().eq_ignore_ascii_case(part))
                .ok_or_else(|| invalid_input("statement_types", part))?;
            if !out.contains(&kind) {
                out.push(kind);
            }
        }
        Ok(out)
    }

    fn joined(kinds: &[Self]) -> String {
        kinds
            .iter()
            .map(|kind| kind.keyword().to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// A call of one of Oracle's packages, by its member and its arguments' text.
pub(super) struct RlsCall {
    pub(super) member: String,
    pub(super) arguments: String,
}

impl RlsCall {
    pub(super) fn of(text: &str, package: &str) -> Option<Self> {
        let text = text.trim();
        if !text.get(..4)?.eq_ignore_ascii_case("call") {
            return None;
        }
        let rest = text.get(4..)?;
        let open = rest.find('(')?;
        let close = rest.rfind(')')?;
        let name = rest
            .get(..open)?
            .trim()
            .replace('"', "")
            .to_ascii_lowercase();
        let parts: Vec<&str> = name.split('.').map(str::trim).collect();
        let member = match parts.as_slice() {
            [named, member] | [OWNER, named, member] if *named == package => (*member).to_owned(),
            _ => return None,
        };
        Some(Self {
            member,
            arguments: rest.get(open + 1..close)?.to_owned(),
        })
    }
}

struct PolicyTarget {
    schema: String,
    object: String,
    policy: String,
}

/// What `ADD_GROUPED_POLICY` and `sec_relevant_cols` add to a policy.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PolicyOptions {
    group: String,
    columns: Vec<String>,
    hides_values: bool,
    function: String,
}

struct StoredPolicy {
    options: PolicyOptions,
    kinds: Vec<GuardedStatement>,
    update_check: bool,
    predicate: Option<String>,
    dynamic: bool,
}

fn rls_error(code: u16, message: String) -> SqlError {
    SqlError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        format!("ORA-{code:05}: {message}"),
    )
    .with_oracle_code(code)
}

fn invalid_input(parameter: &str, value: &str) -> SqlError {
    rls_error(
        INVALID_INPUT,
        format!("input value for {parameter} is not valid: {value}"),
    )
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn simple_oracle_name(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '$' | '#')
        })
}

fn oracle_reference(name: &str) -> String {
    if simple_oracle_name(name) {
        name.to_owned()
    } else {
        identifier(name)
    }
}

fn row_policy_name(policy: &str, kind: GuardedStatement) -> String {
    identifier(&format!(
        "eggdb_vpd_{}_{}",
        policy.to_lowercase(),
        kind.keyword()
    ))
}

fn policy_type_name(raw: &str) -> String {
    let upper = raw
        .trim()
        .trim_matches('\'')
        .to_ascii_uppercase()
        .replace([' ', '"'], "");
    let without_owner = upper.strip_prefix("SYS.").unwrap_or(&upper);
    without_owner
        .strip_prefix("DBMS_RLS.")
        .unwrap_or(without_owner)
        .to_owned()
}

fn listed_columns(text: &str) -> Vec<String> {
    text.split([',', ' '])
        .map(str::trim)
        .filter(|column| !column.is_empty())
        .map(str::to_uppercase)
        .collect()
}

fn truth(value: &Value, default: bool) -> bool {
    match value {
        Value::Null => default,
        Value::Boolean(value) => *value,
        other => other
            .to_text()
            .map(|text| {
                matches!(
                    text.trim().to_ascii_uppercase().as_str(),
                    "TRUE" | "Y" | "YES" | "1"
                )
            })
            .unwrap_or(default),
    }
}

fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        other => other.to_text().filter(|text| !text.is_empty()),
    }
}

impl Run<'_> {
    fn rls_sql(&mut self, text: &str) -> SqlResult<crate::session::QueryResult> {
        let statement = parsed(
            text,
            &self.settings,
            &RoutineFrame::default(),
            Dialect::PostgreSql,
        )?;
        self.execute(statement)
    }

    fn rls_user(&self) -> String {
        self.settings
            .get("session_authorization")
            .unwrap_or_default()
            .to_uppercase()
    }

    pub(super) fn rls_bound(
        arguments: &str,
        names: &[&str],
        member: &str,
    ) -> SqlResult<Vec<(String, String)>> {
        let mut bound = Vec::new();
        for (index, (name, expression)) in split_arguments(arguments).into_iter().enumerate() {
            let name = match name {
                Some(name) if names.contains(&name.as_str()) => name,
                Some(name) => {
                    return Err(SqlError::new(
                        SqlState::UNDEFINED_FUNCTION,
                        format!(
                            "PLS-00306: wrong number or types of arguments in call to '{}' ({name})",
                            member.to_ascii_uppercase()
                        ),
                    ));
                }
                None => names
                    .get(index)
                    .map(|name| (*name).to_owned())
                    .ok_or_else(|| {
                        SqlError::new(
                            SqlState::UNDEFINED_FUNCTION,
                            format!(
                                "PLS-00306: wrong number or types of arguments in call to '{}'",
                                member.to_ascii_uppercase()
                            ),
                        )
                    })?,
            };
            bound.push((name, expression));
        }
        Ok(bound)
    }

    pub(super) fn rls_value(&mut self, bound: &[(String, String)], name: &str) -> SqlResult<Value> {
        match bound.iter().find(|(bound_name, _)| bound_name == name) {
            Some((_, expression)) => self.text_value(expression),
            None => Ok(Value::Null),
        }
    }

    fn rls_target(&mut self, bound: &[(String, String)]) -> SqlResult<PolicyTarget> {
        let schema =
            text_of(&self.rls_value(bound, "object_schema")?).unwrap_or_else(|| self.rls_user());
        let object = text_of(&self.rls_value(bound, "object_name")?)
            .ok_or_else(|| invalid_input("object_name", "NULL"))?;
        let policy = text_of(&self.rls_value(bound, "policy_name")?)
            .ok_or_else(|| invalid_input("policy_name", "NULL"))?
            .to_uppercase();
        let group = self.rls_group(bound)?;
        Ok(PolicyTarget {
            schema: schema.to_uppercase(),
            object: object.to_uppercase(),
            policy: match group == DEFAULT_GROUP {
                true => policy,
                false => format!("{group}.{policy}"),
            },
        })
    }

    /// The policy group a call names, `SYS_DEFAULT` when it names none.
    fn rls_group(&mut self, bound: &[(String, String)]) -> SqlResult<String> {
        for name in ["policy_group", "group_name"] {
            if let Some(group) = text_of(&self.rls_value(bound, name)?) {
                return Ok(group.to_uppercase());
            }
        }
        Ok(DEFAULT_GROUP.to_owned())
    }

    /// The object a call about groups or contexts names, as a target without a policy.
    fn rls_object(&mut self, bound: &[(String, String)]) -> SqlResult<PolicyTarget> {
        let schema =
            text_of(&self.rls_value(bound, "object_schema")?).unwrap_or_else(|| self.rls_user());
        let object = text_of(&self.rls_value(bound, "object_name")?)
            .ok_or_else(|| invalid_input("object_name", "NULL"))?;
        Ok(PolicyTarget {
            schema: schema.to_uppercase(),
            object: object.to_uppercase(),
            policy: String::new(),
        })
    }

    fn rls_object_key(target: &PolicyTarget) -> String {
        format!(
            "object_schema = {} AND object_name = {}",
            quoted(&target.schema),
            quoted(&target.object)
        )
    }

    fn rls_create_tables(&mut self) -> SqlResult<()> {
        for text in [
            CREATE_SCHEMA,
            CREATE_TABLE,
            CREATE_DYNAMIC_TABLE,
            CREATE_OPTIONS_TABLE,
            CREATE_GROUPS_TABLE,
            CREATE_CONTEXTS_TABLE,
        ] {
            self.rls_sql(text)?;
        }
        Ok(())
    }

    /// The condition under which the policies of `group` apply to a session: one of the table's
    /// driving contexts names the group, or none of them is set. `None` when they always apply.
    fn rls_group_applies(
        &mut self,
        target: &PolicyTarget,
        group: &str,
    ) -> SqlResult<Option<String>> {
        if group == DEFAULT_GROUP {
            return Ok(None);
        }
        let contexts: Vec<String> = self
            .rls_sql(&format!(
                "SELECT namespace, attribute FROM {CONTEXTS_TABLE} WHERE {} ORDER BY 1, 2",
                Self::rls_object_key(target)
            ))?
            .rows
            .iter()
            .filter_map(|row| {
                let namespace = row.first().and_then(text_of)?;
                let attribute = row.get(1).and_then(text_of)?;
                Some(format!(
                    "SYS_CONTEXT({}, {})",
                    quoted(&namespace),
                    quoted(&attribute)
                ))
            })
            .collect();
        if contexts.is_empty() {
            return Ok(None);
        }
        let named: Vec<String> = contexts
            .iter()
            .map(|context| format!("UPPER({context}) = {}", quoted(group)))
            .collect();
        let unset: Vec<String> = contexts
            .iter()
            .map(|context| format!("{context} IS NULL"))
            .collect();
        Ok(Some(crate::row_security::oracle_condition(&format!(
            "{} OR ({})",
            named.join(" OR "),
            unset.join(" AND ")
        ))))
    }

    /// The table a policy is on. A policy made without a schema keeps its maker's name there, so
    /// that name is only used when it holds the table.
    fn rls_table(&mut self, target: &PolicyTarget) -> SqlResult<String> {
        let object = identifier(&swap_uniform_case(&target.object));
        if target.schema.eq_ignore_ascii_case(&self.rls_user()) {
            return Ok(object);
        }
        let in_schema = format!(
            "{}.{object}",
            identifier(&swap_uniform_case(&target.schema))
        );
        let found = self.rls_sql(&format!(
            "SELECT to_regclass({}) IS NOT NULL",
            quoted(&in_schema)
        ))?;
        let holds_it = found
            .rows
            .first()
            .and_then(|row| row.first())
            .is_some_and(|value| truth(value, false));
        Ok(if holds_it { in_schema } else { object })
    }

    fn rls_key(target: &PolicyTarget) -> String {
        format!(
            "object_schema = {} AND object_name = {} AND policy_name = {}",
            quoted(&target.schema),
            quoted(&target.object),
            quoted(&target.policy)
        )
    }

    fn rls_stored(&mut self, target: &PolicyTarget) -> SqlResult<Option<StoredPolicy>> {
        let result = self.rls_sql(&format!(
            "SELECT statement_types, update_check, predicate FROM {POLICIES_TABLE} WHERE {}",
            Self::rls_key(target)
        ))?;
        let Some(row) = result.rows.first() else {
            return Ok(None);
        };
        let kinds = GuardedStatement::list(row.first().and_then(text_of).as_deref())?;
        let update_check = row.get(1).is_some_and(|value| truth(value, false));
        let predicate = row.get(2).and_then(text_of);
        let options = self
            .rls_sql(&format!(
                "SELECT policy_group, relevant_columns, hides_values, policy_function FROM {OPTIONS_TABLE} WHERE {}",
                Self::rls_key(target)
            ))?
            .rows
            .first()
            .map(|row| PolicyOptions {
                group: row.first().and_then(text_of).unwrap_or_else(|| DEFAULT_GROUP.to_owned()),
                columns: listed_columns(&row.get(1).and_then(text_of).unwrap_or_default()),
                hides_values: row.get(2).is_some_and(|value| truth(value, false)),
                function: row.get(3).and_then(text_of).unwrap_or_default(),
            })
            .unwrap_or_else(|| PolicyOptions {
                group: DEFAULT_GROUP.to_owned(),
                columns: Vec::new(),
                hides_values: false,
                function: String::new(),
            });
        let dynamic = !self
            .rls_sql(&format!(
                "SELECT 1 FROM {} WHERE {}",
                crate::row_security::DYNAMIC_POLICIES_TABLE,
                Self::rls_key(target)
            ))?
            .rows
            .is_empty();
        Ok(Some(StoredPolicy {
            options,
            kinds,
            update_check,
            predicate,
            dynamic,
        }))
    }

    fn rls_install(&mut self, target: &PolicyTarget, stored: &StoredPolicy) -> SqlResult<()> {
        let table = self.rls_table(target)?;
        let condition = if stored.dynamic {
            crate::row_security::oracle_dynamic_condition(
                &target.schema,
                &target.object,
                &target.policy,
            )
        } else {
            stored
                .predicate
                .as_deref()
                .map_or_else(|| "true".to_owned(), crate::row_security::oracle_condition)
        };
        let condition = match self.rls_group_applies(target, &stored.options.group)? {
            Some(applies) => format!("CASE WHEN {applies} THEN ({condition}) ELSE true END"),
            None => condition,
        };
        let columns: Vec<String> = stored
            .options
            .columns
            .iter()
            .map(|column| identifier(&swap_uniform_case(column)))
            .collect();
        let base = identifier(BASE_POLICY);
        for text in [
            format!("ALTER TABLE {table} ENABLE ROW LEVEL SECURITY"),
            format!("ALTER TABLE {table} FORCE ROW LEVEL SECURITY"),
            format!("DROP POLICY IF EXISTS {base} ON {table}"),
            format!("CREATE POLICY {base} ON {table} AS PERMISSIVE USING (true) WITH CHECK (true)"),
        ] {
            self.rls_sql(&text)?;
        }
        let new_rows = if stored.update_check {
            condition.as_str()
        } else {
            "true"
        };
        for kind in &stored.kinds {
            let clause = match kind {
                GuardedStatement::Select | GuardedStatement::Delete => {
                    format!("USING ({condition})")
                }
                GuardedStatement::Update => format!("USING ({condition}) WITH CHECK ({new_rows})"),
                GuardedStatement::Insert if stored.update_check => {
                    format!("WITH CHECK ({condition})")
                }
                GuardedStatement::Insert => continue,
            };
            let about = match (columns.is_empty(), stored.options.hides_values) {
                (true, _) => String::new(),
                (false, true) if *kind == GuardedStatement::Select => {
                    format!(" HIDING ({})", columns.join(", "))
                }
                (false, _) => format!(" WHEN READING ({})", columns.join(", ")),
            };
            let row_policy = row_policy_name(&target.policy, *kind);
            self.rls_sql(&format!("DROP POLICY IF EXISTS {row_policy} ON {table}"))?;
            self.rls_sql(&format!(
                "CREATE POLICY {row_policy} ON {table} AS RESTRICTIVE FOR {} {clause}{about}",
                kind.keyword().to_ascii_uppercase()
            ))?;
        }
        Ok(())
    }

    fn rls_uninstall(&mut self, target: &PolicyTarget) -> SqlResult<()> {
        let table = self.rls_table(target)?;
        for kind in GuardedStatement::ALL {
            let row_policy = row_policy_name(&target.policy, kind);
            self.rls_sql(&format!("DROP POLICY IF EXISTS {row_policy} ON {table}"))?;
        }
        Ok(())
    }

    fn rls_add_policy(&mut self, bound: &[(String, String)]) -> SqlResult<()> {
        self.rls_create_tables()?;
        let target = self.rls_target(bound)?;
        let group = self.rls_group(bound)?;
        if group != DEFAULT_GROUP && !self.rls_has_group(&target, &group)? {
            return Err(rls_error(
                GROUP_MISSING,
                format!("policy group {group} does not exist"),
            ));
        }
        if self.rls_stored(&target)?.is_some() {
            return Err(rls_error(POLICY_EXISTS, "policy already exists".to_owned()));
        }
        let policy_type = bound
            .iter()
            .find(|(name, _)| name == "policy_type")
            .map(|(_, raw)| policy_type_name(raw))
            .filter(|name| name != "NULL");
        let static_policy = truth(&self.rls_value(bound, "static_policy")?, false);
        let dynamic = match policy_type.as_deref() {
            Some(name) if STATIC_POLICY_TYPES.contains(&name) => false,
            Some(name) if DYNAMIC_POLICY_TYPES.contains(&name) => true,
            None => !static_policy,
            Some(other) => return Err(invalid_input("policy_type", other)),
        };
        let relevant = text_of(&self.rls_value(bound, "sec_relevant_cols")?).unwrap_or_default();
        let hides_values = match bound
            .iter()
            .find(|(name, _)| name == "sec_relevant_cols_opt")
        {
            None => false,
            Some((_, raw)) => match policy_type_name(raw).as_str() {
                "ALL_ROWS" | "1" => true,
                "NULL" | "" => false,
                other => return Err(invalid_input("sec_relevant_cols_opt", other)),
            },
        };
        let function = text_of(&self.rls_value(bound, "policy_function")?)
            .ok_or_else(|| invalid_input("policy_function", "NULL"))?;
        let function = match text_of(&self.rls_value(bound, "function_schema")?) {
            Some(schema) => format!(
                "{}.{}",
                oracle_reference(&schema),
                oracle_reference(&function)
            ),
            None => oracle_reference(&function),
        };
        let kinds =
            GuardedStatement::list(text_of(&self.rls_value(bound, "statement_types")?).as_deref())?;
        let update_check = truth(&self.rls_value(bound, "update_check")?, false);
        let enabled = truth(&self.rls_value(bound, "enable")?, true);
        let predicate = if dynamic {
            None
        } else {
            text_of(&self.text_value(&format!(
                "{function}({}, {})",
                quoted(&target.schema),
                quoted(&target.object)
            ))?)
            .filter(|predicate| !predicate.trim().is_empty())
        };
        if let Some(predicate) = &predicate {
            let tokens = crate::lexer::tokenize_in(predicate, Dialect::Oracle)?;
            let mut parser = crate::parser::Parser::new(predicate, &tokens)
                .with_context(crate::parser::Parameters::Absent, &self.settings)
                .in_dialect(Dialect::Oracle);
            parser.expression().map_err(|error| {
                rls_error(
                    PREDICATE_ERROR,
                    format!("policy predicate has error: {}", error.message()),
                )
            })?;
            if !parser.at_end() {
                return Err(rls_error(
                    PREDICATE_ERROR,
                    "policy predicate has error".to_owned(),
                ));
            }
        }
        let options = PolicyOptions {
            group,
            columns: listed_columns(&relevant),
            hides_values,
            function: function.clone(),
        };
        if hides_values && kinds.iter().any(|kind| *kind != GuardedStatement::Select) {
            return Err(rls_error(
                INVALID_INPUT,
                "sec_relevant_cols_opt ALL_ROWS applies to SELECT statements only".to_owned(),
            ));
        }
        self.rls_sql(&format!(
            "INSERT INTO {OPTIONS_TABLE} VALUES ({}, {}, {}, {}, {}, {hides_values}, {})",
            quoted(&target.schema),
            quoted(&target.object),
            quoted(&target.policy),
            quoted(&options.group),
            quoted(&options.columns.join(",")),
            quoted(&options.function)
        ))?;
        self.rls_sql(&format!(
            "INSERT INTO {POLICIES_TABLE} VALUES ({}, {}, {}, {}, {update_check}, {enabled}, {})",
            quoted(&target.schema),
            quoted(&target.object),
            quoted(&target.policy),
            quoted(&GuardedStatement::joined(&kinds)),
            predicate
                .as_deref()
                .map_or_else(|| "NULL".to_owned(), quoted)
        ))?;
        if dynamic {
            self.rls_sql(&format!(
                "INSERT INTO {} VALUES ({}, {}, {}, {})",
                crate::row_security::DYNAMIC_POLICIES_TABLE,
                quoted(&target.schema),
                quoted(&target.object),
                quoted(&target.policy),
                quoted(&function)
            ))?;
            crate::row_security::dynamic_policy_added();
        }
        if enabled {
            let stored = StoredPolicy {
                options,
                kinds,
                update_check,
                predicate,
                dynamic,
            };
            self.rls_install(&target, &stored)?;
        }
        Ok(())
    }

    fn rls_drop_policy(&mut self, bound: &[(String, String)]) -> SqlResult<()> {
        let target = self.rls_target(bound)?;
        self.rls_create_tables()?;
        if self.rls_stored(&target)?.is_none() {
            return Err(rls_error(
                POLICY_MISSING,
                "policy does not exist".to_owned(),
            ));
        }
        self.rls_uninstall(&target)?;
        self.rls_sql(&format!(
            "DELETE FROM {POLICIES_TABLE} WHERE {}",
            Self::rls_key(&target)
        ))?;
        self.rls_sql(&format!(
            "DELETE FROM {OPTIONS_TABLE} WHERE {}",
            Self::rls_key(&target)
        ))?;
        self.rls_sql(&format!(
            "DELETE FROM {} WHERE {}",
            crate::row_security::DYNAMIC_POLICIES_TABLE,
            Self::rls_key(&target)
        ))?;
        Ok(())
    }

    fn rls_enable_policy(&mut self, bound: &[(String, String)], enables: bool) -> SqlResult<()> {
        let target = self.rls_target(bound)?;
        let enable = truth(&self.rls_value(bound, "enable")?, enables);
        self.rls_create_tables()?;
        let Some(stored) = self.rls_stored(&target)? else {
            return Err(rls_error(
                POLICY_MISSING,
                "policy does not exist".to_owned(),
            ));
        };
        self.rls_sql(&format!(
            "UPDATE {POLICIES_TABLE} SET enabled = {enable} WHERE {}",
            Self::rls_key(&target)
        ))?;
        if stored.dynamic {
            crate::row_security::dynamic_policy_added();
        }
        if enable {
            self.rls_install(&target, &stored)
        } else {
            self.rls_uninstall(&target)
        }
    }

    fn rls_has_group(&mut self, target: &PolicyTarget, group: &str) -> SqlResult<bool> {
        Ok(!self
            .rls_sql(&format!(
                "SELECT 1 FROM {GROUPS_TABLE} WHERE {} AND policy_group = {}",
                Self::rls_object_key(target),
                quoted(group)
            ))?
            .rows
            .is_empty())
    }

    fn rls_change_group(&mut self, bound: &[(String, String)], creates: bool) -> SqlResult<()> {
        self.rls_create_tables()?;
        let target = self.rls_object(bound)?;
        let group = self.rls_group(bound)?;
        let exists = group == DEFAULT_GROUP || self.rls_has_group(&target, &group)?;
        if creates {
            if exists {
                return Err(rls_error(
                    POLICY_EXISTS,
                    format!("policy group {group} already exists"),
                ));
            }
            return self
                .rls_sql(&format!(
                    "INSERT INTO {GROUPS_TABLE} VALUES ({}, {}, {})",
                    quoted(&target.schema),
                    quoted(&target.object),
                    quoted(&group)
                ))
                .map(drop);
        }
        let is_used = !self
            .rls_sql(&format!(
                "SELECT 1 FROM {OPTIONS_TABLE} WHERE {} AND policy_group = {}",
                Self::rls_object_key(&target),
                quoted(&group)
            ))?
            .rows
            .is_empty();
        if !exists || is_used || group == DEFAULT_GROUP {
            return Err(rls_error(
                GROUP_MISSING,
                format!("policy group {group} does not exist or still has policies"),
            ));
        }
        self.rls_sql(&format!(
            "DELETE FROM {GROUPS_TABLE} WHERE {} AND policy_group = {}",
            Self::rls_object_key(&target),
            quoted(&group)
        ))
        .map(drop)
    }

    fn rls_change_context(&mut self, bound: &[(String, String)], adds: bool) -> SqlResult<()> {
        self.rls_create_tables()?;
        let target = self.rls_object(bound)?;
        let mut part = |name: &str| -> SqlResult<String> {
            text_of(&self.rls_value(bound, name)?)
                .map(|text| text.to_uppercase())
                .ok_or_else(|| invalid_input(name, "NULL"))
        };
        let (namespace, attribute) = (part("namespace")?, part("attribute")?);
        self.rls_sql(&format!(
            "DELETE FROM {CONTEXTS_TABLE} WHERE {} AND namespace = {} AND attribute = {}",
            Self::rls_object_key(&target),
            quoted(&namespace),
            quoted(&attribute)
        ))?;
        if adds {
            self.rls_sql(&format!(
                "INSERT INTO {CONTEXTS_TABLE} VALUES ({}, {}, {}, {})",
                quoted(&target.schema),
                quoted(&target.object),
                quoted(&namespace),
                quoted(&attribute)
            ))?;
        }
        self.rls_reinstall(&target)
    }

    /// Writes the row policies of every enabled policy of a table again, after its driving
    /// contexts changed.
    fn rls_reinstall(&mut self, object: &PolicyTarget) -> SqlResult<()> {
        let names: Vec<String> = self
            .rls_sql(&format!(
                "SELECT policy_name FROM {POLICIES_TABLE} WHERE {} AND enabled ORDER BY 1",
                Self::rls_object_key(object)
            ))?
            .rows
            .iter()
            .filter_map(|row| row.first().and_then(text_of))
            .collect();
        for policy in names {
            let target = PolicyTarget {
                schema: object.schema.clone(),
                object: object.object.clone(),
                policy,
            };
            if let Some(stored) = self.rls_stored(&target)? {
                self.rls_install(&target, &stored)?;
            }
        }
        Ok(())
    }

    /// Asks the function of a static policy for its predicate again; the others ask it for every
    /// statement anyway.
    fn rls_refresh(&mut self, bound: &[(String, String)]) -> SqlResult<()> {
        self.rls_create_tables()?;
        let target = self.rls_target(bound)?;
        let Some(mut stored) = self.rls_stored(&target)? else {
            return Err(rls_error(
                POLICY_MISSING,
                "policy does not exist".to_owned(),
            ));
        };
        if stored.dynamic || stored.options.function.is_empty() {
            return Ok(());
        }
        stored.predicate = text_of(&self.text_value(&format!(
            "{}({}, {})",
            stored.options.function,
            quoted(&target.schema),
            quoted(&target.object)
        ))?)
        .filter(|predicate| !predicate.trim().is_empty());
        let predicate = stored
            .predicate
            .as_deref()
            .map_or_else(|| "NULL".to_owned(), quoted);
        let enabled = self.rls_sql(&format!(
            "UPDATE {POLICIES_TABLE} SET predicate = {predicate} WHERE {} RETURNING enabled",
            Self::rls_key(&target)
        ))?;
        let is_enabled = enabled
            .rows
            .first()
            .and_then(|row| row.first())
            .is_some_and(|value| truth(value, false));
        match is_enabled {
            true => self.rls_install(&target, &stored),
            false => Ok(()),
        }
    }

    pub(super) fn dbms_rls_call(&mut self, text: &str) -> SqlResult<Option<Flow>> {
        let Some(call) = RlsCall::of(text, PACKAGE) else {
            return Ok(None);
        };
        let names: &[&str] = match call.member.as_str() {
            "add_policy" => &ADD_POLICY,
            "drop_policy" | "refresh_policy" => &DROP_POLICY,
            "enable_policy" => &ENABLE_POLICY,
            "alter_policy" => &ALTER_POLICY,
            "add_grouped_policy" => &ADD_GROUPED_POLICY,
            "drop_grouped_policy" | "disable_grouped_policy" | "refresh_grouped_policy" => {
                &GROUPED_POLICY
            }
            "enable_grouped_policy" => &ENABLE_GROUPED_POLICY,
            "alter_grouped_policy" => &ALTER_GROUPED_POLICY,
            "create_policy_group" | "delete_policy_group" => &POLICY_GROUP,
            "add_policy_context" | "drop_policy_context" => &POLICY_CONTEXT,
            other => {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_FUNCTION,
                    format!(
                        "PLS-00302: component '{}' must be declared",
                        other.to_ascii_uppercase()
                    ),
                ));
            }
        };
        let bound = Self::rls_bound(&call.arguments, names, &call.member)?;
        match call.member.as_str() {
            "add_policy" | "add_grouped_policy" => self.rls_add_policy(&bound)?,
            "drop_policy" | "drop_grouped_policy" => self.rls_drop_policy(&bound)?,
            "refresh_policy" | "refresh_grouped_policy" => self.rls_refresh(&bound)?,
            "create_policy_group" => self.rls_change_group(&bound, true)?,
            "delete_policy_group" => self.rls_change_group(&bound, false)?,
            "add_policy_context" => self.rls_change_context(&bound, true)?,
            "drop_policy_context" => self.rls_change_context(&bound, false)?,
            "alter_policy" | "alter_grouped_policy" => {
                let target = self.rls_target(&bound)?;
                self.rls_create_tables()?;
                if self.rls_stored(&target)?.is_none() {
                    return Err(rls_error(
                        POLICY_MISSING,
                        "policy does not exist".to_owned(),
                    ));
                }
            }
            "disable_grouped_policy" => self.rls_enable_policy(&bound, false)?,
            _ => self.rls_enable_policy(&bound, true)?,
        }
        Ok(Some(Flow::Next))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy_call(text: &str) -> Option<RlsCall> {
        RlsCall::of(text, PACKAGE)
    }

    #[test]
    fn statement_types_default_to_every_guarded_statement() {
        assert_eq!(
            GuardedStatement::list(None).unwrap(),
            GuardedStatement::ALL.to_vec()
        );
        assert_eq!(
            GuardedStatement::list(Some("select, INDEX, Update, select")).unwrap(),
            vec![GuardedStatement::Select, GuardedStatement::Update]
        );
        assert!(GuardedStatement::list(Some("merge")).is_err());
    }

    #[test]
    fn policy_types_lose_their_package_prefix() {
        assert_eq!(policy_type_name("DBMS_RLS.STATIC"), "STATIC");
        assert_eq!(
            policy_type_name("sys.dbms_rls.shared_static"),
            "SHARED_STATIC"
        );
        assert_eq!(
            policy_type_name("dbms_rls.context_sensitive"),
            "CONTEXT_SENSITIVE"
        );
    }

    #[test]
    fn rls_calls_name_the_package() {
        let call = policy_call("CALL sys.dbms_rls.add_policy(object_name => 'T')").unwrap();
        assert_eq!(call.member, "add_policy");
        assert!(policy_call("CALL dbms_scheduler.run_job('x')").is_none());
    }
}
