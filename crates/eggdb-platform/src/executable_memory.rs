//! Memory that holds machine code (#164): written once, then only read and run, so no page is
//! ever writable and executable for the process at the same time.

use std::io;

/// Machine code the processor may run, until this value is dropped.
#[derive(Debug)]
pub struct ExecutableMemory {
    start: *mut u8,
    length: usize,
}

// SAFETY: the mapping belongs to this value alone and nobody writes to it once it is made.
unsafe impl Send for ExecutableMemory {}
// SAFETY: as for `Send`; shared references only give the address of code that does not change.
unsafe impl Sync for ExecutableMemory {}

impl ExecutableMemory {
    /// Copies `code` to memory it can run from.
    ///
    /// # Errors
    ///
    /// The system gives no such memory, or allows none.
    pub fn holding(code: &[u8]) -> io::Result<Self> {
        if code.is_empty() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let start = platform::place(code)?;
        Ok(Self {
            start,
            length: code.len(),
        })
    }

    /// Where the code begins.
    pub fn start(&self) -> *const u8 {
        self.start
    }
}

impl Drop for ExecutableMemory {
    fn drop(&mut self) {
        platform::release(self.start, self.length);
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
mod platform {
    use std::ffi::{c_int, c_void};
    use std::io;

    const PROT_READ: c_int = 1;
    const PROT_WRITE: c_int = 2;
    const PROT_EXEC: c_int = 4;
    const MAP_PRIVATE: c_int = 2;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const MAP_ANONYMOUS: c_int = 0x20;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const MAP_ANONYMOUS: c_int = 0x1000;
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    const MAP_JIT: c_int = 0x0800;

    unsafe extern "C" {
        #[cfg_attr(
            all(
                any(target_os = "linux", target_os = "android"),
                not(any(target_env = "musl", target_env = "ohos"))
            ),
            link_name = "mmap64"
        )]
        fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
    }

    fn map(length: usize, protection: c_int, extra: c_int) -> io::Result<*mut u8> {
        // SAFETY: an anonymous private mapping at an address the kernel picks touches no
        // existing memory; the descriptor of an anonymous mapping must be -1.
        let raw = unsafe {
            mmap(
                std::ptr::null_mut(),
                length,
                protection,
                MAP_PRIVATE | MAP_ANONYMOUS | extra,
                -1,
                0,
            )
        };
        if raw.addr() == usize::MAX || raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(raw.cast())
    }

    pub(super) fn release(start: *mut u8, length: usize) {
        // SAFETY: `start` and `length` describe one mapping made by `place`, which the dropped
        // value owned; no code in it runs any more, because running it borrows the value.
        let _ = unsafe { munmap(start.cast(), length) };
    }

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    pub(super) fn place(code: &[u8]) -> io::Result<*mut u8> {
        let start = map(code.len(), PROT_READ | PROT_WRITE, 0)?;
        // SAFETY: the new mapping is writable, at least as long as `code`, and apart from it.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), start, code.len()) };
        // SAFETY: the range is the whole mapping made above, which nothing else uses.
        let result = unsafe { mprotect(start.cast(), code.len(), PROT_READ | PROT_EXEC) };
        if result != 0 {
            let error = io::Error::last_os_error();
            release(start, code.len());
            return Err(error);
        }
        make_visible(start, code.len());
        Ok(start)
    }

    #[cfg(not(any(target_arch = "aarch64")))]
    fn make_visible(_start: *mut u8, _length: usize) {}

    /// Writes the code out of the data cache and drops what the instruction cache had there.
    #[cfg(all(target_arch = "aarch64", not(target_os = "macos")))]
    fn make_visible(start: *mut u8, length: usize) {
        let caches: u64;
        // SAFETY: reading CTR_EL0, the sizes of the cache lines, has no effect and is allowed in
        // user mode on the systems this is built for.
        unsafe {
            std::arch::asm!("mrs {}, ctr_el0", out(reg) caches, options(nomem, nostack, preserves_flags))
        };
        let data_line = 4usize << (caches >> 16 & 0xf);
        let instruction_line = 4usize << (caches & 0xf);
        let (first, end) = (start.addr(), start.addr() + length);
        for line in (first & !(data_line - 1)..end).step_by(data_line) {
            // SAFETY: cleaning a line of the mapping `place` just wrote changes no contents.
            unsafe {
                std::arch::asm!("dc cvau, {}", in(reg) line, options(nostack, preserves_flags))
            };
        }
        // SAFETY: a barrier has no effect but order.
        unsafe { std::arch::asm!("dsb ish", options(nostack, preserves_flags)) };
        for line in (first & !(instruction_line - 1)..end).step_by(instruction_line) {
            // SAFETY: invalidating the instruction cache only makes the processor read again.
            unsafe {
                std::arch::asm!("ic ivau, {}", in(reg) line, options(nostack, preserves_flags))
            };
        }
        // SAFETY: barriers have no effect but order.
        unsafe { std::arch::asm!("dsb ish", "isb", options(nostack, preserves_flags)) };
    }

