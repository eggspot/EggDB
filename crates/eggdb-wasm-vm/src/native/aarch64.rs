//! AArch64 instructions, encoded as the Arm Architecture Reference Manual gives them. `x19` holds
//! the context, `x20` the frame, `x21` and `x22` the memory and its length, `x23` the fuel and
//! `x24` the watch's mark; operands wait in `x9` to `x15`.

#![cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]

use super::lower::{
    Arithmetic, Condition, Division, Extension, FloatArithmetic, FloatCondition, Label, Load,
    Register, Target,
};
use super::{
    DEPTH_LEFT, FUEL, GLOBALS, Helper, MEMORY, STACK_END, STACK_POINTER, TABLE, TABLE_LENGTH,
    WATCHED_AT,
};

const CONTEXT: Register = 19;
const FRAME: Register = 20;
const MEMORY_START: Register = 21;
const MEMORY_LENGTH: Register = 22;
const FUEL_LEFT: Register = 23;
const WATCH_MARK: Register = 24;
const FIRST: Register = 16;
const SECOND: Register = 17;
const LINK: Register = 30;
const FRAME_LINK: Register = 29;
const STACK: Register = 31;
const ZERO: Register = 31;
const LARGEST_IMMEDIATE: u32 = 4095;
const CLEARED_ONE_BY_ONE: u32 = 16;
const SAVED_BYTES: i32 = 64;

const EQUAL: u32 = 0;
const NOT_EQUAL: u32 = 1;
const ABOVE_OR_EQUAL: u32 = 2;
const BELOW: u32 = 3;
const NEGATIVE: u32 = 4;
const ABOVE: u32 = 8;
const BELOW_OR_EQUAL: u32 = 9;
const GREATER_OR_EQUAL: u32 = 10;
const LESS: u32 = 11;
const GREATER: u32 = 12;
const LESS_OR_EQUAL: u32 = 13;

#[derive(Debug, Clone, Copy)]
enum Reach {
    /// 26 bits of words from bit 0.
    Jump,
    /// 19 bits of words from bit 5.
    Conditional,
}

pub(super) struct Assembler {
    code: Vec<u32>,
    labels: Vec<Option<usize>>,
    jumps: Vec<(usize, Label, Reach)>,
    exit: Label,
    check: Label,
}

fn sized(wide: bool) -> u32 {
    if wide { 1 << 31 } else { 0 }
}

fn at(register: Register, shift: u32) -> u32 {
    u32::from(register) << shift
}

fn condition_bits(condition: Condition) -> u32 {
    match condition {
        Condition::Equal => EQUAL,
        Condition::NotEqual => NOT_EQUAL,
        Condition::Less => LESS,
        Condition::Below => BELOW,
        Condition::Greater => GREATER,
        Condition::Above => ABOVE,
        Condition::LessOrEqual => LESS_OR_EQUAL,
        Condition::BelowOrEqual => BELOW_OR_EQUAL,
        Condition::GreaterOrEqual => GREATER_OR_EQUAL,
        Condition::AboveOrEqual => ABOVE_OR_EQUAL,
    }
}

impl Assembler {
    fn emit(&mut self, instruction: u32) {
        self.code.push(instruction);
    }

    fn three(&mut self, base: u32, wide: bool, to: Register, left: Register, right: Register) {
        self.emit(base | sized(wide) | at(right, 16) | at(left, 5) | at(to, 0));
    }

    fn load_field(&mut self, to: Register, base: Register, offset: u32) {
        self.emit(0xf940_0000 | (offset / 8) << 10 | at(base, 5) | at(to, 0));
    }

    fn store_field(&mut self, from: Register, base: Register, offset: u32) {
        self.emit(0xf900_0000 | (offset / 8) << 10 | at(base, 5) | at(from, 0));
    }

    fn pair(&mut self, base: u32, first: Register, second: Register, from: Register, offset: i32) {
        let scaled = ((offset / 8) as u32 & 0x7f) << 15;
        self.emit(base | scaled | at(second, 10) | at(from, 5) | at(first, 0));
    }

