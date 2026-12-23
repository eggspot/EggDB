use crate::{
    Argument, Data, Host, HostError, Invocation, Language, Limits, Outcome, QueryAnswer, QueryRequest, ScriptError, Severity,
    Shared, check, data_of_json, json_of, run, text_of,
};

const EVERY: [Language; 5] = [Language::Python, Language::JavaScript, Language::Perl, Language::Tcl, Language::Lua];

/// A database of two hens that remembers what it was asked.
#[derive(Default)]
struct Farm {
    statements: Vec<String>,
    messages: Vec<(Severity, String)>,
    kept: Vec<bool>,
    calls: u64,
    stops_after: Option<u64>,
}

impl Host for Farm {
    fn query(&mut self, request: &QueryRequest<'_>) -> Result<QueryAnswer, HostError> {
        let arguments: Vec<String> = request.arguments.iter().map(json_of).collect();
        self.statements.push(format!("{} {}", request.sql, arguments.join(" ")).trim_end().to_owned());
        if request.sql.starts_with("BROKEN") {
            return Err(HostError {
                sqlstate: "23505".to_owned(),
                message: "the nest is taken".to_owned(),
                detail: Some("Key (id)=(1) already exists.".to_owned()),
                ..HostError::default()
            });
        }
        if !request.sql.starts_with("SELECT") {
            return Ok(QueryAnswer { command: "INSERT".to_owned(), processed: 1, ..QueryAnswer::default() });
        }
        let hen = |id: i64, name: &str| vec![Data::Integer(id), Data::Text(name.to_owned())];
        let mut rows = vec![hen(1, "ada"), hen(2, "bea")];
        rows.truncate(request.limit.map_or(usize::MAX, |limit| limit as usize));
        Ok(QueryAnswer {
            command: "SELECT".to_owned(),
            processed: rows.len() as u64,
            columns: Some(vec!["id".to_owned(), "name".to_owned()]),
            column_types: vec![23, 25],
            rows,
        })
    }

    fn check_query(&mut self, _sql: &str) -> Result<(), HostError> {
        Ok(())
    }

    fn report(&mut self, severity: Severity, error: &HostError) {
        self.messages.push((severity, error.message.clone()));
    }

    fn begin_subtransaction(&mut self) -> Result<(), HostError> {
        Ok(())
    }

    fn end_subtransaction(&mut self, keeps: bool) -> Result<(), HostError> {
        self.kept.push(keeps);
        Ok(())
    }

    fn call_function(&mut self, _name: &str, arguments: &[Data]) -> Result<Data, HostError> {
        Ok(arguments.first().cloned().unwrap_or_default())
    }

    fn random(&mut self) -> f64 {
        0.5
    }

    fn now(&mut self) -> f64 {
        86_400.0
    }

    fn condition_name(&mut self, sqlstate: &str) -> Option<String> {
        (sqlstate == "23505").then(|| "unique_violation".to_owned())
    }

    fn condition_sqlstate(&mut self, name: &str) -> Option<String> {
        (name == "unique_violation").then(|| "23505".to_owned())
    }

    fn interrupted(&mut self) -> Result<(), HostError> {
        self.calls += 1;
        match self.stops_after {
            Some(most) if self.calls > most => Err(HostError {
                sqlstate: "57014".to_owned(),
                message: "canceling statement due to user request".to_owned(),
                is_final: true,
                ..HostError::default()
            }),
            _ => Ok(()),
        }
    }
}

fn argument(name: &str, value: Data) -> Argument {
    Argument { name: Some(name.to_owned()), value }
}

fn text(value: &str) -> Data {
    Data::Text(value.to_owned())
}

fn ran(language: Language, invocation: &Invocation<'_>, farm: &mut Farm) -> Outcome {
    match run(language, invocation, &mut Shared::default(), Limits::default(), farm) {
        Ok(outcome) => outcome,
        Err(error) => panic!("{language:?}: {error:?}\n{}", invocation.source),
    }
}