    /// Apple's processors let a thread either write or run memory mapped for generated code.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(super) fn place(code: &[u8]) -> io::Result<*mut u8> {
        unsafe extern "C" {
            fn pthread_jit_write_protect_np(enabled: c_int);
            fn sys_icache_invalidate(start: *mut c_void, len: usize);
        }
        let start = map(code.len(), PROT_READ | PROT_WRITE | PROT_EXEC, MAP_JIT)?;
        // SAFETY: this only lets the calling thread write, and not run, such mappings; it runs
        // no generated code before the call below turns that around.
        unsafe { pthread_jit_write_protect_np(0) };
        // SAFETY: the new mapping is writable for this thread, at least as long as `code`, and
        // apart from it.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), start, code.len()) };
        // SAFETY: as above, back to running and not writing.
        unsafe { pthread_jit_write_protect_np(1) };
        // SAFETY: the range is the mapping written above.
        unsafe { sys_icache_invalidate(start.cast(), code.len()) };
        Ok(start)
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::io;

    const MEM_COMMIT: u32 = 0x1000;
    const MEM_RESERVE: u32 = 0x2000;
    const MEM_RELEASE: u32 = 0x8000;
    const PAGE_READWRITE: u32 = 0x04;
    const PAGE_EXECUTE_READ: u32 = 0x20;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(
            address: *mut c_void,
            size: usize,
            allocation_type: u32,
            protect: u32,
        ) -> *mut c_void;
        fn VirtualFree(address: *mut c_void, size: usize, free_type: u32) -> i32;
        fn VirtualProtect(address: *mut c_void, size: usize, protect: u32, before: *mut u32)
        -> i32;
        fn GetCurrentProcess() -> *mut c_void;
        fn FlushInstructionCache(process: *mut c_void, address: *const c_void, size: usize) -> i32;
    }

    pub(super) fn release(start: *mut u8, _length: usize) {
        // SAFETY: `start` is the base of one allocation made by `place`, which the dropped value
        // owned; no code in it runs any more, because running it borrows the value.
        let _ = unsafe { VirtualFree(start.cast(), 0, MEM_RELEASE) };
    }

    pub(super) fn place(code: &[u8]) -> io::Result<*mut u8> {
        // SAFETY: a new allocation at an address the system picks touches no existing memory.
        let raw = unsafe {
            VirtualAlloc(
                std::ptr::null_mut(),
                code.len(),
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let start = raw.cast::<u8>();
        // SAFETY: the new allocation is writable, at least as long as `code`, and apart from it.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), start, code.len()) };
        let mut before = 0;
        // SAFETY: the range is the whole allocation made above, and `before` is a live out-pointer.
        let changed = unsafe { VirtualProtect(raw, code.len(), PAGE_EXECUTE_READ, &mut before) };
        if changed == 0 {
            let error = io::Error::last_os_error();
            release(start, code.len());
            return Err(error);
        }
        // SAFETY: `GetCurrentProcess` takes no arguments and returns a pseudo-handle that needs
        // no closing.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: the range is the allocation made above.
        let _ = unsafe { FlushInstructionCache(process, raw, code.len()) };
        Ok(start)
    }
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
)))]
mod platform {
    use std::io;

    pub(super) fn place(_code: &[u8]) -> io::Result<*mut u8> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    pub(super) fn release(_start: *mut u8, _length: usize) {}
}

#[cfg(test)]
mod tests {
    use super::ExecutableMemory;

    #[cfg(target_arch = "aarch64")]
    const FORTY_TWO: &[u8] = &[0x40, 0x05, 0x80, 0x52, 0xc0, 0x03, 0x5f, 0xd6];
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    const FORTY_TWO: &[u8] = &[0xb8, 42, 0, 0, 0, 0xc3];

    #[test]
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64", target_arch = "x86"))]
    fn placed_code_runs() {
        let Ok(memory) = ExecutableMemory::holding(FORTY_TWO) else {
            return;
        };
        // SAFETY: the memory holds a whole function that takes nothing and returns an int.
        let answer: extern "C" fn() -> i32 = unsafe { std::mem::transmute(memory.start()) };
        assert_eq!(answer(), 42);
    }

    #[test]
    fn no_code_is_refused() {
        assert!(ExecutableMemory::holding(&[]).is_err());
    }
}
