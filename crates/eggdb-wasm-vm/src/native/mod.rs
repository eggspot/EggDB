//! Native code for hot modules (#164): once a module has run [`HOT_AFTER`] instructions, its
//! functions are checked against the WebAssembly validation rules, translated to machine code and
//! run directly from then on. What the interpreter bounds stays bounded: fuel is charged for every
//! run of instructions, each access compares its address with the memory's length, calls count
//! against the depth limit, and the watch is asked at the same intervals.
//!
//! A module the translator does not take, a processor it does not know and a system that gives no
//! executable memory all mean the same: the interpreter goes on.
//!
//! A function's locals and operands live in a stack of 8-byte slots apart from the thread's own
//! stack; a call's arguments are the first slots of the function it calls, which leaves its
//! results there. Between two instructions operands may wait in registers, but at every label,
//! branch, call and helper they are in their slots.

#[cfg(target_pointer_width = "64")]
mod aarch64;
mod lower;
#[cfg(target_pointer_width = "64")]
mod x86_64;

#[cfg(all(test, target_pointer_width = "64"))]
mod tests;

use crate::decode::Module;
use crate::run::{Instance, Limits, Trap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// Machine code that may be run.
pub trait ExecutableCode: Send + Sync {
    /// Where the code begins; it stays there, unchanged, as long as this value lives.
    fn start(&self) -> *const u8;
}

/// Puts machine code where the processor may run it; `None` where the system does not allow it.
pub type PlaceCode = fn(&[u8]) -> Option<Box<dyn ExecutableCode>>;

static PLACE: OnceLock<PlaceCode> = OnceLock::new();

/// Lets hot modules run as native code, which `place` makes executable. Without it, and after the
/// first call, nothing changes.
pub fn compile_with(place: PlaceCode) {
    let _ = PLACE.set(place);
}

const HOT_AFTER: u64 = 200_000;
const MOST_CODE_BYTES: usize = 4 << 20;
const VALUE_SLOTS: usize = 1 << 17;
const MOST_NATIVE_DEPTH: usize = 1 << 14;

const TRAP_IN_INSTANCE: u32 = 255;
const OUT_OF_FUEL: u32 = 1;
const UNREACHABLE: u32 = 2;
const OUT_OF_BOUNDS: u32 = 3;
const DIVIDE_BY_ZERO: u32 = 4;
const INTEGER_OVERFLOW: u32 = 5;
const UNDEFINED_ELEMENT: u32 = 6;
const UNINITIALIZED_ELEMENT: u32 = 7;
const TYPE_MISMATCH: u32 = 8;
const TOO_DEEP: u32 = 9;

fn trap_of(code: u32) -> Trap {
    match code {
        OUT_OF_FUEL => Trap::OutOfFuel,
        UNREACHABLE => Trap::Unreachable,
        OUT_OF_BOUNDS => Trap::MemoryOutOfBounds,
        DIVIDE_BY_ZERO => Trap::DivideByZero,
        INTEGER_OVERFLOW => Trap::IntegerOverflow,
        UNDEFINED_ELEMENT => Trap::UndefinedElement,
        UNINITIALIZED_ELEMENT => Trap::UninitializedElement,
        TYPE_MISMATCH => Trap::IndirectCallTypeMismatch,
        TOO_DEEP => Trap::CallDepth,
        _ => Trap::Invalid("native code stopped for no known reason"),
    }
}

/// A function in the table as native code reads it: where it begins, null for an empty element,
/// and the number of its type, the same for equal types.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct TableEntry {
    code: *const u8,
    type_number: u64,
}

/// A helper's answer is 0 to go on, or the code of a trap.
#[cfg(target_arch = "x86_64")]
type HelperCall = unsafe extern "sysv64" fn(*mut Context, u32, *mut u64) -> u32;
#[cfg(not(target_arch = "x86_64"))]
type HelperCall = unsafe extern "C" fn(*mut Context, u32, *mut u64) -> u32;

