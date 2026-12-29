//! R*Tree tables (<https://sqlite.org/rtree.html>): boxes of one to five dimensions in the
//! nodes of `%_node`, with `%_parent` and `%_rowid` leading back from a node and a row. A full
//! node is split as Beckmann and others' R*-tree paper of 1990 does.

use super::fts5::Rowids;
use super::{Shadow, StoredTable, malformed, option_in, settle_conflict, shown_column, wrong};
use crate::error::SqlResult;
use crate::native_tables::{
    NativeChange, NativeColumn, NativeConstraint, NativeOperator, NativeRowSink,
};
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::types::Value;
use std::collections::{BTreeMap, BTreeSet};

const ROOT: i64 = 1;
const MOST_DIMENSIONS: usize = 5;
const MOST_CELLS: usize = 51;
const MOST_NODE_BYTES: usize = 4096 - 64;
const HEADER_BYTES: usize = 4;
const DEEPEST_TREE: u16 = 40;

/// The boxes of a tree: how many numbers each has and whether they are whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shape {
    pub(crate) numbers: usize,
    pub(crate) whole: bool,
}

impl Shape {
    fn cell_bytes(self) -> usize {
        8 + 4 * self.numbers
    }

    pub(crate) fn node_bytes(self) -> usize {
        (HEADER_BYTES + MOST_CELLS * self.cell_bytes()).min(MOST_NODE_BYTES)
    }

    /// A number as the tree keeps it: the least below and the most above what was given.
    pub(crate) fn kept(self, value: f64, is_most: bool) -> f64 {
        if self.whole {
            return f64::from(value as i32);
        }
        let near = value as f32;
        let kept = f64::from(near);
        if is_most && kept < value {
            f64::from(near.next_up())
        } else if !is_most && kept > value {
            f64::from(near.next_down())
        } else {
            kept
        }
    }

    fn read(self, bytes: [u8; 4]) -> f64 {
        if self.whole {
            f64::from(i32::from_be_bytes(bytes))
        } else {
            f64::from(f32::from_be_bytes(bytes))
        }
    }

    fn write(self, value: f64) -> [u8; 4] {
        if self.whole {
            (value as i32).to_be_bytes()
        } else {
            (value as f32).to_be_bytes()
        }
    }
}

/// A box with the row or the node it stands for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Cell {
    pub(crate) id: i64,
    pub(crate) sides: Vec<f64>,
}

fn joined(left: &[f64], right: &[f64]) -> Vec<f64> {
    left.chunks_exact(2)
        .zip(right.chunks_exact(2))
        .flat_map(|(a, b)| [a[0].min(b[0]), a[1].max(b[1])])
        .collect()
}

fn area(sides: &[f64]) -> f64 {
    sides
        .chunks_exact(2)
        .map(|side| side[1] - side[0])
        .product()
}

fn margin(sides: &[f64]) -> f64 {
    sides.chunks_exact(2).map(|side| side[1] - side[0]).sum()
}

fn shared_area(left: &[f64], right: &[f64]) -> f64 {
    left.chunks_exact(2)
        .zip(right.chunks_exact(2))
        .map(|(a, b)| (a[1].min(b[1]) - a[0].max(b[0])).max(0.0))
        .product()
}

fn around(cells: &[Cell]) -> Vec<f64> {
    let mut cells = cells.iter();
    let first = cells
        .next()
        .map(|cell| cell.sides.clone())
        .unwrap_or_default();
    cells.fold(first, |sides, cell| joined(&sides, &cell.sides))
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Node {
    depth: u16,
    cells: Vec<Cell>,
}

impl Node {
    fn decode(bytes: &[u8], shape: Shape) -> SqlResult<Self> {
        let short = |at: usize| {
            bytes
                .get(at..at + 2)
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                .ok_or_else(malformed)
        };
        let (depth, count) = (short(0)?, usize::from(short(2)?));
        let size = shape.cell_bytes();
        let cells = bytes
            .get(HEADER_BYTES..HEADER_BYTES + count * size)
            .ok_or_else(malformed)?
            .chunks_exact(size)
            .map(|cell| {
                let (id, sides) = cell.split_at(8);
                Cell {
                    id: id
                        .iter()
                        .fold(0u64, |number, byte| number << 8 | u64::from(*byte))
                        as i64,
                    sides: sides
                        .chunks_exact(4)
                        .map(|side| shape.read([side[0], side[1], side[2], side[3]]))
                        .collect(),
                }
            })
            .collect();
        Ok(Self { depth, cells })
    }

    fn encode(&self, shape: Shape, size: usize) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(size);
        bytes.extend_from_slice(&self.depth.to_be_bytes());
        bytes.extend_from_slice(&(self.cells.len() as u16).to_be_bytes());
        for cell in &self.cells {
            bytes.extend_from_slice(&cell.id.to_be_bytes());
            for side in &cell.sides {
                bytes.extend_from_slice(&shape.write(*side));
            }
        }
        bytes.resize(size.max(bytes.len()), 0);
        bytes
    }
}

