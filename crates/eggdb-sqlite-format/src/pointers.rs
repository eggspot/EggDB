//! The pointer map of a file with auto-vacuum: who refers to each page, so pages can move off
//! the end of the file.

use crate::node::{Cell, Node, parts_of};
use crate::pager::{AutoVacuum, LARGEST_ROOT, SqliteDatabase};
use crate::{Result, TABLE_INTERIOR, damaged, u32_at};
use std::collections::BTreeSet;

const ENTRY_BYTES: usize = 5;

/// Who refers to a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Owner {
    /// It is the root of a b-tree.
    Root,
    /// It is on the free list.
    Free,
    /// It is the first overflow page of a cell on this page.
    Cell(u32),
    /// It is a later overflow page, after this one.
    Overflow(u32),
    /// It is a b-tree page whose parent is this page.
    Parent(u32),
}

impl Owner {
    fn entry(self) -> [u8; ENTRY_BYTES] {
        let (kind, page) = match self {
            Self::Root => (1, 0),
            Self::Free => (2, 0),
            Self::Cell(page) => (3, page),
            Self::Overflow(page) => (4, page),
            Self::Parent(page) => (5, page),
        };
        let mut entry = [kind, 0, 0, 0, 0];
        entry[1..].copy_from_slice(&u32::to_be_bytes(page));
        entry
    }

    fn of(entry: &[u8]) -> Result<Self> {
        let page = u32_at(entry, 1)?;
        Ok(match entry[0] {
            1 => Self::Root,
            2 => Self::Free,
            3 => Self::Cell(page),
            4 => Self::Overflow(page),
            5 => Self::Parent(page),
            _ => return Err(damaged("the pointer map holds an unknown entry")),
        })
    }
}

/// The first overflow page a cell's body names, when its payload does not fit in it.
pub(crate) fn overflow_of(database: &SqliteDatabase, kind: u8, cell: &Cell) -> Result<Option<u32>> {
    if kind == TABLE_INTERIOR {
        return Ok(None);
    }
    let parts = parts_of(kind, &cell.body)?;
    let local = database.layout.local_bytes(kind, parts.total);
    if local == parts.total {
        return Ok(None);
    }
    u32_at(&cell.body, parts.start + local).map(Some)
}

impl SqliteDatabase {
    fn entries_per_page(&self) -> u32 {
        (self.layout.usable / ENTRY_BYTES) as u32
    }

    fn pointer_page_of(&self, number: u32) -> u32 {
        let every = self.entries_per_page() + 1;
        let page = (number - 2) / every * every + 2;
        if page == self.lock_page() {
            page + 1
        } else {
            page
        }
    }

    /// Whether page `number` of this file holds pointer map entries.
    pub(crate) fn is_pointer_page(&mut self, number: u32) -> Result<bool> {
        Ok(number >= 2
            && self.header_field(LARGEST_ROOT)? != 0
            && self.pointer_page_of(number) == number)
    }

    fn pointer_place(&self, number: u32) -> Result<(u32, usize)> {
        let page = self.pointer_page_of(number);
        let index = number
            .checked_sub(page + 1)
            .ok_or_else(|| damaged("a pointer map page has no entry of its own"))?;
        let at = index as usize * ENTRY_BYTES;
        if at + ENTRY_BYTES > self.layout.usable {
            return Err(damaged("a pointer map entry lies outside its page"));
        }
        Ok((page, at))
    }

    /// Records who refers to page `number`, in a file with auto-vacuum.
    pub(crate) fn set_pointer(&mut self, number: u32, owner: Owner) -> Result<()> {
        if number < 2 || self.header_field(LARGEST_ROOT)? == 0 {
            return Ok(());
        }
        let (page, at) = self.pointer_place(number)?;
        let entry = owner.entry();
        if self.page(page)?[at..at + ENTRY_BYTES] != entry {
            self.edit_page(page)?[at..at + ENTRY_BYTES].copy_from_slice(&entry);
        }
        Ok(())
    }

    pub(crate) fn pointer(&mut self, number: u32) -> Result<Owner> {
        let (page, at) = self.pointer_place(number)?;
        Owner::of(&self.page(page)?[at..at + ENTRY_BYTES])
    }

    /// Records the pages `node`, on page `number`, refers to.
    pub(crate) fn point_children(&mut self, number: u32, node: &Node) -> Result<()> {
        if self.header_field(LARGEST_ROOT)? == 0 {
            return Ok(());
        }
        for cell in &node.cells {
            if let Some(child) = cell.child {
                self.set_pointer(child, Owner::Parent(number))?;
            }
            if let Some(overflow) = overflow_of(self, node.kind, cell)? {
                self.set_pointer(overflow, Owner::Cell(number))?;
            }
        }
        if let Some(right) = node.right {
            self.set_pointer(right, Owner::Parent(number))?;
        }
        Ok(())
    }

