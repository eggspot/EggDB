//! Native code answers as the interpreter does (#164): the same results, the same traps and the
//! same bounds, for each kind of instruction with values at the edges of its type.

use eggdb_platform::executable_memory::ExecutableMemory;
use eggdb_wasm_vm::{ExecutableCode, Instance, Limits, Module, Trap, Value, compile_with};

const I32: u8 = 0x7f;
const I64: u8 = 0x7e;
const F32: u8 = 0x7d;
const F64: u8 = 0x7c;

struct Placed(ExecutableMemory);

impl ExecutableCode for Placed {
    fn start(&self) -> *const u8 {
        self.0.start()
    }
}

pub(crate) fn allow_native_code() {
    compile_with(|code| Some(Box::new(Placed(ExecutableMemory::holding(code).ok()?))));
}

fn leb(mut value: usize, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn sized(bytes: &[u8], out: &mut Vec<u8>) {
    leb(bytes.len(), out);
    out.extend_from_slice(bytes);
}

fn section(id: u8, items: &[Vec<u8>], out: &mut Vec<u8>) {
    let mut body = Vec::new();
    leb(items.len(), &mut body);
    body.extend(items.iter().flatten());
    out.push(id);
    sized(&body, out);
}

struct Function {
    params: Vec<u8>,
    results: Vec<u8>,
    locals: Vec<u8>,
    code: Vec<u8>,
}

fn function(params: &[u8], results: &[u8], locals: &[u8], code: &[u8]) -> Function {
    Function {
        params: params.to_vec(),
        results: results.to_vec(),
        locals: locals.to_vec(),
        code: code.to_vec(),
    }
}

/// A module with one page of memory that may grow to three, a mutable `i64` global, a table that
/// holds its first functions, and each function exported by its number.
fn module(functions: &[Function], in_table: usize) -> Module {
    let mut out = b"\0asm\x01\0\0\0".to_vec();
    let types: Vec<Vec<u8>> = functions
        .iter()
        .map(|function| {
            let mut signature = vec![0x60];
            sized(&function.params, &mut signature);
            sized(&function.results, &mut signature);
            signature
        })
        .collect();
    let numbers = |count: usize| -> Vec<Vec<u8>> {
        (0..count)
            .map(|at| {
                let mut number = Vec::new();
                leb(at, &mut number);
                number
            })
            .collect()
    };
    section(1, &types, &mut out);
    section(3, &numbers(functions.len()), &mut out);
    section(4, &[vec![0x70, 0, in_table as u8 + 1]], &mut out);
    section(5, &[vec![1, 1, 3]], &mut out);
    section(6, &[vec![I64, 1, 0x42, 5, 0x0b]], &mut out);
    let exports: Vec<Vec<u8>> = (0..functions.len())
        .map(|at| {
            let mut export = Vec::new();
            sized(at.to_string().as_bytes(), &mut export);
            export.push(0);
            leb(at, &mut export);
            export
        })
        .collect();
    section(7, &exports, &mut out);
    let mut elements = vec![0, 0x41, 0, 0x0b, in_table as u8];
    elements.extend(0..in_table as u8);
    section(9, &[elements], &mut out);
    let bodies: Vec<Vec<u8>> = functions
        .iter()
        .map(|function| {
            let mut body = Vec::new();
            leb(function.locals.len(), &mut body);
            for local in &function.locals {
                body.extend_from_slice(&[1, *local]);
            }
            body.extend_from_slice(&function.code);
            let mut whole = Vec::new();
            sized(&body, &mut whole);
            whole
        })
        .collect();
    section(10, &bodies, &mut out);
    Module::parse(&out).expect("a module")
}

fn bits(value: &Value) -> (u8, u64) {
    match value {
        Value::I32(value) => (I32, u64::from(*value as u32)),
        Value::I64(value) => (I64, *value as u64),
        Value::F32(value) if value.is_nan() => (F32, u64::MAX),
        Value::F32(value) => (F32, u64::from(value.to_bits())),
        Value::F64(value) if value.is_nan() => (F64, u64::MAX),
        Value::F64(value) => (F64, value.to_bits()),
    }
}

/// Calls the function `name` in the interpreter and as native code, each on a new instance.
fn both(
    module: &Module,
    name: &str,
    arguments: &[Value],
    limits: &Limits,
) -> [Result<Vec<Value>, Trap>; 2] {
    let native = module.clone();
    assert!(native.compile(), "the module was not translated");
    [module.clone(), native].map(|module| {
        let mut instance = Instance::new(module, limits)?;
        let first = instance.call_values(name, arguments, limits)?;
        let again = instance.call_values(name, arguments, limits)?;
        Ok(first.into_iter().chain(again).collect())
    })
}

fn agree(module: &Module, name: &str, arguments: &[Value], what: &str) -> Result<Vec<Value>, Trap> {
    let [interpreted, native] = both(module, name, arguments, &Limits::default());
    let shown = |answer: &Result<Vec<Value>, Trap>| {
        answer
            .clone()
            .map(|values| values.iter().map(bits).collect::<Vec<_>>())
    };
    assert_eq!(
        shown(&native),
        shown(&interpreted),
        "{what} of {arguments:?}"
    );
    interpreted
}

fn edges(value_type: u8) -> Vec<Value> {
    match value_type {
        I32 => [
            0,
            1,
            -1,
            7,
            31,
            32,
            255,
            0x8000,
            i32::MAX,
            i32::MIN,
            0x1234_5678,
        ]
        .map(Value::I32)
        .to_vec(),
        I64 => [
            0,
            1,
            -1,
            63,
            64,
            0x80,
            0xffff_ffff,
            i64::MAX,
            i64::MIN,
            0x1234_5678_9abc_def0,
        ]
        .map(Value::I64)
        .to_vec(),
        F32 => [
            0.0,
            -0.0,
            1.5,
            -2.5,
            3.0e9,
            f32::MAX,
            f32::MIN_POSITIVE,
            f32::INFINITY,
            f32::NAN,
        ]
        .map(Value::F32)
        .to_vec(),
        _ => [
            0.0,
            -0.0,
            0.5,
            -1.5,
            5.0e18,
            1.0e300,
            f64::MIN_POSITIVE,
            f64::NEG_INFINITY,
            f64::NAN,
        ]
        .map(Value::F64)
        .to_vec(),
    }
}

fn signature(opcode: u8) -> (Vec<u8>, u8) {
    match opcode {
        0x45 | 0x67..=0x69 | 0xc0 | 0xc1 => (vec![I32], I32),
        0x46..=0x4f | 0x6a..=0x78 => (vec![I32; 2], I32),
        0x50 | 0xa7 => (vec![I64], I32),
        0x51..=0x5a => (vec![I64; 2], I32),
        0x5b..=0x60 => (vec![F32; 2], I32),
        0x61..=0x66 => (vec![F64; 2], I32),
        0x79..=0x7b | 0xc2..=0xc4 => (vec![I64], I64),
        0x7c..=0x8a => (vec![I64; 2], I64),
        0x8b..=0x91 => (vec![F32], F32),
        0x92..=0x98 => (vec![F32; 2], F32),
        0x99..=0x9f => (vec![F64], F64),
        0xa0..=0xa6 => (vec![F64; 2], F64),
        0xa8 | 0xa9 | 0xbc => (vec![F32], I32),
        0xaa | 0xab => (vec![F64], I32),
        0xac | 0xad => (vec![I32], I64),
        0xae | 0xaf => (vec![F32], I64),
        0xb0 | 0xb1 | 0xbd => (vec![F64], I64),
        0xb2 | 0xb3 | 0xbe => (vec![I32], F32),
        0xb4 | 0xb5 => (vec![I64], F32),
        0xb6 => (vec![F64], F32),
        0xb7 | 0xb8 => (vec![I32], F64),
        0xb9 | 0xba | 0xbf => (vec![I64], F64),
        _ => (vec![F32], F64),
    }
}

#[test]
fn every_instruction_that_computes_answers_as_the_interpreter_does() {
    allow_native_code();
    for opcode in 0x45..=0xc4u8 {
        let (params, result) = signature(opcode);
        let mut code: Vec<u8> = (0..params.len() as u8).flat_map(|at| [0x20, at]).collect();
        code.extend_from_slice(&[opcode, 0x0b]);
        let module = module(&[function(&params, &[result], &[], &code)], 0);
        let first = edges(params[0]);
        let second = if params.len() == 2 {
            edges(params[1])
        } else {
            vec![Value::I32(0)]
        };
        for left in &first {
            for right in &second {
                let arguments = &[*left, *right][..params.len()];
                let _ = agree(&module, "0", arguments, &format!("0x{opcode:02x}"));
            }
        }
    }
    for operation in 0..8u8 {
        let from = if operation & 2 == 0 { F32 } else { F64 };
        let to = if operation < 4 { I32 } else { I64 };
        let module = module(
            &[function(
                &[from],
                &[to],
                &[],
                &[0x20, 0, 0xfc, operation, 0x0b],
            )],
            0,
        );
        for value in edges(from) {
            let _ = agree(&module, "0", &[value], &format!("0xfc {operation}"));
        }
    }
}

#[test]
fn memory_is_reached_inside_its_bounds_only() {
    allow_native_code();
    let loads = [
        (0x28, I32),
        (0x29, I64),
        (0x2a, F32),
        (0x2b, F64),
        (0x2c, I32),
        (0x2d, I32),
        (0x2e, I32),
        (0x2f, I32),
        (0x30, I64),
        (0x31, I64),
        (0x32, I64),
        (0x33, I64),
        (0x34, I64),
        (0x35, I64),
    ];
    for (opcode, value_type) in loads {
        let code = [
            &[0x20, 0, 0x42][..],
            &[0xf0, 0xfd, 0xf3, 0xd5, 0x89, 0x4f],
            &[0x37, 3, 0, 0x20, 0, opcode, 0, 1, 0x0b],
        ]
        .concat();
        let module = module(&[function(&[I32], &[value_type], &[], &code)], 0);
        for at in [0, 8, 65_520, 65_528, 65_529, 65_536, -1, -8] {
            let _ = agree(&module, "0", &[Value::I32(at)], &format!("0x{opcode:02x}"));
        }
    }
    for (opcode, value_type) in [
        (0x36, I32),
        (0x38, F32),
        (0x39, F64),
        (0x3a, I32),
        (0x3b, I32),
        (0x3c, I64),
        (0x3d, I64),
        (0x3e, I64),
    ] {
        let code = [
            0x20, 0, 0x20, 1, opcode, 0, 0x84, 0x20, 0x20, 0, 0x29, 0, 0x80, 0x20, 0x0b,
        ];
        let module = module(&[function(&[I32, value_type], &[I64], &[], &code)], 0);
        for at in [0, 61_416, 61_432, 61_433, -4] {
            for value in edges(value_type) {
                let _ = agree(
                    &module,
                    "0",
                    &[Value::I32(at), value],
                    &format!("0x{opcode:02x}"),
                );
            }
        }
    }
}

#[test]
fn memory_grows_and_is_copied_and_filled() {
    allow_native_code();
    let code = [
        &[0x41, 10, 0x41, 7, 0x41, 5, 0xfc, 11, 0][..],
        &[0x41, 0xe4, 0, 0x41, 8, 0x41, 9, 0xfc, 10, 0, 0],
        &[0x20, 0, 0x40, 0, 0x3f, 0],
        &[0x41, 0xe4, 0, 0x29, 0, 0, 0x0b],
    ]
    .concat();
    let module = module(&[function(&[I32], &[I32, I32, I64], &[], &code)], 0);
    for pages in [0, 1, 2, 3, -1] {
        let _ = agree(&module, "0", &[Value::I32(pages)], "growing");
    }
    let outside = [0x20, 0, 0x41, 0, 0x20, 1, 0xfc, 10, 0, 0, 0x0b];
    let module = self::module(&[function(&[I32, I32], &[], &[], &outside)], 0);
    for (to, length) in [(0, 65_536), (1, 65_536), (65_536, 0), (65_537, 0), (-1, -1)] {
        let _ = agree(
            &module,
            "0",
            &[Value::I32(to), Value::I32(length)],
            "copying",
        );
    }
}

/// A recursive sum, a loop with an early way out, a branch table, a block whose values stay, a
/// `select`, a global that counts, and calls through the table.
fn flowing() -> Module {
    module(
        &[
            function(
                &[I32],
                &[I32],
                &[],
                &[
                    0x20, 0, 0x45, 0x04, I32, 0x41, 0, 0x05, 0x20, 0, 0x20, 0, 0x41, 1, 0x6b, 0x10,
                    0, 0x6a, 0x0b, 0x0b,
                ],
            ),
            function(
                &[I32],
                &[I32],
                &[I32],
                &[
                    0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4e, 0x0d, 1, 0x20, 1, 0x41, 3,
                    0x6a, 0x22, 1, 0x41, 50, 0x4a, 0x0d, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 1, 0x0b,
                ],
            ),
            function(
                &[I32],
                &[I32],
                &[],
                &[
                    0x02, 0x40, 0x02, 0x40, 0x02, 0x40, 0x20, 0, 0x0e, 2, 0, 1, 2, 0x0b, 0x41, 10,
                    0x0f, 0x0b, 0x41, 20, 0x0f, 0x0b, 0x41, 30, 0x0b,
                ],
            ),
            function(
                &[I32],
                &[I32],
                &[],
                &[
                    0x41, 100, 0x02, I32, 0x41, 1, 0x41, 2, 0x20, 0, 0x0d, 0, 0x6a, 0x0b, 0x6a,
                    0x0b,
                ],
            ),
            function(
                &[I32, I64, I64],
                &[I64, I64],
                &[],
                &[
                    0x20, 1, 0x20, 2, 0x20, 0, 0x1b, 0x23, 0, 0x42, 1, 0x7c, 0x24, 0, 0x23, 0, 0x0b,
                ],
            ),
            function(
                &[I32, I32],
                &[I32],
                &[],
                &[0x20, 1, 0x20, 0, 0x11, 0, 0, 0x0b],
            ),
            function(
                &[I32],
                &[I32],
                &[],
                &[0x20, 0, 0x41, 1, 0x21, 0, 0x20, 0, 0x6a, 0x0b],
            ),
            function(
                &[F64],
                &[F64],
                &[I32; 40],
                &[
                    0x20, 0, 0x20, 0, 0x20, 0, 0x20, 0, 0x20, 0, 0x20, 0, 0x20, 0, 0x20, 0, 0x20,
                    0, 0xa0, 0xa2, 0xa0, 0xa1, 0xa0, 0xa2, 0xa0, 0xa1, 0x20, 40, 0xb7, 0xa0, 0x0b,
                ],
            ),
        ],
        5,
    )
}

#[test]
fn control_flow_calls_and_operands_agree() {
    allow_native_code();
    let module = flowing();
    for name in ["0", "1", "2", "3", "6"] {
        for value in [0, 1, 2, 3, 10, 49, 100, -1] {
            let _ = agree(&module, name, &[Value::I32(value)], name);
        }
    }
    assert_eq!(
        agree(&module, "3", &[Value::I32(1)], "a branch over a value"),
        Ok(vec![Value::I32(102); 2])
    );
    for condition in [0, 1, -5] {
        let arguments = [Value::I32(condition), Value::I64(-7), Value::I64(i64::MAX)];
        let _ = agree(&module, "4", &arguments, "select");
    }
    for element in [0, 1, 2, 3, 4, 5, 6, 60_000, -1] {
        let _ = agree(
            &module,
            "5",
            &[Value::I32(element), Value::I32(9)],
            "a call through the table",
        );
    }
    for value in edges(F64) {
        let _ = agree(&module, "7", &[value], "more operands than registers");
    }
}

#[test]
fn deep_recursion_and_endless_loops_end_in_native_code_too() {
    allow_native_code();
    let module = flowing();
    let limits = Limits {
        max_call_depth: 100_000,
        ..Limits::default()
    };
    let [_, native] = both(&module, "0", &[Value::I32(-1)], &limits);
    assert_eq!(native, Err(Trap::CallDepth));
    let [interpreted, native] = both(&module, "0", &[Value::I32(100)], &Limits::default());
    assert_eq!(interpreted, native);
    let endless = self::module(
        &[function(&[], &[], &[], &[0x03, 0x40, 0x0c, 0, 0x0b, 0x0b])],
        0,
    );
    let short = Limits {
        fuel: 1_000_000,
        ..Limits::default()
    };
    let [interpreted, native] = both(&endless, "0", &[], &short);
    assert_eq!(
        (interpreted, native),
        (Err(Trap::OutOfFuel), Err(Trap::OutOfFuel))
    );
}

#[test]
fn a_watch_and_a_host_answer_native_code() {
    allow_native_code();
    let mut asked = 0;
    let watch = || {
        asked += 1;
        (asked == 3).then(|| Trap::Stopped("long enough".to_owned()))
    };
    let endless = module(
        &[function(&[], &[], &[], &[0x03, 0x40, 0x0c, 0, 0x0b, 0x0b])],
        0,
    );
    assert!(endless.compile());
    let limits = Limits {
        fuel: u64::MAX,
        ..Limits::default()
    };
    let mut instance = Instance::with_memory_host(
        endless,
        &limits,
        Box::new(|_, _, _, _| Err(Trap::Unreachable)),
        Some(Box::new(watch)),
    )
    .unwrap();
    assert_eq!(
        instance.call_values("0", &[], &limits),
        Err(Trap::Stopped("long enough".to_owned()))
    );
    let mut bytes = b"\0asm\x01\0\0\0".to_vec();
    section(1, &[vec![0x60, 2, I32, I64, 1, I64]], &mut bytes);
    section(2, &[vec![1, b'h', 1, b'f', 0, 0]], &mut bytes);
    section(3, &[vec![0]], &mut bytes);
    section(5, &[vec![0, 1]], &mut bytes);
    section(7, &[vec![1, b'g', 0, 1]], &mut bytes);
    let code = [0, 0x20, 0, 0x20, 1, 0x10, 0, 0x20, 1, 0x7c, 0x0b];
    section(10, &[[&[code.len() as u8][..], &code].concat()], &mut bytes);
    let calling = Module::parse(&bytes).unwrap();
    assert!(calling.compile());
    let host = |_: &str, _: &str, arguments: &[Value], memory: &mut [u8]| {
        memory[0] += 1;
        match arguments {
            [Value::I32(1), Value::I64(value)] => {
                Ok(vec![Value::I64(value * 2 + i64::from(memory[0]))])
            }
            _ => Err(Trap::DivideByZero),
        }
    };
    let limits = Limits::default();
    let mut instance = Instance::with_memory_host(calling, &limits, Box::new(host), None).unwrap();
    let mut call = |first, second| {
        instance.call_values("g", &[Value::I32(first), Value::I64(second)], &limits)
    };
    assert_eq!(call(1, 10), Ok(vec![Value::I64(31)]));
    assert_eq!(call(1, 10), Ok(vec![Value::I64(32)]));
    assert_eq!(call(2, 10), Err(Trap::DivideByZero));
}

#[test]
fn a_module_becomes_native_once_it_is_hot() {
    allow_native_code();
    let module = std::sync::Arc::new(flowing());
    let limits = Limits::default();
    let mut instance = Instance::new(std::sync::Arc::clone(&module), &limits).unwrap();
    for _ in 0..400 {
        assert_eq!(
            instance.call_values("0", &[Value::I32(100)], &limits),
            Ok(vec![Value::I32(5_050)])
        );
    }
    assert!(format!("{module:?}").contains("is_native: true"));
}
