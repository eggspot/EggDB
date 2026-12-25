//! From a function's WebAssembly to one processor's instructions, in one pass that validates as it
//! goes: every operand has a known type and height, so the code never needs to check either.

use super::{
    DIVIDE_BY_ZERO, Helper, INTEGER_OVERFLOW, OUT_OF_BOUNDS, TOO_DEEP, TYPE_MISMATCH,
    UNDEFINED_ELEMENT, UNINITIALIZED_ELEMENT, UNREACHABLE,
};
use crate::decode::{F32, F64, FuncType, Function, I32, I64, Module, Reader, WasmError};

pub(super) type Register = u8;

/// A place in the code that jumps go to, known once it is bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Label(pub(super) usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Arithmetic {
    Add,
    Subtract,
    Multiply,
    And,
    Or,
    Xor,
    ShiftLeft,
    ShiftRightSigned,
    ShiftRight,
    RotateLeft,
    RotateRight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Division {
    pub(super) signed: bool,
    pub(super) remainder: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Condition {
    Equal,
    NotEqual,
    Less,
    Below,
    Greater,
    Above,
    LessOrEqual,
    BelowOrEqual,
    GreaterOrEqual,
    AboveOrEqual,
}

impl Condition {
    pub(super) fn negated(self) -> Self {
        match self {
            Self::Equal => Self::NotEqual,
            Self::NotEqual => Self::Equal,
            Self::Less => Self::GreaterOrEqual,
            Self::GreaterOrEqual => Self::Less,
            Self::Below => Self::AboveOrEqual,
            Self::AboveOrEqual => Self::Below,
            Self::Greater => Self::LessOrEqual,
            Self::LessOrEqual => Self::Greater,
            Self::Above => Self::BelowOrEqual,
            Self::BelowOrEqual => Self::Above,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FloatArithmetic {
    Add,
    Subtract,
    Multiply,
    Divide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FloatCondition {
    Equal,
    NotEqual,
    Less,
    Greater,
    LessOrEqual,
    GreaterOrEqual,
}

/// A change of a register in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Extension {
    /// The low byte with its sign.
    Byte,
    Half,
    Word,
    /// The low word, zeros above.
    ZeroWord,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Load {
    pub(super) size: u32,
    pub(super) signed: bool,
    pub(super) wide: bool,
}

/// One processor's instructions. Registers hold a value's bits, those of a 32-bit value with zeros
/// above; `wide` is whether an operation is on 64 bits.
pub(super) trait Target {
    /// The registers operands may wait in; a helper may change them.
    const POOL: &'static [Register];
    /// A register for a moment's use, never an operand's.
    const SPARE: Register;

    fn new() -> Self;
    fn new_label(&mut self) -> Label;
    fn bind(&mut self, label: Label);
    fn position(&self) -> u32;
    /// The way in from the host and the way out to it, and the routine that asks the watch.
    fn frame_the_module(&mut self);
    /// A function that calls the imported function `index`.
    fn import(&mut self, index: u32);
    /// Checks the depth and the frame, whose size [`Target::set_frame`] tells later, and clears
    /// the locals that are not parameters.
    fn enter_function(&mut self, parameters: u32, locals: u32, too_deep: Label) -> usize;
    fn set_frame(&mut self, at: usize, slots: u32);
    fn leave_function(&mut self);
    /// Takes fuel for a run of instructions, whose number [`Target::set_charge`] tells later, and
    /// asks the watch when it is time; operands are in their slots.
    fn charge(&mut self) -> usize;
    fn set_charge(&mut self, at: usize, instructions: u32);
    fn load_slot(&mut self, to: Register, slot: u32);
    fn store_slot(&mut self, slot: u32, from: Register);
    fn constant(&mut self, to: Register, value: u64);
    fn arithmetic(&mut self, operation: Arithmetic, wide: bool, to: Register, right: Register);
    fn add_constant(&mut self, wide: bool, to: Register, right: u32, subtract: bool);
    fn divide(
        &mut self,
        division: Division,
        wide: bool,
        to: Register,
        right: Register,
        by_zero: Label,
        overflow: Label,
    );
    fn compare(&mut self, wide: bool, left: Register, right: Register);
    fn compare_constant(&mut self, wide: bool, left: Register, right: u32);
    fn set(&mut self, to: Register, condition: Condition);
    fn jump(&mut self, label: Label);
    fn jump_if(&mut self, condition: Condition, label: Label);
    /// `to` becomes `first` when `condition` is not 0, or `second`; `to` is neither of them.
    fn select(&mut self, to: Register, condition: Register, first: Register, second: Register);
    fn extend(&mut self, extension: Extension, wide: bool, register: Register);
    /// Counts leading or trailing zeros in place; `false` when it takes the helper.
    fn count_zeros(&mut self, leading: bool, wide: bool, register: Register) -> bool;
    /// Adds `offset` to the address in `register`, which must leave `size` bytes in the memory.
    fn address(&mut self, register: Register, offset: u32, size: u32, outside: Label);
    fn load(&mut self, load: Load, to: Register, address: Register);
    fn store(&mut self, size: u32, address: Register, value: Register);
    fn memory_pages(&mut self, to: Register);
    fn load_global(&mut self, to: Register, index: u32);
    fn store_global(&mut self, index: u32, from: Register);
    fn float_arithmetic(
        &mut self,
        operation: FloatArithmetic,
        wide: bool,
        to: Register,
        right: Register,
    );
    fn compare_floats(
        &mut self,
        condition: FloatCondition,
        wide: bool,
        to: Register,
        right: Register,
    );
    fn square_root(&mut self, wide: bool, register: Register);
    fn float_of_integer(&mut self, from_wide: bool, to_wide: bool, register: Register);
    /// Turns a double into a single, or the other way when `to_wide`.
    fn resize_float(&mut self, to_wide: bool, register: Register);
    fn call(&mut self, function: Label, first_slot: u32);
    /// Calls the element whose number `element` holds; the traps are an element past the end, an
    /// empty one, and one of another type.
    fn call_element(
        &mut self,
        element: Register,
        type_number: u64,
        first_slot: u32,
        traps: [Label; 3],
    );
    fn helper(&mut self, helper: Helper, immediate: u32, first_slot: u32);
    /// Leaves for the host with a trap's code.
    fn leave_with(&mut self, code: u32);
    /// The code with every jump in place; `None` when one is too far away.
    fn finish(self) -> Option<Vec<u8>>;
}

/// Why a module stays with the interpreter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct NotTranslated;

impl From<WasmError> for NotTranslated {
    fn from(_: WasmError) -> Self {
        Self
    }
}

type Lowered<T> = Result<T, NotTranslated>;

pub(super) struct Translated {
    pub(super) code: Vec<u8>,
    pub(super) enter: u32,
    pub(super) functions: Vec<u32>,
}

const MOST_SLOTS: usize = 4000;
const MOST_GLOBALS: u32 = 4000;
const LONGEST_RUN: u32 = 4000;
const SMALL_CONSTANT: u64 = 4096;
const SATURATING: u32 = 0xfc00;

pub(super) fn translate<T: Target>(module: &Module) -> Option<Translated> {
    let mut target = T::new();
    let labels: Vec<Label> = (0..module.function_count())
        .map(|_| target.new_label())
        .collect();
    let enter = target.position();
    target.frame_the_module();
    let mut functions = Vec::with_capacity(labels.len());
    for (index, label) in labels.iter().take(module.imports.len()).enumerate() {
        functions.push(target.position());
        target.bind(*label);
        target.import(index as u32);
    }
    for (function, label) in module
        .functions
        .iter()
        .zip(labels.iter().skip(module.imports.len()))
    {
        functions.push(target.position());
        target.bind(*label);
        Lowering::of(module, function, &labels, &mut target)?
            .run()
            .ok()?;
    }
    Some(Translated {
        code: target.finish()?,
        enter,
        functions,
    })
}

/// How many operands the instruction `opcode`, one [`Helper::Slow`] runs, takes.
pub(super) fn operands_of(opcode: u8) -> usize {
    plain_signature(opcode).map_or(0, |(parameters, _)| parameters.len())
}

/// What an instruction that only computes takes and gives.
fn plain_signature(opcode: u8) -> Option<(&'static [u8], u8)> {
    const ONE_I32: &[u8] = &[I32];
    const TWO_I32: &[u8] = &[I32, I32];
    const ONE_I64: &[u8] = &[I64];
    const TWO_I64: &[u8] = &[I64, I64];
    const ONE_F32: &[u8] = &[F32];
    const TWO_F32: &[u8] = &[F32, F32];
    const ONE_F64: &[u8] = &[F64];
    const TWO_F64: &[u8] = &[F64, F64];
    Some(match opcode {
        0x45 | 0x67..=0x69 | 0xc0 | 0xc1 => (ONE_I32, I32),
        0x46..=0x4f | 0x6a..=0x78 => (TWO_I32, I32),
        0x50 | 0xa7 => (ONE_I64, I32),
        0x51..=0x5a => (TWO_I64, I32),
        0x5b..=0x60 => (TWO_F32, I32),
        0x61..=0x66 => (TWO_F64, I32),
        0x79..=0x7b | 0xc2..=0xc4 => (ONE_I64, I64),
        0x7c..=0x8a => (TWO_I64, I64),
        0x8b..=0x91 => (ONE_F32, F32),
        0x92..=0x98 => (TWO_F32, F32),
        0x99..=0x9f => (ONE_F64, F64),
        0xa0..=0xa6 => (TWO_F64, F64),
        0xa8 | 0xa9 | 0xbc => (ONE_F32, I32),
        0xaa | 0xab => (ONE_F64, I32),
        0xac | 0xad => (ONE_I32, I64),
        0xae | 0xaf => (ONE_F32, I64),
        0xb0 | 0xb1 | 0xbd => (ONE_F64, I64),
        0xb2 | 0xb3 | 0xbe => (ONE_I32, F32),
        0xb4 | 0xb5 => (ONE_I64, F32),
        0xb6 => (ONE_F64, F32),
        0xb7 | 0xb8 => (ONE_I32, F64),
        0xb9 | 0xba | 0xbf => (ONE_I64, F64),
        0xbb => (ONE_F32, F64),
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Its own slot in the frame.
    Slot,
    Constant(u64),
    /// Still what this local holds.
    Local(u32),
    Register(Register),
}

#[derive(Debug, Clone, Copy)]
struct Operand {
    value_type: u8,
    place: Place,
}

/// A block, loop, `if` or the function's body that is open.
struct Open {
    is_loop: bool,
    /// Operands below the block's own.
    height: usize,
    parameters: Vec<u8>,
    results: Vec<u8>,
    /// Where a branch to it goes: a loop's start, the others' end.
    target: Label,
    /// Where an `if` goes when its condition is 0, until its `else`.
    otherwise: Option<Label>,
}

struct Lowering<'m, T: Target> {
    module: &'m Module,
    target: &'m mut T,
    functions: &'m [Label],
    reader: Reader<'m>,
    locals: Vec<u8>,
    results: &'m [u8],
    parameters: u32,
    operands: Vec<Operand>,
    free: Vec<Register>,
    open: Vec<Open>,
    most_operands: usize,
    traps: Vec<(u32, Label)>,
    run: Option<usize>,
    run_length: u32,
    /// The condition a comparison left in the flags for the branch right after it.
    pending: Option<Condition>,
    is_dead: bool,
}

impl<'m, T: Target> Lowering<'m, T> {
    fn of(
        module: &'m Module,
        function: &'m Function,
        functions: &'m [Label],
        target: &'m mut T,
    ) -> Option<Self> {
        let signature = module.types.get(function.type_index as usize)?;
        let mut locals = signature.params.clone();
        locals.extend_from_slice(&function.locals);
        if locals.len() > MOST_SLOTS {
            return None;
        }
        Some(Self {
            module,
            target,
            functions,
            reader: Reader {
                bytes: &function.code,
                at: 0,
            },
            locals,
            results: &signature.results,
            parameters: signature.params.len() as u32,
            operands: Vec::new(),
            free: T::POOL.to_vec(),
            open: Vec::new(),
            most_operands: 0,
            traps: Vec::new(),
            run: None,
            run_length: 0,
            pending: None,
            is_dead: false,
        })
    }

    fn run(mut self) -> Lowered<()> {
        let too_deep = self.trap(TOO_DEEP);
        let frame = self
            .target
            .enter_function(self.parameters, self.locals.len() as u32, too_deep);
        let leave = self.target.new_label();
        self.open.push(Open {
            is_loop: false,
            height: 0,
            parameters: Vec::new(),
            results: self.results.to_vec(),
            target: leave,
            otherwise: None,
        });
        self.start_run()?;
        while !self.open.is_empty() {
            self.instruction()?;
        }
        if self.reader.at != self.reader.bytes.len() {
            return Err(NotTranslated);
        }
        self.end_run();
        let first = self.locals.len() as u32;
        if first > 0 {
            for at in 0..self.results.len() as u32 {
                self.target.load_slot(T::SPARE, first + at);
                self.target.store_slot(at, T::SPARE);
            }
        }
        self.target.leave_function();
        for (code, label) in std::mem::take(&mut self.traps) {
            self.target.bind(label);
            self.target.leave_with(code);
        }
        let slots = self.locals.len() + self.most_operands.max(self.results.len()) + 1;
        if slots > MOST_SLOTS {
            return Err(NotTranslated);
        }
        self.target.set_frame(frame, slots as u32);
        Ok(())
    }

    fn trap(&mut self, code: u32) -> Label {
        if let Some((_, label)) = self.traps.iter().find(|(known, _)| *known == code) {
            return *label;
        }
        let label = self.target.new_label();
        self.traps.push((code, label));
        label
    }

    fn slot(&self, height: usize) -> u32 {
        (self.locals.len() + height) as u32
    }

    fn end_run(&mut self) {
        if let Some(at) = self.run.take() {
            self.target.set_charge(at, self.run_length);
        }
        self.run_length = 0;
    }

    /// Starts to charge for the instructions from here; every operand must be in its slot.
    fn start_run(&mut self) -> Lowered<()> {
        self.flush();
        self.end_run();
        self.run = Some(self.target.charge());
        Ok(())
    }

    fn take_register(&mut self) -> Lowered<Register> {
        if let Some(register) = self.free.pop() {
            return Ok(register);
        }
        let deepest = self
            .operands
            .iter()
            .enumerate()
            .find_map(|(height, operand)| match operand.place {
                Place::Register(register) => Some((height, register)),
                _ => None,
            });
        let (height, register) = deepest.ok_or(NotTranslated)?;
        let slot = self.slot(height);
        self.target.store_slot(slot, register);
        self.operands[height].place = Place::Slot;
        Ok(register)
    }

    fn put_back(&mut self, register: Register) {
        self.free.push(register);
    }

    fn push(&mut self, value_type: u8, place: Place) -> Lowered<()> {
        self.operands.push(Operand { value_type, place });
        self.most_operands = self.most_operands.max(self.operands.len());
        if self.locals.len() + self.operands.len() >= MOST_SLOTS {
            return Err(NotTranslated);
        }
        Ok(())
    }

    fn pop_operand(&mut self, value_type: u8) -> Lowered<Operand> {
        let floor = self.open.last().map_or(0, |open| open.height);
        if self.operands.len() <= floor {
            return Err(NotTranslated);
        }
        let operand = self.operands.pop().ok_or(NotTranslated)?;
        if operand.value_type != value_type {
            return Err(NotTranslated);
        }
        Ok(operand)
    }

    /// Takes the top operand into a register of its own.
    fn pop(&mut self, value_type: u8) -> Lowered<Register> {
        let operand = self.pop_operand(value_type)?;
        let slot = self.slot(self.operands.len());
        self.in_register(operand.place, slot)
    }

    fn in_register(&mut self, place: Place, slot: u32) -> Lowered<Register> {
        if let Place::Register(register) = place {
            return Ok(register);
        }
        let register = self.take_register()?;
        match place {
            Place::Slot | Place::Register(_) => self.target.load_slot(register, slot),
            Place::Constant(value) => self.target.constant(register, value),
            Place::Local(local) => self.target.load_slot(register, local),
        }
        Ok(register)
    }

    /// Puts every operand into its slot.
    fn flush(&mut self) {
        for height in 0..self.operands.len() {
            let slot = self.slot(height);
            match self.operands[height].place {
                Place::Slot => continue,
                Place::Register(register) => {
                    self.target.store_slot(slot, register);
                    self.free.push(register);
                }
                Place::Constant(value) => {
                    self.target.constant(T::SPARE, value);
                    self.target.store_slot(slot, T::SPARE);
                }
                Place::Local(local) => {
                    self.target.load_slot(T::SPARE, local);
                    self.target.store_slot(slot, T::SPARE);
                }
            }
            self.operands[height].place = Place::Slot;
        }
    }

    /// Saves the operands that are still what `local` holds, before it changes.
    fn keep_reads_of(&mut self, local: u32) {
        for height in 0..self.operands.len() {
            if self.operands[height].place == Place::Local(local) {
                let slot = self.slot(height);
                self.target.load_slot(T::SPARE, local);
                self.target.store_slot(slot, T::SPARE);
                self.operands[height].place = Place::Slot;
            }
        }
    }

    fn block_type(&mut self) -> Lowered<FuncType> {
        Ok(match self.reader.signed(33)? {
            -64 => FuncType {
                params: Vec::new(),
                results: Vec::new(),
            },
            code @ -4..=-1 => FuncType {
                params: Vec::new(),
                results: vec![(code & 0x7f) as u8],
            },
            code => usize::try_from(code)
                .ok()
                .and_then(|index| self.module.types.get(index))
                .cloned()
                .ok_or(NotTranslated)?,
        })
    }

    /// The operands on top have these types.
    fn check_top(&self, types: &[u8]) -> Lowered<()> {
        let floor = self.open.last().map_or(0, |open| open.height);
        let first = self
            .operands
            .len()
            .checked_sub(types.len())
            .ok_or(NotTranslated)?;
        let fits = first >= floor
            && self.operands[first..]
                .iter()
                .zip(types)
                .all(|(operand, wanted)| operand.value_type == *wanted);
        if fits { Ok(()) } else { Err(NotTranslated) }
    }

    /// The operands are now `height` old ones and these in their slots.
    fn settle(&mut self, height: usize, types: &[u8]) -> Lowered<()> {
        self.operands.truncate(height);
        for value_type in types {
            self.push(*value_type, Place::Slot)?;
        }
        Ok(())
    }

    /// Reads past code that cannot run, to the `else` or `end` of the block it is in.
    fn skip_dead(&mut self) -> Lowered<u8> {
        let mut depth = 0usize;
        loop {
            let opcode = self.reader.byte()?;
            match opcode {
                0x02..=0x04 => depth += 1,
                0x05 if depth == 0 => return Ok(opcode),
                0x0b if depth == 0 => return Ok(opcode),
                0x0b => depth -= 1,
                _ => {}
            }
            crate::run::skip_immediates(opcode, &mut self.reader).map_err(|_| NotTranslated)?;
        }
    }

    fn instruction(&mut self) -> Lowered<()> {
        let opcode = if self.is_dead {
            self.skip_dead()?
        } else {
            self.reader.byte()?
        };
        if self.pending.is_some() && !matches!(opcode, 0x04 | 0x0d) {
            return Err(NotTranslated);
        }
        self.run_length += 1;
        if self.run_length >= LONGEST_RUN && self.pending.is_none() && !self.is_dead {
            self.start_run()?;
        }
        match opcode {
            0x00 => {
                let label = self.trap(UNREACHABLE);
                self.target.jump(label);
                self.is_dead = true;
            }
            0x01 => {}
            0x02..=0x04 => self.open_block(opcode)?,
            0x05 => self.start_else()?,
            0x0b => self.end_block()?,
            0x0c => {
                let depth = self.reader.u32()?;
                self.flush();
                self.branch(depth)?;
                self.is_dead = true;
            }
            0x0d => self.branch_if()?,
            0x0e => self.branch_table()?,
            0x0f => {
                self.flush();
                self.branch(self.open.len() as u32 - 1)?;
                self.is_dead = true;
            }
            0x10 => self.call()?,
            0x11 => self.call_indirect()?,
            0x1a => {
                let operand = self.operands.last().copied().ok_or(NotTranslated)?;
                if let Place::Register(register) = self.pop_operand(operand.value_type)?.place {
                    self.put_back(register);
                }
            }
            0x1b => self.select()?,
            0x20..=0x24 => self.variable(opcode)?,
            0x28..=0x35 => self.load(opcode)?,
            0x36..=0x3e => self.store(opcode)?,
            0x3f => {
                self.reader.byte()?;
                let register = self.take_register()?;
                self.target.memory_pages(register);
                self.push(I32, Place::Register(register))?;
            }
            0x40 => {
                self.reader.byte()?;
                self.helped(Helper::Grow, 0, &[I32], Some(I32))?;
            }
            0x41 => {
                let value = self.reader.signed(32)? as i32 as u32;
                self.push(I32, Place::Constant(u64::from(value)))?;
            }
            0x42 => {
                let value = self.reader.signed(64)? as u64;
                self.push(I64, Place::Constant(value))?;
            }
            0x43 => {
                let bytes = <[u8; 4]>::try_from(self.reader.take(4)?).map_err(|_| NotTranslated)?;
                self.push(F32, Place::Constant(u64::from(u32::from_le_bytes(bytes))))?;
            }
            0x44 => {
                let bytes = <[u8; 8]>::try_from(self.reader.take(8)?).map_err(|_| NotTranslated)?;
                self.push(F64, Place::Constant(u64::from_le_bytes(bytes)))?;
            }
            0xfc => self.extended()?,
            _ => self.computed(opcode)?,
        }
        Ok(())
    }

    fn condition(&mut self) -> Lowered<Condition> {
        if let Some(condition) = self.pending.take() {
            return Ok(condition);
        }
        let register = self.pop(I32)?;
        self.target.compare_constant(false, register, 0);
        self.put_back(register);
        Ok(Condition::NotEqual)
    }

    fn open_block(&mut self, opcode: u8) -> Lowered<()> {
        let signature = self.block_type()?;
        let condition = if opcode == 0x04 {
            Some(self.condition()?)
        } else {
            None
        };
        self.check_top(&signature.params)?;
        self.flush();
        let target = self.target.new_label();
        let mut otherwise = None;
        if let Some(condition) = condition {
            let label = self.target.new_label();
            self.target.jump_if(condition.negated(), label);
            otherwise = Some(label);
        }
        let is_loop = opcode == 0x03;
        if is_loop {
            self.end_run();
            self.target.bind(target);
        }
        self.open.push(Open {
            is_loop,
            height: self.operands.len() - signature.params.len(),
            parameters: signature.params,
            results: signature.results,
            target,
            otherwise,
        });
        if opcode != 0x02 {
            self.start_run()?;
        }
        Ok(())
    }

    /// The block's results are on top of its operands, and nothing else of it is left.
    fn check_results(&self) -> Lowered<()> {
        let open = self.open.last().ok_or(NotTranslated)?;
        if self.is_dead {
            return Ok(());
        }
        self.check_top(&open.results)?;
        if self.operands.len() != open.height + open.results.len() {
            return Err(NotTranslated);
        }
        Ok(())
    }

    fn start_else(&mut self) -> Lowered<()> {
        self.check_results()?;
        if !self.is_dead {
            self.flush();
        }
        let open = self.open.last_mut().ok_or(NotTranslated)?;
        let otherwise = open.otherwise.take().ok_or(NotTranslated)?;
        let (target, height, parameters) = (open.target, open.height, open.parameters.clone());
        if !self.is_dead {
            self.target.jump(target);
        }
        self.target.bind(otherwise);
        self.is_dead = false;
        self.release_above(height);
        self.settle(height, &parameters)?;
        self.start_run()
    }

    fn end_block(&mut self) -> Lowered<()> {
        self.check_results()?;
        if !self.is_dead {
            self.flush();
        }
        let open = self.open.pop().ok_or(NotTranslated)?;
        if let Some(otherwise) = open.otherwise {
            if open.parameters != open.results {
                return Err(NotTranslated);
            }
            self.target.bind(otherwise);
        }
        if !open.is_loop {
            self.target.bind(open.target);
        }
        self.is_dead = false;
        self.release_above(open.height);
        self.settle(open.height, &open.results)?;
        if !self.open.is_empty() {
            self.start_run()?;
        }
        Ok(())
    }

    /// Frees the registers of operands that a branch left behind.
    fn release_above(&mut self, height: usize) {
        for operand in self.operands.iter().skip(height) {
            if let Place::Register(register) = operand.place {
                self.free.push(register);
            }
        }
    }

    fn branch_target(&self, depth: u32) -> Lowered<(Label, usize, Vec<u8>)> {
        let at = self
            .open
            .len()
            .checked_sub(1 + depth as usize)
            .ok_or(NotTranslated)?;
        let open = &self.open[at];
        let carried = if open.is_loop {
            &open.parameters
        } else {
            &open.results
        };
        Ok((open.target, open.height, carried.clone()))
    }

    /// Jumps to an open block with every operand in its slot, moving what the block gets.
    fn branch(&mut self, depth: u32) -> Lowered<()> {
        let (label, height, carried) = self.branch_target(depth)?;
        self.check_top(&carried)?;
        self.move_down(height, carried.len());
        self.target.jump(label);
        Ok(())
    }

    fn move_down(&mut self, height: usize, count: usize) {
        let first = self.operands.len() - count;
        if first == height {
            return;
        }
        for at in 0..count {
            let (from, to) = (self.slot(first + at), self.slot(height + at));
            self.target.load_slot(T::SPARE, from);
            self.target.store_slot(to, T::SPARE);
        }
    }

    fn branch_if(&mut self) -> Lowered<()> {
        let depth = self.reader.u32()?;
        let condition = self.condition()?;
        self.flush();
        let (label, height, carried) = self.branch_target(depth)?;
        self.check_top(&carried)?;
        if carried.is_empty() || self.operands.len() - carried.len() == height {
            self.target.jump_if(condition, label);
        } else {
            let past = self.target.new_label();
            self.target.jump_if(condition.negated(), past);
            self.move_down(height, carried.len());
            self.target.jump(label);
            self.target.bind(past);
        }
        Ok(())
    }

    fn branch_table(&mut self) -> Lowered<()> {
        let count = self.reader.u32()?;
        let mut depths = Vec::new();
        for _ in 0..=count {
            depths.push(self.reader.u32()?);
        }
        let chosen = self.pop(I32)?;
        self.flush();
        let last = depths.pop().ok_or(NotTranslated)?;
        let mut ways: Vec<(u32, Label)> = Vec::new();
        for (at, depth) in depths.iter().enumerate() {
            let label = match ways.iter().find(|(known, _)| known == depth) {
                Some((_, label)) => *label,
                None => {
                    let label = self.target.new_label();
                    ways.push((*depth, label));
                    label
                }
            };
            self.target.compare_constant(false, chosen, at as u32);
            self.target.jump_if(Condition::Equal, label);
        }
        self.put_back(chosen);
        self.branch(last)?;
        for (depth, label) in ways {
            self.target.bind(label);
            self.branch(depth)?;
        }
        self.is_dead = true;
        Ok(())
    }

    /// Checks a call's arguments; gives where the first of them is.
    fn arguments(&mut self, signature: &FuncType) -> Lowered<usize> {
        self.check_top(&signature.params)?;
        self.flush();
        Ok(self.operands.len() - signature.params.len())
    }

    fn call(&mut self) -> Lowered<()> {
        let index = self.reader.u32()?;
        let signature = self
            .module
            .signature_of(index)
            .cloned()
            .ok_or(NotTranslated)?;
        let label = *self.functions.get(index as usize).ok_or(NotTranslated)?;
        let first = self.arguments(&signature)?;
        let slot = self.slot(first);
        self.target.call(label, slot);
        self.settle(first, &signature.results)
    }

    fn call_indirect(&mut self) -> Lowered<()> {
        let type_index = self.reader.u32()?;
        if self.reader.byte()? != 0 || self.module.table.is_none() {
            return Err(NotTranslated);
        }
        let signature = self
            .module
            .types
            .get(type_index as usize)
            .cloned()
            .ok_or(NotTranslated)?;
        let element = self.pop(I32)?;
        let first = self.arguments(&signature)?;
        let traps = [
            self.trap(UNDEFINED_ELEMENT),
            self.trap(UNINITIALIZED_ELEMENT),
            self.trap(TYPE_MISMATCH),
        ];
        let slot = self.slot(first);
        let type_number = self.module.type_number(type_index);
        self.target.call_element(element, type_number, slot, traps);
        self.put_back(element);
        self.settle(first, &signature.results)
    }

    /// Runs an instruction through a helper that finds its operands in their slots.
    fn helped(
        &mut self,
        helper: Helper,
        immediate: u32,
        parameters: &[u8],
        result: Option<u8>,
    ) -> Lowered<()> {
        self.check_top(parameters)?;
        self.flush();
        let first = self.operands.len() - parameters.len();
        let slot = self.slot(first);
        self.target.helper(helper, immediate, slot);
        self.settle(first, result.as_slice())
    }

    fn select(&mut self) -> Lowered<()> {
        let condition = self.pop(I32)?;
        let value_type = self.operands.last().ok_or(NotTranslated)?.value_type;
        let second = self.pop(value_type)?;
        let first = self.pop(value_type)?;
        let to = self.take_register()?;
        self.target.select(to, condition, first, second);
        for register in [condition, second, first] {
            self.put_back(register);
        }
        self.push(value_type, Place::Register(to))
    }

    fn variable(&mut self, opcode: u8) -> Lowered<()> {
        let index = self.reader.u32()?;
        if opcode >= 0x23 {
            let global = self
                .module
                .globals
                .get(index as usize)
                .ok_or(NotTranslated)?;
            if index >= MOST_GLOBALS {
                return Err(NotTranslated);
            }
            if opcode == 0x23 {
                let register = self.take_register()?;
                self.target.load_global(register, index);
                return self.push(global.value_type, Place::Register(register));
            }
            if !global.mutable {
                return Err(NotTranslated);
            }
            let register = self.pop(global.value_type)?;
            self.target.store_global(index, register);
            self.put_back(register);
            return Ok(());
        }
        let value_type = *self.locals.get(index as usize).ok_or(NotTranslated)?;
        if opcode == 0x20 {
            return self.push(value_type, Place::Local(index));
        }
        let register = self.pop(value_type)?;
        self.keep_reads_of(index);
        self.target.store_slot(index, register);
        if opcode == 0x22 {
            return self.push(value_type, Place::Register(register));
        }
        self.put_back(register);
        Ok(())
    }

    fn address(&mut self, size: u32) -> Lowered<Register> {
        self.reader.u32()?;
        let offset = self.reader.u32()?;
        if self.module.memory.is_none() {
            return Err(NotTranslated);
        }
        let register = self.pop(I32)?;
        let outside = self.trap(OUT_OF_BOUNDS);
        self.target.address(register, offset, size, outside);
        Ok(register)
    }

    fn load(&mut self, opcode: u8) -> Lowered<()> {
        let (size, signed, value_type) = match opcode {
            0x28 => (4, false, I32),
            0x29 => (8, false, I64),
            0x2a => (4, false, F32),
            0x2b => (8, false, F64),
            0x2c => (1, true, I32),
            0x2d => (1, false, I32),
            0x2e => (2, true, I32),
            0x2f => (2, false, I32),
            0x30 => (1, true, I64),
            0x31 => (1, false, I64),
            0x32 => (2, true, I64),
            0x33 => (2, false, I64),
            0x34 => (4, true, I64),
            _ => (4, false, I64),
        };
        let register = self.address(size)?;
        let load = Load {
            size,
            signed,
            wide: matches!(value_type, I64 | F64),
        };
        self.target.load(load, register, register);
        self.push(value_type, Place::Register(register))
    }

    fn store(&mut self, opcode: u8) -> Lowered<()> {
        let (size, value_type) = match opcode {
            0x36 => (4, I32),
            0x37 => (8, I64),
            0x38 => (4, F32),
            0x39 => (8, F64),
            0x3a => (1, I32),
            0x3b => (2, I32),
            0x3c => (1, I64),
            0x3d => (2, I64),
            _ => (4, I64),
        };
        let value = self.pop(value_type)?;
        let register = self.address(size)?;
        self.target.store(size, register, value);
        self.put_back(register);
        self.put_back(value);
        Ok(())
    }

    fn extended(&mut self) -> Lowered<()> {
        let operation = self.reader.u32()?;
        match operation {
            0..=7 => {
                let from = if operation & 2 == 0 { F32 } else { F64 };
                let to = if operation < 4 { I32 } else { I64 };
                self.helped(Helper::Slow, SATURATING | operation, &[from], Some(to))
            }
            10 | 11 => {
                self.reader.byte()?;
                if operation == 10 {
                    self.reader.byte()?;
                }
                if self.module.memory.is_none() {
                    return Err(NotTranslated);
                }
                let helper = if operation == 10 {
                    Helper::CopyMemory
                } else {
                    Helper::FillMemory
                };
                self.helped(helper, 0, &[I32; 3], None)
            }
            _ => Err(NotTranslated),
        }
    }

    fn slow(&mut self, opcode: u8) -> Lowered<()> {
        let (parameters, result) = plain_signature(opcode).ok_or(NotTranslated)?;
        self.helped(Helper::Slow, u32::from(opcode), parameters, Some(result))
    }

    /// Whether the instruction that comes next branches on what this one gives.
    fn branches_next(&self) -> bool {
        matches!(self.reader.bytes.get(self.reader.at), Some(0x04 | 0x0d))
    }

    fn compared(&mut self, condition: Condition) -> Lowered<()> {
        if self.branches_next() {
            self.pending = Some(condition);
            return Ok(());
        }
        let register = self.take_register()?;
        self.target.set(register, condition);
        self.push(I32, Place::Register(register))
    }

    /// The top operand when it is a constant that fits into an instruction.
    fn small_constant(&self) -> Option<u32> {
        match self.operands.last()?.place {
            Place::Constant(value) if value < SMALL_CONSTANT => Some(value as u32),
            _ => None,
        }
    }

    fn comparison(&mut self, condition: Condition, wide: bool) -> Lowered<()> {
        let value_type = if wide { I64 } else { I32 };
        if let Some(constant) = self.small_constant() {
            self.pop_operand(value_type)?;
            let left = self.pop(value_type)?;
            self.target.compare_constant(wide, left, constant);
            self.put_back(left);
        } else {
            let right = self.pop(value_type)?;
            let left = self.pop(value_type)?;
            self.target.compare(wide, left, right);
            self.put_back(left);
            self.put_back(right);
        }
        self.compared(condition)
    }

    fn arithmetic(&mut self, operation: Arithmetic, wide: bool) -> Lowered<()> {
        let value_type = if wide { I64 } else { I32 };
        let adds = matches!(operation, Arithmetic::Add | Arithmetic::Subtract);
        if let Some(constant) = self.small_constant().filter(|_| adds) {
            self.pop_operand(value_type)?;
            let left = self.pop(value_type)?;
            self.target
                .add_constant(wide, left, constant, operation == Arithmetic::Subtract);
            return self.push(value_type, Place::Register(left));
        }
        let right = self.pop(value_type)?;
        let left = self.pop(value_type)?;
        self.target.arithmetic(operation, wide, left, right);
        self.put_back(right);
        self.push(value_type, Place::Register(left))
    }

    fn division(&mut self, division: Division, wide: bool) -> Lowered<()> {
        let value_type = if wide { I64 } else { I32 };
        let right = self.pop(value_type)?;
        let left = self.pop(value_type)?;
        let (by_zero, overflow) = (self.trap(DIVIDE_BY_ZERO), self.trap(INTEGER_OVERFLOW));
        self.target
            .divide(division, wide, left, right, by_zero, overflow);
        self.put_back(right);
        self.push(value_type, Place::Register(left))
    }

    /// Runs an instruction on one operand in its register.
    fn in_place(&mut self, opcode: u8, change: impl FnOnce(&mut T, Register)) -> Lowered<()> {
        let (parameters, result) = plain_signature(opcode).ok_or(NotTranslated)?;
        let register = self.pop(*parameters.first().ok_or(NotTranslated)?)?;
        change(self.target, register);
        self.push(result, Place::Register(register))
    }

    fn float_pair(
        &mut self,
        wide: bool,
        result: u8,
        join: impl FnOnce(&mut T, Register, Register),
    ) -> Lowered<()> {
        let value_type = if wide { F64 } else { F32 };
        let right = self.pop(value_type)?;
        let left = self.pop(value_type)?;
        join(self.target, left, right);
        self.put_back(right);
        self.push(result, Place::Register(left))
    }

    fn computed(&mut self, opcode: u8) -> Lowered<()> {
        const COMPARISONS: [Condition; 10] = [
            Condition::Equal,
            Condition::NotEqual,
            Condition::Less,
            Condition::Below,
            Condition::Greater,
            Condition::Above,
            Condition::LessOrEqual,
            Condition::BelowOrEqual,
            Condition::GreaterOrEqual,
            Condition::AboveOrEqual,
        ];
        const FLOAT_COMPARISONS: [FloatCondition; 6] = [
            FloatCondition::Equal,
            FloatCondition::NotEqual,
            FloatCondition::Less,
            FloatCondition::Greater,
            FloatCondition::LessOrEqual,
            FloatCondition::GreaterOrEqual,
        ];
        const FLOAT_ARITHMETIC: [FloatArithmetic; 4] = [
            FloatArithmetic::Add,
            FloatArithmetic::Subtract,
            FloatArithmetic::Multiply,
            FloatArithmetic::Divide,
        ];
        match opcode {
            0x45 | 0x50 => {
                let wide = opcode == 0x50;
                let register = self.pop(if wide { I64 } else { I32 })?;
                self.target.compare_constant(wide, register, 0);
                self.put_back(register);
                self.compared(Condition::Equal)
            }
            0x46..=0x4f => self.comparison(COMPARISONS[usize::from(opcode - 0x46)], false),
            0x51..=0x5a => self.comparison(COMPARISONS[usize::from(opcode - 0x51)], true),
            0x5b..=0x60 => {
                let condition = FLOAT_COMPARISONS[usize::from(opcode - 0x5b)];
                self.float_pair(false, I32, |target, left, right| {
                    target.compare_floats(condition, false, left, right)
                })
            }
            0x61..=0x66 => {
                let condition = FLOAT_COMPARISONS[usize::from(opcode - 0x61)];
                self.float_pair(true, I32, |target, left, right| {
                    target.compare_floats(condition, true, left, right)
                })
            }
            0x67 | 0x68 | 0x79 | 0x7a => {
                let wide = opcode >= 0x79;
                let value_type = if wide { I64 } else { I32 };
                let leading = matches!(opcode, 0x67 | 0x79);
                let register = self.pop(value_type)?;
                let is_done = self.target.count_zeros(leading, wide, register);
                self.push(value_type, Place::Register(register))?;
                if is_done { Ok(()) } else { self.slow(opcode) }
            }
            0x6a..=0x78 | 0x7c..=0x8a => {
                let wide = opcode >= 0x7c;
                let operation = match if wide { opcode - 0x7c } else { opcode - 0x6a } {
                    0 => Arithmetic::Add,
                    1 => Arithmetic::Subtract,
                    2 => Arithmetic::Multiply,
                    kind @ 3..=6 => {
                        let division = Division {
                            signed: kind % 2 == 1,
                            remainder: kind >= 5,
                        };
                        return self.division(division, wide);
                    }
                    7 => Arithmetic::And,
                    8 => Arithmetic::Or,
                    9 => Arithmetic::Xor,
                    10 => Arithmetic::ShiftLeft,
                    11 => Arithmetic::ShiftRightSigned,
                    12 => Arithmetic::ShiftRight,
                    13 => Arithmetic::RotateLeft,
                    _ => Arithmetic::RotateRight,
                };
                self.arithmetic(operation, wide)
            }
            0x8b | 0x8c | 0x99 | 0x9a => {
                let wide = opcode >= 0x99;
                let sign = if wide { 1u64 << 63 } else { 1u64 << 31 };
                let is_absolute = matches!(opcode, 0x8b | 0x99);
                let (operation, mask) = if is_absolute {
                    (Arithmetic::And, sign - 1)
                } else {
                    (Arithmetic::Xor, sign)
                };
                self.in_place(opcode, |target, register| {
                    target.constant(T::SPARE, mask);
                    target.arithmetic(operation, wide, register, T::SPARE);
                })
            }
            0x91 | 0x9f => self.in_place(opcode, |target, register| {
                target.square_root(opcode == 0x9f, register)
            }),
            0x92..=0x95 => {
                let operation = FLOAT_ARITHMETIC[usize::from(opcode - 0x92)];
                self.float_pair(false, F32, |target, left, right| {
                    target.float_arithmetic(operation, false, left, right);
                })
            }
            0xa0..=0xa3 => {
                let operation = FLOAT_ARITHMETIC[usize::from(opcode - 0xa0)];
                self.float_pair(true, F64, |target, left, right| {
                    target.float_arithmetic(operation, true, left, right);
                })
            }
            0xa7 => self.in_place(opcode, |target, register| {
                target.extend(Extension::ZeroWord, false, register);
            }),
            0xac | 0xc4 => self.in_place(opcode, |target, register| {
                target.extend(Extension::Word, true, register);
            }),
            0xad | 0xbc..=0xbf => self.in_place(opcode, |_, _| {}),
            0xb2 | 0xb7 => self.in_place(opcode, |target, register| {
                target.float_of_integer(false, opcode == 0xb7, register);
            }),
            0xb3 | 0xb4 | 0xb8 | 0xb9 => self.in_place(opcode, |target, register| {
                target.float_of_integer(true, opcode >= 0xb8, register);
            }),
            0xb6 | 0xbb => self.in_place(opcode, |target, register| {
                target.resize_float(opcode == 0xbb, register)
            }),
            0xc0..=0xc3 => {
                let wide = opcode >= 0xc2;
                let extension = if opcode % 2 == 0 {
                    Extension::Byte
                } else {
                    Extension::Half
                };
                self.in_place(opcode, |target, register| {
                    target.extend(extension, wide, register)
                })
            }
            _ => self.slow(opcode),
        }
    }
}