    /// Moves the content of page `from` to the page `to`, which nothing uses, and tells the
    /// page that refers to it.
    fn relocate(&mut self, from: u32, to: u32) -> Result<()> {
        let owner = self.pointer(from)?;
        let content = self.page(from)?.as_ref().clone();
        self.dirty.insert(to, content);
        match owner {
            Owner::Free => return Err(damaged("a free page was to be moved")),
            Owner::Root => self.moved_roots.push((from, to)),
            Owner::Overflow(before) => {
                self.edit_page(before)?[..4].copy_from_slice(&to.to_be_bytes());
            }
            Owner::Parent(parent) => {
                let mut node = self.node(parent)?;
                let index = (0..=node.cells.len())
                    .find(|index| node.child(*index) == Some(from))
                    .ok_or_else(|| damaged("the pointer map names a parent without the page"))?;
                node.set_child(index, to);
                self.put_node(parent, &node)?;
            }
            Owner::Cell(holder) => {
                let mut node = self.node(holder)?;
                let kind = node.kind;
                let mut found = false;
                for cell in &mut node.cells {
                    if overflow_of(self, kind, cell)? == Some(from) {
                        let at = cell.body.len() - 4;
                        cell.body[at..].copy_from_slice(&to.to_be_bytes());
                        found = true;
                        break;
                    }
                }
                if !found {
                    return Err(damaged("the pointer map names a cell without the page"));
                }
                self.put_node(holder, &node)?;
            }
        }
        self.set_pointer(to, owner)?;
        match owner {
            Owner::Root | Owner::Parent(_) => {
                let node = self.node(to)?;
                self.point_children(to, &node)
            }
            Owner::Cell(_) | Owner::Overflow(_) => {
                let next = u32_at(&self.page(to)?, 0)?;
                if next == 0 {
                    Ok(())
                } else {
                    self.set_pointer(next, Owner::Overflow(to))
                }
            }
            Owner::Free => Ok(()),
        }
    }

    /// A page for the root of a new b-tree: in a file with auto-vacuum the one right after the
    /// last root, whose content moves elsewhere, so roots stay at the front of the file.
    pub(crate) fn allocate_root(&mut self) -> Result<u32> {
        let largest = self.header_field(LARGEST_ROOT)?;
        if largest == 0 {
            return self.allocate();
        }
        let mut wanted = largest + 1;
        while self.is_pointer_page(wanted)? || wanted == self.lock_page() {
            wanted += 1;
        }
        let root = self.allocate()?;
        if root != wanted {
            if wanted > self.page_count {
                return Err(damaged("the header names a root past the end of the file"));
            }
            if self.pointer(wanted)? == Owner::Free {
                let mut free = self.free_pages()?;
                free.remove(&wanted);
                free.insert(root);
                self.rebuild_free_list(&free)?;
            } else {
                self.relocate(wanted, root)?;
            }
            self.dirty.insert(wanted, vec![0; self.layout.page_size]);
        }
        self.set_header_field(LARGEST_ROOT, wanted)?;
        self.set_pointer(wanted, Owner::Root)?;
        Ok(wanted)
    }

    /// Frees the page of a dropped root; in a file with auto-vacuum the last root moves into
    /// its place and `moved_roots` says so.
    pub(crate) fn release_root(&mut self, root: u32) -> Result<()> {
        let largest = self.header_field(LARGEST_ROOT)?;
        if largest == 0 {
            return self.free(root);
        }
        if largest != root {
            self.relocate(largest, root)?;
        }
        self.free(largest)?;
        let mut last = largest - 1;
        while last > 2 && (self.is_pointer_page(last)? || last == self.lock_page()) {
            last -= 1;
        }
        self.set_header_field(LARGEST_ROOT, last.max(1))
    }

    /// Moves pages off the end of a file with auto-vacuum into free ones and cuts the file, at
    /// most `most` free pages when there is a limit. Answers how many pages the file lost.
    ///
    /// # Errors
    /// The file has no auto-vacuum pointers, or its pages do not agree with them.
    pub fn give_back_free_pages(&mut self, most: Option<u32>) -> Result<u32> {
        if self.auto_vacuum()? == AutoVacuum::None {
            return Ok(0);
        }
        let mut free = self.free_pages()?;
        let mut given = 0;
        let before = self.page_count;
        while most.is_none_or(|most| given < most) && !free.is_empty() {
            let last = self.page_count;
            if last == self.lock_page() || self.is_pointer_page(last)? {
                self.drop_last_page();
                continue;
            }
            if !free.remove(&last) {
                let Some(target) = free.pop_first() else {
                    break;
                };
                self.relocate(last, target)?;
            }
            self.drop_last_page();
            given += 1;
        }
        while self.page_count > 1
            && (self.page_count == self.lock_page() || self.is_pointer_page(self.page_count)?)
        {
            self.drop_last_page();
        }
        let free: BTreeSet<u32> = free
            .into_iter()
            .filter(|page| *page <= self.page_count)
            .collect();
        self.rebuild_free_list(&free)?;
        Ok(before - self.page_count)
    }

    fn drop_last_page(&mut self) {
        self.dirty.remove(&self.page_count);
        self.page_count -= 1;
    }
}