/// The nodes of a tree, read as they are needed.
pub(crate) struct TreeReader<'r> {
    reader: &'r dyn KeyValueRead,
    nodes: Shadow,
    rowids: Shadow,
    shape: Shape,
}

impl<'r> TreeReader<'r> {
    pub(crate) fn open(reader: &'r dyn KeyValueRead, table: &str, shape: Shape) -> SqlResult<Self> {
        Ok(Self {
            reader,
            nodes: Shadow::open(reader, table, "node")?,
            rowids: Shadow::open(reader, table, "rowid")?,
            shape,
        })
    }

    fn node(&self, number: i64) -> SqlResult<Node> {
        let bytes = self
            .nodes
            .blob(self.reader, &[Value::BigInt(number)], 1)?
            .ok_or_else(malformed)?;
        Node::decode(&bytes, self.shape)
    }

    /// The row of `%_rowid` for a box, whose first columns are the rowid and its node.
    pub(crate) fn row(&self, rowid: i64) -> SqlResult<Option<Vec<Value>>> {
        self.rowids.get(self.reader, &[Value::BigInt(rowid)])
    }

    pub(crate) fn cell(&self, rowid: i64) -> SqlResult<Option<Cell>> {
        let Some(row) = self.row(rowid)? else {
            return Ok(None);
        };
        let node = row
            .get(1)
            .and_then(Value::as_integer)
            .ok_or_else(malformed)?;
        Ok(self
            .node(node)?
            .cells
            .into_iter()
            .find(|cell| cell.id == rowid))
    }

