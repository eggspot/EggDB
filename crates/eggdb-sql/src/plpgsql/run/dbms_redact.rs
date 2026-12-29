use super::dbms_rls::RlsCall;
use super::{Flow, Run};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::swap_uniform_case;
use crate::redaction::{self, FUNCTION_TYPES, RedactedColumn, Redaction, RedactionPolicy};
use crate::types::Value;

const PACKAGE: &str = "dbms_redact";
const ADD_POLICY: [&str; 15] = [
    "object_schema",
    "object_name",
    "policy_name",
    "column_name",
    "function_type",
    "function_parameters",
    "expression",
    "enable",
    "regexp_pattern",
    "regexp_replace_string",
    "regexp_position",
    "regexp_occurrence",
    "regexp_match_parameter",
    "policy_description",
    "column_description",
];
const ALTER_POLICY: [&str; 15] = [
    "object_schema",
    "object_name",
    "policy_name",
    "action",
    "column_name",
    "function_type",
    "function_parameters",
    "expression",
    "regexp_pattern",
    "regexp_replace_string",
    "regexp_position",
    "regexp_occurrence",
    "regexp_match_parameter",
    "policy_description",
    "column_description",
];
const NAME_POLICY: [&str; 3] = ["object_schema", "object_name", "policy_name"];
const FULL_VALUES: [&str; 13] = [
    "number_val",
    "binfloat_val",
    "bindouble_val",
    "char_val",
    "varchar_val",
    "nchar_val",
    "nvarchar_val",
    "date_val",
    "ts_val",
    "tswtz_val",
    "blob_val",
    "clob_val",
    "nclob_val",
];
const ACTIONS: [(&str, i64); 7] = [
    ("ADD_COLUMN", 1),
    ("DROP_COLUMN", 2),
    ("MODIFY_EXPRESSION", 3),
    ("MODIFY_COLUMN", 4),
    ("SET_POLICY_DESCRIPTION", 5),
    ("SET_COLUMN_DESCRIPTION", 6),
    ("MODIFY_POLICY", 7),
];

type Bound = [(String, String)];

fn redaction_error(code: u16, message: impl Into<String>) -> SqlError {
    SqlError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        format!("ORA-{code:05}: {}", message.into()),
    )
    .with_oracle_code(code)
}

fn missing_policy(name: &str) -> SqlError {
    redaction_error(
        28068,
        format!("the object does not have a data redaction policy named {name}"),
    )
}

/// The code of a package constant (`DBMS_REDACT.PARTIAL`) or of the number it stands for.
fn constant(raw: &str, known: &[(&str, i64)]) -> Option<i64> {
    let upper = raw.trim().to_ascii_uppercase().replace([' ', '"'], "");
    let name = upper.rsplit('.').next().unwrap_or_default();
    known
        .iter()
        .find(|(constant, code)| *constant == name || code.to_string() == upper)
        .map(|(_, code)| *code)
}

