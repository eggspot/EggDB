use crate::allocations::CountingAllocator;
use crate::baseline::Metric;
use crate::measure;
use eggdb_platform::executable_memory::ExecutableMemory;
use eggdb_wasm_vm::{ExecutableCode, Instance, Limits, Module, Value, compile_with};
use std::hint::black_box;

pub(crate) const FIBONACCI: &str = "wasm.fibonacci";
pub(crate) const PRIMES: &str = "wasm.primes";
pub(crate) const WAVE: &str = "wasm.wave";

const KERNELS: &[u8] = include_bytes!("wasm_kernels.wasm");
const FIBONACCI_OF: i32 = 20;
const PRIMES_BELOW: i32 = 20_000;
const WAVE_STEPS: i32 = 20_000;

struct Placed(ExecutableMemory);

impl ExecutableCode for Placed {
    fn start(&self) -> *const u8 {
        self.0.start()
    }
}

fn limits() -> Limits {
    Limits {
        fuel: u64::MAX,
        ..Limits::default()
    }
}

fn kernels(natively: bool) -> Result<Instance<'static>, String> {
    let module = Module::parse(KERNELS).map_err(|error| error.to_string())?;
    if natively {
        compile_with(|code| Some(Box::new(Placed(ExecutableMemory::holding(code).ok()?))));
        if !module.compile() {
            return Err("this machine runs no native code of WebAssembly modules".to_owned());
        }
    }
    Instance::new(module, &limits()).map_err(|error| error.to_string())
}

fn repeated<'k>(
    instance: &'k mut Instance<'static>,
    name: &'k str,
    argument: i32,
) -> impl FnMut(u64) -> Result<(), String> + 'k {
    move |iterations| {
        for _ in 0..iterations {
            let answer = instance
                .call_values(name, &[Value::I32(argument)], &limits())
                .map_err(|trap| trap.to_string())?;
            black_box(answer);
        }
        Ok(())
    }
}

fn measured(
    benchmark: &'static str,
    name: &str,
    argument: i32,
    in_rust: fn(i32) -> f64,
) -> Result<Vec<Metric>, String> {
    let mut native = kernels(true)?;
    let mut interpreted = Instance::new(
        Module::parse(KERNELS).map_err(|error| error.to_string())?,
        &limits(),
    )
    .map_err(|error| error.to_string())?;
    let mut rust = |iterations: u64| -> Result<(), String> {
        for _ in 0..iterations {
            black_box(in_rust(black_box(argument)));
        }
        Ok(())
    };
    let translated = measure::paired(&mut repeated(&mut native, name, argument), &mut rust)?;
    let short = Limits {
        fuel: 100_000,
        ..Limits::default()
    };
    let stepped = measure::single(&mut |iterations| {
        for _ in 0..iterations {
            let _ = black_box(interpreted.call_values(name, &[Value::I32(argument / 8)], &short));
        }
        Ok(())
    })?;
    Ok(vec![
        Metric::ratio(benchmark, "ratio_to_rust", translated.ratio),
        Metric::reported(benchmark, "ns_per_call", translated.subject_ns),
        Metric::reported(benchmark, "interpreted_ns_per_smaller_call", stepped),
    ])
}

fn fibonacci_in_rust(of: i32) -> f64 {
    fn fibonacci(of: i32) -> i64 {
        if of < 2 {
            return i64::from(of);
        }
        black_box(fibonacci(of - 1)) + black_box(fibonacci(of - 2))
    }
    fibonacci(of) as f64
}

fn primes_in_rust(below: i32) -> f64 {
    let below = below as usize;
    let mut is_composite = vec![0u8; below];
    let mut count = 0;
    for number in 2..below {
        if is_composite[number] == 0 {
            count += 1;
            for multiple in (2 * number..below).step_by(number) {
                is_composite[multiple] = 1;
            }
        }
    }
    f64::from(count)
}

fn wave_in_rust(steps: i32) -> f64 {
    (0..steps).fold(1.0f64, |height, step| {
        (height * height + f64::from(step)).sqrt() / 1.0001
    })
}

pub(crate) fn fibonacci(_allocator: &CountingAllocator) -> Result<Vec<Metric>, String> {
    measured(FIBONACCI, "fibonacci", FIBONACCI_OF, fibonacci_in_rust)
}

pub(crate) fn primes(_allocator: &CountingAllocator) -> Result<Vec<Metric>, String> {
    measured(PRIMES, "primes", PRIMES_BELOW, primes_in_rust)
}

pub(crate) fn wave(_allocator: &CountingAllocator) -> Result<Vec<Metric>, String> {
    measured(WAVE, "wave", WAVE_STEPS, wave_in_rust)
}