fn value(language: Language, source: &str, arguments: Vec<Argument>) -> Data {
    ran(language, &Invocation { source, arguments, ..Invocation::default() }, &mut Farm::default()).value
}

fn shown(language: Language, source: &str) -> String {
    text_of(language, &value(language, source, Vec::new()))
}

fn failed(language: Language, source: &str) -> ScriptError {
    let invocation = Invocation { source, ..Invocation::default() };
    match run(language, &invocation, &mut Shared::default(), Limits::default(), &mut Farm::default()) {
        Ok(outcome) => panic!("{language:?} returned {outcome:?}"),
        Err(error) => error,
    }
}

#[test]
fn a_function_adds_its_arguments_in_every_language() {
    let sources = [
        "return a + b",
        "return a + b;",
        "my ($a, $b) = @_; return $a + $b;",
        "expr {$1 + $2}",
        "return a + b",
    ];
    for (language, source) in EVERY.into_iter().zip(sources) {
        let sum = value(language, source, vec![argument("a", Data::Integer(40)), argument("b", Data::Integer(2))]);
        assert_eq!(text_of(language, &sum), "42", "{language:?}");
    }
}

#[test]
fn python_has_its_containers_comprehensions_classes_and_formats() {
    let cases = [
        ("return ', '.join(sorted({'b', 'a'}))", "a, b"),
        ("return sum(n * n for n in range(5) if n % 2)", "10"),
        ("return f'{3.14159:.2f} {42:05d} {\"x\"!r}'", "3.14 00042 'x'"),
        ("return [1, 2, 3][::-1]", "[3,2,1]"),
        ("return {'a': [1, None], 'b': True}", "{\"a\":[1,null],\"b\":true}"),
        ("return -7 // 2, -7 % 3, 2 ** 100", "[-4,2,1267650600228229401496703205376]"),
        ("class Hen:\n  def __init__(self, n):\n    self.n = n\n  def cluck(self):\n    return self.n * 2\nreturn Hen(4).cluck()", "8"),
        ("def fib(n):\n  a, b = 0, 1\n  while a < n:\n    yield a\n    a, b = b, a + b\nreturn list(fib(10))", "[0,1,1,2,3,5,8]"),
        ("import json\nreturn json.loads('{\"n\": [1, 2]}')['n'][1]", "2"),
        ("import re\nreturn re.sub(r'(\\w+)@(\\w+)', r'\\2 at \\1', 'ada@farm')", "farm at ada"),
        ("try:\n  return 1 / 0\nexcept ZeroDivisionError as e:\n  return str(e)\nfinally:\n  pass", "division by zero"),
        ("return True", "True"),
        ("return 3.0", "3.0"),
    ];
    for (source, expected) in cases {
        assert_eq!(shown(Language::Python, source), expected, "{source}");
    }
}

#[test]
fn javascript_has_closures_classes_destructuring_and_json() {
    let cases = [
        ("return [3, 1, 2].sort().map(n => n * 2).join('-');", "2-4-6"),
        ("const { a, ...rest } = { a: 1, b: 2, c: 3 }; return JSON.stringify(rest);", "{\"b\":2,\"c\":3}"),
        ("class Hen { constructor(n) { this.n = n; } cluck() { return `${this.n}!`; } } return new Hen('ada').cluck();", "ada!"),
        ("let n = 0; for (const x of [1, 2, 3]) { if (x === 2) continue; n += x; } return n;", "4"),
        ("try { null.x; } catch (e) { return e instanceof TypeError; }", "true"),
        ("return 'a-b-c'.replace(/-/g, '+');", "a+b+c"),
        ("return 0.1 + 0.2;", "0.30000000000000004"),
        ("return typeof undefined + (1 == '1') + (null ?? 'x');", "undefinedtruex"),
        ("function* g() { yield 1; yield 2; } return [...g()].length;", "2"),
        ("switch (2) { case 1: return 'a'; case 2: return 'b'; default: return 'c'; }", "b"),
    ];
    for (source, expected) in cases {
        assert_eq!(shown(Language::JavaScript, source), expected, "{source}");
    }
}

