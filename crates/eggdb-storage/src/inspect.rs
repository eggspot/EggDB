use crate::bytes::{read_u16, read_u64, write_u16, write_u64};
use crate::error::FormatError;
use crate::format::{PAGE_HEADER_SIZE, PageHeader, PageSize, PageType};
#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::prelude::*;
use crate::tree_page::{Shape, StoredValue};

const TYPE_AT: usize = 4;
const LAYOUT_AT: usize = 5;
const FLAGS_AT: usize = 6;
const LSN_AT: usize = 8;

/// What one page of a database file holds, for people and tools that look inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageInspection {
    /// The page's number.
    pub page: u64,
    /// Its header.
    pub header: PageHeader,
    /// Its whole contents, decrypted, with the header first and the checksum's four bytes zero.
    pub bytes: Vec<u8>,
    /// Its keys and children, when it is a page of a B+tree.
    pub tree: Option<TreePageInspection>,
}

/// What a page of a B+tree holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreePageInspection {
    /// Its distance from the leaves, which are at level 0.
    pub level: u8,
    /// Its entries, in key order.
    pub items: Vec<PageItem>,
    /// The lowest key the page may hold.
    pub low_fence: Vec<u8>,
    /// The key every key of the page is below, or `None` on the tree's last page.
    pub high_fence: Option<Vec<u8>>,
    /// Where the free space starts, from the start of the page.
    pub free_start: usize,
    /// Where the free space ends.
    pub free_end: usize,
    /// The bytes that removed entries left among the entries.
    pub unused_bytes: usize,
    /// The child that holds the keys from the last separator on, in an inner page.
    pub rightmost_child: Option<u64>,
}

/// One entry of a page of a B+tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageItem {
    /// Where the entry starts, from the start of the page.
    pub offset: usize,
    /// The bytes it takes on the page.
    pub bytes: usize,
    /// Its whole key, with the prefix the page keeps once.
    pub key: Vec<u8>,
    /// What the key leads to.
    pub content: PageItemContent,
}

/// What an entry's key leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageItemContent {
    /// The page that holds the keys below this separator.
    Child(u64),
    /// A value of this many bytes, on the page.
    Value(usize),
    /// A value of `bytes` bytes in overflow pages from `first_page` on.
    Overflow {
        /// The value's length.
        bytes: u64,
        /// The first page that holds it.
        first_page: u64,
    },
}

impl PageInspection {
    pub(crate) fn of(page: u64, header: PageHeader, body: &[u8]) -> Result<Self, FormatError> {
        let mut bytes = vec![0; PAGE_HEADER_SIZE];
        bytes[TYPE_AT] = header.page_type.to_byte();
        bytes[LAYOUT_AT] = header.layout;
        write_u16(&mut bytes, FLAGS_AT, header.flags);
        write_u64(&mut bytes, LSN_AT, header.lsn);
        bytes.extend_from_slice(body);
        bytes.resize(bytes.len().next_power_of_two(), 0);
        let tree = match header.page_type {
            PageType::BTreeInner | PageType::BTreeLeaf => {
                Some(TreePageInspection::of(page, header, body)?)
            }
            _ => None,
        };
        Ok(Self {
            page,
            header,
            bytes,
            tree,
        })
    }

    /// Reads the page that `bytes` holds, as [`PageInspection::bytes`] gives them.
    ///
    /// # Errors
    ///
    /// When the length is not a page size, the page's type is unknown, or a tree page's
    /// contents do not fit together.
    pub fn from_bytes(page: u64, bytes: &[u8]) -> Result<Self, FormatError> {
        let page_size = PageSize::from_log2(bytes.len().trailing_zeros() as u8)?;
        if page_size.bytes() != bytes.len() {
            return Err(FormatError::WrongLength {
                expected: page_size.bytes(),
                actual: bytes.len(),
            });
        }
        let page_type =
            PageType::from_byte(bytes[TYPE_AT]).ok_or(FormatError::UnknownPageType {
                page,
                found: bytes[TYPE_AT],
            })?;
        let header = PageHeader {
            page_type,
            layout: bytes[LAYOUT_AT],
            flags: read_u16(bytes, FLAGS_AT),
            lsn: read_u64(bytes, LSN_AT),
        };
        Self::of(page, header, &bytes[PAGE_HEADER_SIZE..])
    }
}

impl TreePageInspection {
    fn of(page: u64, header: PageHeader, body: &[u8]) -> Result<Self, FormatError> {
        let shape = Shape::parse(page, header, body)?;
        let prefix = shape.prefix(body);
        let whole = |suffix: &[u8]| [prefix, suffix].concat();
        let mut items = Vec::with_capacity(shape.count);
        for index in 0..shape.count {
            let cell = shape.cell_at(body, index)?;
            let content = if shape.is_leaf() {
                match shape.stored_value(&cell)? {
                    StoredValue::Inline(value) => PageItemContent::Value(value.len()),
                    StoredValue::Overflow(reference) => PageItemContent::Overflow {
                        bytes: reference.value_bytes,
                        first_page: reference.first_page,
                    },
                }
            } else {
                PageItemContent::Child(shape.child_at(body, index)?)
            };
            items.push(PageItem {
                offset: PAGE_HEADER_SIZE + cell.offset,
                bytes: cell.len,
                key: whole(cell.key),
                content,
            });
        }
        Ok(Self {
            level: shape.level,
            items,
            low_fence: whole(shape.low_suffix(body)),
            high_fence: shape.high_suffix(body).map(whole),
            free_start: PAGE_HEADER_SIZE + shape.slots_end(),
            free_end: PAGE_HEADER_SIZE + shape.cell_start,
            unused_bytes: shape.garbage,
            rightmost_child: if shape.is_leaf() {
                None
            } else {
                Some(shape.child_at(body, shape.count)?)
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::PageInspection;
    use crate::error::FormatError;

    #[test]
    fn bytes_that_are_no_page_are_refused() {
        assert!(PageInspection::from_bytes(1, &[]).is_err());
        assert!(PageInspection::from_bytes(1, &[0; 5000]).is_err());
        assert_eq!(
            PageInspection::from_bytes(9, &[0; 4096]),
            Err(FormatError::UnknownPageType { page: 9, found: 0 })
        );
    }

    #[test]
    fn a_tree_page_whose_fields_are_out_of_range_is_refused() {
        for filler in [0x01, 0x7f, 0xff] {
            let mut bytes = [filler; 4096];
            for page_type in [2, 3] {
                bytes[4] = page_type;
                assert!(PageInspection::from_bytes(9, &bytes).is_err());
            }
        }
    }
}
