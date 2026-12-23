use super::{Parser, joined_dml};
use crate::ast::{FromClause, SelectItem, TableReference};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::TokenKind;
use crate::row_versions::{NEW_LABEL, OLD_LABEL, relabelled};

#[derive(Default)]
struct VersionNames {
    old: Option<String>,
    new: Option<String>,
}

/// The names the tables of `from` go by.
pub(super) fn labels_in(from: &FromClause) -> Vec<String> {
    std::iter::once(&from.first)
        .chain(from.joins.iter().map(|join| &join.table))
        .map(|reference| joined_dml::label_of(reference).to_owned())
        .collect()
}

fn relabel(items: &mut [SelectItem], name: &str, label: &str) {
    for item in items {
        match item {
            SelectItem::Wildcard {
                qualifier: Some(qualifier),
                ..
            } if qualifier == name => *qualifier = label.to_owned(),
            SelectItem::Wildcard { .. } => {}
            SelectItem::Expr { expr, .. } => {
                crate::expression_walk::replace(expr, &mut |part| relabelled(part, name, label));
            }
        }
    }
}

impl Parser<'_> {
    fn version_names(&mut self, labels: &[String]) -> SqlResult<VersionNames> {
        let mut names = VersionNames::default();
        if self.is_word("with") && self.peek_kind_at(1) == &TokenKind::LeftParen {
            self.at += 2;
            loop {
                let position = self.position();
                let is_old = self.take_word("old");
                if !is_old {
                    self.expect_word("new")?;
                }
                self.expect_word("as")?;
                let alias = self.name()?;
                let slot = if is_old { &mut names.old } else { &mut names.new };
                if slot.is_some() {
                    return Err(SqlError::syntax(
                        format!(
                            "{} cannot be specified multiple times",
                            if is_old { "OLD" } else { "NEW" }
                        ),
                        position,
                    ));
                }
                *slot = Some(alias.text.clone());
                let taken = labels.contains(&alias.text)
                    || names.old.is_some() && names.old == names.new;
                if taken {
                    return Err(SqlError::new(
                        SqlState::DUPLICATE_ALIAS,
                        format!("table name \"{}\" specified more than once", alias.text),
                    )
                    .at(alias.position));
                }
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
        }
        let unless_taken = |name: &str, other: &Option<String>| {
            let free = !labels.iter().any(|label| label == name) && other.as_deref() != Some(name);
            free.then(|| name.to_owned())
        };
        Ok(VersionNames {
            old: names.old.clone().or_else(|| unless_taken("old", &names.new)),
            new: names.new.clone().or_else(|| unless_taken("new", &names.old)),
        })
    }

    /// Parses the `RETURNING` list of a statement that changes `target` and also reads the
    /// tables named `others`. `old` and `new` name the row before and after the change.
    pub(super) fn returning(
        &mut self,
        target: &TableReference,
        others: Vec<String>,
    ) -> SqlResult<Option<Vec<SelectItem>>> {
        if self.sqlserver() || !self.take_word("returning") {
            return Ok(None);
        }
        if !self.postgresql() {
            return Ok(Some(self.select_items()?));
        }
        let mut labels = others;
        labels.push(joined_dml::label_of(target).to_owned());
        let versions = self.version_names(&labels)?;
        let mut items = self.select_items()?;
        labels.extend(versions.old.clone());
        labels.extend(versions.new.clone());
        crate::json_functions::mark_whole_rows(&mut items, &labels);
        if let Some(old) = &versions.old {
            relabel(&mut items, old, OLD_LABEL);
        }
        if let Some(new) = &versions.new {
            relabel(&mut items, new, NEW_LABEL);
        }
        Ok(Some(items))
    }
}
