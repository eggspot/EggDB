//! `PRAGMA integrity_check`'s look at a file's structure, `dbstat`'s view of its pages, and what
//! can still be read from a damaged file.

use crate::node::{Node, PageLayout, parts_of};
use crate::pager::{AutoVacuum, SqliteDatabase, header_layout};
use crate::pointers::{Owner, overflow_of};
use crate::writer::{KeyOrder, compare_entries};
use crate::{
    HEADER_BYTES, MOST_DEPTH, Result, SqliteRow, SqliteValue, TABLE_INTERIOR, TABLE_LEAF,
    TextEncoding, damaged, record, u32_at,
};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

/// One b-tree to check: its root and, for an index, how its key sorts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedTree {
    /// The root page.
    pub root: u32,
    /// How each key column sorts, for an index b-tree whose order is checked.
    pub orders: Option<Vec<KeyOrder>>,
}

struct Check<'d> {
    database: &'d mut SqliteDatabase,
    used: BTreeSet<u32>,
    problems: Vec<String>,
    most: usize,
}

impl Check<'_> {
    fn report(&mut self, problem: String) {
        if self.problems.len() < self.most {
            self.problems.push(problem);
        }
    }

    fn is_full(&self) -> bool {
        self.problems.len() >= self.most
    }

    fn take(&mut self, place: &str, page: u32) -> bool {
        if page == 0 || page > self.database.page_count {
            self.report(format!("{place}: invalid page number {page}"));
            return false;
        }
        if !self.used.insert(page) {
            self.report(format!("{place}: 2nd reference to page {page}"));
            return false;
        }
        true
    }

    fn pointer_is(&mut self, place: &str, page: u32, expected: Owner) {
        if !self
            .database
            .auto_vacuum()
            .is_ok_and(|mode| mode != AutoVacuum::None)
            || page < 2
        {
            return;
        }
        match self.database.pointer(page) {
            Ok(found) if found == expected => {}
            Ok(found) => self.report(format!(
                "{place}: Bad ptr map entry key={page} expected={expected:?} got={found:?}"
            )),
            Err(_) => self.report(format!("{place}: Failed to read ptrmap key={page}")),
        }
    }

    fn free_list(&mut self) {
        match self.database.free_pages() {
            Err(error) => self.report(format!("Freelist: {error}")),
            Ok(free) => {
                let counted = self.database.free_page_count().unwrap_or(0);
                if counted as usize != free.len() {
                    self.report(format!(
                        "Freelist: size is {} but should be {counted}",
                        free.len()
                    ));
                }
                for page in free {
                    if self.take("Freelist", page) {
                        self.pointer_is("Freelist", page, Owner::Free);
                    }
                }
            }
        }
    }

    fn overflow(&mut self, place: &str, holder: u32, first: u32, bytes: usize) {
        let room = self.database.layout.usable - 4;
        let mut next = first;
        let mut owner = Owner::Cell(holder);
        for _ in 0..bytes.div_ceil(room) {
            if !self.take(place, next) {
                return;
            }
            self.pointer_is(place, next, owner);
            owner = Owner::Overflow(next);
            next = match self.database.page(next).and_then(|page| u32_at(&page, 0)) {
                Ok(next) => next,
                Err(error) => {
                    self.report(format!("{place}: {error}"));
                    return;
                }
            };
        }
        if next != 0 {
            self.report(format!(
                "{place}: overflow list length is larger than its record needs"
            ));
        }
    }

    fn table(
        &mut self,
        root: u32,
        page: u32,
        depth: usize,
        bounds: &mut Option<i64>,
    ) -> Option<usize> {
        let place = format!("Tree {root} page {page}");
        let node = self.checked_node(&place, page, depth)?;
        if !node.is_table() {
            self.report(format!("{place}: an index page inside a table"));
            return None;
        }
        let mut below = None;
        for index in 0..=node.cells.len() {
            if self.is_full() {
                return None;
            }
            let cell_place = format!("{place} cell {index}");
            if node.is_interior() {
                let child = node.child(index).unwrap_or(0);
                if self.take(&cell_place, child) {
                    self.pointer_is(&cell_place, child, Owner::Parent(page));
                    let depth_below = self.table(root, child, depth + 1, bounds);
                    if below.is_some() && depth_below.is_some() && below != depth_below {
                        self.report(format!("{cell_place}: Child page depth differs"));
                    }
                    below = below.or(depth_below);
                }
            }
            let Some(cell) = node.cells.get(index) else {
                continue;
            };
            let Ok(parts) = parts_of(node.kind, &cell.body) else {
                self.report(format!("{cell_place}: a damaged cell"));
                continue;
            };
            let rowid = parts.rowid.unwrap_or(0);
            let ordered = if node.kind == TABLE_LEAF {
                bounds.is_none_or(|last| last < rowid)
            } else {
                bounds.is_none_or(|last| last <= rowid)
            };
            if !ordered {
                self.report(format!("{cell_place}: Rowid {rowid} out of order"));
            }
            *bounds = Some(rowid);
            if let Ok(Some(first)) = overflow_of(self.database, node.kind, cell) {
                let local = self.database.layout.local_bytes(node.kind, parts.total);
                self.overflow(&cell_place, page, first, parts.total - local);
            }
        }
        Some(below.map_or(0, |depth| depth + 1))
    }

    fn index(
        &mut self,
        root: u32,
        page: u32,
        depth: usize,
        orders: Option<&[KeyOrder]>,
        last: &mut Option<Vec<SqliteValue>>,
    ) -> Option<usize> {
        let place = format!("Tree {root} page {page}");
        let node = self.checked_node(&place, page, depth)?;
        if node.is_table() {
            self.report(format!("{place}: a table page inside an index"));
            return None;
        }
        let encoding = self.database.encoding;
        let mut below = None;
        for index in 0..=node.cells.len() {
            if self.is_full() {
                return None;
            }
            let cell_place = format!("{place} cell {index}");
            if node.is_interior() {
                let child = node.child(index).unwrap_or(0);
                if self.take(&cell_place, child) {
                    self.pointer_is(&cell_place, child, Owner::Parent(page));
                    let depth_below = self.index(root, child, depth + 1, orders, last);
                    if below.is_some() && depth_below.is_some() && below != depth_below {
                        self.report(format!("{cell_place}: Child page depth differs"));
                    }
                    below = below.or(depth_below);
                }
            }
            let Some(cell) = node.cells.get(index) else {
                continue;
            };
            if let Ok(Some(first)) = overflow_of(self.database, node.kind, cell)
                && let Ok(parts) = parts_of(node.kind, &cell.body)
            {
                let local = self.database.layout.local_bytes(node.kind, parts.total);
                self.overflow(&cell_place, page, first, parts.total - local);
            }
            let values = self
                .database
                .payload_of(node.kind, cell)
                .and_then(|payload| record(&payload, encoding));
            match values {
                Err(error) => self.report(format!("{cell_place}: {error}")),
                Ok(values) => {
                    if let (Some(orders), Some(last)) = (orders, last.as_ref())
                        && compare_entries(last, &values, orders, encoding) != Ordering::Less
                    {
                        self.report(format!("{cell_place}: an entry out of order"));
                    }
                    *last = Some(values);
                }
            }
        }
        Some(below.map_or(0, |depth| depth + 1))
    }

    fn checked_node(&mut self, place: &str, page: u32, depth: usize) -> Option<Node> {
        if depth > MOST_DEPTH {
            self.report(format!("{place}: the tree is too deep"));
            return None;
        }
        match self.database.node(page) {
            Ok(node) => Some(node),
            Err(error) => {
                self.report(format!("{place}: btreeInitPage() returns error: {error}"));
                None
            }
        }
    }
}