    fn move_register(&mut self, to: Register, from: Register) {
        self.emit(0xaa00_03e0 | at(from, 16) | at(to, 0));
    }

    fn add_immediate(&mut self, base: u32, to: Register, from: Register, value: u32) {
        self.emit(base | value << 10 | at(from, 5) | at(to, 0));
    }

    fn move_frame(&mut self, to: Register, slot: u32, back: bool) {
        let base = if back { 0xd100_0000 } else { 0x9100_0000 };
        let bytes = slot * 8;
        self.add_immediate(base, to, FRAME, bytes & LARGEST_IMMEDIATE);
        if bytes > LARGEST_IMMEDIATE {
            self.add_immediate(base | 1 << 22, to, to, bytes >> 12);
        }
    }

    fn jump_to(&mut self, instruction: u32, label: Label, reach: Reach) {
        self.jumps.push((self.code.len(), label, reach));
        self.emit(instruction);
    }

    fn branch_on(&mut self, condition: u32, label: Label) {
        self.jump_to(0x5400_0000 | condition, label, Reach::Conditional);
    }

    fn reload_state(&mut self) {
        self.pair(
            0xa940_0000,
            MEMORY_START,
            MEMORY_LENGTH,
            CONTEXT,
            MEMORY as i32,
        );
        self.pair(0xa940_0000, FUEL_LEFT, WATCH_MARK, CONTEXT, FUEL as i32);
    }

    /// Calls a helper whose operands begin at `first_slot`, and leaves when it gives a trap.
    fn call_helper(&mut self, helper: Helper, immediate: u32, first_slot: u32) {
        self.move_register(0, CONTEXT);
        self.constant(1, u64::from(immediate));
        self.move_frame(2, first_slot, false);
        self.store_field(FUEL_LEFT, CONTEXT, FUEL);
        self.load_field(FIRST, CONTEXT, helper.offset());
        self.emit(0xd63f_0000 | at(FIRST, 5));
        self.reload_state();
        let past = self.new_label();
        self.jump_to(0x3400_0000, past, Reach::Conditional);
        let exit = self.exit;
        self.jump_to(0x1400_0000, exit, Reach::Jump);
        self.bind(past);
    }

    fn save_link(&mut self) {
        self.pair(0xa980_0000, FRAME_LINK, LINK, STACK, -16);
    }

    fn restore_link_and_return(&mut self) {
        self.pair(0xa8c0_0000, FRAME_LINK, LINK, STACK, 16);
        self.emit(0xd65f_03c0);
    }

    fn to_float(&mut self, wide: bool, float: Register, from: Register) {
        let base = if wide { 0x9e67_0000 } else { 0x1e27_0000 };
        self.emit(base | at(from, 5) | at(float, 0));
    }

    fn from_float(&mut self, wide: bool, to: Register, float: Register) {
        let base = if wide { 0x9e66_0000 } else { 0x1e26_0000 };
        self.emit(base | at(float, 5) | at(to, 0));
    }

    fn set_on(&mut self, to: Register, condition: u32) {
        self.emit(0x1a9f_07e0 | (condition ^ 1) << 12 | at(to, 0));
    }
}

fn double(wide: bool) -> u32 {
    if wide { 1 << 22 } else { 0 }
}

impl Target for Assembler {
    const POOL: &'static [Register] = &[15, 14, 13, 12, 11, 10, 9];
    const SPARE: Register = FIRST;

    fn new() -> Self {
        Self {
            code: Vec::new(),
            labels: vec![None, None],
            jumps: Vec::new(),
            exit: Label(0),
            check: Label(1),
        }
    }

    fn new_label(&mut self) -> Label {
        self.labels.push(None);
        Label(self.labels.len() - 1)
    }

    fn bind(&mut self, label: Label) {
        self.labels[label.0] = Some(self.code.len());
    }

    fn position(&self) -> u32 {
        self.code.len() as u32 * 4
    }

