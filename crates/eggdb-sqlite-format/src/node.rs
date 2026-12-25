use crate::writer::put_varint;
use crate::{
    HEADER_BYTES, INDEX_INTERIOR, INDEX_LEAF, Result, TABLE_INTERIOR, TABLE_LEAF, damaged, u16_at,
    u32_at, varint,
};

const LEAF_HEADER_BYTES: usize = 8;
const INTERIOR_HEADER_BYTES: usize = 12;
const CELL_POINTER_BYTES: usize = 2;
const CHILD_POINTER_BYTES: usize = 4;
const SMALLEST_CELL_BYTES: usize = 4;
pub(crate) const MOST_PAYLOAD_BYTES: usize = (1 << 30) + 1024;

/// How the pages of one file are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PageLayout {
    pub(crate) page_size: usize,
    pub(crate) usable: usize,
}

impl PageLayout {
    pub(crate) fn most_local(self, kind: u8) -> usize {
        if kind == TABLE_LEAF {
            self.usable - 35
        } else {
            (self.usable - 12) * 64 / 255 - 23
        }
    }

    /// How many bytes of a payload of `total` bytes stay in the cell of a page of `kind`.
    pub(crate) fn local_bytes(self, kind: u8, total: usize) -> usize {
        let most = self.most_local(kind);
        if total <= most {
            return total;
        }
        let least = (self.usable - 12) * 32 / 255 - 23;
        let kept = least + (total - least) % (self.usable - 4);
        if kept <= most { kept } else { least }
    }

    /// The bytes a node on page `number` may use for its header, pointers and cells.
    pub(crate) fn capacity(self, number: u32) -> usize {
        self.usable - page_start(number)
    }
}

pub(crate) fn page_start(number: u32) -> usize {
    if number == 1 { HEADER_BYTES } else { 0 }
}

/// A cell of a b-tree page: the child to its left on an interior page, and the rest of its
/// bytes as they lie in the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cell {
    pub(crate) child: Option<u32>,
    pub(crate) body: Vec<u8>,
}

impl Cell {
    fn bytes(&self) -> usize {
        (self.body.len() + self.child.map_or(0, |_| CHILD_POINTER_BYTES)).max(SMALLEST_CELL_BYTES)
    }

    pub(crate) fn space(&self) -> usize {
        self.bytes() + CELL_POINTER_BYTES
    }
}

/// The parts of a cell's body: its rowid (table trees only), its payload's length, and where
/// the payload's local bytes start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CellParts {
    pub(crate) rowid: Option<i64>,
    pub(crate) total: usize,
    pub(crate) start: usize,
}

pub(crate) fn parts_of(kind: u8, body: &[u8]) -> Result<CellParts> {
    let mut at = 0;
    if kind == TABLE_INTERIOR {
        let rowid = varint(body, &mut at)? as i64;
        return Ok(CellParts {
            rowid: Some(rowid),
            total: 0,
            start: at,
        });
    }
    let total = usize::try_from(varint(body, &mut at)?)
        .ok()
        .filter(|bytes| *bytes <= MOST_PAYLOAD_BYTES)
        .ok_or_else(|| damaged("a record is larger than any SQLite record can be"))?;
    let rowid = if kind == TABLE_LEAF {
        Some(varint(body, &mut at)? as i64)
    } else {
        None
    };
    Ok(CellParts {
        rowid,
        total,
        start: at,
    })
}

/// A decoded b-tree page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Node {
    pub(crate) kind: u8,
    pub(crate) cells: Vec<Cell>,
    pub(crate) right: Option<u32>,
}

impl Node {
    pub(crate) fn empty_leaf(kind: u8) -> Self {
        Self {
            kind,
            cells: Vec::new(),
            right: None,
        }
    }

    pub(crate) fn is_interior(&self) -> bool {
        matches!(self.kind, TABLE_INTERIOR | INDEX_INTERIOR)
    }

    pub(crate) fn is_table(&self) -> bool {
        matches!(self.kind, TABLE_INTERIOR | TABLE_LEAF)
    }

    pub(crate) fn space(&self) -> usize {
        let header = if self.is_interior() {
            INTERIOR_HEADER_BYTES
        } else {
            LEAF_HEADER_BYTES
        };
        header + self.cells.iter().map(Cell::space).sum::<usize>()
    }

    /// The child page at `index`: the cells' children in order, then the rightmost one.
    pub(crate) fn child(&self, index: usize) -> Option<u32> {
        match self.cells.get(index) {
            Some(cell) => cell.child,
            None => self.right.filter(|_| index == self.cells.len()),
        }
    }

    pub(crate) fn set_child(&mut self, index: usize, page: u32) {
        match self.cells.get_mut(index) {
            Some(cell) => cell.child = Some(page),
            None => self.right = Some(page),
        }
    }

