//! x86-64 instructions, encoded as the Intel 64 and IA-32 Architectures Software Developer's
//! Manual gives them. `rbx` holds the context, `r12` the frame, `r13` and `r14` the memory and
//! its length, and `r15` the fuel; operands wait in `rsi`, `rdi` and `r8` to `r11`. The host calls
//! in and is called by the System V convention on every system.

#![cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]

use super::lower::{
    Arithmetic, Condition, Division, Extension, FloatArithmetic, FloatCondition, Label, Load,
    Register, Target,
};
use super::{
    DEPTH_LEFT, FUEL, GLOBALS, Helper, MEMORY, MEMORY_BYTES, STACK_END, STACK_POINTER, TABLE,
    TABLE_LENGTH, WATCHED_AT,
};

const RAX: Register = 0;
const RCX: Register = 1;
const RDX: Register = 2;
const RBX: Register = 3;
const RSP: Register = 4;
const RSI: Register = 6;
const RDI: Register = 7;
const R12: Register = 12;
const R13: Register = 13;
const R14: Register = 14;
const R15: Register = 15;
const CONTEXT: Register = RBX;
const FRAME: Register = R12;
const MEMORY_START: Register = R13;
const MEMORY_LENGTH: Register = R14;
const FUEL_LEFT: Register = R15;
const SAVED: [Register; 5] = [RBX, R12, R13, R14, R15];
const CLEARED_ONE_BY_ONE: u32 = 16;

const OVER: u8 = 0x7;
const BELOW: u8 = 0x2;
const ABOVE_OR_EQUAL: u8 = 0x3;
const EQUAL: u8 = 0x4;
const NOT_EQUAL: u8 = 0x5;
const PARITY: u8 = 0xa;
const NO_PARITY: u8 = 0xb;
const GREATER: u8 = 0xf;

pub(super) struct Assembler {
    code: Vec<u8>,
    labels: Vec<Option<usize>>,
    jumps: Vec<(usize, Label)>,
    exit: Label,
    check: Label,
}

fn condition_bits(condition: Condition) -> u8 {
    match condition {
        Condition::Equal => EQUAL,
        Condition::NotEqual => NOT_EQUAL,
        Condition::Less => 0xc,
        Condition::Below => BELOW,
        Condition::Greater => GREATER,
        Condition::Above => OVER,
        Condition::LessOrEqual => 0xe,
        Condition::BelowOrEqual => 0x6,
        Condition::GreaterOrEqual => 0xd,
        Condition::AboveOrEqual => ABOVE_OR_EQUAL,
    }
}