/// A page of the file as `dbstat` and `sqlite3_analyzer` describe it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageUse {
    /// The root page of the tree it belongs to; 0 for a free page, a pointer map page or a page
    /// nothing uses.
    pub root: u32,
    /// Its path from the root: `/`, `/001/`, `/001/000+000000` for an overflow page.
    pub path: String,
    /// The page.
    pub page: u32,
    /// `internal`, `leaf`, `overflow`, `free`, `pointers` or `unused`.
    pub kind: &'static str,
    /// Its cells.
    pub cells: usize,
    /// The bytes of its cells' payloads that lie on it.
    pub payload: usize,
    /// Its unused bytes.
    pub unused: usize,
    /// The largest payload of its cells, whole.
    pub largest_payload: usize,
}

impl SqliteDatabase {
    /// Checks the file's structure and answers what is wrong, at most `most` lines: the free
    /// list, every b-tree in `trees` (page 1, the schema's own, is always checked), overflow
    /// chains, the order of keys, the pointer map, and that every page is used once.
    pub fn check_structure(&mut self, trees: &[CheckedTree], most: usize) -> Vec<String> {
        let mut check = Check {
            database: self,
            used: BTreeSet::new(),
            problems: Vec::new(),
            most,
        };
        check.free_list();
        let schema = CheckedTree {
            root: 1,
            orders: None,
        };
        for tree in std::iter::once(&schema).chain(trees) {
            let place = format!("Tree {}", tree.root);
            if !check.take(&place, tree.root) {
                continue;
            }
            check.pointer_is(&place, tree.root, Owner::Root);
            let is_table = check
                .database
                .node(tree.root)
                .is_ok_and(|node| node.is_table());
            if is_table {
                check.table(tree.root, tree.root, 0, &mut None);
            } else {
                check.index(tree.root, tree.root, 0, tree.orders.as_deref(), &mut None);
            }
        }
        for page in 1..=check.database.page_count {
            if check.is_full() {
                break;
            }
            let pointers = check.database.is_pointer_page(page).unwrap_or(false);
            if page == check.database.lock_page() {
                continue;
            }
            match (check.used.contains(&page), pointers) {
                (false, false) => check.report(format!("Page {page}: never used")),
                (true, true) => {
                    check.report(format!("Page {page}: pointer map page is referenced"));
                }
                _ => {}
            }
        }
        check.problems
    }

