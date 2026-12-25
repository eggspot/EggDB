use eggdb_wasm_vm::{Instance, Limits, Module, Trap, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Number(String),
    Text(String),
    List(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(fields) => fields
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    fn text(&self) -> Option<&str> {
        match self {
            Json::Text(text) => Some(text),
            _ => None,
        }
    }

    fn list(&self) -> &[Json] {
        match self {
            Json::List(items) => items,
            _ => &[],
        }
    }
}

struct JsonReader<'t> {
    bytes: &'t [u8],
    at: usize,
}

impl JsonReader<'_> {
    fn skip_spaces(&mut self) {
        while self.bytes.get(self.at).is_some_and(u8::is_ascii_whitespace) {
            self.at += 1;
        }
    }

    fn value(&mut self) -> Option<Json> {
        self.skip_spaces();
        match *self.bytes.get(self.at)? {
            b'{' => {
                self.at += 1;
                let mut fields = Vec::new();
                loop {
                    self.skip_spaces();
                    if self.bytes.get(self.at) == Some(&b'}') {
                        self.at += 1;
                        return Some(Json::Object(fields));
                    }
                    let Json::Text(name) = self.value()? else {
                        return None;
                    };
                    self.skip_spaces();
                    if self.bytes.get(self.at) != Some(&b':') {
                        return None;
                    }
                    self.at += 1;
                    fields.push((name, self.value()?));
                    self.skip_spaces();
                    if self.bytes.get(self.at) == Some(&b',') {
                        self.at += 1;
                    }
                }
            }
            b'[' => {
                self.at += 1;
                let mut items = Vec::new();
                loop {
                    self.skip_spaces();
                    if self.bytes.get(self.at) == Some(&b']') {
                        self.at += 1;
                        return Some(Json::List(items));
                    }
                    items.push(self.value()?);
                    self.skip_spaces();
                    if self.bytes.get(self.at) == Some(&b',') {
                        self.at += 1;
                    }
                }
            }
            b'"' => {
                self.at += 1;
                let mut text = Vec::new();
                loop {
                    match *self.bytes.get(self.at)? {
                        b'"' => {
                            self.at += 1;
                            return String::from_utf8(text).ok().map(Json::Text);
                        }
                        b'\\' => {
                            self.at += 1;
                            match *self.bytes.get(self.at)? {
                                b'n' => text.push(b'\n'),
                                b't' => text.push(b'\t'),
                                b'u' => {
                                    let digits = std::str::from_utf8(
                                        self.bytes.get(self.at + 1..self.at + 5)?,
                                    )
                                    .ok()?;
                                    let code = u32::from_str_radix(digits, 16).ok()?;
                                    let mut buffer = [0u8; 4];
                                    text.extend_from_slice(
                                        char::from_u32(code)
                                            .unwrap_or('\u{FFFD}')
                                            .encode_utf8(&mut buffer)
                                            .as_bytes(),
                                    );
                                    self.at += 4;
                                }
                                other => text.push(other),
                            }
                            self.at += 1;
                        }
                        other => {
                            text.push(other);
                            self.at += 1;
                        }
                    }
                }
            }
            b't' if self.bytes[self.at..].starts_with(b"true") => {
                self.at += 4;
                Some(Json::Bool(true))
            }
            b'f' if self.bytes[self.at..].starts_with(b"false") => {
                self.at += 5;
                Some(Json::Bool(false))
            }
            b'n' if self.bytes[self.at..].starts_with(b"null") => {
                self.at += 4;
                Some(Json::Null)
            }
            _ => {
                let start = self.at;
                while self.bytes.get(self.at).is_some_and(|byte| {
                    byte.is_ascii_digit() || matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E')
                }) {
                    self.at += 1;
                }
                (self.at > start).then(|| {
                    Json::Number(String::from_utf8_lossy(&self.bytes[start..self.at]).into_owned())
                })
            }
        }
    }
}