impl Assembler {
    fn bytes(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    /// A REX prefix; `always` for one that only makes the low byte of `rsi` and `rdi` reachable.
    fn rex(
        &mut self,
        wide: bool,
        register: Register,
        index: Register,
        base: Register,
        always: bool,
    ) {
        let bits = u8::from(wide) << 3 | (register >> 3) << 2 | (index >> 3) << 1 | base >> 3;
        if bits != 0 || always {
            self.code.push(0x40 | bits);
        }
    }

    /// An instruction on `register` and the register `other`.
    fn on_registers(
        &mut self,
        prefix: &[u8],
        wide: bool,
        opcode: &[u8],
        register: Register,
        other: Register,
    ) {
        self.bytes(prefix);
        self.rex(wide, register, 0, other, false);
        self.bytes(opcode);
        self.code.push(0xc0 | (register & 7) << 3 | other & 7);
    }

    /// An instruction on `register` and the 8 bytes or fewer at `base` plus `offset`.
    fn on_field(
        &mut self,
        wide: bool,
        opcode: &[u8],
        register: Register,
        base: Register,
        offset: u32,
    ) {
        self.rex(wide, register, 0, base, false);
        self.bytes(opcode);
        self.code.push(0x80 | (register & 7) << 3 | base & 7);
        if base & 7 == RSP {
            self.code.push(0x24);
        }
        self.bytes(&offset.to_le_bytes());
    }

    /// An instruction on `register` and the wasm memory at the address in `address`.
    fn on_memory(
        &mut self,
        prefix: &[u8],
        wide: bool,
        opcode: &[u8],
        register: Register,
        address: Register,
    ) {
        self.bytes(prefix);
        self.rex(wide, register, address, MEMORY_START, register >= RSP);
        self.bytes(opcode);
        self.code.push(0x80 | (register & 7) << 3 | RSP);
        self.code.push((address & 7) << 3 | MEMORY_START & 7);
        self.bytes(&0u32.to_le_bytes());
    }

    fn load_field(&mut self, to: Register, base: Register, offset: u32) {
        self.on_field(true, &[0x8b], to, base, offset);
    }

    fn store_field(&mut self, from: Register, base: Register, offset: u32) {
        self.on_field(true, &[0x89], from, base, offset);
    }

    fn move_register(&mut self, wide: bool, to: Register, from: Register) {
        self.on_registers(&[], wide, &[0x89], from, to);
    }

    /// `kind` is the operation's number in the group of opcode 81.
    fn immediate(&mut self, kind: Register, wide: bool, to: Register, value: u32) {
        self.on_registers(&[], wide, &[0x81], kind, to);
        self.bytes(&value.to_le_bytes());
    }

    fn jump_to(&mut self, opcode: &[u8], label: Label) {
        self.bytes(opcode);
        self.jumps.push((self.code.len(), label));
        self.bytes(&[0; 4]);
    }

    fn branch_on(&mut self, condition: u8, label: Label) {
        self.jump_to(&[0x0f, 0x80 | condition], label);
    }

    fn slot_address(&mut self, to: Register, slot: u32) {
        self.on_field(true, &[0x8d], to, FRAME, slot * 8);
    }

    fn call_helper(&mut self, helper: Helper, immediate: u32, first_slot: u32) {
        self.move_register(true, RDI, CONTEXT);
        self.constant(RSI, u64::from(immediate));
        self.slot_address(RDX, first_slot);
        self.store_field(FUEL_LEFT, CONTEXT, FUEL);
        self.on_field(false, &[0xff], 2, CONTEXT, helper.offset());
        self.reload_state();
        self.on_registers(&[], false, &[0x85], RAX, RAX);
        let exit = self.exit;
        self.branch_on(NOT_EQUAL, exit);
    }

    fn reload_state(&mut self) {
        self.load_field(MEMORY_START, CONTEXT, MEMORY);
        self.load_field(MEMORY_LENGTH, CONTEXT, MEMORY_BYTES);
        self.load_field(FUEL_LEFT, CONTEXT, FUEL);
    }

    /// Keeps the stack on 16 bytes in a routine that calls others.
    fn align_stack(&mut self) {
        self.immediate(5, true, RSP, 8);
    }

    fn unalign_and_return(&mut self) {
        self.immediate(0, true, RSP, 8);
        self.code.push(0xc3);
    }

    fn to_float(&mut self, wide: bool, float: Register, from: Register) {
        self.on_registers(&[0x66], wide, &[0x0f, 0x6e], float, from);
    }

    fn from_float(&mut self, wide: bool, to: Register, float: Register) {
        self.on_registers(&[0x66], wide, &[0x0f, 0x7e], float, to);
    }

    fn set_byte(&mut self, to: Register, condition: u8) {
        self.on_registers(&[], false, &[0x0f, 0x90 | condition], 0, to);
    }

    fn shift(&mut self, kind: Register, wide: bool, to: Register, by: Register) {
        self.move_register(true, RCX, by);
        self.on_registers(&[], wide, &[0xd3], kind, to);
    }
}

fn scalar(wide: bool) -> u8 {
    if wide { 0xf2 } else { 0xf3 }
}

impl Target for Assembler {
    const POOL: &'static [Register] = &[RSI, RDI, 8, 9, 10, 11];
    const SPARE: Register = RAX;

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
        self.code.len() as u32
    }

    fn frame_the_module(&mut self) {
        for register in SAVED {
            self.rex(false, 0, 0, register, false);
            self.code.push(0x50 | register & 7);
        }
        self.move_register(true, CONTEXT, RDI);
        self.move_register(true, FRAME, RSI);
        self.store_field(RSP, CONTEXT, STACK_POINTER);
        self.reload_state();
        self.on_registers(&[], false, &[0xff], 2, RDX);
        self.constant(RAX, 0);
        let exit = self.exit;
        self.bind(exit);
        self.load_field(RSP, CONTEXT, STACK_POINTER);
        self.store_field(FUEL_LEFT, CONTEXT, FUEL);
        for register in SAVED.into_iter().rev() {
            self.rex(false, 0, 0, register, false);
            self.code.push(0x58 | register & 7);
        }
        self.code.push(0xc3);
        let check = self.check;
        self.bind(check);
        self.align_stack();
        self.call_helper(Helper::Check, 0, 0);
        self.unalign_and_return();
    }