    fn frame_the_module(&mut self) {
        self.pair(0xa980_0000, FRAME_LINK, LINK, STACK, -SAVED_BYTES);
        self.pair(0xa900_0000, CONTEXT, FRAME, STACK, 16);
        self.pair(0xa900_0000, MEMORY_START, MEMORY_LENGTH, STACK, 32);
        self.pair(0xa900_0000, FUEL_LEFT, WATCH_MARK, STACK, 48);
        self.move_register(CONTEXT, 0);
        self.move_register(FRAME, 1);
        self.add_immediate(0x9100_0000, FIRST, STACK, 0);
        self.store_field(FIRST, CONTEXT, STACK_POINTER);
        self.reload_state();
        self.emit(0xd63f_0000 | at(2, 5));
        self.constant(0, 0);
        let exit = self.exit;
        self.bind(exit);
        self.load_field(FIRST, CONTEXT, STACK_POINTER);
        self.add_immediate(0x9100_0000, STACK, FIRST, 0);
        self.store_field(FUEL_LEFT, CONTEXT, FUEL);
        self.pair(0xa940_0000, CONTEXT, FRAME, STACK, 16);
        self.pair(0xa940_0000, MEMORY_START, MEMORY_LENGTH, STACK, 32);
        self.pair(0xa940_0000, FUEL_LEFT, WATCH_MARK, STACK, 48);
        self.pair(0xa8c0_0000, FRAME_LINK, LINK, STACK, SAVED_BYTES);
        self.emit(0xd65f_03c0);
        let check = self.check;
        self.bind(check);
        self.save_link();
        self.call_helper(Helper::Check, 0, 0);
        self.restore_link_and_return();
    }

    fn import(&mut self, index: u32) {
        self.save_link();
        self.call_helper(Helper::Import, index, 0);
        self.restore_link_and_return();
    }

    fn enter_function(&mut self, parameters: u32, locals: u32, too_deep: Label) -> usize {
        self.save_link();
        self.load_field(FIRST, CONTEXT, DEPTH_LEFT);
        self.add_immediate(0xf100_0000, FIRST, FIRST, 1);
        self.branch_on(LESS, too_deep);
        self.store_field(FIRST, CONTEXT, DEPTH_LEFT);
        let frame = self.code.len();
        self.emit(0xd280_0000 | at(FIRST, 0));
        self.three(0x0b00_0000, true, FIRST, FRAME, FIRST);
        self.load_field(SECOND, CONTEXT, STACK_END);
        self.compare(true, FIRST, SECOND);
        self.branch_on(ABOVE, too_deep);
        let cleared = locals.saturating_sub(parameters);
        if cleared <= CLEARED_ONE_BY_ONE {
            for slot in parameters..locals {
                self.store_slot(slot, ZERO);
            }
        } else {
            self.move_frame(FIRST, parameters, false);
            self.constant(SECOND, u64::from(cleared));
            self.emit(0xf800_8400 | at(FIRST, 5) | at(ZERO, 0));
            self.add_immediate(0xf100_0000, SECOND, SECOND, 1);
            self.emit(0x5400_0000 | ((-2i32 as u32) & 0x7_ffff) << 5 | NOT_EQUAL);
        }
        frame
    }

    fn set_frame(&mut self, at: usize, slots: u32) {
        self.code[at] |= (slots * 8) << 5;
    }

    fn leave_function(&mut self) {
        self.load_field(FIRST, CONTEXT, DEPTH_LEFT);
        self.add_immediate(0x9100_0000, FIRST, FIRST, 1);
        self.store_field(FIRST, CONTEXT, DEPTH_LEFT);
        self.restore_link_and_return();
    }

    fn charge(&mut self) -> usize {
        let charged = self.code.len();
        self.add_immediate(0xd100_0000, FUEL_LEFT, FUEL_LEFT, 0);
        self.compare(true, FUEL_LEFT, WATCH_MARK);
        let past = self.new_label();
        self.branch_on(GREATER, past);
        let check = self.check;
        self.jump_to(0x9400_0000, check, Reach::Jump);
        self.bind(past);
        charged
    }