fn parse_json(text: &str) -> Option<Json> {
    JsonReader {
        bytes: text.as_bytes(),
        at: 0,
    }
    .value()
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Expected {
    Exact(Value),
    CanonicalNan32,
    ArithmeticNan32,
    CanonicalNan64,
    ArithmeticNan64,
}

fn value_of(json: &Json) -> Option<Value> {
    let kind = json.get("type")?.text()?;
    let written = json.get("value")?.text()?;
    Some(match kind {
        "i32" => Value::I32(written.parse::<u32>().ok()? as i32),
        "i64" => Value::I64(written.parse::<u64>().ok()? as i64),
        "f32" => Value::F32(f32::from_bits(written.parse::<u32>().ok()?)),
        "f64" => Value::F64(f64::from_bits(written.parse::<u64>().ok()?)),
        _ => return None,
    })
}

fn expected_of(json: &Json) -> Option<Expected> {
    let kind = json.get("type")?.text()?;
    match (kind, json.get("value")?.text()?) {
        ("f32", "nan:canonical") => Some(Expected::CanonicalNan32),
        ("f32", "nan:arithmetic") => Some(Expected::ArithmeticNan32),
        ("f64", "nan:canonical") => Some(Expected::CanonicalNan64),
        ("f64", "nan:arithmetic") => Some(Expected::ArithmeticNan64),
        _ => value_of(json).map(Expected::Exact),
    }
}

fn matches(found: &Value, expected: &Expected) -> bool {
    match (found, expected) {
        (Value::F32(found), Expected::Exact(Value::F32(wanted))) => {
            found.to_bits() == wanted.to_bits()
        }
        (Value::F64(found), Expected::Exact(Value::F64(wanted))) => {
            found.to_bits() == wanted.to_bits()
        }
        (found, Expected::Exact(wanted)) => found == wanted,
        (Value::F32(found), Expected::CanonicalNan32) => {
            found.to_bits() & 0x7FFF_FFFF == 0x7FC0_0000
        }
        (Value::F32(found), Expected::ArithmeticNan32) => {
            found.to_bits() & 0x7FC0_0000 == 0x7FC0_0000
        }
        (Value::F64(found), Expected::CanonicalNan64) => {
            found.to_bits() & 0x7FFF_FFFF_FFFF_FFFF == 0x7FF8_0000_0000_0000
        }
        (Value::F64(found), Expected::ArithmeticNan64) => {
            found.to_bits() & 0x7FF8_0000_0000_0000 == 0x7FF8_0000_0000_0000
        }
        _ => false,
    }
}

#[derive(Debug, Default)]
struct Tally {
    passed: usize,
    failed: usize,
    skipped: usize,
    failures: Vec<String>,
}

impl Tally {
    fn record(&mut self, passed: bool, file: &Path, line: &str, what: &str) {
        if passed {
            self.passed += 1;
        } else {
            self.failed += 1;
            if self.failures.len() < 500 {
                self.failures
                    .push(format!("{}:{line}: {what}", file.display()));
            }
        }
    }
}

fn spectest_host() -> Box<eggdb_wasm_vm::HostCall<'static>> {
    Box::new(
        |module: &str, name: &str, _: &[Value]| match (module, name.starts_with("print")) {
            ("spectest", true) => Ok(Vec::new()),
            _ => Err(Trap::Unreachable),
        },
    )
}

thread_local! {
    static NATIVELY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn instantiate(bytes: &[u8], limits: &Limits) -> Result<Instance<'static>, String> {
    let module = Module::parse(bytes).map_err(|error| error.to_string())?;
    if NATIVELY.get() {
        module.compile();
    }
    Instance::with_host(module, limits, spectest_host()).map_err(|trap| trap.to_string())
}

fn invoke(
    instances: &mut HashMap<String, Instance<'static>>,
    current: &mut Option<Instance<'static>>,
    action: &Json,
    limits: &Limits,
) -> Option<Result<Vec<Value>, Trap>> {
    if action.get("type")?.text()? != "invoke" {
        return None;
    }
    let field = action.get("field")?.text()?;
    let arguments: Option<Vec<Value>> = action.get("args").map_or(Some(Vec::new()), |args| {
        args.list().iter().map(value_of).collect()
    });
    let arguments = arguments?;
    let instance = match action.get("module").and_then(Json::text) {
        Some(name) => instances.get_mut(name)?,
        None => current.as_mut()?,
    };
    Some(instance.call_values(field, &arguments, limits))
}