#[test]
fn perl_has_its_contexts_references_and_patterns() {
    let cases = [
        ("my @n = (3, 1, 2); return join('-', sort { $a <=> $b } @n);", "1-2-3"),
        ("my %h = (a => 1, b => 2); return join(',', map { \"$_=$h{$_}\" } sort keys %h);", "a=1,b=2"),
        ("my $t = 'ada@farm'; $t =~ s/(\\w+)\\@(\\w+)/$2 at $1/; return $t;", "farm at ada"),
        ("my $r = { hens => [ { name => 'ada' } ] }; return $r->{hens}[0]{name};", "ada"),
        ("my $n = 0; for my $x (1 .. 4) { next if $x % 2; $n += $x; } return $n;", "6"),
        ("my $f = sub { my $n = shift; return $n * 2 }; return $f->(21);", "42"),
        ("eval { die \"no eggs\\n\" }; return \"caught: $@\";", "caught: no eggs\n"),
        ("return sprintf('%05.1f|%-4s|%x', 3.14159, 'ab', 255);", "003.1|ab  |ff"),
        ("my ($first, @rest) = split /,/, 'a,b,c'; return scalar(@rest) . $first;", "2a"),
    ];
    for (source, expected) in cases {
        assert_eq!(shown(Language::Perl, source), expected, "{source}");
    }
}

#[test]
fn tcl_has_its_lists_arrays_and_procedures() {
    let cases = [
        ("return [join [lsort -integer {10 9 8}] -]", "8-9-10"),
        ("set n 0; foreach x {1 2 3} { if {$x == 2} continue; incr n $x }; return $n", "4"),
        ("proc twice {n} { return [expr {$n * 2}] }; return [twice 21]", "42"),
        ("array set hens {1 ada 2 bea}; return $hens(2)", "bea"),
        ("return [string toupper [lindex {a b c} end]]", "C"),
        ("if {[catch {error \"no eggs\"} message]} { return \"caught $message\" }", "caught no eggs"),
        ("regsub -all {b} abcb X out; return $out", "aXcX"),
        ("return [format %05.1f 3.14159]", "003.1"),
        ("return [dict get [dict create a 1 b 2] b]", "2"),
    ];
    for (source, expected) in cases {
        assert_eq!(shown(Language::Tcl, source), expected, "{source}");
    }
}

#[test]
fn rows_of_a_query_reach_every_language() {
    let sources = [
        "return ','.join(r['name'] for r in plpy.execute('SELECT id, name FROM hens'))",
        "return plv8.execute('SELECT id, name FROM hens').map(r => r.name).join(',');",
        "my $r = spi_exec_query('SELECT id, name FROM hens'); return join(',', map { $_->{name} } @{$r->{rows}});",
        "set names {}; spi_exec {SELECT id, name FROM hens} { lappend names $name }; return [join $names ,]",
        "local names = {} for row in server.rows('SELECT id, name FROM hens') do names[#names + 1] = row.name end return table.concat(names, ',')",
    ];
    for (language, source) in EVERY.into_iter().zip(sources) {
        assert_eq!(shown(language, source), "ada,bea", "{language:?}");
    }
}

#[test]
fn a_failed_statement_can_be_caught_and_an_uncaught_one_keeps_its_state() {
    let caught = [
        "try:\n  plpy.execute('BROKEN')\nexcept plpy.SPIError as e:\n  return e.sqlstate",
        "try { plv8.execute('BROKEN'); } catch (e) { return e.message; }",
        "eval { spi_exec_query('BROKEN'); }; return $@ =~ /nest is taken/ ? 'yes' : \"no: $@\";",
        "catch {spi_exec BROKEN} message; return $message",
        "local fine, message = pcall(server.execute, 'BROKEN') return tostring(fine)",
    ];
    let expected = ["23505", "the nest is taken", "yes", "the nest is taken", "false"];
    for ((language, source), expected) in EVERY.into_iter().zip(caught).zip(expected) {
        assert_eq!(shown(language, source), expected, "{language:?}");
    }
    let uncaught = [
        "plpy.execute('BROKEN')",
        "plv8.execute('BROKEN');",
        "spi_exec_query('BROKEN');",
        "spi_exec BROKEN",
        "server.execute('BROKEN')",
    ];
    for (language, source) in EVERY.into_iter().zip(uncaught) {
        let error = failed(language, source);
        assert_eq!(error.sqlstate, "23505", "{language:?}: {error:?}");
        assert!(error.message.contains("the nest is taken"), "{language:?}: {error:?}");
    }
}