    fn set_charge(&mut self, at: usize, instructions: u32) {
        self.code[at] |= instructions.min(LARGEST_IMMEDIATE) << 10;
    }

    fn load_slot(&mut self, to: Register, slot: u32) {
        self.load_field(to, FRAME, slot * 8);
    }

    fn store_slot(&mut self, slot: u32, from: Register) {
        self.store_field(from, FRAME, slot * 8);
    }

    fn constant(&mut self, to: Register, value: u64) {
        let halves = [0u32, 1, 2, 3].map(|half| (half, (value >> (16 * half)) as u32 & 0xffff));
        self.emit(0xd280_0000 | halves[0].1 << 5 | at(to, 0));
        for (half, bits) in halves.into_iter().skip(1).filter(|(_, bits)| *bits != 0) {
            self.emit(0xf280_0000 | half << 21 | bits << 5 | at(to, 0));
        }
    }

    fn arithmetic(&mut self, operation: Arithmetic, wide: bool, to: Register, right: Register) {
        let base = match operation {
            Arithmetic::Add => 0x0b00_0000,
            Arithmetic::Subtract => 0x4b00_0000,
            Arithmetic::Multiply => 0x1b00_7c00,
            Arithmetic::And => 0x0a00_0000,
            Arithmetic::Or => 0x2a00_0000,
            Arithmetic::Xor => 0x4a00_0000,
            Arithmetic::ShiftLeft => 0x1ac0_2000,
            Arithmetic::ShiftRight => 0x1ac0_2400,
            Arithmetic::ShiftRightSigned => 0x1ac0_2800,
            Arithmetic::RotateRight => 0x1ac0_2c00,
            Arithmetic::RotateLeft => {
                self.three(0x4b00_0000, wide, SECOND, ZERO, right);
                return self.three(0x1ac0_2c00, wide, to, to, SECOND);
            }
        };
        self.three(base, wide, to, to, right);
    }

    fn add_constant(&mut self, wide: bool, to: Register, right: u32, subtract: bool) {
        let base = if subtract { 0x5100_0000 } else { 0x1100_0000 };
        self.add_immediate(base | sized(wide), to, to, right);
    }

    fn divide(
        &mut self,
        division: Division,
        wide: bool,
        to: Register,
        right: Register,
        by_zero: Label,
        overflow: Label,
    ) {
        let is_zero = if wide { 0xb400_0000 } else { 0x3400_0000 };
        self.jump_to(is_zero | at(right, 0), by_zero, Reach::Conditional);
        if division.signed && !division.remainder {
            let past = self.new_label();
            self.add_immediate(0x3100_0000 | sized(wide), ZERO, right, 1);
            self.branch_on(NOT_EQUAL, past);
            self.constant(FIRST, if wide { 1 << 63 } else { 1 << 31 });
            self.compare(wide, to, FIRST);
            self.branch_on(EQUAL, overflow);
            self.bind(past);
        }
        let base = if division.signed {
            0x1ac0_0c00
        } else {
            0x1ac0_0800
        };
        if division.remainder {
            self.three(base, wide, FIRST, to, right);
            self.emit(
                0x1b00_8000 | sized(wide) | at(right, 16) | at(to, 10) | at(FIRST, 5) | at(to, 0),
            );
        } else {
            self.three(base, wide, to, to, right);
        }
    }

    fn compare(&mut self, wide: bool, left: Register, right: Register) {
        self.three(0x6b00_0000, wide, ZERO, left, right);
    }

    fn compare_constant(&mut self, wide: bool, left: Register, right: u32) {
        if right <= LARGEST_IMMEDIATE {
            self.add_immediate(0x7100_0000 | sized(wide), ZERO, left, right);
        } else {
            self.constant(FIRST, u64::from(right));
            self.compare(wide, left, FIRST);
        }
    }

    fn set(&mut self, to: Register, condition: Condition) {
        self.set_on(to, condition_bits(condition));
    }

    fn jump(&mut self, label: Label) {
        self.jump_to(0x1400_0000, label, Reach::Jump);
    }