#[cfg(target_arch = "x86_64")]
type EnterCall = unsafe extern "sysv64" fn(*mut Context, *mut u64, *const u8) -> u32;
#[cfg(not(target_arch = "x86_64"))]
type EnterCall = unsafe extern "C" fn(*mut Context, *mut u64, *const u8) -> u32;

/// What native code reaches through one register while it runs. The first four fields are loaded
/// in pairs, in this order.
#[repr(C)]
struct Context {
    memory: *mut u8,
    memory_bytes: u64,
    fuel: i64,
    watched_at: i64,
    stack_end: *mut u64,
    globals: *mut u64,
    table: *const TableEntry,
    table_length: u64,
    depth_left: i64,
    stack_pointer: u64,
    helpers: [HelperCall; 6],
    instance: *mut Instance<'static>,
}

/// What native code asks the host to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Helper {
    /// The fuel passed the watch's mark.
    Check,
    /// Calls the imported function with the number given.
    Import,
    Grow,
    CopyMemory,
    FillMemory,
    /// An instruction with no short translation, by its opcode; `0xfc00` and its number for a
    /// saturating conversion.
    Slow,
}

impl Helper {
    fn offset(self) -> u32 {
        std::mem::offset_of!(Context, helpers) as u32 + 8 * self as u32
    }
}

const MEMORY: u32 = std::mem::offset_of!(Context, memory) as u32;
const MEMORY_BYTES: u32 = std::mem::offset_of!(Context, memory_bytes) as u32;
const FUEL: u32 = std::mem::offset_of!(Context, fuel) as u32;
const WATCHED_AT: u32 = std::mem::offset_of!(Context, watched_at) as u32;
const STACK_END: u32 = std::mem::offset_of!(Context, stack_end) as u32;
const GLOBALS: u32 = std::mem::offset_of!(Context, globals) as u32;
const TABLE: u32 = std::mem::offset_of!(Context, table) as u32;
const TABLE_LENGTH: u32 = std::mem::offset_of!(Context, table_length) as u32;
const DEPTH_LEFT: u32 = std::mem::offset_of!(Context, depth_left) as u32;
const STACK_POINTER: u32 = std::mem::offset_of!(Context, stack_pointer) as u32;

/// The code of a module: the way in, and where each of its functions begins, the imported ones
/// first.
struct Compiled {
    code: Box<dyn ExecutableCode>,
    enter: u32,
    functions: Vec<u32>,
}

/// How hot a module is, and its native code once it was hot enough to try.
#[derive(Default)]
pub(crate) struct NativeCode {
    instructions: AtomicU64,
    compiled: OnceLock<Option<Arc<Compiled>>>,
}

impl std::fmt::Debug for NativeCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeCode")
            .field("instructions", &self.instructions)
            .field("is_native", &self.is_ready())
            .finish()
    }
}

impl Clone for NativeCode {
    fn clone(&self) -> Self {
        Self {
            instructions: AtomicU64::new(self.instructions.load(Ordering::Relaxed)),
            compiled: self.compiled.clone(),
        }
    }
}

impl PartialEq for NativeCode {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for NativeCode {}

impl NativeCode {
    pub(crate) fn is_ready(&self) -> bool {
        matches!(self.compiled.get(), Some(Some(_)))
    }
}

impl Module {
    /// Counts instructions the module ran, and translates it when it has become hot.
    pub(crate) fn ran(&self, instructions: u64) {
        if self.native.compiled.get().is_some() {
            return;
        }
        let before = self
            .native
            .instructions
            .fetch_add(instructions, Ordering::Relaxed);
        if before.saturating_add(instructions) >= HOT_AFTER {
            self.compile();
        }
    }

    /// Translates the module to native code now, if [`compile_with`] was called and the module and
    /// the machine allow it; whether its functions run natively from now on.
    pub fn compile(&self) -> bool {
        self.native
            .compiled
            .get_or_init(|| self.compiled().map(Arc::new))
            .is_some()
    }

