//! Editing table and index b-trees in place: a changed page is written again without holes, a
//! page that no longer fits splits, and one that is nearly empty joins its neighbours.

use crate::node::{Cell, MOST_PAYLOAD_BYTES, Node, interior_key, parts_of};
use crate::pager::SqliteDatabase;
use crate::pointers::{Owner, overflow_of};
use crate::writer::{KeyOrder, compare_entries, encode_record_in, put_varint};
use crate::{
    INDEX_INTERIOR, INDEX_LEAF, MOST_DEPTH, Result, SqliteFormatError, SqliteRow, SqliteValue,
    TABLE_INTERIOR, TABLE_LEAF, damaged, record, u32_at,
};
use std::cmp::Ordering;
use std::collections::HashSet;

struct Step {
    page: u32,
    node: Node,
    index: usize,
}

/// What a b-tree holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeKind {
    /// Rows by their rowid.
    Table,
    /// Records in key order: an index, or a `WITHOUT ROWID` table.
    Index,
}

impl SqliteDatabase {
    pub(crate) fn put_node(&mut self, number: u32, node: &Node) -> Result<()> {
        let layout = self.layout;
        node.encode(layout, number, self.edit_page(number)?)?;
        self.point_children(number, node)
    }

    /// Makes an empty b-tree and answers its root page. Roots that moved to make room are
    /// answered by [`SqliteDatabase::take_moved_roots`].
    ///
    /// # Errors
    /// The file is damaged or has no more room.
    pub fn create_tree(&mut self, kind: TreeKind) -> Result<u32> {
        let root = self.allocate_root()?;
        let leaf = match kind {
            TreeKind::Table => TABLE_LEAF,
            TreeKind::Index => INDEX_LEAF,
        };
        self.put_node(root, &Node::empty_leaf(leaf))?;
        Ok(root)
    }

    /// Empties the b-tree at `root`, which stays its root.
    ///
    /// # Errors
    /// The tree is damaged.
    pub fn clear_tree(&mut self, root: u32) -> Result<()> {
        let node = self.node(root)?;
        let leaf = if node.is_table() {
            TABLE_LEAF
        } else {
            INDEX_LEAF
        };
        let mut seen = HashSet::from([root]);
        self.free_below(&node, &mut seen, 0)?;
        self.put_node(root, &Node::empty_leaf(leaf))
    }

    /// Removes the b-tree at `root` and its pages.
    ///
    /// # Errors
    /// The tree is damaged.
    pub fn drop_tree(&mut self, root: u32) -> Result<()> {
        self.clear_tree(root)?;
        self.release_root(root)
    }

    /// The roots that moved since the last call, each with its old page and its new one, for
    /// `sqlite_schema` to follow.
    pub fn take_moved_roots(&mut self) -> Vec<(u32, u32)> {
        std::mem::take(&mut self.moved_roots)
    }

    fn free_below(&mut self, node: &Node, seen: &mut HashSet<u32>, depth: usize) -> Result<()> {
        if depth > MOST_DEPTH {
            return Err(damaged("a b-tree loops or is too deep"));
        }
        for cell in &node.cells {
            self.free_overflow(node.kind, cell)?;
        }
        if node.is_interior() {
            for index in 0..=node.cells.len() {
                let child = node
                    .child(index)
                    .ok_or_else(|| damaged("a page misses a child"))?;
                if !seen.insert(child) {
                    return Err(damaged("a b-tree loops or is too deep"));
                }
                let below = self.node(child)?;
                self.free_below(&below, seen, depth + 1)?;
                self.free(child)?;
            }
        }
        Ok(())
    }

    fn free_overflow(&mut self, kind: u8, cell: &Cell) -> Result<()> {
        let mut next = overflow_of(self, kind, cell)?.unwrap_or(0);
        let mut left = self.page_count;
        while next != 0 {
            left = left
                .checked_sub(1)
                .ok_or_else(|| damaged("an overflow chain loops"))?;
            let page = next;
            next = u32_at(&self.page(page)?, 0)?;
            self.free(page)?;
        }
        Ok(())
    }