    fn import(&mut self, index: u32) {
        self.align_stack();
        self.call_helper(Helper::Import, index, 0);
        self.unalign_and_return();
    }

    fn enter_function(&mut self, parameters: u32, locals: u32, too_deep: Label) -> usize {
        self.align_stack();
        self.load_field(RAX, CONTEXT, DEPTH_LEFT);
        self.immediate(5, true, RAX, 1);
        self.branch_on(0xc, too_deep);
        self.store_field(RAX, CONTEXT, DEPTH_LEFT);
        self.slot_address(RAX, 0);
        let frame = self.code.len() - 4;
        self.on_field(true, &[0x3b], RAX, CONTEXT, STACK_END);
        self.branch_on(OVER, too_deep);
        let cleared = locals.saturating_sub(parameters);
        if cleared > 0 {
            self.constant(RAX, 0);
        }
        if cleared <= CLEARED_ONE_BY_ONE {
            for slot in parameters..locals {
                self.store_slot(slot, RAX);
            }
        } else {
            self.slot_address(RDI, parameters);
            self.constant(RCX, u64::from(cleared));
            self.bytes(&[0xf3, 0x48, 0xab]);
        }
        frame
    }

    fn set_frame(&mut self, at: usize, slots: u32) {
        self.code[at..at + 4].copy_from_slice(&(slots * 8).to_le_bytes());
    }

    fn leave_function(&mut self) {
        self.on_field(true, &[0x81], 0, CONTEXT, DEPTH_LEFT);
        self.bytes(&1u32.to_le_bytes());
        self.unalign_and_return();
    }

    fn charge(&mut self) -> usize {
        self.immediate(5, true, FUEL_LEFT, 0);
        let charged = self.code.len() - 4;
        self.on_field(true, &[0x3b], FUEL_LEFT, CONTEXT, WATCHED_AT);
        let past = self.new_label();
        self.branch_on(GREATER, past);
        let check = self.check;
        self.jump_to(&[0xe8], check);
        self.bind(past);
        charged
    }

    fn set_charge(&mut self, at: usize, instructions: u32) {
        self.code[at..at + 4].copy_from_slice(&instructions.to_le_bytes());
    }

    fn load_slot(&mut self, to: Register, slot: u32) {
        self.load_field(to, FRAME, slot * 8);
    }

    fn store_slot(&mut self, slot: u32, from: Register) {
        self.store_field(from, FRAME, slot * 8);
    }

    fn constant(&mut self, to: Register, value: u64) {
        match u32::try_from(value) {
            Ok(narrow) => {
                self.rex(false, 0, 0, to, false);
                self.code.push(0xb8 | to & 7);
                self.bytes(&narrow.to_le_bytes());
            }
            Err(_) => {
                self.rex(true, 0, 0, to, false);
                self.code.push(0xb8 | to & 7);
                self.bytes(&value.to_le_bytes());
            }
        }
    }

    fn arithmetic(&mut self, operation: Arithmetic, wide: bool, to: Register, right: Register) {
        let opcode = match operation {
            Arithmetic::Add => 0x01,
            Arithmetic::Subtract => 0x29,
            Arithmetic::And => 0x21,
            Arithmetic::Or => 0x09,
            Arithmetic::Xor => 0x31,
            Arithmetic::Multiply => return self.on_registers(&[], wide, &[0x0f, 0xaf], to, right),
            Arithmetic::ShiftLeft => return self.shift(4, wide, to, right),
            Arithmetic::ShiftRight => return self.shift(5, wide, to, right),
            Arithmetic::ShiftRightSigned => return self.shift(7, wide, to, right),
            Arithmetic::RotateLeft => return self.shift(0, wide, to, right),
            Arithmetic::RotateRight => return self.shift(1, wide, to, right),
        };
        self.on_registers(&[], wide, &[opcode], right, to);
    }