    fn jump_if(&mut self, condition: Condition, label: Label) {
        self.branch_on(condition_bits(condition), label);
    }

    fn select(&mut self, to: Register, condition: Register, first: Register, second: Register) {
        self.compare_constant(false, condition, 0);
        self.emit(0x9a80_0000 | at(second, 16) | NOT_EQUAL << 12 | at(first, 5) | at(to, 0));
    }

    fn extend(&mut self, extension: Extension, wide: bool, register: Register) {
        let base = match (extension, wide) {
            (Extension::Byte, false) => 0x1300_1c00,
            (Extension::Byte, true) => 0x9340_1c00,
            (Extension::Half, false) => 0x1300_3c00,
            (Extension::Half, true) => 0x9340_3c00,
            (Extension::Word, _) => 0x9340_7c00,
            (Extension::ZeroWord, _) => {
                return self.emit(0x2a00_03e0 | at(register, 16) | at(register, 0));
            }
        };
        self.emit(base | at(register, 5) | at(register, 0));
    }

    fn count_zeros(&mut self, leading: bool, wide: bool, register: Register) -> bool {
        if !leading {
            self.emit(0x5ac0_0000 | sized(wide) | at(register, 5) | at(register, 0));
        }
        self.emit(0x5ac0_1000 | sized(wide) | at(register, 5) | at(register, 0));
        true
    }

    fn address(&mut self, register: Register, offset: u32, size: u32, outside: Label) {
        if offset > LARGEST_IMMEDIATE {
            self.constant(FIRST, u64::from(offset));
            self.three(0x0b00_0000, true, register, register, FIRST);
        } else if offset > 0 {
            self.add_immediate(0x9100_0000, register, register, offset);
        }
        self.add_immediate(0x9100_0000, FIRST, register, size);
        self.compare(true, FIRST, MEMORY_LENGTH);
        self.branch_on(ABOVE, outside);
    }

    fn load(&mut self, load: Load, to: Register, address: Register) {
        let base = match (load.size, load.signed, load.wide) {
            (1, false, _) => 0x3860_6800,
            (1, true, false) => 0x38e0_6800,
            (1, true, true) => 0x38a0_6800,
            (2, false, _) => 0x7860_6800,
            (2, true, false) => 0x78e0_6800,
            (2, true, true) => 0x78a0_6800,
            (4, true, true) => 0xb8a0_6800,
            (4, _, _) => 0xb860_6800,
            _ => 0xf860_6800,
        };
        self.emit(base | at(address, 16) | at(MEMORY_START, 5) | at(to, 0));
    }

    fn store(&mut self, size: u32, address: Register, value: Register) {
        let base = match size {
            1 => 0x3820_6800,
            2 => 0x7820_6800,
            4 => 0xb820_6800,
            _ => 0xf820_6800,
        };
        self.emit(base | at(address, 16) | at(MEMORY_START, 5) | at(value, 0));
    }

    fn memory_pages(&mut self, to: Register) {
        self.emit(0xd350_fc00 | at(MEMORY_LENGTH, 5) | at(to, 0));
    }

    fn load_global(&mut self, to: Register, index: u32) {
        self.load_field(FIRST, CONTEXT, GLOBALS);
        self.load_field(to, FIRST, index * 8);
    }

    fn store_global(&mut self, index: u32, from: Register) {
        self.load_field(FIRST, CONTEXT, GLOBALS);
        self.store_field(from, FIRST, index * 8);
    }

    fn float_arithmetic(
        &mut self,
        operation: FloatArithmetic,
        wide: bool,
        to: Register,
        right: Register,
    ) {
        self.to_float(wide, 0, to);
        self.to_float(wide, 1, right);
        let base = match operation {
            FloatArithmetic::Add => 0x1e20_2800,
            FloatArithmetic::Subtract => 0x1e20_3800,
            FloatArithmetic::Multiply => 0x1e20_0800,
            FloatArithmetic::Divide => 0x1e20_1800,
        };
        self.emit(base | double(wide) | at(1, 16));
        self.from_float(wide, to, 0);
    }