    /// How every page is used, the trees of `roots` first, then the free pages and the rest.
    ///
    /// # Errors
    /// A tree is damaged.
    pub fn page_uses(&mut self, roots: &[u32]) -> Result<Vec<PageUse>> {
        let mut uses = Vec::new();
        for root in roots {
            self.uses_below(*root, *root, "/".to_owned(), 0, &mut uses)?;
        }
        let mut seen: BTreeSet<u32> = uses.iter().map(|used| used.page).collect();
        let usable = self.layout.usable;
        let other = |page: u32, kind: &'static str| PageUse {
            root: 0,
            path: String::new(),
            page,
            kind,
            cells: 0,
            payload: 0,
            unused: usable,
            largest_payload: 0,
        };
        for page in self.free_pages()? {
            seen.insert(page);
            uses.push(other(page, "free"));
        }
        for page in 1..=self.page_count {
            if !seen.contains(&page) {
                let kind = if self.is_pointer_page(page)? {
                    "pointers"
                } else {
                    "unused"
                };
                uses.push(other(page, kind));
            }
        }
        Ok(uses)
    }

    fn uses_below(
        &mut self,
        root: u32,
        page: u32,
        path: String,
        depth: usize,
        uses: &mut Vec<PageUse>,
    ) -> Result<()> {
        if depth > MOST_DEPTH || uses.len() > self.page_count as usize {
            return Err(damaged("a b-tree loops or is too deep"));
        }
        let node = self.node(page)?;
        let place = uses.len();
        let mut used = PageUse {
            root,
            path: path.clone(),
            page,
            kind: if node.is_interior() {
                "internal"
            } else {
                "leaf"
            },
            cells: node.cells.len(),
            payload: 0,
            unused: self.layout.capacity(page).saturating_sub(node.space()),
            largest_payload: 0,
        };
        uses.push(used.clone());
        for (index, cell) in node.cells.iter().enumerate() {
            if node.kind == TABLE_INTERIOR {
                break;
            }
            let parts = parts_of(node.kind, &cell.body)?;
            let local = self.layout.local_bytes(node.kind, parts.total);
            used.payload += local;
            used.largest_payload = used.largest_payload.max(parts.total);
            let mut next = overflow_of(self, node.kind, cell)?.unwrap_or(0);
            let mut left = parts.total - local;
            let mut position = 0;
            while next != 0 && left > 0 {
                if uses.len() > self.page_count as usize {
                    return Err(damaged("an overflow chain loops"));
                }
                let take = left.min(self.layout.usable - 4);
                uses.push(PageUse {
                    root,
                    path: format!("{path}{index:03x}+{position:06x}"),
                    page: next,
                    kind: "overflow",
                    cells: 0,
                    payload: take,
                    unused: self.layout.usable - 4 - take,
                    largest_payload: 0,
                });
                left -= take;
                position += 1;
                next = u32_at(&self.page(next)?, 0)?;
            }
        }
        uses[place] = used;
        if node.is_interior() {
            for index in 0..=node.cells.len() {
                let child = node
                    .child(index)
                    .ok_or_else(|| damaged("a page misses a child"))?;
                self.uses_below(root, child, format!("{path}{index:03x}/"), depth + 1, uses)?;
            }
        }
        Ok(())
    }
}