    fn add_constant(&mut self, wide: bool, to: Register, right: u32, subtract: bool) {
        self.immediate(if subtract { 5 } else { 0 }, wide, to, right);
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
        self.on_registers(&[], wide, &[0x85], right, right);
        self.branch_on(EQUAL, by_zero);
        let past = self.new_label();
        if division.signed {
            let divides = self.new_label();
            self.immediate(7, wide, right, u32::MAX);
            self.branch_on(NOT_EQUAL, divides);
            if division.remainder {
                self.constant(to, 0);
                self.jump(past);
            } else {
                self.constant(RAX, if wide { 1 << 63 } else { 1 << 31 });
                self.compare(wide, to, RAX);
                self.branch_on(EQUAL, overflow);
            }
            self.bind(divides);
        }
        self.move_register(true, RAX, to);
        if division.signed {
            self.rex(wide, 0, 0, 0, false);
            self.code.push(0x99);
        } else {
            self.constant(RDX, 0);
        }
        self.on_registers(
            &[],
            wide,
            &[0xf7],
            if division.signed { 7 } else { 6 },
            right,
        );
        self.move_register(wide, to, if division.remainder { RDX } else { RAX });
        self.bind(past);
    }

    fn compare(&mut self, wide: bool, left: Register, right: Register) {
        self.on_registers(&[], wide, &[0x39], right, left);
    }

    fn compare_constant(&mut self, wide: bool, left: Register, right: u32) {
        self.immediate(7, wide, left, right);
    }

    fn set(&mut self, to: Register, condition: Condition) {
        self.set_byte(RAX, condition_bits(condition));
        self.on_registers(&[], false, &[0x0f, 0xb6], to, RAX);
    }

    fn jump(&mut self, label: Label) {
        self.jump_to(&[0xe9], label);
    }

    fn jump_if(&mut self, condition: Condition, label: Label) {
        self.branch_on(condition_bits(condition), label);
    }

    fn select(&mut self, to: Register, condition: Register, first: Register, second: Register) {
        self.move_register(true, to, second);
        self.on_registers(&[], false, &[0x85], condition, condition);
        self.on_registers(&[], true, &[0x0f, 0x45], to, first);
    }

    fn extend(&mut self, extension: Extension, wide: bool, register: Register) {
        match extension {
            Extension::Byte => {
                self.move_register(true, RAX, register);
                self.on_registers(&[], wide, &[0x0f, 0xbe], register, RAX);
            }
            Extension::Half => self.on_registers(&[], wide, &[0x0f, 0xbf], register, register),
            Extension::Word => self.on_registers(&[], true, &[0x63], register, register),
            Extension::ZeroWord => self.move_register(false, register, register),
        }
    }

    fn count_zeros(&mut self, _leading: bool, _wide: bool, _register: Register) -> bool {
        false
    }

    fn address(&mut self, register: Register, offset: u32, size: u32, outside: Label) {
        if i32::try_from(offset).is_err() {
            self.constant(RAX, u64::from(offset));
            self.arithmetic(Arithmetic::Add, true, register, RAX);
        } else if offset > 0 {
            self.immediate(0, true, register, offset);
        }
        self.on_field(true, &[0x8d], RAX, register, size);
        self.compare(true, RAX, MEMORY_LENGTH);
        self.branch_on(OVER, outside);
    }

    fn load(&mut self, load: Load, to: Register, address: Register) {
        let (wide, opcode): (bool, &[u8]) = match (load.size, load.signed) {
            (1, false) => (false, &[0x0f, 0xb6]),
            (1, true) => (load.wide, &[0x0f, 0xbe]),
            (2, false) => (false, &[0x0f, 0xb7]),
            (2, true) => (load.wide, &[0x0f, 0xbf]),
            (4, true) => (true, &[0x63]),
            (4, false) => (false, &[0x8b]),
            _ => (true, &[0x8b]),
        };
        self.on_memory(&[], wide, opcode, to, address);
    }

    fn store(&mut self, size: u32, address: Register, value: Register) {
        match size {
            1 => self.on_memory(&[], false, &[0x88], value, address),
            2 => self.on_memory(&[0x66], false, &[0x89], value, address),
            4 => self.on_memory(&[], false, &[0x89], value, address),
            _ => self.on_memory(&[], true, &[0x89], value, address),
        }
    }

    fn memory_pages(&mut self, to: Register) {
        self.move_register(true, to, MEMORY_LENGTH);
        self.on_registers(&[], true, &[0xc1], 5, to);
        self.code.push(16);
    }

    fn load_global(&mut self, to: Register, index: u32) {
        self.load_field(RAX, CONTEXT, GLOBALS);
        self.load_field(to, RAX, index * 8);
    }