impl Run<'_> {
    fn redaction_text(&mut self, bound: &Bound, name: &str) -> SqlResult<Option<String>> {
        Ok(match self.rls_value(bound, name)? {
            Value::Null => None,
            other => other.to_text(),
        })
    }

    fn redaction_target(&mut self, bound: &Bound) -> SqlResult<(String, String)> {
        let object = self
            .redaction_text(bound, "object_name")?
            .ok_or_else(|| redaction_error(28061, "the object name is missing"))?;
        let object = swap_uniform_case(&object.to_uppercase());
        let schema = self.redaction_text(bound, "object_schema")?;
        let user = self.settings.current_user();
        let written = match schema {
            Some(schema) if !schema.eq_ignore_ascii_case(&user) => {
                crate::schemas::written_qualified(
                    &swap_uniform_case(&schema.to_uppercase()),
                    &object,
                )
            }
            _ => object.clone(),
        };
        let reader = self.writer.get();
        let mut table = crate::schemas::resolve_relation(&*reader, &written)?;
        if reader.get(&crate::encoding::table_key(&table))?.is_none() {
            table = crate::schemas::resolve_relation(&*reader, &object)?;
        }
        if reader.get(&crate::encoding::table_key(&table))?.is_none() {
            return Err(redaction_error(942, "table or view does not exist"));
        }
        let policy = self
            .redaction_text(bound, "policy_name")?
            .ok_or_else(|| redaction_error(28062, "the policy name is missing"))?;
        Ok((table, policy.to_uppercase()))
    }

    fn redacted_column(&mut self, bound: &Bound, table: &str) -> SqlResult<RedactedColumn> {
        let written = self
            .redaction_text(bound, "column_name")?
            .ok_or_else(|| redaction_error(28063, "the column name is missing"))?;
        let name = self.table_column(table, &written)?;
        let kinds: Vec<(&str, i64)> = FUNCTION_TYPES
            .iter()
            .map(|(name, code, _)| (*name, *code))
            .collect();
        let raw = bound
            .iter()
            .find(|(name, _)| name == "function_type")
            .map_or("FULL", |(_, raw)| raw.as_str());
        let code = constant(raw, &kinds)
            .ok_or_else(|| redaction_error(28076, format!("invalid function type {raw}")))?;
        let redaction = match code {
            0 => Redaction::None,
            1 => Redaction::Full(redaction::full_values(&*self.writer.get())?),
            2 => Redaction::Partial(
                self.redaction_text(bound, "function_parameters")?
                    .ok_or_else(|| {
                        redaction_error(28077, "partial redaction needs function_parameters")
                    })?,
            ),
            4 => Redaction::Random,
            5 => {
                let number = |value: Value, default: i64| match value {
                    Value::Null => default,
                    other => other
                        .to_text()
                        .and_then(|text| text.parse().ok())
                        .unwrap_or(default),
                };
                Redaction::Regexp {
                    pattern: self
                        .redaction_text(bound, "regexp_pattern")?
                        .ok_or_else(|| {
                            redaction_error(
                                28087,
                                "regular expression redaction needs regexp_pattern",
                            )
                        })?,
                    replacement: self
                        .redaction_text(bound, "regexp_replace_string")?
                        .unwrap_or_default(),
                    position: number(self.rls_value(bound, "regexp_position")?, 1),
                    occurrence: number(self.rls_value(bound, "regexp_occurrence")?, 0),
                    options: self
                        .redaction_text(bound, "regexp_match_parameter")?
                        .unwrap_or_default(),
                }
            }
            _ => Redaction::Nullify,
        };
        Ok(RedactedColumn {
            name,
            redaction,
            description: self
                .redaction_text(bound, "column_description")?
                .unwrap_or_default(),
        })
    }

    fn table_column(&mut self, table: &str, written: &str) -> SqlResult<String> {
        crate::roles::relation_columns(&*self.writer.get(), table)?
            .unwrap_or_default()
            .into_iter()
            .find(|column| column.eq_ignore_ascii_case(written.trim_matches('"')))
            .ok_or_else(|| redaction_error(28073, format!("the column {written} does not exist")))
    }

    fn redaction_expression(&mut self, bound: &Bound) -> SqlResult<String> {
        let expression = self
            .redaction_text(bound, "expression")?
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| redaction_error(28092, "the policy expression is missing"))?;
        let tokens = crate::lexer::tokenize_in(&expression, crate::dialect::Dialect::Oracle)?;
        let mut parser = crate::parser::Parser::new(&expression, &tokens)
            .with_context(crate::parser::Parameters::Absent, &self.settings)
            .in_dialect(crate::dialect::Dialect::Oracle);
        parser.expression().map_err(|error| {
            redaction_error(
                28094,
                format!("the policy expression has an error: {}", error.message()),
            )
        })?;
        match parser.at_end() {
            true => Ok(expression),
            false => Err(redaction_error(28094, "the policy expression has an error")),
        }
    }

    fn redaction_policy(&mut self, bound: &Bound) -> SqlResult<RedactionPolicy> {
        let (table, name) = self.redaction_target(bound)?;
        redaction::policy_of(&*self.writer.get(), &table)?
            .filter(|policy| policy.name == name)
            .ok_or_else(|| missing_policy(&name))
    }

    fn add_redaction_policy(&mut self, bound: &Bound) -> SqlResult<()> {
        let (table, name) = self.redaction_target(bound)?;
        if redaction::policy_of(&*self.writer.get(), &table)?.is_some() {
            return Err(redaction_error(
                28069,
                "a data redaction policy already exists on this object",
            ));
        }
        let columns = match self.redaction_text(bound, "column_name")? {
            Some(_) => vec![self.redacted_column(bound, &table)?],
            None => Vec::new(),
        };
        let policy = RedactionPolicy {
            expression: self.redaction_expression(bound)?,
            enabled: !matches!(self.rls_value(bound, "enable")?, Value::Boolean(false)),
            description: self
                .redaction_text(bound, "policy_description")?
                .unwrap_or_default(),
            table,
            name,
            columns,
        };
        redaction::save(self.writer.get(), &policy)
    }

    fn alter_redaction_policy(&mut self, bound: &Bound) -> SqlResult<()> {
        let mut policy = self.redaction_policy(bound)?;
        let raw = bound
            .iter()
            .find(|(name, _)| name == "action")
            .map_or("ADD_COLUMN", |(_, raw)| raw.as_str());
        let action = constant(raw, &ACTIONS)
            .ok_or_else(|| redaction_error(28080, format!("invalid action {raw}")))?;
        match action {
            1 | 4 => {
                let column = self.redacted_column(bound, &policy.table)?;
                let known = policy
                    .columns
                    .iter()
                    .position(|known| known.name == column.name);
                match (known, action) {
                    (Some(_), 1) => {
                        return Err(redaction_error(
                            28082,
                            format!("the column {} is already redacted", column.name),
                        ));
                    }
                    (Some(at), _) => {
                        if let Some(known) = policy.columns.get_mut(at) {
                            *known = column;
                        }
                    }
                    (None, 1) => policy.columns.push(column),
                    (None, _) => return Err(self.not_redacted(&column.name)),
                }
            }
            2 | 6 => {
                let written = self
                    .redaction_text(bound, "column_name")?
                    .unwrap_or_default();
                let name = self.table_column(&policy.table, &written)?;
                let Some(at) = policy.columns.iter().position(|known| known.name == name) else {
                    return Err(self.not_redacted(&name));
                };
                if action == 2 {
                    policy.columns.remove(at);
                } else {
                    let description = self.redaction_text(bound, "column_description")?;
                    if let Some(known) = policy.columns.get_mut(at) {
                        known.description = description.unwrap_or_default();
                    }
                }
            }
            5 => {
                policy.description = self
                    .redaction_text(bound, "policy_description")?
                    .unwrap_or_default();
            }
            _ => policy.expression = self.redaction_expression(bound)?,
        }
        redaction::save(self.writer.get(), &policy)
    }

    fn not_redacted(&self, column: &str) -> SqlError {
        redaction_error(28083, format!("the column {column} is not redacted"))
    }

    fn update_full_values(&mut self, bound: &Bound) -> SqlResult<()> {
        let mut values = redaction::full_values(&*self.writer.get())?;
        for name in ["number_val", "binfloat_val", "bindouble_val"] {
            if let Some(number) = self.redaction_text(bound, name)? {
                values.number = number;
            }
        }
        for name in [
            "char_val",
            "varchar_val",
            "nchar_val",
            "nvarchar_val",
            "clob_val",
        ] {
            if let Some(text) = self.redaction_text(bound, name)? {
                values.text = text;
            }
        }
        for name in ["date_val", "ts_val", "tswtz_val"] {
            match self.rls_value(bound, name)? {
                Value::Timestamp(micros) | Value::TimestampTz(micros) => values.moment = micros,
                _ => {}
            }
        }
        redaction::set_full_values(self.writer.get(), &values)?;
        for mut policy in redaction::every_policy(&*self.writer.get())? {
            for column in &mut policy.columns {
                if let Redaction::Full(shown) = &mut column.redaction {
                    shown.clone_from(&values);
                }
            }
            redaction::save(self.writer.get(), &policy)?;
        }
        Ok(())
    }

    /// Runs a call of Oracle's `DBMS_REDACT`; `None` for another call. Only a superuser may
    /// change what others see.
    pub(super) fn dbms_redact_call(&mut self, text: &str) -> SqlResult<Option<Flow>> {
        let Some(call) = RlsCall::of(text, PACKAGE) else {
            return Ok(None);
        };
        if self.settings.checked_role.is_some() {
            return Err(SqlError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                "ORA-01031: insufficient privileges",
            )
            .with_oracle_code(1031));
        }
        let names: &[&str] = match call.member.as_str() {
            "add_policy" => &ADD_POLICY,
            "alter_policy" => &ALTER_POLICY,
            "drop_policy" | "enable_policy" | "disable_policy" => &NAME_POLICY,
            "update_full_redaction_values" => &FULL_VALUES,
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
            "add_policy" => self.add_redaction_policy(&bound)?,
            "alter_policy" => self.alter_redaction_policy(&bound)?,
            "drop_policy" => {
                let policy = self.redaction_policy(&bound)?;
                redaction::drop_policy(self.writer.get(), &policy.table)?;
            }
            "enable_policy" | "disable_policy" => {
                let mut policy = self.redaction_policy(&bound)?;
                policy.enabled = call.member == "enable_policy";
                redaction::save(self.writer.get(), &policy)?;
            }
            _ => self.update_full_values(&bound)?,
        }
        Ok(Some(Flow::Next))
    }
}
