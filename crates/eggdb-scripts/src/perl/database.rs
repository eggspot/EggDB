//! What a function written in Perl asks of the database: `spi_*`, `elog`, `quote_*` and the rest.

use super::functions::is_number;
use super::run::{Given, Interpreter, Run, Want};
use super::tree::Expr;
use super::value::{Scalar, Slot, Target};
use super::{data_of, one};
use crate::{Data, HostError, QueryAnswer, QueryRequest, Severity, quote_ident, quote_literal};
use std::collections::{BTreeMap, VecDeque};

/// `SPI_OK_SELECT` and its like.
fn status(answer: &QueryAnswer) -> String {
    let word = match answer.command.as_str() {
        word @ ("SELECT" | "INSERT" | "UPDATE" | "DELETE" | "MERGE") => word,
        _ => return "SPI_OK_UTILITY".to_owned(),
    };
    let returns = if word != "SELECT" && answer.columns.is_some() { "_RETURNING" } else { "" };
    format!("SPI_OK_{word}{returns}")
}

fn severity(level: &str) -> Option<Severity> {
    Some(match level {
        "DEBUG" => Severity::Debug,
        "LOG" => Severity::Log,
        "INFO" => Severity::Info,
        "NOTICE" => Severity::Notice,
        "WARNING" => Severity::Warning,
        _ => return None,
    })
}