    fn cell_of(&mut self, kind: u8, rowid: Option<i64>, payload: &[u8]) -> Result<Cell> {
        if payload.len() > MOST_PAYLOAD_BYTES {
            return Err(SqliteFormatError::Unsupported(
                "a record larger than 1 GiB".to_owned(),
            ));
        }
        let mut body = Vec::new();
        put_varint(&mut body, payload.len() as u64);
        if let Some(rowid) = rowid {
            put_varint(&mut body, rowid as u64);
        }
        let local = self.layout.local_bytes(kind, payload.len());
        body.extend_from_slice(&payload[..local]);
        if local < payload.len() {
            let mut pages = Vec::new();
            let room = self.layout.usable - 4;
            for _ in payload[local..].chunks(room) {
                pages.push(self.allocate()?);
            }
            for (index, chunk) in payload[local..].chunks(room).enumerate() {
                let next = pages.get(index + 1).copied().unwrap_or(0);
                let page = self.edit_page(pages[index])?;
                page.fill(0);
                page[..4].copy_from_slice(&next.to_be_bytes());
                page[4..4 + chunk.len()].copy_from_slice(chunk);
                if next != 0 {
                    self.set_pointer(next, Owner::Overflow(pages[index]))?;
                }
            }
            body.extend_from_slice(&pages[0].to_be_bytes());
        }
        Ok(Cell { child: None, body })
    }

    pub(crate) fn payload_of(&mut self, kind: u8, cell: &Cell) -> Result<Vec<u8>> {
        let parts = parts_of(kind, &cell.body)?;
        let local = self.layout.local_bytes(kind, parts.total);
        let mut payload = cell
            .body
            .get(parts.start..parts.start + local)
            .ok_or_else(|| damaged("a record runs past its page"))?
            .to_vec();
        let mut next = overflow_of(self, kind, cell)?.unwrap_or(0);
        while payload.len() < parts.total {
            let page = self.page(next)?;
            let take = (parts.total - payload.len()).min(self.layout.usable - 4);
            payload.extend_from_slice(&page[4..4 + take]);
            next = u32_at(&page, 0)?;
        }
        Ok(payload)
    }

    fn values_of(&mut self, kind: u8, cell: &Cell) -> Result<Vec<SqliteValue>> {
        let payload = self.payload_of(kind, cell)?;
        record(&payload, self.encoding)
    }

    fn step_down(&mut self, path: &mut Vec<Step>, page: u32) -> Result<()> {
        if path.len() > MOST_DEPTH || path.iter().any(|step| step.page == page) {
            return Err(damaged("a b-tree loops or is too deep"));
        }
        let node = self.node(page)?;
        path.push(Step {
            page,
            node,
            index: 0,
        });
        Ok(())
    }

    fn seek_row(&mut self, root: u32, rowid: i64) -> Result<(Vec<Step>, bool)> {
        let mut path = Vec::new();
        self.step_down(&mut path, root)?;
        loop {
            let Some(step) = path.last_mut() else {
                return Err(damaged("an empty b-tree path"));
            };
            if !step.node.is_table() {
                return Err(damaged("a table's rows are not in a table b-tree"));
            }
            let kind = step.node.kind;
            let key = |cell: &Cell| -> Result<i64> {
                parts_of(kind, &cell.body)?
                    .rowid
                    .ok_or_else(|| damaged("a cell without a rowid"))
            };
            let (mut low, mut high) = (0, step.node.cells.len());
            while low < high {
                let middle = low.midpoint(high);
                if key(&step.node.cells[middle])? < rowid {
                    low = middle + 1;
                } else {
                    high = middle;
                }
            }
            step.index = low;
            if kind == TABLE_LEAF {
                let found = match step.node.cells.get(low) {
                    Some(cell) => key(cell)? == rowid,
                    None => false,
                };
                return Ok((path, found));
            }
            let child = step
                .node
                .child(low)
                .ok_or_else(|| damaged("a page misses a child"))?;
            self.step_down(&mut path, child)?;
        }
    }

