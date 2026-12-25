//! EggDB's WebAssembly interpreter (D232), written from the WebAssembly 1.0 core specification,
//! for functions users write in any language that compiles to WebAssembly. [`Module::parse`]
//! reads the binary format (types, functions, one memory, globals, exports, code and data) and
//! refuses what it does not run yet; [`Instance`] runs exported functions over the integer
//! and floating-point instruction sets of WebAssembly 1.0, the non-trapping float-to-integer
//! conversions, sign extension and `memory.copy`/`memory.fill`, with every run bounded by
//! [`Limits`]: fuel per instruction, memory pages and call depth, so a function can neither hang
//! the server nor exhaust its memory (D45). A function table with `call_indirect` and a start
//! function run too, and imported functions, answered by the host [`Instance::with_host`] is
//! given; imported tables, memories and globals are refused at parse time. A module that runs a
//! lot is translated to native code when the host lends it executable memory ([`compile_with`]).

mod decode;
mod float;
#[cfg_attr(
    not(any(target_arch = "aarch64", target_arch = "x86_64")),
    allow(dead_code)
)]
mod native;
mod run;

pub use decode::{Module, ValueType, WasmError};
pub use native::{ExecutableCode, PlaceCode, compile_with};
pub use run::{HostCall, Instance, Limits, MemoryHostCall, Trap, Value, Watch};

#[cfg(test)]
mod tests;