#[test]
fn a_set_is_returned_row_by_row() {
    let sources = [
        "for n in range(3):\n  yield n",
        "for (let n = 0; n < 3; n++) plv8.return_next(n);",
        "return_next($_) for (0 .. 2); return undef;",
        "foreach n {0 1 2} { return_next $n }",
        "for n = 0, 2 do coroutine.yield(n) end",
    ];
    for (language, source) in EVERY.into_iter().zip(sources) {
        let invocation = Invocation { source, returns_set: true, ..Invocation::default() };
        let rows = ran(language, &invocation, &mut Farm::default()).rows;
        let rows: Vec<String> = rows.iter().map(|row| text_of(language, row)).collect();
        assert_eq!(rows, ["0", "1", "2"], "{language:?}");
    }
}

fn hen_trigger(level: i64) -> Data {
    let row = |level: i64| {
        Data::Map(vec![("id".to_owned(), Data::Integer(1)), ("level".to_owned(), Data::Integer(level))])
    };
    let entries = [
        ("name", text("rise")),
        ("table_name", text("hens")),
        ("table_schema", text("public")),
        ("relid", Data::Integer(16_384)),
        ("event", text("UPDATE")),
        ("when", text("BEFORE")),
        ("level", text("ROW")),
        ("new", row(level)),
        ("old", row(0)),
        ("args", Data::List(vec![text("5")])),
        ("columns", Data::List(vec![text("id"), text("level")])),
    ];
    Data::Map(entries.into_iter().map(|(name, value)| (name.to_owned(), value)).collect())
}

#[test]
fn a_trigger_function_changes_the_row_or_leaves_it_out() {
    let sources = [
        "if TD['new']['level'] < 0:\n  return 'SKIP'\nTD['new']['level'] += int(TD['args'][0])\nreturn 'MODIFY'",
        "if (NEW.level < 0) return null; NEW.level += Number(TG_ARGV[0]); return NEW;",
        "return 'SKIP' if $_TD->{new}{level} < 0; $_TD->{new}{level} += $_TD->{args}[0]; return 'MODIFY';",
        "if {$NEW(level) < 0} { return SKIP }; incr NEW(level) $1; return [array get NEW]",
        "if trigger.new.level < 0 then return nil end trigger.new.level = trigger.new.level + tonumber((...)) return trigger.new",
    ];
    for (language, source) in EVERY.into_iter().zip(sources) {
        let changed = Invocation { source, trigger: Some(hen_trigger(3)), ..Invocation::default() };
        let outcome = ran(language, &changed, &mut Farm::default());
        let row = outcome.new_row.unwrap_or_default();
        assert_eq!(row.get("level").map(|level| text_of(language, level)).as_deref(), Some("8"), "{language:?}");
        let skipped = Invocation { source, trigger: Some(hen_trigger(-1)), ..Invocation::default() };
        assert!(ran(language, &skipped, &mut Farm::default()).skips_row, "{language:?}");
    }
}