    /// The row of the table at `root` with this rowid.
    ///
    /// # Errors
    /// The tree is damaged.
    pub fn row(&mut self, root: u32, rowid: i64) -> Result<Option<SqliteRow>> {
        let (path, found) = self.seek_row(root, rowid)?;
        let Some(step) = path.last().filter(|_| found) else {
            return Ok(None);
        };
        let cell = step.node.cells[step.index].clone();
        let values = self.values_of(TABLE_LEAF, &cell)?;
        Ok(Some(SqliteRow { rowid, values }))
    }

    /// Every row of the table at `root` as this transaction sees it, in rowid order.
    ///
    /// # Errors
    /// The tree is damaged.
    pub fn tree_rows(&mut self, root: u32) -> Result<Vec<SqliteRow>> {
        let mut rows = Vec::new();
        for cell in self.leaf_cells(root, true)? {
            let rowid = parts_of(TABLE_LEAF, &cell.body)?.rowid.unwrap_or(0);
            rows.push(SqliteRow {
                rowid,
                values: self.values_of(TABLE_LEAF, &cell)?,
            });
        }
        Ok(rows)
    }

    /// Every record of the index b-tree at `root` as this transaction sees it, in key order.
    ///
    /// # Errors
    /// The tree is damaged.
    pub fn tree_entries(&mut self, root: u32) -> Result<Vec<Vec<SqliteValue>>> {
        self.leaf_cells(root, false)?
            .iter()
            .map(|cell| self.values_of(INDEX_LEAF, cell))
            .collect()
    }

    fn leaf_cells(&mut self, root: u32, table: bool) -> Result<Vec<Cell>> {
        enum Visit {
            Page(u32, usize),
            Entry(Cell),
        }
        let mut cells = Vec::new();
        let mut seen = HashSet::new();
        let mut waiting = vec![Visit::Page(root, 0)];
        while let Some(visit) = waiting.pop() {
            let (page, depth) = match visit {
                Visit::Entry(cell) => {
                    cells.push(cell);
                    continue;
                }
                Visit::Page(page, depth) => (page, depth),
            };
            if depth > MOST_DEPTH || !seen.insert(page) {
                return Err(damaged("a b-tree loops or is too deep"));
            }
            let node = self.node(page)?;
            if node.is_table() != table {
                return Err(damaged("a b-tree holds pages of the other kind"));
            }
            if !node.is_interior() {
                cells.extend(node.cells);
                continue;
            }
            let right = node.right.ok_or_else(|| damaged("a page misses a child"))?;
            waiting.push(Visit::Page(right, depth + 1));
            for cell in node.cells.into_iter().rev() {
                let child = cell.child.ok_or_else(|| damaged("a page misses a child"))?;
                if !table {
                    waiting.push(Visit::Entry(cell));
                }
                waiting.push(Visit::Page(child, depth + 1));
            }
        }
        Ok(cells)
    }

    /// The largest rowid of the table at `root`.
    ///
    /// # Errors
    /// The tree is damaged.
    pub fn last_rowid(&mut self, root: u32) -> Result<Option<i64>> {
        let (path, found) = self.seek_row(root, i64::MAX)?;
        if found {
            return Ok(Some(i64::MAX));
        }
        match path.last().and_then(|step| step.node.cells.last()) {
            Some(cell) => Ok(parts_of(TABLE_LEAF, &cell.body)?.rowid),
            None => Ok(None),
        }
    }