    fn compiled(&self) -> Option<Compiled> {
        let place = PLACE.get()?;
        let size: usize = self
            .functions
            .iter()
            .map(|function| function.code.len())
            .sum();
        if size > MOST_CODE_BYTES {
            return None;
        }
        #[cfg(all(
            target_arch = "aarch64",
            target_endian = "little",
            target_pointer_width = "64"
        ))]
        let translated = lower::translate::<aarch64::Assembler>(self);
        #[cfg(all(target_arch = "x86_64", target_pointer_width = "64"))]
        let translated = lower::translate::<x86_64::Assembler>(self);
        #[cfg(not(any(
            all(
                target_arch = "aarch64",
                target_endian = "little",
                target_pointer_width = "64"
            ),
            all(target_arch = "x86_64", target_pointer_width = "64")
        )))]
        let translated: Option<lower::Translated> = None;
        let translated = translated?;
        Some(Compiled {
            code: place(&translated.code)?,
            enter: translated.enter,
            functions: translated.functions,
        })
    }

    pub(crate) fn type_number(&self, type_index: u32) -> u64 {
        let wanted = self.types.get(type_index as usize);
        self.types
            .iter()
            .position(|known| Some(known) == wanted)
            .map_or(u64::MAX, |at| at as u64)
    }
}

impl Compiled {
    fn address(&self, offset: u32) -> *const u8 {
        self.code.start().wrapping_add(offset as usize)
    }

    fn table(&self, module: &Module, table: &[Option<u32>]) -> Vec<TableEntry> {
        let empty = TableEntry {
            code: std::ptr::null(),
            type_number: u64::MAX,
        };
        table
            .iter()
            .map(|element| {
                let Some(index) = *element else {
                    return empty;
                };
                let (Some(offset), Some(type_index)) = (
                    self.functions.get(index as usize),
                    module.type_index_of(index),
                ) else {
                    return empty;
                };
                TableEntry {
                    code: self.address(*offset),
                    type_number: module.type_number(type_index),
                }
            })
            .collect()
    }
}

/// What an instance keeps for native code between calls.
#[derive(Debug, Default)]
pub(crate) struct NativeState {
    values: Vec<u64>,
    table: Option<Vec<TableEntry>>,
    scratch: Vec<u64>,
    trap: Option<Trap>,
}