/// A row a damaged file still holds on a page no table leads to.
#[derive(Debug, Clone, PartialEq)]
pub struct LostRow {
    /// The page it was found on.
    pub page: u32,
    /// The root its page led to, by the parents that are left; the page itself when none are.
    pub root: u32,
    /// The row.
    pub row: SqliteRow,
}

/// What [`recover_rows`] read from a damaged file.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RecoveredRows {
    /// The rows of each table whose root the schema names, by root page.
    pub tables: BTreeMap<u32, Vec<SqliteRow>>,
    /// The rows of pages that no named root leads to.
    pub lost: Vec<LostRow>,
}

struct Salvage<'b> {
    bytes: &'b [u8],
    layout: PageLayout,
    encoding: TextEncoding,
    pages: u32,
}

impl Salvage<'_> {
    fn page(&self, number: u32) -> Option<&[u8]> {
        let start = (number as usize)
            .checked_sub(1)?
            .checked_mul(self.layout.page_size)?;
        self.bytes.get(start..start + self.layout.page_size)
    }

    fn payload(&self, page: &[u8], at: usize, total: usize) -> Option<Vec<u8>> {
        let local = self.layout.local_bytes(TABLE_LEAF, total);
        let mut payload = page.get(at..at + local)?.to_vec();
        if local == total {
            return Some(payload);
        }
        let mut next = u32_at(page, at + local).ok()?;
        let mut seen = BTreeSet::new();
        while payload.len() < total {
            if !seen.insert(next) {
                return None;
            }
            let overflow = self.page(next)?;
            let take = (total - payload.len()).min(self.layout.usable - 4);
            payload.extend_from_slice(&overflow[4..4 + take]);
            next = u32_at(overflow, 0).ok()?;
        }
        Some(payload)
    }

    fn rows_of(&self, number: u32) -> Vec<SqliteRow> {
        let Some(page) = self.page(number) else {
            return Vec::new();
        };
        let start = if number == 1 { HEADER_BYTES } else { 0 };
        if page[start] != TABLE_LEAF {
            return Vec::new();
        }
        let count = usize::from(u16::from_be_bytes([page[start + 3], page[start + 4]]));
        let mut rows = Vec::new();
        for index in 0..count {
            let pointer = start + 8 + index * 2;
            let Some(offset) = page.get(pointer..pointer + 2) else {
                break;
            };
            let offset = usize::from(u16::from_be_bytes([offset[0], offset[1]]));
            let Some(body) = page.get(offset..self.layout.usable) else {
                continue;
            };
            let Ok(parts) = parts_of(TABLE_LEAF, body) else {
                continue;
            };
            let Some(payload) = self.payload(page, offset + parts.start, parts.total) else {
                continue;
            };
            let (Ok(values), Some(rowid)) = (record(&payload, self.encoding), parts.rowid) else {
                continue;
            };
            rows.push(SqliteRow { rowid, values });
        }
        rows
    }

    fn parents(&self) -> BTreeMap<u32, u32> {
        let mut parents = BTreeMap::new();
        for number in 1..=self.pages {
            let Some(page) = self.page(number) else {
                continue;
            };
            let start = if number == 1 { HEADER_BYTES } else { 0 };
            if page[start] != TABLE_INTERIOR {
                continue;
            }
            let count = usize::from(u16::from_be_bytes([page[start + 3], page[start + 4]]));
            let mut children = vec![u32_at(page, start + 8).unwrap_or(0)];
            for index in 0..count {
                let pointer = start + 12 + index * 2;
                let Some(offset) = page.get(pointer..pointer + 2) else {
                    break;
                };
                let offset = usize::from(u16::from_be_bytes([offset[0], offset[1]]));
                children.push(u32_at(page, offset).unwrap_or(0));
            }
            for child in children {
                if child > 1 && child <= self.pages && child != number {
                    parents.entry(child).or_insert(number);
                }
            }
        }
        parents
    }
}