    /// Stores a row in the table at `root`, in place of the row with the same rowid.
    ///
    /// # Errors
    /// The tree is damaged or the row is too large.
    pub fn put_row(&mut self, root: u32, rowid: i64, values: &[SqliteValue]) -> Result<()> {
        let payload = encode_record_in(values, self.encoding);
        let (mut path, found) = self.seek_row(root, rowid)?;
        let appended = path.iter().all(|step| step.index == step.node.cells.len());
        let cell = self.cell_of(TABLE_LEAF, Some(rowid), &payload)?;
        let step = path
            .last_mut()
            .ok_or_else(|| damaged("an empty b-tree path"))?;
        if found {
            let old = std::mem::replace(&mut step.node.cells[step.index], cell);
            self.free_overflow(TABLE_LEAF, &old)?;
        } else {
            step.node.cells.insert(step.index, cell);
        }
        self.balance(path, appended)
    }

    /// Removes the row with this rowid; whether it was there.
    ///
    /// # Errors
    /// The tree is damaged.
    pub fn delete_row(&mut self, root: u32, rowid: i64) -> Result<bool> {
        let (mut path, found) = self.seek_row(root, rowid)?;
        if !found {
            return Ok(false);
        }
        let step = path
            .last_mut()
            .ok_or_else(|| damaged("an empty b-tree path"))?;
        let old = step.node.cells.remove(step.index);
        self.free_overflow(TABLE_LEAF, &old)?;
        self.balance(path, false)?;
        Ok(true)
    }

    fn seek_entry(
        &mut self,
        root: u32,
        key: &[SqliteValue],
        orders: &[KeyOrder],
    ) -> Result<(Vec<Step>, bool)> {
        let encoding = self.encoding;
        let mut path = Vec::new();
        self.step_down(&mut path, root)?;
        loop {
            let depth = path.len() - 1;
            let kind = path[depth].node.kind;
            if path[depth].node.is_table() {
                return Err(damaged("an index's entries are not in an index b-tree"));
            }
            let (mut low, mut high) = (0, path[depth].node.cells.len());
            let mut found = false;
            while low < high {
                let middle = low.midpoint(high);
                let cell = path[depth].node.cells[middle].clone();
                let values = self.values_of(kind, &cell)?;
                let compared = values.get(..key.len()).unwrap_or(&values);
                match compare_entries(compared, key, orders, encoding) {
                    Ordering::Less => low = middle + 1,
                    Ordering::Equal => {
                        low = middle;
                        found = true;
                        break;
                    }
                    Ordering::Greater => high = middle,
                }
            }
            path[depth].index = low;
            if found || kind == INDEX_LEAF {
                return Ok((path, found));
            }
            let child = path[depth]
                .node
                .child(low)
                .ok_or_else(|| damaged("a page misses a child"))?;
            self.step_down(&mut path, child)?;
        }
    }

    /// The first record found in the index b-tree at `root` that starts with `key`.
    ///
    /// # Errors
    /// The tree is damaged.
    pub fn entry(
        &mut self,
        root: u32,
        key: &[SqliteValue],
        orders: &[KeyOrder],
    ) -> Result<Option<Vec<SqliteValue>>> {
        let (path, found) = self.seek_entry(root, key, orders)?;
        let Some(step) = path.last().filter(|_| found) else {
            return Ok(None);
        };
        let (kind, cell) = (step.node.kind, step.node.cells[step.index].clone());
        self.values_of(kind, &cell).map(Some)
    }

