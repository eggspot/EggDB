use crate::ast::{Expr, ExprKind, SelectItem};
use crate::encoding::TableDefinition;
use crate::eval::{Scope, Source, Sources};
use crate::types::Value;
use std::borrow::Cow;

/// The label `old.` takes in `RETURNING`, and `deleted.` in Transact-SQL's `OUTPUT`: the row
/// before the change.
pub(crate) const OLD_LABEL: &str = "\u{0}deleted";
/// The label `new.` takes in `RETURNING`: the row after the change.
pub(crate) const NEW_LABEL: &str = "\u{0}inserted";
/// The label `excluded.` takes in a subquery of `ON CONFLICT DO UPDATE`: the row proposed for
/// insertion.
pub(crate) const EXCLUDED_LABEL: &str = "\u{0}excluded";

/// `expr` under `label` when it is a column, or the whole row, of the table named `name`.
pub(crate) fn relabelled(expr: &Expr, name: &str, label: &str) -> Option<Expr> {
    let ExprKind::Column {
        qualifier: Some(qualifier),
        name: column,
    } = &expr.kind
    else {
        return None;
    };
    (qualifier == name).then(|| Expr {
        kind: ExprKind::Column {
            qualifier: Some(label.to_owned()),
            name: column.clone(),
        },
        position: expr.position,
    })
}

/// Whether the columns of the source `label` are found only by a qualified name, so they never
/// make an unqualified one ambiguous.
pub(crate) fn needs_qualifier(label: &str) -> bool {
    label.starts_with('\u{0}')
}

pub(crate) fn is_version(label: &str) -> bool {
    label == OLD_LABEL || label == NEW_LABEL
}

fn expr_mentions(expr: &Expr, found: &dyn Fn(&Expr) -> bool) -> bool {
    let mut mentioned = false;
    crate::expression_walk::visit(expr, &mut |part| mentioned |= found(part));
    mentioned
}

/// Whether a `RETURNING` list reads the row before or after the change by name.
pub(crate) fn mentions_versions(items: Option<&[SelectItem]>) -> bool {
    let names_version = |expr: &Expr| matches!(&expr.kind, ExprKind::Column { qualifier: Some(qualifier), .. } if is_version(qualifier));
    items.into_iter().flatten().any(|item| match item {
        SelectItem::Wildcard { qualifier, .. } => qualifier.as_deref().is_some_and(is_version),
        SelectItem::Expr { expr, .. } => expr_mentions(expr, &names_version),
    })
}

/// Whether one of `exprs` reads the address of a row of `table`, which stands right after the
/// row's columns.
pub(crate) fn mentions_address<'e>(
    table: &TableDefinition,
    exprs: impl IntoIterator<Item = &'e Expr>,
) -> bool {
    let reads_address =
        |expr: &Expr| crate::system_columns::is_address_slot(expr, table.columns.len());
    exprs
        .into_iter()
        .any(|expr| expr_mentions(expr, &reads_address))
}

/// How the rows a `RETURNING` list reads are laid out: the row's own columns, and when the list
/// asks for them, its address, the row before the change and the row after it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RowLayout {
    width: usize,
    address: bool,
    versions: bool,
}

impl RowLayout {
    pub(crate) fn of(table: &TableDefinition, returning: Option<&[SelectItem]>) -> Self {
        let exprs = returning
            .into_iter()
            .flatten()
            .filter_map(|item| match item {
                SelectItem::Expr { expr, .. } => Some(expr),
                SelectItem::Wildcard { .. } => None,
            });
        Self {
            width: table.columns.len(),
            address: mentions_address(table, exprs),
            versions: mentions_versions(returning),
        }
    }

    /// The layout that has what either of two lists asks for.
    pub(crate) fn with(self, other: Self) -> Self {
        Self {
            width: self.width,
            address: self.address || other.address,
            versions: self.versions || other.versions,
        }
    }

    pub(crate) fn has_versions(&self) -> bool {
        self.versions
    }

    pub(crate) fn sources<'a>(&self, table: &'a TableDefinition, label: &'a str) -> Sources<'a> {
        let own = Source {
            table,
            label,
            offset: 0,
        };
        let mut list = vec![own];
        if self.versions {
            list.extend(version_sources(table, self.width + 1));
        }
        Sources {
            star: Scope::One(own).star(),
            list,
            merged: Vec::new(),
            out_of_reach: Vec::new(),
            merged_names: Vec::new(),
            full_merged: Vec::new(),
        }
    }

    /// `current` as `RETURNING` reads it. `old` is `None` for an inserted row and `new` for a
    /// deleted one, whose columns are `NULL`.
    pub(crate) fn row<'r>(
        &self,
        current: &'r [Value],
        address: impl FnOnce() -> Value,
        old: Option<&[Value]>,
        new: Option<&[Value]>,
    ) -> Cow<'r, [Value]> {
        if !self.address && !self.versions {
            return Cow::Borrowed(current);
        }
        let mut shown = current.to_vec();
        shown.resize(self.width, Value::Null);
        shown.push(if self.address { address() } else { Value::Null });
        if self.versions {
            append_versions(&mut shown, self.width, old, new);
        }
        Cow::Owned(shown)
    }
}

/// What `ON CONFLICT DO UPDATE` reads: the row that was there, then the row proposed for
/// insertion.
pub(crate) fn conflict_sources<'a>(table: &'a TableDefinition, label: &'a str) -> Sources<'a> {
    let own = Source {
        table,
        label,
        offset: 0,
    };
    Sources {
        star: Scope::One(own).star(),
        list: vec![
            own,
            Source {
                table,
                label: EXCLUDED_LABEL,
                offset: table.columns.len(),
            },
        ],
        merged: Vec::new(),
        out_of_reach: Vec::new(),
        merged_names: Vec::new(),
        full_merged: Vec::new(),
    }
}

/// `row`, stored at `key`, with its address after its columns when `wanted`.
pub(crate) fn with_address<'r>(
    table: &TableDefinition,
    key: &[u8],
    row: &'r [Value],
    wanted: bool,
) -> Cow<'r, [Value]> {
    if !wanted {
        return Cow::Borrowed(row);
    }
    let mut shown = row.to_vec();
    shown.resize(table.columns.len(), Value::Null);
    shown.push(crate::system_columns::row_address(table, key));
    Cow::Owned(shown)
}

/// The sources `old.` and `new.` read, the first at `offset` and the second right after it.
pub(crate) fn version_sources(table: &TableDefinition, offset: usize) -> [Source<'_>; 2] {
    [
        Source {
            table,
            label: OLD_LABEL,
            offset,
        },
        Source {
            table,
            label: NEW_LABEL,
            offset: offset + table.columns.len(),
        },
    ]
}

/// Appends the row before and after a change, `NULL` columns for the one there is not.
pub(crate) fn append_versions(
    shown: &mut Vec<Value>,
    width: usize,
    old: Option<&[Value]>,
    new: Option<&[Value]>,
) {
    for version in [old, new] {
        let end = shown.len() + width;
        shown.extend(version.into_iter().flatten().take(width).cloned());
        shown.resize(end, Value::Null);
    }
}