#[test]
fn what_a_function_keeps_is_there_in_its_next_call() {
    let sources = [
        "GD['n'] = GD.get('n', 0) + 1\nreturn GD['n']",
        "globalThis.n = (globalThis.n || 0) + 1; return globalThis.n;",
        "$_SHARED{n}++; return $_SHARED{n};",
        "if {![info exists GD(n)]} { set GD(n) 0 }; incr GD(n); return $GD(n)",
        "shared.n = (shared.n or 0) + 1 return shared.n",
    ];
    for (language, source) in EVERY.into_iter().zip(sources) {
        let mut shared = Shared::default();
        let invocation = Invocation { source, ..Invocation::default() };
        for call in 1..=3 {
            let outcome = run(language, &invocation, &mut shared, Limits::default(), &mut Farm::default());
            let value = outcome.map(|outcome| text_of(language, &outcome.value));
            assert_eq!(value, Ok(call.to_string()), "{language:?}");
        }
    }
}

const ENDLESS: [&str; 5] = [
    "while True:\n  pass",
    "while (true) {}",
    "while (1) {}",
    "while {1} {}",
    "while true do end",
];

#[test]
fn an_endless_loop_ends_at_its_steps_or_when_it_is_cancelled() {
    for (language, source) in EVERY.into_iter().zip(ENDLESS) {
        check(language, source).unwrap_or_else(|error| panic!("{language:?}: {error:?}"));
        let limits = Limits { steps: 100_000, ..Limits::default() };
        let invocation = Invocation { source, ..Invocation::default() };
        let ended = run(language, &invocation, &mut Shared::default(), limits, &mut Farm::default());
        assert_eq!(ended.map_err(|error| error.sqlstate), Err("54000".to_owned()), "{language:?}");
        let mut farm = Farm { stops_after: Some(3), ..Farm::default() };
        let cancelled = run(language, &invocation, &mut Shared::default(), Limits::default(), &mut farm);
        assert_eq!(cancelled.map_err(|error| error.sqlstate), Err("57014".to_owned()), "{language:?}");
    }
}

#[test]
fn a_script_that_grows_without_end_stops_at_its_memory() {
    let sources = [
        "hens = []\nwhile True:\n  hens.append('x' * 100000)",
        "const hens = []; while (true) hens.push('x'.repeat(100000) + hens.length);",
        "my @hens; while (1) { push @hens, 'x' x 100000; }",
        "set hens {}; while {1} { lappend hens [string repeat x 100000] }",
        "local hens = {} while true do hens[#hens + 1] = string.rep('x', 100000) .. #hens end",
    ];
    for (language, source) in EVERY.into_iter().zip(sources) {
        let limits = Limits { bytes: 8 << 20, ..Limits::default() };
        let invocation = Invocation { source, ..Invocation::default() };
        let ended = run(language, &invocation, &mut Shared::default(), limits, &mut Farm::default());
        assert_eq!(ended.map_err(|error| error.sqlstate), Err("54000".to_owned()), "{language:?}");
    }
}

#[test]
fn a_function_that_calls_itself_without_end_is_an_error() {
    let sources = [
        "def f():\n  return f()\nreturn f()",
        "function f() { return f(); } return f();",
        "sub f { return f(); } return f();",
        "proc f {} { f }; f",
        "local function f() return 1 + f() end return f()",
    ];
    for (language, source) in EVERY.into_iter().zip(sources) {
        assert!(!failed(language, source).message.is_empty(), "{language:?}");
    }
}

#[test]
fn nothing_outside_the_database_is_within_reach() {
    let sources = [
        (Language::Python, "import os\nreturn os.getcwd()"),
        (Language::Python, "return open('/etc/passwd').read()"),
        (Language::JavaScript, "return require('fs').readFileSync('/etc/passwd');"),
        (Language::Perl, "open(my $f, '<', '/etc/passwd') or die; return <$f>;"),
        (Language::Perl, "return `id`;"),
        (Language::Tcl, "return [exec id]"),
        (Language::Tcl, "return [open /etc/passwd]"),
        (Language::Lua, "return io.open('/etc/passwd')"),
        (Language::Lua, "return os.execute('id')"),
    ];
    for (language, source) in sources {
        let refused = check(language, source).is_err() || !failed(language, source).message.is_empty();
        assert!(refused, "{source}");
    }
}