    /// Sends the boxes of the rows that `may_hold` leaves to `sink`, looking only into nodes it
    /// leaves.
    pub(crate) fn visit(
        &self,
        may_hold: &dyn Fn(&[f64]) -> bool,
        sink: &mut dyn FnMut(Cell) -> SqlResult<bool>,
    ) -> SqlResult<()> {
        let root = self.node(ROOT)?;
        if root.depth > DEEPEST_TREE {
            return Err(malformed());
        }
        let depth = root.depth;
        let mut waiting = vec![(root, depth)];
        while let Some((node, height)) = waiting.pop() {
            crate::cancel::check()?;
            for cell in node
                .cells
                .into_iter()
                .rev()
                .filter(|cell| may_hold(&cell.sides))
            {
                if height > 0 {
                    waiting.push((self.node(cell.id)?, height - 1));
                } else if !sink(cell)? {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

/// A tree while a statement changes it.
pub(crate) struct Tree<'w> {
    writer: &'w mut dyn KeyValueWrite,
    nodes: Shadow,
    parents: Shadow,
    rowids: Shadow,
    shape: Shape,
    node_bytes: usize,
    held: BTreeMap<i64, Node>,
    changed: BTreeSet<i64>,
    last_node: i64,
}

impl<'w> Tree<'w> {
    pub(crate) fn open(
        writer: &'w mut dyn KeyValueWrite,
        table: &str,
        shape: Shape,
    ) -> SqlResult<Self> {
        let nodes = Shadow::open(writer, table, "node")?;
        let root = nodes
            .blob(writer, &[Value::BigInt(ROOT)], 1)?
            .ok_or_else(malformed)?;
        let last_node = nodes.last_key(writer)?;
        Ok(Self {
            parents: Shadow::open(writer, table, "parent")?,
            rowids: Shadow::open(writer, table, "rowid")?,
            nodes,
            shape,
            node_bytes: root.len().max(HEADER_BYTES + 2 * shape.cell_bytes()),
            held: BTreeMap::new(),
            changed: BTreeSet::new(),
            last_node,
            writer,
        })
    }

    fn most_cells(&self) -> usize {
        (self.node_bytes - HEADER_BYTES) / self.shape.cell_bytes()
    }

    fn node(&mut self, number: i64) -> SqlResult<&mut Node> {
        if !self.held.contains_key(&number) {
            let bytes = self
                .nodes
                .blob(self.writer, &[Value::BigInt(number)], 1)?
                .ok_or_else(malformed)?;
            self.held.insert(number, Node::decode(&bytes, self.shape)?);
        }
        self.held.get_mut(&number).ok_or_else(malformed)
    }

    fn parent_of(&self, number: i64) -> SqlResult<i64> {
        self.parents
            .get(self.writer, &[Value::BigInt(number)])?
            .and_then(|row| row.get(1)?.as_integer())
            .ok_or_else(malformed)
    }

    fn place(&mut self, cell: i64, node: i64, height: u16) -> SqlResult<()> {
        if height > 0 {
            return self
                .parents
                .put(self.writer, &[Value::BigInt(cell), Value::BigInt(node)]);
        }
        let key = [Value::BigInt(cell)];
        let mut row = match self.rowids.get(self.writer, &key)? {
            Some(row) => row,
            None => {
                let mut row = vec![Value::Null; self.rowids.definition().columns.len()];
                row[0] = Value::BigInt(cell);
                row
            }
        };
        row[1] = Value::BigInt(node);
        self.rowids.put(self.writer, &row)
    }

    /// Keeps the other columns of a row beside its box.
    pub(crate) fn keep_values(&mut self, rowid: i64, values: &[Value]) -> SqlResult<()> {
        let key = [Value::BigInt(rowid)];
        let mut row = self.rowids.get(self.writer, &key)?.ok_or_else(malformed)?;
        row.truncate(2);
        row.extend_from_slice(values);
        row.resize(self.rowids.definition().columns.len(), Value::Null);
        self.rowids.put(self.writer, &row)
    }

    pub(crate) fn holds(&self, rowid: i64) -> SqlResult<bool> {
        Ok(self
            .rowids
            .get(self.writer, &[Value::BigInt(rowid)])?
            .is_some())
    }

    pub(crate) fn next_rowid(&self) -> SqlResult<i64> {
        Ok(self.rowids.last_key(self.writer)? + 1)
    }

    pub(crate) fn insert(&mut self, cell: Cell) -> SqlResult<()> {
        self.insert_at(cell, 0)
    }

    fn insert_at(&mut self, cell: Cell, height: u16) -> SqlResult<()> {
        let mut number = ROOT;
        let mut here = self.node(ROOT)?.depth;
        if here > DEEPEST_TREE || height > here {
            return Err(malformed());
        }
        while here > height {
            let node = self.node(number)?;
            let chosen = node
                .cells
                .iter_mut()
                .map(|child| {
                    let grown = joined(&child.sides, &cell.sides);
                    let size = area(&child.sides);
                    (area(&grown) - size, size, grown, child)
                })
                .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
            let Some((_, _, grown, child)) = chosen else {
                return Err(malformed());
            };
            child.sides = grown;
            let next = child.id;
            self.changed.insert(number);
            number = next;
            here -= 1;
        }
        self.add_cell(number, cell, height)
    }

    fn add_cell(&mut self, number: i64, cell: Cell, height: u16) -> SqlResult<()> {
        self.place(cell.id, number, height)?;
        self.node(number)?.cells.push(cell);
        self.changed.insert(number);
        if self.node(number)?.cells.len() > self.most_cells() {
            self.split(number, height)?;
        }
        Ok(())
    }

    fn new_node(&mut self, cells: Vec<Cell>, height: u16) -> SqlResult<i64> {
        self.last_node += 1;
        let number = self.last_node;
        for cell in &cells {
            self.place(cell.id, number, height)?;
        }
        self.held.insert(number, Node { depth: 0, cells });
        self.changed.insert(number);
        Ok(number)
    }

    fn split(&mut self, number: i64, height: u16) -> SqlResult<()> {
        let cells = std::mem::take(&mut self.node(number)?.cells);
        let (kept, moved) = split_cells(cells, self.shape.numbers / 2);
        let (kept_sides, moved_sides) = (around(&kept), around(&moved));
        if number == ROOT {
            let left = self.new_node(kept, height)?;
            let right = self.new_node(moved, height)?;
            let root = self.node(ROOT)?;
            root.depth += 1;
            root.cells = vec![
                Cell {
                    id: left,
                    sides: kept_sides,
                },
                Cell {
                    id: right,
                    sides: moved_sides,
                },
            ];
            self.changed.insert(ROOT);
            self.place(left, ROOT, height + 1)?;
            return self.place(right, ROOT, height + 1);
        }
        self.node(number)?.cells = kept;
        let right = self.new_node(moved, height)?;
        let parent = self.parent_of(number)?;
        let own = self
            .node(parent)?
            .cells
            .iter_mut()
            .find(|cell| cell.id == number)
            .ok_or_else(malformed)?;
        own.sides = kept_sides;
        self.changed.insert(parent);
        self.add_cell(
            parent,
            Cell {
                id: right,
                sides: moved_sides,
            },
            height + 1,
        )
    }

    /// Removes the box of a row; answers whether it was there.
    pub(crate) fn remove(&mut self, rowid: i64) -> SqlResult<bool> {
        let key = [Value::BigInt(rowid)];
        let Some(row) = self.rowids.get(self.writer, &key)? else {
            return Ok(false);
        };
        let node = row
            .get(1)
            .and_then(Value::as_integer)
            .ok_or_else(malformed)?;
        self.rowids.remove(self.writer, &key)?;
        let mut homeless = Vec::new();
        self.remove_cell(node, rowid, 0, &mut homeless)?;
        let root = self.node(ROOT)?;
        if root.depth > 0
            && let [only] = root.cells.as_slice()
        {
            let child = only.id;
            let depth = root.depth - 1;
            let cells = std::mem::take(&mut self.node(child)?.cells);
            for cell in &cells {
                self.place(cell.id, ROOT, depth)?;
            }
            *self.node(ROOT)? = Node { depth, cells };
            self.changed.insert(ROOT);
            self.drop_node(child)?;
        }
        for (cells, height) in homeless {
            for cell in cells {
                self.insert_again(cell, height)?;
            }
        }
        Ok(true)
    }

    fn insert_again(&mut self, cell: Cell, height: u16) -> SqlResult<()> {
        if height <= self.node(ROOT)?.depth {
            return self.insert_at(cell, height);
        }
        let below = std::mem::take(&mut self.node(cell.id)?.cells);
        self.drop_node(cell.id)?;
        for cell in below {
            self.insert_again(cell, height - 1)?;
        }
        Ok(())
    }

    fn drop_node(&mut self, number: i64) -> SqlResult<()> {
        self.held.remove(&number);
        self.changed.remove(&number);
        let key = [Value::BigInt(number)];
        self.nodes.remove(self.writer, &key)?;
        self.parents.remove(self.writer, &key)
    }

    fn remove_cell(
        &mut self,
        number: i64,
        cell: i64,
        height: u16,
        homeless: &mut Vec<(Vec<Cell>, u16)>,
    ) -> SqlResult<()> {
        if height > DEEPEST_TREE {
            return Err(malformed());
        }
        let least = self.most_cells() / 3;
        let node = self.node(number)?;
        let at = node
            .cells
            .iter()
            .position(|held| held.id == cell)
            .ok_or_else(malformed)?;
        node.cells.remove(at);
        let left = node.cells.len();
        let sides = around(&node.cells);
        self.changed.insert(number);
        if number == ROOT {
            return Ok(());
        }
        let parent = self.parent_of(number)?;
        if left < least {
            let cells = std::mem::take(&mut self.node(number)?.cells);
            homeless.push((cells, height));
            self.drop_node(number)?;
            return self.remove_cell(parent, number, height + 1, homeless);
        }
        self.shrink(parent, number, sides)
    }

    fn shrink(&mut self, parent: i64, child: i64, sides: Vec<f64>) -> SqlResult<()> {
        let (mut number, mut child, mut sides) = (parent, child, sides);
        for _ in 0..=DEEPEST_TREE {
            let node = self.node(number)?;
            let cell = node
                .cells
                .iter_mut()
                .find(|cell| cell.id == child)
                .ok_or_else(malformed)?;
            cell.sides = sides;
            sides = around(&node.cells);
            self.changed.insert(number);
            if number == ROOT {
                return Ok(());
            }
            child = number;
            number = self.parent_of(number)?;
        }
        Err(malformed())
    }

    /// Writes the nodes the statement changed.
    pub(crate) fn finish(self) -> SqlResult<()> {
        for number in &self.changed {
            if let Some(node) = self.held.get(number) {
                let bytes = node.encode(self.shape, self.node_bytes);
                self.nodes
                    .put(self.writer, &[Value::BigInt(*number), Value::Bytea(bytes)])?;
            }
        }
        Ok(())
    }
}

/// Cuts a full node's boxes in two groups: along the axis whose cuts have the smallest margins,
/// where the groups share the least area.
fn split_cells(cells: Vec<Cell>, dimensions: usize) -> (Vec<Cell>, Vec<Cell>) {
    let least = (cells.len() / 3).max(1);
    let mut best: Option<(f64, f64, f64, Vec<Cell>, usize)> = None;
    for dimension in 0..dimensions.max(1) {
        let mut sorted = cells.clone();
        sorted.sort_by(|a, b| {
            let side = |cell: &Cell, at: usize| cell.sides.get(2 * dimension + at).copied();
            let compared = |at: usize| {
                side(a, at)
                    .unwrap_or(0.0)
                    .total_cmp(&side(b, at).unwrap_or(0.0))
            };
            compared(0).then(compared(1))
        });
        let mut margins = 0.0;
        let mut cut: Option<(f64, f64, usize)> = None;
        for at in least..=sorted.len() - least {
            let (left, right) = (around(&sorted[..at]), around(&sorted[at..]));
            margins += margin(&left) + margin(&right);
            let (shared, size) = (shared_area(&left, &right), area(&left) + area(&right));
            if cut.is_none_or(|(least_shared, least_size, _)| {
                (shared, size) < (least_shared, least_size)
            }) {
                cut = Some((shared, size, at));
            }
        }
        let Some((shared, size, at)) = cut else {
            continue;
        };
        if best.as_ref().is_none_or(|(least, ..)| margins < *least) {
            best = Some((margins, shared, size, sorted, at));
        }
    }
    match best {
        Some((_, _, _, mut sorted, at)) => {
            let right = sorted.split_off(at);
            (sorted, right)
        }
        None => (cells, Vec::new()),
    }
}

pub(crate) fn number_in(value: &Value) -> f64 {
    value
        .to_text()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0.0)
}

/// Whether a box, or the boxes below it, may meet the constraints on its sides.
pub(crate) fn may_meet(sides: &[f64], asked: &[(usize, NativeOperator, f64)]) -> bool {
    asked.iter().all(|(side, operator, value)| {
        let pair = side - side % 2;
        let (least, most) = (sides[pair], sides[pair + 1]);
        match operator {
            NativeOperator::Equal => least <= *value && *value <= most,
            NativeOperator::Greater => most > *value,
            NativeOperator::GreaterOrEqual => most >= *value,
            NativeOperator::Less => least < *value,
            NativeOperator::LessOrEqual => least <= *value,
            _ => true,
        }
    })
}

/// The shadow tables of a tree whose rows keep `others` more columns.
pub(crate) fn tree_shadows(name: &str, others: usize) -> Vec<(&'static str, String)> {
    let more: String = (0..others).map(|at| format!(",a{at}")).collect();
    vec![
        (
            "rowid",
            format!("CREATE TABLE \"{name}_rowid\"(rowid INTEGER PRIMARY KEY,nodeno{more})"),
        ),
        (
            "node",
            format!("CREATE TABLE \"{name}_node\"(nodeno INTEGER PRIMARY KEY,data)"),
        ),
        (
            "parent",
            format!("CREATE TABLE \"{name}_parent\"(nodeno INTEGER PRIMARY KEY,parentnode)"),
        ),
    ]
}

pub(crate) fn make_root(writer: &mut dyn KeyValueWrite, name: &str, shape: Shape) -> SqlResult<()> {
    let empty = Node::default().encode(shape, shape.node_bytes());
    Shadow::open(writer, name, "node")?.put(writer, &[Value::BigInt(ROOT), Value::Bytea(empty)])
}

/// An `rtree` or `rtree_i32` table.
pub(crate) struct RTreeTable {
    name: String,
    key: String,
    sides: Vec<String>,
    others: Vec<(String, String)>,
    shape: Shape,
}

impl RTreeTable {
    pub(crate) fn new(name: &str, arguments: &[String], whole: bool) -> SqlResult<Self> {
        let mut key = None;
        let mut sides = Vec::new();
        let mut others = Vec::new();
        for argument in arguments {
            if option_in(argument).is_some() {
                return Err(wrong(format!("unrecognized option: {argument}")));
            }
            let (more, written) = match argument.trim().strip_prefix('+') {
                Some(rest) => (true, rest.trim()),
                None => (false, argument.trim()),
            };
            let (column, declared) = written
                .split_once(char::is_whitespace)
                .map_or((written, ""), |(column, declared)| {
                    (column, declared.trim())
                });
            let column = super::dequoted(column);
            if more {
                others.push((column, declared.to_owned()));
            } else if !others.is_empty() {
                return Err(wrong("Auxiliary rtree columns must be last"));
            } else if key.is_none() {
                key = Some(column);
            } else {
                sides.push(column);
            }
        }
        if sides.len() < 2 {
            return Err(wrong("Too few columns for an rtree table"));
        }
        if sides.len() > 2 * MOST_DIMENSIONS {
            return Err(wrong("Too many columns for an rtree table"));
        }
        if sides.len() % 2 == 1 {
            return Err(wrong("Wrong number of columns for an rtree table"));
        }
        Ok(Self {
            name: name.to_owned(),
            key: key.unwrap_or_default(),
            shape: Shape {
                numbers: sides.len(),
                whole,
            },
            sides,
            others,
        })
    }

    fn cell(&self, rowid: i64, values: &[Value]) -> SqlResult<Cell> {
        let sides: Vec<f64> = (0..self.sides.len())
            .map(|side| {
                let value = values.get(side + 1).map_or(0.0, number_in);
                self.shape.kept(value, side % 2 == 1)
            })
            .collect();
        for (at, side) in sides.chunks_exact(2).enumerate() {
            if side[0] > side[1] {
                return Err(wrong(format!(
                    "rtree constraint failed: {}.({}<={})",
                    self.name,
                    self.sides[2 * at],
                    self.sides[2 * at + 1]
                )));
            }
        }
        Ok(Cell { id: rowid, sides })
    }

    fn shown(&self, tree: &TreeReader<'_>, cell: &Cell) -> SqlResult<Vec<Value>> {
        let mut row = vec![Value::BigInt(cell.id)];
        row.extend(cell.sides.iter().map(|side| {
            if self.shape.whole {
                Value::BigInt(*side as i64)
            } else {
                Value::Double(*side)
            }
        }));
        if !self.others.is_empty() {
            let kept = tree.row(cell.id)?.ok_or_else(malformed)?;
            row.extend(kept.into_iter().skip(2).take(self.others.len()));
        }
        Ok(row)
    }

    fn insert(&self, tree: &mut Tree<'_>, cell: Cell, values: &[Value]) -> SqlResult<()> {
        let rowid = cell.id;
        tree.insert(cell)?;
        if !self.others.is_empty() {
            let others = values.get(1 + self.sides.len()..).unwrap_or_default();
            tree.keep_values(rowid, others)?;
        }
        Ok(())
    }
}

impl StoredTable for RTreeTable {
    fn columns(&self) -> Vec<NativeColumn> {
        let kind = if self.shape.whole { "INT" } else { "REAL" };
        std::iter::once(shown_column(&self.key, "INT"))
            .chain(self.sides.iter().map(|name| shown_column(name, kind)))
            .chain(
                self.others
                    .iter()
                    .map(|(name, declared)| shown_column(name, declared)),
            )
            .collect()
    }

    fn shadows(&self) -> Vec<(&'static str, String)> {
        tree_shadows(&self.name, self.others.len())
    }

    fn created(&self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        make_root(writer, &self.name, self.shape)
    }

    fn rows(
        &self,
        reader: &dyn KeyValueRead,
        constraints: &[NativeConstraint],
        sink: &mut NativeRowSink<'_>,
    ) -> SqlResult<()> {
        let tree = TreeReader::open(reader, &self.name, self.shape)?;
        let mut wanted = Rowids::default();
        let mut asked = Vec::new();
        for constraint in constraints {
            match constraint.column {
                None | Some(0) => wanted.narrow(constraint),
                Some(column) if column <= self.sides.len() && !constraint.value.is_null() => {
                    asked.push((
                        column - 1,
                        constraint.operator,
                        number_in(&constraint.value),
                    ));
                }
                _ => {}
            }
        }
        if let Some(rowid) = wanted.exact {
            if let Some(cell) = tree.cell(rowid)?.filter(|_| wanted.takes(rowid)) {
                sink(rowid, self.shown(&tree, &cell)?);
            }
            return Ok(());
        }
        tree.visit(&|sides| may_meet(sides, &asked), &mut |cell| {
            if !wanted.takes(cell.id) {
                return Ok(true);
            }
            let row = self.shown(&tree, &cell)?;
            Ok(sink(cell.id, row))
        })
    }

    fn change(
        &self,
        writer: &mut dyn KeyValueWrite,
        changes: Vec<NativeChange>,
    ) -> SqlResult<(usize, Option<i64>)> {
        let mut tree = Tree::open(writer, &self.name, self.shape)?;
        let (mut count, mut last) = (0, None);
        for change in changes {
            let (old, new, values, on_conflict) = match change {
                NativeChange::Delete(rowid) => {
                    count += usize::from(tree.remove(rowid)?);
                    continue;
                }
                NativeChange::Insert {
                    rowid,
                    values,
                    on_conflict,
                } => {
                    let given = values.first().and_then(Value::as_integer).or(rowid);
                    let new = match given {
                        Some(rowid) => rowid,
                        None => tree.next_rowid()?,
                    };
                    last = Some(new);
                    (None, new, values, on_conflict)
                }
                NativeChange::Update {
                    rowid,
                    new_rowid,
                    values,
                    on_conflict,
                } => {
                    let new = match values.first().and_then(Value::as_integer) {
                        Some(key) if key != rowid => key,
                        _ => new_rowid,
                    };
                    (Some(rowid), new, values, on_conflict)
                }
            };
            let cell = self.cell(new, &values)?;
            if old != Some(new) && tree.holds(new)? {
                if !settle_conflict(&self.name, &self.key, on_conflict)? {
                    continue;
                }
                tree.remove(new)?;
            }
            if let Some(old) = old {
                tree.remove(old)?;
            }
            self.insert(&mut tree, cell, &values)?;
            count += 1;
        }
        tree.finish()?;
        Ok((count, last))
    }
}

/// `rtreenode(dimensions, node)` and `rtreedepth(node)`.
pub(crate) fn function(name: &str, values: &[Value]) -> SqlResult<Value> {
    let bytes = |value: Option<&Value>| match value {
        Some(Value::Bytea(bytes)) => Ok(bytes.clone()),
        _ => Err(wrong(format!("Invalid argument to {name}()"))),
    };
    match (name, values) {
        ("rtreedepth", [node]) => {
            let bytes = bytes(Some(node))?;
            let depth = bytes.get(..2).ok_or_else(malformed)?;
            Ok(Value::BigInt(i64::from(u16::from_be_bytes([
                depth[0], depth[1],
            ]))))
        }
        ("rtreenode", [dimensions, node]) => {
            let dimensions = dimensions
                .as_integer()
                .and_then(|count| usize::try_from(count).ok())
                .filter(|count| (1..=MOST_DIMENSIONS).contains(count));
            let Some(dimensions) = dimensions else {
                return Ok(Value::Null);
            };
            let shape = Shape {
                numbers: 2 * dimensions,
                whole: false,
            };
            let node = Node::decode(&bytes(Some(node))?, shape)?;
            let cells: Vec<String> = node
                .cells
                .iter()
                .map(|cell| {
                    let sides: String = cell.sides.iter().map(|side| format!(" {side}")).collect();
                    format!("{{{}{sides}}}", cell.id)
                })
                .collect();
            Ok(Value::Text(cells.join(" ")))
        }
        _ => Err(wrong(format!(
            "wrong number of arguments to function {name}()"
        ))),
    }
}