impl Interpreter<'_> {
    pub(super) fn database_function(&mut self, name: &str, arguments: &[Expr], _wants: Want) -> Run<Given> {
        let values: Vec<Scalar> = self.values_of(arguments)?.iter().map(Slot::get).collect();
        let first = values.first().cloned().unwrap_or_default();
        let second = values.get(1).cloned().unwrap_or_default();
        one(match name {
            "quote_literal" if first.is_undef() => Scalar::Undef,
            "quote_nullable" if first.is_undef() => Scalar::text("NULL"),
            "quote_literal" | "quote_nullable" => Scalar::text(quote_literal(&first.to_text())),
            "quote_ident" => Scalar::text(quote_ident(&first.to_text())),
            "decode_bytea" => self.decoded_bytes(&first),
            "encode_bytea" => self.encoded_bytes(&first),
            "encode_array_literal" => Scalar::text(self.array_literal(&first, false, 0)?),
            "encode_array_constructor" => Scalar::text(self.array_literal(&first, true, 0)?),
            "encode_typed_literal" => return self.typed_literal(&first, &second.to_text()),
            "return_next" => {
                self.return_next(&first)?;
                Scalar::Undef
            }
            "elog" => return self.elog(&first.to_text(), &second.to_text()),
            "spi_exec_query" => {
                let limit = if is_number(&second.to_text()) { u64::try_from(second.to_integer()).ok().filter(|limit| *limit > 0) } else { None };
                let answer = self.run_query(&first.to_text(), &[], &[], limit)?;
                self.result_of(answer)?
            }
            "spi_query" => {
                let answer = self.run_query(&first.to_text(), &[], &[], None)?;
                self.opened(answer)?
            }
            "spi_prepare" => {
                let types = values.iter().skip(1).map(Scalar::to_text).collect();
                let sql = first.to_text();
                if let Err(error) = self.host.check_query(&sql) {
                    return self.host_fault(error);
                }
                self.made_names += 1;
                let plan = format!("plan {}", self.made_names);
                self.plans.insert(plan.clone(), (sql, types));
                Scalar::text(plan)
            }
            "spi_exec_prepared" | "spi_query_prepared" => return self.run_plan(name, &values),
            "spi_freeplan" => {
                if self.plans.remove(&first.to_text()).is_none() {
                    return self.die(format!("{name}: Invalid prepared query passed"));
                }
                Scalar::Undef
            }
            "spi_fetchrow" => {
                let cursor = first.to_text();
                let row = self.cursors.get_mut(&cursor).and_then(VecDeque::pop_front);
                if row.is_none() {
                    self.cursors.remove(&cursor);
                }
                row.unwrap_or_default()
            }
            "spi_cursor_close" => {
                self.cursors.remove(&first.to_text());
                Scalar::Undef
            }
            "spi_commit" | "spi_rollback" => {
                let message = "invalid transaction termination".to_owned();
                return self.host_fault(HostError { sqlstate: "2D000".to_owned(), message, ..HostError::default() });
            }
            _ => return self.die(format!("Undefined subroutine &main::{name} called")),
        })
    }

    /// Runs one statement in a subtransaction, so that an `eval` around it leaves nothing behind.
    fn run_query(&mut self, sql: &str, arguments: &[Data], types: &[String], limit: Option<u64>) -> Run<QueryAnswer> {
        self.spend(16)?;
        if let Err(error) = self.host.begin_subtransaction() {
            return self.host_fault(error);
        }
        let answer = self.host.query(&QueryRequest { sql, arguments, types, limit });
        let ended = self.host.end_subtransaction(answer.is_ok());
        match answer.and_then(|answer| ended.map(|()| answer)) {
            Ok(answer) => Ok(answer),
            Err(error) => self.host_fault(error),
        }
    }

    fn rows_of(&mut self, answer: QueryAnswer) -> Run<Vec<Scalar>> {
        let columns = answer.columns.unwrap_or_default();
        let mut rows = Vec::with_capacity(answer.rows.len());
        for row in answer.rows {
            rows.push(self.row_reference(&columns, row)?);
        }
        Ok(rows)
    }

    fn result_of(&mut self, answer: QueryAnswer) -> Run<Scalar> {
        let mut entries = BTreeMap::new();
        entries.insert("status".into(), Slot::new(Scalar::text(status(&answer))));
        entries.insert("processed".into(), Slot::new(Scalar::Integer(i64::try_from(answer.processed).unwrap_or(i64::MAX))));
        if answer.columns.is_some() {
            let rows = self.rows_of(answer)?;
            let rows = self.array_reference(rows.into_iter().map(Slot::new).collect());
            entries.insert("rows".into(), Slot::new(rows));
        }
        Ok(self.hash_reference(entries))
    }

    fn opened(&mut self, answer: QueryAnswer) -> Run<Scalar> {
        if answer.columns.is_none() {
            return self.die(format!("cannot open {} query as cursor", answer.command));
        }
        let rows = self.rows_of(answer)?;
        self.made_names += 1;
        let cursor = format!("<unnamed portal {}>", self.made_names);
        self.cursors.insert(cursor.clone(), rows.into());
        Ok(Scalar::text(cursor))
    }

    fn run_plan(&mut self, name: &str, values: &[Scalar]) -> Run<Given> {
        let mut values = values.iter();
        let plan = values.next().map(Scalar::to_text).unwrap_or_default();
        let Some((sql, types)) = self.plans.get(&plan).cloned() else {
            return self.die(format!("{name}: Invalid prepared query passed"));
        };
        let mut limit = None;
        let mut rest: Vec<&Scalar> = values.collect();
        if name == "spi_exec_prepared" {
            if let Some(Scalar::Ref(Target::Hash(options))) = rest.first() {
                limit = options.get("limit").and_then(|slot| u64::try_from(slot.get().to_integer()).ok()).filter(|limit| *limit > 0);
                rest.remove(0);
            }
        }
        if rest.len() != types.len() {
            return self.die(format!("{name}: expected {} argument(s), {} passed", types.len(), rest.len()));
        }
        let mut arguments = Vec::with_capacity(rest.len());
        for value in rest {
            arguments.push(data_of(self, value, 0, false)?);
        }
        let answer = self.run_query(&sql, &arguments, &types, limit)?;
        one(if name == "spi_exec_prepared" { self.result_of(answer)? } else { self.opened(answer)? })
    }

    fn typed_literal(&mut self, value: &Scalar, type_name: &str) -> Run<Given> {
        if value.is_undef() {
            return one(Scalar::Undef);
        }
        let data = data_of(self, value, 0, false)?;
        let answer = self.run_query("SELECT CAST($1 AS text)", &[data], &[type_name.to_owned()], None)?;
        let text = answer.rows.into_iter().next().and_then(|row| row.into_iter().next()).unwrap_or_default();
        super::value_of(self, &text).map(Given::One)
    }

    fn elog(&mut self, level: &str, message: &str) -> Run<Given> {
        if level == "ERROR" {
            return self.die(message);
        }
        let Some(severity) = severity(level) else { return self.die(format!("unrecognized error level: {level}")) };
        self.message(severity, message);
        one(Scalar::Undef)
    }
}