#[test]
fn a_mistake_in_the_source_is_found_when_the_function_is_made() {
    let sources = ["return (1", "return (1;", "return (1;", "set x [expr {1}", "return (1"];
    for (language, source) in EVERY.into_iter().zip(sources) {
        assert_eq!(check(language, source).map_err(|error| error.sqlstate), Err("42601".to_owned()), "{language:?}");
    }
}

#[test]
fn messages_carry_their_severity() {
    let sources = [
        "plpy.notice('cluck')\nplpy.warning('fox')",
        "plv8.elog(NOTICE, 'cluck'); plv8.elog(WARNING, 'fox');",
        "elog(NOTICE, 'cluck'); elog(WARNING, 'fox'); return undef;",
        "elog NOTICE cluck; elog WARNING fox",
        "notice('cluck') warning('fox')",
    ];
    for (language, source) in EVERY.into_iter().zip(sources) {
        let mut farm = Farm::default();
        ran(language, &Invocation { source, ..Invocation::default() }, &mut farm);
        let expected = [(Severity::Notice, "cluck".to_owned()), (Severity::Warning, "fox".to_owned())];
        assert_eq!(farm.messages, expected, "{language:?}");
    }
}

#[test]
fn a_prepared_statement_runs_with_its_arguments() {
    let sources = [
        "p = plpy.prepare('INSERT INTO hens VALUES ($1, $2)', ['int4', 'text'])\nplpy.execute(p, [3, 'cleo'])",
        "const p = plv8.prepare('INSERT INTO hens VALUES ($1, $2)', ['int4', 'text']); p.execute([3, 'cleo']); p.free();",
        "my $p = spi_prepare('INSERT INTO hens VALUES ($1, $2)', 'int4', 'text'); spi_exec_prepared($p, 3, 'cleo'); spi_freeplan($p); return undef;",
        "set p [spi_prepare {INSERT INTO hens VALUES ($1, $2)} {int4 text}]; spi_execp $p {3 cleo}; return {}",
        "local p = server.prepare('INSERT INTO hens VALUES ($1, $2)', {'int4', 'text'}) p:execute(3, 'cleo')",
    ];
    for (language, source) in EVERY.into_iter().zip(sources) {
        let mut farm = Farm::default();
        ran(language, &Invocation { source, ..Invocation::default() }, &mut farm);
        let statements = farm.statements.join("\n").replace("\"3\"", "3");
        assert_eq!(statements, "INSERT INTO hens VALUES ($1, $2) 3 \"cleo\"", "{language:?}");
    }
}

#[test]
fn a_subtransaction_is_undone_when_its_block_fails() {
    let sources = [
        (Language::Python, "try:\n  with plpy.subtransaction():\n    plpy.execute('BROKEN')\nexcept plpy.SPIError:\n  pass"),
        (Language::JavaScript, "try { plv8.subtransaction(() => plv8.execute('BROKEN')); } catch (e) {}"),
        (Language::Tcl, "catch { subtransaction { spi_exec BROKEN } }"),
        (Language::Lua, "pcall(server.execute, 'BROKEN')"),
    ];
    for (language, source) in sources {
        let mut farm = Farm::default();
        ran(language, &Invocation { source, ..Invocation::default() }, &mut farm);
        assert_eq!(farm.kept.last(), Some(&false), "{language:?}");
    }
}

#[test]
fn json_text_and_values_go_both_ways() {
    let source = "{\"a\":[1,2.5,null,true],\"b\":\"x\\n\"}";
    let data = data_of_json(source).unwrap_or_default();
    assert_eq!(data.get("a"), Some(&Data::List(vec![Data::Integer(1), Data::Float(2.5), Data::Null, Data::Boolean(true)])));
    assert_eq!(json_of(&data), source);
    assert_eq!(data_of_json("{"), None);
    assert_eq!(json_of(&Data::Float(f64::NAN)), "null");
    assert_eq!(json_of(&Data::Bytes(vec![0, 255])), "\"\\\\x00ff\"");
}