    fn compare_floats(
        &mut self,
        condition: FloatCondition,
        wide: bool,
        to: Register,
        right: Register,
    ) {
        self.to_float(wide, 0, to);
        self.to_float(wide, 1, right);
        self.emit(0x1e20_2000 | double(wide) | at(1, 16));
        self.set_on(
            to,
            match condition {
                FloatCondition::Equal => EQUAL,
                FloatCondition::NotEqual => NOT_EQUAL,
                FloatCondition::Less => NEGATIVE,
                FloatCondition::Greater => GREATER,
                FloatCondition::LessOrEqual => BELOW_OR_EQUAL,
                FloatCondition::GreaterOrEqual => GREATER_OR_EQUAL,
            },
        );
    }

    fn square_root(&mut self, wide: bool, register: Register) {
        self.to_float(wide, 0, register);
        self.emit(0x1e21_c000 | double(wide));
        self.from_float(wide, register, 0);
    }

    fn float_of_integer(&mut self, from_wide: bool, to_wide: bool, register: Register) {
        self.emit(0x1e22_0000 | sized(from_wide) | double(to_wide) | at(register, 5));
        self.from_float(to_wide, register, 0);
    }

    fn resize_float(&mut self, to_wide: bool, register: Register) {
        self.to_float(!to_wide, 0, register);
        self.emit(if to_wide { 0x1e22_c000 } else { 0x1e62_4000 });
        self.from_float(to_wide, register, 0);
    }

    fn call(&mut self, function: Label, first_slot: u32) {
        self.move_frame(FRAME, first_slot, false);
        self.jump_to(0x9400_0000, function, Reach::Jump);
        self.move_frame(FRAME, first_slot, true);
    }

    fn call_element(
        &mut self,
        element: Register,
        type_number: u64,
        first_slot: u32,
        traps: [Label; 3],
    ) {
        let [undefined, empty, mismatched] = traps;
        self.load_field(SECOND, CONTEXT, TABLE_LENGTH);
        self.compare(true, element, SECOND);
        self.branch_on(ABOVE_OR_EQUAL, undefined);
        self.load_field(SECOND, CONTEXT, TABLE);
        self.emit(0x8b00_0000 | at(element, 16) | 4 << 10 | at(SECOND, 5) | at(SECOND, 0));
        self.load_field(FIRST, SECOND, 0);
        self.load_field(SECOND, SECOND, 8);
        self.jump_to(0xb400_0000 | at(FIRST, 0), empty, Reach::Conditional);
        self.constant(element, type_number);
        self.compare(true, SECOND, element);
        self.branch_on(NOT_EQUAL, mismatched);
        self.move_frame(FRAME, first_slot, false);
        self.emit(0xd63f_0000 | at(FIRST, 5));
        self.move_frame(FRAME, first_slot, true);
    }

    fn helper(&mut self, helper: Helper, immediate: u32, first_slot: u32) {
        self.call_helper(helper, immediate, first_slot);
    }

    fn leave_with(&mut self, code: u32) {
        self.constant(0, u64::from(code));
        let exit = self.exit;
        self.jump_to(0x1400_0000, exit, Reach::Jump);
    }

    fn finish(mut self) -> Option<Vec<u8>> {
        for (from, label, reach) in std::mem::take(&mut self.jumps) {
            let to = (*self.labels.get(label.0)?)?;
            let distance = i64::try_from(to).ok()? - i64::try_from(from).ok()?;
            let (bits, shift) = match reach {
                Reach::Jump => (26, 0),
                Reach::Conditional => (19, 5),
            };
            let limit = 1i64 << (bits - 1);
            if !(-limit..limit).contains(&distance) {
                return None;
            }
            self.code[from] |= (distance as u32 & ((1 << bits) - 1)) << shift;
        }
        Some(
            self.code
                .iter()
                .flat_map(|instruction| instruction.to_le_bytes())
                .collect(),
        )
    }
}

const _: () = assert!(WATCHED_AT == FUEL + 8 && FUEL == MEMORY + 16 && MEMORY == 0);
