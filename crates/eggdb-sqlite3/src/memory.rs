//! SQLite's allocator functions. Memory they give knows its size and is freed by `sqlite3_free`,
//! whichever function of this library answered it.

use crate::abi::c_api;
use std::alloc::{Layout, alloc, dealloc, realloc};
use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};

const HEADER: usize = 16;
const MOST_BYTES: u64 = 0x7fff_ff00;

static USED: AtomicI64 = AtomicI64::new(0);
static HIGHEST: AtomicI64 = AtomicI64::new(0);
static BLOCKS: AtomicI64 = AtomicI64::new(0);
static MOST_BLOCKS: AtomicI64 = AtomicI64::new(0);
static LARGEST: AtomicI64 = AtomicI64::new(0);
static SOFT_LIMIT: AtomicI64 = AtomicI64::new(0);
static HARD_LIMIT: AtomicI64 = AtomicI64::new(0);

fn layout(bytes: usize) -> Option<Layout> {
    Layout::from_size_align(bytes.checked_add(HEADER)?, HEADER).ok()
}

fn may_grow(bytes: i64) -> bool {
    let limit = HARD_LIMIT.load(Relaxed);
    limit <= 0 || USED.load(Relaxed).saturating_add(bytes) <= limit
}

fn count(bytes: i64, blocks: i64) {
    let used = USED.fetch_add(bytes, Relaxed) + bytes;
    HIGHEST.fetch_max(used, Relaxed);
    let live = BLOCKS.fetch_add(blocks, Relaxed) + blocks;
    MOST_BLOCKS.fetch_max(live, Relaxed);
}

/// # Safety
/// `block` is the start of a whole block with room for its header.
unsafe fn past_header(block: *mut u8, bytes: usize) -> *mut c_void {
    // SAFETY: the block is aligned for its header and large enough for it.
    unsafe { block.cast::<usize>().write(bytes) };
    // SAFETY: the block holds more than its header.
    unsafe { block.add(HEADER) }.cast()
}

/// # Safety
/// `memory` came from [`allocate`] or [`resize`] and was not freed.
unsafe fn block_of(memory: *mut c_void) -> (*mut u8, usize) {
    // SAFETY: the header lies right before the memory handed out.
    let block = unsafe { memory.cast::<u8>().sub(HEADER) };
    // SAFETY: the header holds the size written when the block was made.
    let bytes = unsafe { block.cast::<usize>().read() };
    (block, bytes)
}

/// `bytes` bytes of memory for the program, or NULL for none.
pub(crate) fn allocate(bytes: u64) -> *mut c_void {
    let Some(layout) = usize::try_from(bytes)
        .ok()
        .filter(|_| bytes > 0 && bytes <= MOST_BYTES && may_grow(bytes as i64))
        .and_then(layout)
    else {
        return std::ptr::null_mut();
    };
    // SAFETY: the layout has a size above zero.
    let block = unsafe { alloc(layout) };
    if block.is_null() {
        return std::ptr::null_mut();
    }
    count(bytes as i64, 1);
    LARGEST.fetch_max(bytes as i64, Relaxed);
    // SAFETY: the block was made with room for the header.
    unsafe { past_header(block, bytes as usize) }
}

/// # Safety
/// `memory` is NULL or memory of this library, used no more.
pub(crate) unsafe fn free(memory: *mut c_void) {
    if memory.is_null() {
        return;
    }
    // SAFETY: the caller hands back memory of this library.
    let (block, bytes) = unsafe { block_of(memory) };
    if let Some(layout) = layout(bytes) {
        count(-(bytes as i64), -1);
        // SAFETY: the block was made with this layout and is freed once.
        unsafe { dealloc(block, layout) };
    }
}

/// # Safety
/// `memory` is NULL or memory of this library, used no more when the answer is not NULL.
unsafe fn resize(memory: *mut c_void, bytes: u64) -> *mut c_void {
    if memory.is_null() {
        return allocate(bytes);
    }
    if bytes == 0 {
        // SAFETY: the caller hands back memory of this library.
        unsafe { free(memory) };
        return std::ptr::null_mut();
    }
    // SAFETY: the caller hands back memory of this library.
    let (block, before) = unsafe { block_of(memory) };
    let grown = bytes as i64 - before as i64;
    if bytes > MOST_BYTES || (grown > 0 && !may_grow(grown)) {
        return std::ptr::null_mut();
    }
    let (Some(old), Some(new)) = (layout(before), layout(bytes as usize)) else {
        return std::ptr::null_mut();
    };
    // SAFETY: the block was made with `old`, and the new size is above zero and in range.
    let moved = unsafe { realloc(block, old, new.size()) };
    if moved.is_null() {
        return std::ptr::null_mut();
    }
    count(grown, 0);
    LARGEST.fetch_max(bytes as i64, Relaxed);
    // SAFETY: the moved block has room for the header.
    unsafe { past_header(moved, bytes as usize) }
}

/// A copy of `bytes` with `zeros` zero bytes after them, for the program to free.
pub(crate) fn copy_with_zeros(bytes: &[u8], zeros: usize) -> *mut c_void {
    let memory = allocate((bytes.len() + zeros) as u64);
    if memory.is_null() {
        return memory;
    }
    // SAFETY: the new memory holds the bytes and does not overlap them.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), memory.cast(), bytes.len()) };
    // SAFETY: the zeros lie within the new memory.
    let end = unsafe { memory.cast::<u8>().add(bytes.len()) };
    // SAFETY: as above.
    unsafe { end.write_bytes(0, zeros) };
    memory
}