    /// Stores a record in the index b-tree at `root`; one whose first `key_width` values are
    /// the same is replaced. An index's key is its whole record, a `WITHOUT ROWID` table's the
    /// primary key's columns.
    ///
    /// # Errors
    /// The tree is damaged or the record is too large.
    pub fn put_entry(
        &mut self,
        root: u32,
        entry: &[SqliteValue],
        key_width: usize,
        orders: &[KeyOrder],
    ) -> Result<()> {
        let payload = encode_record_in(entry, self.encoding);
        let key = entry.get(..key_width).unwrap_or(entry);
        let (mut path, found) = self.seek_entry(root, key, orders)?;
        let appended = !found && path.iter().all(|step| step.index == step.node.cells.len());
        let cell = self.cell_of(INDEX_LEAF, None, &payload)?;
        let step = path
            .last_mut()
            .ok_or_else(|| damaged("an empty b-tree path"))?;
        if found {
            let kind = step.node.kind;
            let place = &mut step.node.cells[step.index];
            let new = Cell {
                child: place.child,
                body: cell.body,
            };
            let old = std::mem::replace(place, new);
            self.free_overflow(kind, &old)?;
        } else {
            step.node.cells.insert(step.index, cell);
        }
        self.balance(path, appended)
    }

    /// Removes the record that starts with `key` from the index b-tree at `root`; whether there
    /// was one.
    ///
    /// # Errors
    /// The tree is damaged.
    pub fn delete_entry(
        &mut self,
        root: u32,
        key: &[SqliteValue],
        orders: &[KeyOrder],
    ) -> Result<bool> {
        let (mut path, found) = self.seek_entry(root, key, orders)?;
        if !found {
            return Ok(false);
        }
        let at = path.len() - 1;
        let old = path[at].node.cells[path[at].index].clone();
        self.free_overflow(path[at].node.kind, &old)?;
        if path[at].node.is_interior() {
            let child = old.child.ok_or_else(|| damaged("a page misses a child"))?;
            self.step_down(&mut path, child)?;
            loop {
                let last = path.len() - 1;
                if !path[last].node.is_interior() {
                    break;
                }
                path[last].index = path[last].node.cells.len();
                let child = path[last]
                    .node
                    .right
                    .ok_or_else(|| damaged("a page misses a child"))?;
                self.step_down(&mut path, child)?;
            }
            let last = path.len() - 1;
            let moved = path[last]
                .node
                .cells
                .pop()
                .ok_or_else(|| damaged("an empty b-tree page"))?;
            let index = path[at].index;
            path[at].node.cells[index].body = moved.body;
        } else {
            let index = path[at].index;
            path[at].node.cells.remove(index);
        }
        self.balance(path, false)?;
        Ok(true)
    }

    fn balance(&mut self, mut path: Vec<Step>, appended: bool) -> Result<()> {
        while let Some(mut step) = path.pop() {
            let capacity = self.layout.capacity(step.page);
            let space = step.node.space();
            let Some(parent) = path.last_mut() else {
                return self.settle_root(step, appended);
            };
            let sparse = step.node.cells.is_empty() || space < capacity / 3;
            if space <= capacity && !sparse {
                self.put_node(step.page, &step.node)?;
                continue;
            }
            let index = parent.index;
            let count = parent.node.cells.len() + 1;
            let first = if space > capacity {
                index
            } else {
                index.saturating_sub(1)
            };
            let last = if space > capacity {
                index
            } else {
                (index + 1).min(count - 1)
            };
            let mut pages = Vec::with_capacity(last - first + 1);
            let mut nodes = Vec::with_capacity(last - first + 1);
            for sibling in first..=last {
                let page = parent
                    .node
                    .child(sibling)
                    .ok_or_else(|| damaged("a page misses a child"))?;
                pages.push(page);
                if sibling == index {
                    nodes.push(std::mem::replace(
                        &mut step.node,
                        Node::empty_leaf(TABLE_LEAF),
                    ));
                } else {
                    nodes.push(self.node(page)?);
                }
            }
            let kind = nodes[0].kind;
            if nodes.iter().any(|node| node.kind != kind) {
                return Err(damaged("sibling pages of a b-tree differ in kind"));
            }
            let dividers: Vec<Vec<u8>> = parent.node.cells[first..last]
                .iter()
                .map(|cell| cell.body.clone())
                .collect();
            let (nodes, separators) =
                spread(kind, nodes, dividers, self.layout.capacity(2), appended)?;
            let mut numbers = pages.clone();
            numbers.truncate(nodes.len());
            while numbers.len() < nodes.len() {
                numbers.push(self.allocate()?);
            }
            numbers.sort_unstable();
            for page in &pages[nodes.len().min(pages.len())..] {
                self.free(*page)?;
            }
            for (number, node) in numbers.iter().zip(&nodes) {
                self.put_node(*number, node)?;
            }
            let after = last;
            let Some((last_number, first_numbers)) = numbers.split_last() else {
                return Err(damaged("a b-tree level lost its pages"));
            };
            parent.node.set_child(after, *last_number);
            let fresh = first_numbers
                .iter()
                .zip(separators)
                .map(|(number, body)| Cell {
                    child: Some(*number),
                    body,
                });
            parent.node.cells.splice(first..after, fresh);
            parent.index = first;
        }
        Ok(())
    }