impl Instance<'_> {
    /// Runs the function `index` as native code, its arguments on `stack` and its results after
    /// it; `false` when the module has none.
    pub(crate) fn run_natively(
        &mut self,
        index: u32,
        stack: &mut Vec<u64>,
        fuel: &mut u64,
        depth: usize,
        limits: &Limits,
    ) -> Result<bool, Trap> {
        let module = Arc::clone(self.module());
        let Some(Some(compiled)) = module.native.compiled.get() else {
            return Ok(false);
        };
        let compiled = Arc::clone(compiled);
        let (Some(offset), Some(signature)) = (
            compiled.functions.get(index as usize),
            module.signature_of(index),
        ) else {
            return Err(Trap::Invalid("a call to a function that does not exist"));
        };
        let first = stack
            .len()
            .checked_sub(signature.params.len())
            .ok_or(Trap::Invalid("too few values for a call"))?;
        let table = match self.native.table.take() {
            Some(table) => table,
            None => compiled.table(&module, self.table()),
        };
        let mut values = std::mem::take(&mut self.native.values);
        if values.is_empty() {
            values = vec![0; VALUE_SLOTS];
        }
        values[..signature.params.len()].copy_from_slice(&stack[first..]);
        stack.truncate(first);
        let mut context = Context {
            memory: self.memory_mut().as_mut_ptr(),
            memory_bytes: self.memory_mut().len() as u64,
            fuel: i64::try_from(*fuel).unwrap_or(i64::MAX),
            watched_at: i64::try_from(self.watched_at()).unwrap_or(i64::MAX),
            stack_end: values.as_mut_ptr_range().end,
            globals: self.globals_mut().as_mut_ptr(),
            table: table.as_ptr(),
            table_length: table.len() as u64,
            depth_left: limits
                .max_call_depth
                .saturating_sub(depth)
                .min(MOST_NATIVE_DEPTH) as i64,
            stack_pointer: 0,
            helpers: [check, import, grow, copy_memory, fill_memory, slow],
            instance: std::ptr::from_mut(self).cast(),
        };
        // SAFETY: `enter` is where the way in of this module's code begins, which `translate`
        // made with exactly this signature.
        let enter: EnterCall = unsafe { std::mem::transmute(compiled.address(compiled.enter)) };
        // SAFETY: the context, the values, the table, the globals and the memory it points to
        // live until the call returns, and nothing else uses them meanwhile: helpers reach the
        // instance only through the context. The code was translated from functions that passed
        // validation, checks each address against the memory's length and each frame against the
        // end of the values, and is kept alive by `compiled`.
        let code = unsafe {
            enter(
                &raw mut context,
                values.as_mut_ptr(),
                compiled.address(*offset),
            )
        };
        *fuel = u64::try_from(context.fuel).unwrap_or(0);
        let outcome = match code {
            0 => {
                stack.extend_from_slice(&values[..signature.results.len()]);
                Ok(true)
            }
            TRAP_IN_INSTANCE => Err(self.native.trap.take().unwrap_or(Trap::Unreachable)),
            code => Err(trap_of(code)),
        };
        self.native.values = values;
        self.native.table = Some(table);
        outcome
    }

    fn stopped(&mut self, trap: Trap) -> u32 {
        self.native.trap = Some(trap);
        TRAP_IN_INSTANCE
    }

    fn native_check(&mut self, context: &mut Context) -> u32 {
        let Ok(fuel) = u64::try_from(context.fuel) else {
            return OUT_OF_FUEL;
        };
        if fuel == 0 {
            context.watched_at = -1;
            return 0;
        }
        match self.asked_to_go_on(fuel) {
            Ok(()) => {
                context.watched_at = i64::try_from(self.watched_at()).unwrap_or(i64::MAX);
                0
            }
            Err(trap) => self.stopped(trap),
        }
    }

    fn native_import(&mut self, context: &mut Context, index: u32, slots: &mut dyn Slots) -> u32 {
        let module = Arc::clone(self.module());
        let Some(signature) = module.signature_of(index) else {
            return UNREACHABLE;
        };
        let mut stack = std::mem::take(&mut self.native.scratch);
        stack.clear();
        stack.extend((0..signature.params.len()).map(|at| slots.get(at)));
        let mut fuel = u64::try_from(context.fuel).unwrap_or(0);
        let outcome = self.call_host(index as usize, &mut stack, &mut fuel);
        context.fuel = i64::try_from(fuel).unwrap_or(i64::MAX);
        let code = match outcome {
            Ok(()) => {
                for (at, value) in stack.iter().enumerate() {
                    slots.set(at, *value);
                }
                0
            }
            Err(trap) => self.stopped(trap),
        };
        self.native.scratch = stack;
        code
    }

    fn native_grow(&mut self, context: &mut Context, slots: &mut dyn Slots) -> u32 {
        let answer = self.grow_memory(slots.get(0) as u32);
        slots.set(0, u64::from(answer));
        context.memory = self.memory_mut().as_mut_ptr();
        context.memory_bytes = self.memory_mut().len() as u64;
        0
    }

    fn native_bulk(&mut self, context: &mut Context, copies: bool, slots: &mut dyn Slots) -> u32 {
        let mut fuel = u64::try_from(context.fuel).unwrap_or(0);
        let (first, second, length) = (slots.get(0) as u32, slots.get(1), slots.get(2) as u32);
        let outcome = if copies {
            self.copy_within_memory(first, second as u32, length, &mut fuel)
        } else {
            self.fill_memory(first, second as u8, length, &mut fuel)
        };
        context.fuel = i64::try_from(fuel).unwrap_or(i64::MAX);
        outcome.map_or_else(|trap| self.stopped(trap), |()| 0)
    }

    fn native_slow(&mut self, opcode: u32, slots: &mut dyn Slots) -> u32 {
        let mut stack = std::mem::take(&mut self.native.scratch);
        stack.clear();
        let outcome = match u8::try_from(opcode) {
            Ok(opcode @ 0x67..=0x7b) => {
                stack.push(counted_bits(opcode, slots.get(0)));
                Ok(())
            }
            Ok(opcode) => {
                stack.extend((0..lower::operands_of(opcode)).map(|at| slots.get(at)));
                crate::float::apply(opcode, &mut stack)
            }
            Err(_) => {
                stack.push(slots.get(0));
                crate::float::saturating(opcode & 0xff, &mut stack)
            }
        };
        let code = match (outcome, stack.last()) {
            (Ok(()), Some(value)) => {
                slots.set(0, *value);
                0
            }
            (Ok(()), None) => UNREACHABLE,
            (Err(trap), _) => self.stopped(trap),
        };
        self.native.scratch = stack;
        code
    }
}