    fn store_global(&mut self, index: u32, from: Register) {
        self.load_field(RAX, CONTEXT, GLOBALS);
        self.store_field(from, RAX, index * 8);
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
        let opcode = match operation {
            FloatArithmetic::Add => 0x58,
            FloatArithmetic::Subtract => 0x5c,
            FloatArithmetic::Multiply => 0x59,
            FloatArithmetic::Divide => 0x5e,
        };
        self.on_registers(&[scalar(wide)], false, &[0x0f, opcode], 0, 1);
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
        let prefix: &[u8] = if wide { &[0x66] } else { &[] };
        let is_less = matches!(
            condition,
            FloatCondition::Less | FloatCondition::LessOrEqual
        );
        let (first, second) = if is_less { (1, 0) } else { (0, 1) };
        self.on_registers(prefix, false, &[0x0f, 0x2e], first, second);
        match condition {
            FloatCondition::Less | FloatCondition::Greater => self.set_byte(RAX, OVER),
            FloatCondition::LessOrEqual | FloatCondition::GreaterOrEqual => {
                self.set_byte(RAX, ABOVE_OR_EQUAL)
            }
            FloatCondition::Equal => {
                self.set_byte(RAX, EQUAL);
                self.set_byte(RCX, NO_PARITY);
                self.on_registers(&[], false, &[0x20], RCX, RAX);
            }
            FloatCondition::NotEqual => {
                self.set_byte(RAX, NOT_EQUAL);
                self.set_byte(RCX, PARITY);
                self.on_registers(&[], false, &[0x08], RCX, RAX);
            }
        }
        self.on_registers(&[], false, &[0x0f, 0xb6], to, RAX);
    }

    fn square_root(&mut self, wide: bool, register: Register) {
        self.to_float(wide, 0, register);
        self.on_registers(&[scalar(wide)], false, &[0x0f, 0x51], 0, 0);
        self.from_float(wide, register, 0);
    }

    fn float_of_integer(&mut self, from_wide: bool, to_wide: bool, register: Register) {
        self.on_registers(&[scalar(to_wide)], from_wide, &[0x0f, 0x2a], 0, register);
        self.from_float(to_wide, register, 0);
    }

    fn resize_float(&mut self, to_wide: bool, register: Register) {
        self.to_float(!to_wide, 0, register);
        self.on_registers(&[scalar(!to_wide)], false, &[0x0f, 0x5a], 0, 0);
        self.from_float(to_wide, register, 0);
    }

    fn call(&mut self, function: Label, first_slot: u32) {
        self.immediate(0, true, FRAME, first_slot * 8);
        self.jump_to(&[0xe8], function);
        self.immediate(5, true, FRAME, first_slot * 8);
    }

    fn call_element(
        &mut self,
        element: Register,
        type_number: u64,
        first_slot: u32,
        traps: [Label; 3],
    ) {
        let [undefined, empty, mismatched] = traps;
        self.on_field(true, &[0x3b], element, CONTEXT, TABLE_LENGTH);
        self.branch_on(ABOVE_OR_EQUAL, undefined);
        self.on_registers(&[], true, &[0xc1], 4, element);
        self.code.push(4);
        self.on_field(true, &[0x03], element, CONTEXT, TABLE);
        self.load_field(RAX, element, 0);
        self.load_field(RCX, element, 8);
        self.on_registers(&[], true, &[0x85], RAX, RAX);
        self.branch_on(EQUAL, empty);
        self.constant(element, type_number);
        self.compare(true, RCX, element);
        self.branch_on(NOT_EQUAL, mismatched);
        self.immediate(0, true, FRAME, first_slot * 8);
        self.on_registers(&[], false, &[0xff], 2, RAX);
        self.immediate(5, true, FRAME, first_slot * 8);
    }

    fn helper(&mut self, helper: Helper, immediate: u32, first_slot: u32) {
        self.call_helper(helper, immediate, first_slot);
    }

    fn leave_with(&mut self, code: u32) {
        self.constant(RAX, u64::from(code));
        let exit = self.exit;
        self.jump(exit);
    }

    fn finish(mut self) -> Option<Vec<u8>> {
        for (from, label) in std::mem::take(&mut self.jumps) {
            let to = (*self.labels.get(label.0)?)?;
            let distance = i64::try_from(to).ok()? - i64::try_from(from + 4).ok()?;
            let distance = i32::try_from(distance).ok()?;
            self.code
                .get_mut(from..from + 4)?
                .copy_from_slice(&distance.to_le_bytes());
        }
        Some(self.code)
    }
}