    fn settle_root(&mut self, step: Step, appended: bool) -> Result<()> {
        let Step { page, mut node, .. } = step;
        let mut depth = 0;
        while node.is_interior() && node.cells.is_empty() {
            let only = node.right.ok_or_else(|| damaged("a page misses a child"))?;
            let child = self.node(only)?;
            if child.space() > self.layout.capacity(page) {
                break;
            }
            depth += 1;
            if depth > MOST_DEPTH || only == page {
                return Err(damaged("a b-tree loops or is too deep"));
            }
            self.free(only)?;
            node = child;
        }
        if node.space() <= self.layout.capacity(page) {
            return self.put_node(page, &node);
        }
        let kind = node.kind;
        let interior = if node.is_table() {
            TABLE_INTERIOR
        } else {
            INDEX_INTERIOR
        };
        let (nodes, separators) = spread(
            kind,
            vec![node],
            Vec::new(),
            self.layout.capacity(2),
            appended,
        )?;
        let mut numbers = Vec::with_capacity(nodes.len());
        for node in &nodes {
            let number = self.allocate()?;
            self.put_node(number, node)?;
            numbers.push(number);
        }
        let root = Node {
            kind: interior,
            right: numbers.pop(),
            cells: numbers
                .into_iter()
                .zip(separators)
                .map(|(number, body)| Cell {
                    child: Some(number),
                    body,
                })
                .collect(),
        };
        self.put_node(page, &root)
    }
}