fn counted_bits(opcode: u8, value: u64) -> u64 {
    let narrow = value as u32;
    u64::from(match opcode {
        0x67 => narrow.leading_zeros(),
        0x68 => narrow.trailing_zeros(),
        0x69 => narrow.count_ones(),
        0x79 => value.leading_zeros(),
        0x7a => value.trailing_zeros(),
        _ => value.count_ones(),
    })
}

/// The operands of a helper, in their slots.
trait Slots {
    fn get(&self, at: usize) -> u64;
    fn set(&mut self, at: usize, value: u64);
}

struct RawSlots(*mut u64);

impl Slots for RawSlots {
    fn get(&self, at: usize) -> u64 {
        // SAFETY: the translator gives a helper the address of its first operand's slot, and the
        // slots of its operands and results are inside the frame that was checked on entry.
        unsafe { self.0.add(at).read() }
    }

    fn set(&mut self, at: usize, value: u64) {
        // SAFETY: as in `get`.
        unsafe { self.0.add(at).write(value) }
    }
}

macro_rules! helper {
    ($name:ident, |$instance:ident, $context:ident, $immediate:ident, $slots:ident| $body:expr) => {
        #[cfg(target_arch = "x86_64")]
        unsafe extern "sysv64" fn $name(
            context: *mut Context,
            $immediate: u32,
            slots: *mut u64,
        ) -> u32 {
            let mut raw = RawSlots(slots);
            let $slots: &mut dyn Slots = &mut raw;
            // SAFETY: native code passes on the context `run_natively` gave it, which lives on
            // that function's stack and is not used there while native code runs.
            let $context = unsafe { &mut *context };
            // SAFETY: the context's instance is the one `run_natively` borrowed for the call,
            // which it does not touch while native code runs.
            let $instance = unsafe { &mut *$context.instance };
            $body
        }

        #[cfg(not(target_arch = "x86_64"))]
        unsafe extern "C" fn $name(context: *mut Context, $immediate: u32, slots: *mut u64) -> u32 {
            let mut raw = RawSlots(slots);
            let $slots: &mut dyn Slots = &mut raw;
            // SAFETY: native code passes on the context `run_natively` gave it, which lives on
            // that function's stack and is not used there while native code runs.
            let $context = unsafe { &mut *context };
            // SAFETY: the context's instance is the one `run_natively` borrowed for the call,
            // which it does not touch while native code runs.
            let $instance = unsafe { &mut *$context.instance };
            $body
        }
    };
}

helper!(check, |instance, context, _immediate, _slots| instance
    .native_check(context));
helper!(import, |instance, context, index, slots| instance
    .native_import(context, index, slots));
helper!(grow, |instance, context, _immediate, slots| instance
    .native_grow(context, slots));
helper!(copy_memory, |instance, context, _immediate, slots| instance
    .native_bulk(context, true, slots));
helper!(fill_memory, |instance, context, _immediate, slots| instance
    .native_bulk(context, false, slots));
helper!(slow, |instance, _context, opcode, slots| instance
    .native_slow(opcode, slots));