fn run_file(path: &Path, tally: &mut Tally) {
    let Ok(text) = std::fs::read_to_string(path) else {
        tally.skipped += 1;
        return;
    };
    let Some(script) = parse_json(&text) else {
        tally.record(false, path, "0", "the command file is not JSON");
        return;
    };
    let directory = path.parent().map_or_else(PathBuf::new, Path::to_path_buf);
    let limits = Limits::default();
    let mut current: Option<Instance<'static>> = None;
    let mut named: HashMap<String, Instance<'static>> = HashMap::new();
    for command in script.get("commands").map(Json::list).unwrap_or_default() {
        let line = command
            .get("line")
            .map_or_else(String::new, |line| match line {
                Json::Number(number) => number.clone(),
                _ => String::new(),
            });
        let kind = command.get("type").and_then(Json::text).unwrap_or_default();
        let module_bytes = || {
            command
                .get("filename")
                .and_then(Json::text)
                .and_then(|file| std::fs::read(directory.join(file)).ok())
        };
        match kind {
            "module" => {
                let Some(bytes) = module_bytes() else {
                    tally.skipped += 1;
                    current = None;
                    continue;
                };
                match instantiate(&bytes, &limits) {
                    Ok(instance) => {
                        if let Some(name) = command.get("name").and_then(Json::text)
                            && let Ok(again) = instantiate(&bytes, &limits)
                        {
                            named.insert(name.to_owned(), again);
                        }
                        current = Some(instance);
                        tally.passed += 1;
                    }
                    Err(error) => {
                        tally.record(
                            false,
                            path,
                            &line,
                            &format!("the module does not load: {error}"),
                        );
                        current = None;
                    }
                }
            }
            "assert_return" | "action" => {
                let Some(action) = command.get("action") else {
                    tally.skipped += 1;
                    continue;
                };
                let expected: Option<Vec<Expected>> = command
                    .get("expected")
                    .map_or(Some(Vec::new()), |expected| {
                        expected.list().iter().map(expected_of).collect()
                    });
                let (Some(expected), Some(outcome)) =
                    (expected, invoke(&mut named, &mut current, action, &limits))
                else {
                    tally.skipped += 1;
                    continue;
                };
                let passed = match &outcome {
                    Ok(found) => {
                        kind == "action"
                            || (found.len() == expected.len()
                                && found
                                    .iter()
                                    .zip(&expected)
                                    .all(|(found, expected)| matches(found, expected)))
                    }
                    Err(_) => false,
                };
                tally.record(
                    passed,
                    path,
                    &line,
                    &format!("{kind} answered {outcome:?}, expected {expected:?}"),
                );
            }
            "assert_trap" | "assert_exhaustion" => {
                let Some(action) = command.get("action") else {
                    tally.skipped += 1;
                    continue;
                };
                if action.get("type").and_then(Json::text) == Some("invoke") {
                    let Some(outcome) = invoke(&mut named, &mut current, action, &limits) else {
                        tally.skipped += 1;
                        continue;
                    };
                    let passed = outcome.is_err();
                    tally.record(passed, path, &line, &format!("{kind} answered {outcome:?}"));
                } else {
                    tally.skipped += 1;
                }
            }
            "assert_invalid"
            | "assert_malformed"
            | "assert_unlinkable"
            | "assert_uninstantiable" => {
                if command.get("module_type").and_then(Json::text) == Some("text") {
                    tally.skipped += 1;
                    continue;
                }
                let Some(bytes) = module_bytes() else {
                    tally.skipped += 1;
                    continue;
                };
                let refused = instantiate(&bytes, &limits).is_err();
                tally.record(refused, path, &line, &format!("{kind}: the module loaded"));
            }
            "register" => {
                if let (Some(from), Some(name)) = (
                    command.get("name").and_then(Json::text),
                    command.get("as").and_then(Json::text),
                ) && let Some(instance) = named.remove(from)
                {
                    named.insert(name.to_owned(), instance);
                }
                tally.skipped += 1;
            }
            _ => tally.skipped += 1,
        }
    }
}

fn command_files(directory: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(directory)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.extension()
                        .is_some_and(|extension| extension == "json")
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

#[test]
fn the_webassembly_spec_suite_passes_as_native_code() {
    crate::native::allow_native_code();
    NATIVELY.set(true);
    run_suite(".native");
}

#[test]
fn the_webassembly_spec_suite_passes_at_least_the_recorded_minimum() {
    run_suite("");
}

fn run_suite(report_suffix: &str) {
    let Ok(directory) = std::env::var("EGGDB_WASM_SPEC_DIR") else {
        eprintln!(
            "EGGDB_WASM_SPEC_DIR is not set: scripts/wasm-spec/check.sh converts the suite and runs this test"
        );
        return;
    };
    let mut tally = Tally::default();
    for file in command_files(Path::new(&directory)) {
        run_file(&file, &mut tally);
    }
    let report = format!(
        "passed {} failed {} skipped {}\n{}\n",
        tally.passed,
        tally.failed,
        tally.skipped,
        tally.failures.join("\n")
    );
    if let Ok(path) = std::env::var("EGGDB_WASM_SPEC_REPORT") {
        let _ = std::fs::write(format!("{path}{report_suffix}"), &report);
    }
    eprintln!("{}", report.lines().next().unwrap_or_default());
    let minimum: usize = std::env::var("EGGDB_WASM_SPEC_MINIMUM")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    assert!(
        tally.passed >= minimum,
        "the WebAssembly spec suite passed {} assertions, fewer than the recorded minimum {minimum}",
        tally.passed
    );
}

#[test]
fn the_runner_reads_wast2json_values_and_nans() {
    let script = parse_json(r#"{"commands": [{"type": "assert_return", "line": 3, "expected": [{"type": "f32", "value": "nan:canonical"}, {"type": "i32", "value": "4294967295"}]}]}"#)
        .expect("the sample parses");
    let command = &script.get("commands").expect("commands").list()[0];
    let expected: Vec<Expected> = command
        .get("expected")
        .expect("expected")
        .list()
        .iter()
        .filter_map(expected_of)
        .collect();
    assert_eq!(expected.len(), 2);
    assert!(matches(&Value::F32(f32::NAN), &expected[0]));
    assert!(matches(&Value::I32(-1), &expected[1]));
}