/// A copy of `text` that ends in NUL, for the program to free.
pub(crate) fn copy_text(text: &[u8]) -> *mut c_char {
    copy_with_zeros(text, 1).cast()
}

/// What `sqlite3_status64` tells of the allocator: now and at most.
pub(crate) fn figures(operation: c_int, reset: bool) -> Option<(i64, i64)> {
    let (now, most) = match operation {
        0 => (USED.load(Relaxed), &HIGHEST),
        5 => (0, &LARGEST),
        9 => (BLOCKS.load(Relaxed), &MOST_BLOCKS),
        1..=4 | 6..=8 => return Some((0, 0)),
        _ => return None,
    };
    let highest = most.load(Relaxed);
    if reset {
        most.store(now, Relaxed);
    }
    Some((now, highest))
}

fn set_limit(limit: &AtomicI64, bytes: i64) -> i64 {
    if bytes < 0 {
        limit.load(Relaxed)
    } else {
        limit.swap(bytes, Relaxed)
    }
}

c_api! {
    /// `bytes` bytes of memory, freed with [`sqlite3_free`]; NULL for zero or fewer.
    fn sqlite3_malloc(bytes: c_int) -> *mut c_void {
        allocate(u64::try_from(bytes).unwrap_or(0))
    }

    /// As [`sqlite3_malloc`], with a 64-bit size.
    fn sqlite3_malloc64(bytes: u64) -> *mut c_void {
        allocate(bytes)
    }

    /// Makes `memory` `bytes` bytes long, moving it when it must; NULL, with the old memory still
    /// there, when there is none left. Zero or fewer bytes free it.
    fn sqlite3_realloc(memory: *mut c_void, bytes: c_int) -> *mut c_void {
        // SAFETY: the caller hands back memory of this library.
        unsafe { resize(memory, u64::try_from(bytes).unwrap_or(0)) }
    }

    /// As [`sqlite3_realloc`], with a 64-bit size.
    fn sqlite3_realloc64(memory: *mut c_void, bytes: u64) -> *mut c_void {
        // SAFETY: the caller hands back memory of this library.
        unsafe { resize(memory, bytes) }
    }

    /// Frees memory this library gave. NULL does nothing.
    fn sqlite3_free(memory: *mut c_void) {
        // SAFETY: the caller hands back memory of this library, used no more.
        unsafe { free(memory) };
    }

    /// How many bytes `memory`, from this library, has.
    fn sqlite3_msize(memory: *mut c_void) -> u64 {
        if memory.is_null() {
            return 0;
        }
        // SAFETY: the caller passes memory of this library.
        unsafe { block_of(memory) }.1 as u64
    }

    /// How many bytes programs hold of this allocator now.
    fn sqlite3_memory_used() -> i64 {
        USED.load(Relaxed)
    }

    /// The most bytes they held at once; `reset` starts counting again from now.
    fn sqlite3_memory_highwater(reset: c_int) -> i64 {
        figures(0, reset != 0).map_or(0, |(_, highest)| highest)
    }

    /// Sets the number of bytes past which memory is to be saved and answers the one before; a
    /// negative number only asks.
    fn sqlite3_soft_heap_limit64(bytes: i64) -> i64 {
        let hard = HARD_LIMIT.load(Relaxed);
        let bytes = if hard > 0 && (bytes == 0 || bytes > hard) { hard } else { bytes };
        set_limit(&SOFT_LIMIT, bytes)
    }

    /// Sets the number of bytes past which allocating fails and answers the one before; a
    /// negative number only asks, and 0 takes the limit away.
    fn sqlite3_hard_heap_limit64(bytes: i64) -> i64 {
        let before = set_limit(&HARD_LIMIT, bytes);
        let soft = SOFT_LIMIT.load(Relaxed);
        if bytes >= 0 && (soft == 0 || soft > bytes) {
            SOFT_LIMIT.store(bytes, Relaxed);
        }
        before
    }

    /// [`sqlite3_soft_heap_limit64`] as it once was.
    fn sqlite3_soft_heap_limit(bytes: c_int) {
        // SAFETY: the function takes no pointer.
        unsafe { sqlite3_soft_heap_limit64(i64::from(bytes.max(0))) };
    }

    /// Gives back memory not needed; EggDB's caches keep to their own size, so there is none.
    fn sqlite3_release_memory(_bytes: c_int) -> c_int {
        0
    }

    /// Once told programs of much memory in use; it does nothing.
    fn sqlite3_memory_alarm(
        _alarm: Option<unsafe extern "C" fn(*mut c_void, i64, c_int)>,
        _argument: *mut c_void,
        _threshold: i64,
    ) -> c_int {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_keeps_its_bytes_and_size_when_it_grows() {
        let text = copy_text(b"egg");
        // SAFETY: memory of this library.
        assert_eq!(unsafe { sqlite3_msize(text.cast()) }, 4);
        // SAFETY: as above.
        let grown = unsafe { sqlite3_realloc64(text.cast(), 4096) };
        // SAFETY: as above.
        assert_eq!(unsafe { sqlite3_msize(grown) }, 4096);
        // SAFETY: the first four bytes were copied over and end in NUL.
        let kept = unsafe { std::ffi::CStr::from_ptr(grown.cast()) };
        assert_eq!(kept, c"egg");
        // SAFETY: memory of this library, used no more.
        unsafe { sqlite3_free(grown) };
        // SAFETY: no pointer.
        assert!(unsafe { sqlite3_malloc(0) }.is_null());
        // SAFETY: no pointer.
        assert!(unsafe { sqlite3_malloc(-5) }.is_null());
    }
}