/// Reads every table row a damaged file still holds, page by page, without following the trees
/// from their roots: `roots` are the tables' root pages the schema names. A cell that cannot be
/// read is left out.
///
/// # Errors
/// The first 100 bytes are not an SQLite header; [`guess_page_size`] helps with a file that
/// lost it.
pub fn recover_rows(bytes: &[u8], roots: &[u32]) -> Result<RecoveredRows> {
    let (layout, encoding) = header_layout(bytes)?;
    let pages = u32::try_from(bytes.len() / layout.page_size).unwrap_or(u32::MAX);
    let salvage = Salvage {
        bytes,
        layout,
        encoding,
        pages,
    };
    let parents = salvage.parents();
    let named: BTreeSet<u32> = roots.iter().copied().collect();
    let mut found = RecoveredRows::default();
    for number in 1..=pages {
        let rows = salvage.rows_of(number);
        if rows.is_empty() {
            continue;
        }
        let mut root = number;
        let mut steps = 0;
        while !named.contains(&root) && root != 1 && steps <= MOST_DEPTH {
            let Some(parent) = parents.get(&root) else {
                break;
            };
            root = *parent;
            steps += 1;
        }
        if named.contains(&root) || root == 1 {
            found.tables.entry(root).or_default().extend(rows);
        } else {
            found.lost.extend(rows.into_iter().map(|row| LostRow {
                page: number,
                root,
                row,
            }));
        }
    }
    for rows in found.tables.values_mut() {
        rows.sort_by_key(|row| row.rowid);
        rows.dedup_by_key(|row| row.rowid);
    }
    Ok(found)
}

/// A header for a file whose own is damaged: the page size at whose multiples the most b-tree
/// pages start.
pub fn guess_page_size(bytes: &[u8]) -> Option<usize> {
    let looks_like_a_page = |page: &[u8]| {
        matches!(page.first(), Some(2 | 5 | 10 | 13))
            && page.get(7).is_some_and(|fragments| *fragments <= 60)
            && page
                .get(5..7)
                .map(|start| usize::from(u16::from_be_bytes([start[0], start[1]])))
                .is_some_and(|start| start == 0 || start <= page.len())
    };
    (9..=16)
        .map(|bits| 1usize << bits)
        .filter(|size| bytes.len() >= size * 2)
        .map(|size| {
            let pages = bytes.len() / size;
            let good = bytes
                .chunks_exact(size)
                .skip(1)
                .filter(|page| looks_like_a_page(page))
                .count();
            (good * 1000 / pages, size)
        })
        .filter(|(share, _)| *share > 0)
        .max()
        .map(|(_, size)| size)
}