/// Spreads the cells of sibling pages of one kind over as few pages as hold them, and answers
/// the new pages with the parent's cells between them. An index's dividers and an interior
/// page's children take part.
fn spread(
    kind: u8,
    nodes: Vec<Node>,
    dividers: Vec<Vec<u8>>,
    capacity: usize,
    appended: bool,
) -> Result<(Vec<Node>, Vec<Vec<u8>>)> {
    let separates = kind != TABLE_LEAF;
    let mut pool: Vec<Cell> = Vec::new();
    let mut right = None;
    let mut dividers = dividers.into_iter();
    for (position, node) in nodes.into_iter().enumerate() {
        if position > 0 {
            let divider = dividers
                .next()
                .ok_or_else(|| damaged("a parent page misses a cell"))?;
            if separates {
                pool.push(Cell {
                    child: right,
                    body: divider,
                });
            }
        }
        pool.extend(node.cells);
        right = node.right;
    }
    let room = capacity - Node::empty_leaf(kind).space();
    let total: usize = pool.iter().map(Cell::space).sum();
    let target = if appended {
        room
    } else {
        let pages = total.div_ceil(room).max(1);
        (total / pages + total / (pages * 16)).min(room)
    };
    let mut out = Vec::new();
    let mut separators = Vec::new();
    let mut current: Vec<Cell> = Vec::new();
    let mut used = 0;
    let mut cells = pool.into_iter().peekable();
    while let Some(cell) = cells.next() {
        let space = cell.space();
        let overfull = used + space > room;
        if !current.is_empty() && (overfull || used >= target) {
            if !separates {
                let key = current
                    .last()
                    .map(|cell| parts_of(kind, &cell.body))
                    .transpose()?
                    .and_then(|parts| parts.rowid)
                    .ok_or_else(|| damaged("a cell without a rowid"))?;
                out.push(Node {
                    kind,
                    cells: std::mem::take(&mut current),
                    right: None,
                });
                separators.push(interior_key(key));
                used = 0;
            } else if cells.peek().is_some() {
                out.push(Node {
                    kind,
                    cells: std::mem::take(&mut current),
                    right: cell.child,
                });
                separators.push(cell.body);
                used = 0;
                continue;
            } else if overfull && let Some(divider) = current.pop() {
                out.push(Node {
                    kind,
                    cells: std::mem::take(&mut current),
                    right: divider.child,
                });
                separators.push(divider.body);
                used = 0;
            }
        }
        used += space;
        current.push(cell);
    }
    out.push(Node {
        kind,
        cells: current,
        right,
    });
    Ok((out, separators))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf_cell(rowid: i64, bytes: usize) -> Cell {
        let mut body = Vec::new();
        put_varint(&mut body, bytes as u64);
        put_varint(&mut body, rowid as u64);
        body.resize(body.len() + bytes, 0);
        Cell { child: None, body }
    }

    #[test]
    fn an_overfull_table_page_splits_near_the_middle_unless_rows_are_appended() {
        let cells: Vec<Cell> = (1..=10).map(|rowid| leaf_cell(rowid, 50)).collect();
        let node = Node {
            kind: TABLE_LEAF,
            cells,
            right: None,
        };
        let (nodes, separators) =
            spread(TABLE_LEAF, vec![node.clone()], Vec::new(), 512, false).unwrap();
        let counts: Vec<usize> = nodes.iter().map(|node| node.cells.len()).collect();
        assert_eq!(counts, [6, 4]);
        assert_eq!(separators, [interior_key(6)]);
        let (nodes, _) = spread(TABLE_LEAF, vec![node], Vec::new(), 512, true).unwrap();
        let counts: Vec<usize> = nodes.iter().map(|node| node.cells.len()).collect();
        assert_eq!(counts, [9, 1]);
    }

    #[test]
    fn index_pages_that_join_take_their_divider_back() {
        let leaf = |bytes: &[u8]| Node {
            kind: INDEX_LEAF,
            cells: bytes
                .iter()
                .map(|byte| Cell {
                    child: None,
                    body: vec![3, 2, 1, *byte],
                })
                .collect(),
            right: None,
        };
        let (nodes, separators) = spread(
            INDEX_LEAF,
            vec![leaf(&[1]), leaf(&[3])],
            vec![vec![3, 2, 1, 2]],
            512,
            false,
        )
        .unwrap();
        assert!(separators.is_empty());
        assert_eq!(nodes, [leaf(&[1, 2, 3])]);
    }

    #[test]
    fn interior_pages_keep_every_child_when_they_split() {
        let cells: Vec<Cell> = (0..80)
            .map(|at| Cell {
                child: Some(at + 10),
                body: interior_key(i64::from(at)),
            })
            .collect();
        let node = Node {
            kind: TABLE_INTERIOR,
            cells,
            right: Some(90),
        };
        let (nodes, separators) =
            spread(TABLE_INTERIOR, vec![node], Vec::new(), 512, false).unwrap();
        assert_eq!(separators.len() + 1, nodes.len());
        let children: Vec<u32> = nodes
            .iter()
            .flat_map(|node| (0..=node.cells.len()).filter_map(|index| node.child(index)))
            .collect();
        assert_eq!(children, (10..=90).collect::<Vec<u32>>());
        assert!(nodes.iter().all(|node| node.space() <= 512));
    }
}