    pub(crate) fn decode(layout: PageLayout, number: u32, page: &[u8]) -> Result<Self> {
        let start = page_start(number);
        let kind = *page.get(start).ok_or_else(|| damaged("an empty page"))?;
        if !matches!(
            kind,
            TABLE_LEAF | TABLE_INTERIOR | INDEX_LEAF | INDEX_INTERIOR
        ) {
            return Err(damaged(format!(
                "page {number} has an unknown b-tree type {kind}"
            )));
        }
        let interior = matches!(kind, TABLE_INTERIOR | INDEX_INTERIOR);
        let header = if interior {
            INTERIOR_HEADER_BYTES
        } else {
            LEAF_HEADER_BYTES
        };
        let count = usize::from(u16_at(page, start + 3)?);
        let right = if interior {
            Some(u32_at(page, start + 8)?)
        } else {
            None
        };
        let mut cells = Vec::with_capacity(count.min(layout.usable / CELL_POINTER_BYTES));
        for index in 0..count {
            let pointer = start + header + index * CELL_POINTER_BYTES;
            let offset = usize::from(u16_at(page, pointer)?);
            if offset < pointer + CELL_POINTER_BYTES || offset >= layout.usable {
                return Err(damaged(format!(
                    "a cell of page {number} lies outside its content"
                )));
            }
            let mut at = offset;
            let child = if interior {
                at += CHILD_POINTER_BYTES;
                Some(u32_at(page, offset)?)
            } else {
                None
            };
            let rest = page
                .get(at..layout.usable)
                .ok_or_else(|| damaged(format!("a cell of page {number} is cut short")))?;
            let parts = parts_of(kind, rest)?;
            let local = layout.local_bytes(kind, parts.total);
            let length = parts.start
                + local
                + if local < parts.total {
                    CHILD_POINTER_BYTES
                } else {
                    0
                };
            let body = rest
                .get(..length)
                .ok_or_else(|| damaged(format!("a cell of page {number} is cut short")))?;
            cells.push(Cell {
                child,
                body: body.to_vec(),
            });
        }
        Ok(Self { kind, cells, right })
    }

    /// Writes the node into `page`, which keeps its first 100 bytes when it is page 1 and its
    /// reserved bytes at the end.
    pub(crate) fn encode(&self, layout: PageLayout, number: u32, page: &mut [u8]) -> Result<()> {
        let overflowed = || damaged("a page overflowed");
        let start = page_start(number);
        if self.space() > layout.capacity(number) {
            return Err(overflowed());
        }
        page.get_mut(start..layout.usable)
            .ok_or_else(overflowed)?
            .fill(0);
        let header = if self.is_interior() {
            INTERIOR_HEADER_BYTES
        } else {
            LEAF_HEADER_BYTES
        };
        let mut content = layout.usable;
        let mut pointer = start + header;
        for cell in &self.cells {
            content -= cell.bytes();
            let mut at = content;
            if let Some(child) = cell.child {
                page[at..at + CHILD_POINTER_BYTES].copy_from_slice(&child.to_be_bytes());
                at += CHILD_POINTER_BYTES;
            }
            page[at..at + cell.body.len()].copy_from_slice(&cell.body);
            let offset = u16::try_from(content).map_err(|_| overflowed())?;
            page[pointer..pointer + CELL_POINTER_BYTES].copy_from_slice(&offset.to_be_bytes());
            pointer += CELL_POINTER_BYTES;
        }
        page[start] = self.kind;
        let count = u16::try_from(self.cells.len()).map_err(|_| overflowed())?;
        page[start + 3..start + 5].copy_from_slice(&count.to_be_bytes());
        let content = u16::try_from(content).unwrap_or(0);
        page[start + 5..start + 7].copy_from_slice(&content.to_be_bytes());
        if let Some(right) = self.right {
            page[start + 8..start + 12].copy_from_slice(&right.to_be_bytes());
        }
        Ok(())
    }
}

pub(crate) fn interior_key(rowid: i64) -> Vec<u8> {
    let mut body = Vec::with_capacity(9);
    put_varint(&mut body, rowid as u64);
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAYOUT: PageLayout = PageLayout {
        page_size: 512,
        usable: 500,
    };

    #[test]
    fn a_node_comes_back_from_its_page_and_leaves_the_file_header_and_reserved_bytes_alone() {
        let node = Node {
            kind: TABLE_INTERIOR,
            cells: vec![
                Cell {
                    child: Some(7),
                    body: interior_key(300),
                },
                Cell {
                    child: Some(9),
                    body: interior_key(-1),
                },
            ],
            right: Some(11),
        };
        let mut page = vec![0xEE; 512];
        node.encode(LAYOUT, 1, &mut page).unwrap();
        assert!(
            page[..100]
                .iter()
                .chain(&page[500..])
                .all(|byte| *byte == 0xEE)
        );
        assert_eq!(Node::decode(LAYOUT, 1, &page).unwrap(), node);
        assert_eq!(node.child(0), Some(7));
        assert_eq!(node.child(2), Some(11));
        assert_eq!(node.child(3), None);
    }

    #[test]
    fn a_cell_takes_at_least_four_bytes() {
        let node = Node {
            kind: INDEX_LEAF,
            cells: vec![Cell {
                child: None,
                body: vec![2, 2, 0],
            }],
            right: None,
        };
        let mut page = vec![0; 512];
        node.encode(LAYOUT, 3, &mut page).unwrap();
        assert_eq!(&page[496..500], &[2, 2, 0, 0]);
        assert_eq!(Node::decode(LAYOUT, 3, &page).unwrap(), node);
    }

    #[test]
    fn a_page_that_is_too_full_or_points_outside_itself_is_refused() {
        let cells = (0..5)
            .map(|_| Cell {
                child: None,
                body: vec![0; 120],
            })
            .collect();
        let node = Node {
            kind: INDEX_LEAF,
            cells,
            right: None,
        };
        assert!(node.encode(LAYOUT, 2, &mut vec![0; 512]).is_err());
        let mut page = vec![0; 512];
        page[0] = INDEX_LEAF;
        page[4] = 1;
        for offset in [0u16, 3, 500, 511] {
            page[8..10].copy_from_slice(&offset.to_be_bytes());
            assert!(Node::decode(LAYOUT, 2, &page).is_err(), "{offset}");
        }
    }
}
