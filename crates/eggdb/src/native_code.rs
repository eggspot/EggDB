//! Native code for hot WebAssembly functions (#164): lends the engine the platform's executable
//! memory, unless `EGGDB_WASM_COMPILE=off` keeps every function in the interpreter.

use eggdb_platform::executable_memory::ExecutableMemory;
use eggdb_sql::{ExecutableCode, compile_wasm_with};
use std::sync::Once;

const VARIABLE: &str = "EGGDB_WASM_COMPILE";

struct Placed(ExecutableMemory);

impl ExecutableCode for Placed {
    fn start(&self) -> *const u8 {
        self.0.start()
    }
}

/// Lets hot WebAssembly functions of this process run as native code; only the first call counts.
pub(crate) fn allow() {
    static ALLOWED: Once = Once::new();
    ALLOWED.call_once(|| {
        let is_off = std::env::var(VARIABLE)
            .is_ok_and(|value| matches!(value.trim(), "off" | "0" | "false"));
        if !is_off {
            compile_wasm_with(|code| Some(Box::new(Placed(ExecutableMemory::holding(code).ok()?))));
        }
    });
}
