use crate::Session;
use crate::memory_store::MemoryStore;
use crate::server_view_tests::{one, rows, state};

const LANGUAGES: [&str; 5] = ["plpython3u", "plv8", "plperl", "pltcl", "pllua"];

fn run(session: &mut Session<'_>, sql: &str) {
    crate::server_view_tests::run(session, &[sql]);
}

fn create(session: &mut Session<'_>, signature: &str, bodies: [&str; 5]) {
    for (language, body) in LANGUAGES.into_iter().zip(bodies) {
        run(session, &format!("CREATE FUNCTION {language}_{signature} LANGUAGE {language} AS $body$\n{body}\n$body$"));
    }
}

#[test]
fn a_function_in_each_language_runs_over_rows() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let bodies = [
        "return a * 2 + len(b)",
        "return a * 2 + b.length;",
        "my ($a, $b) = @_; return $a * 2 + length($b);",
        "return [expr {$1 * 2 + [string length $2]}]",
        "return a * 2 + #b",
    ];
    create(&mut session, "sum(a integer, b text) RETURNS integer", bodies);
    run(&mut session, "CREATE TABLE eggs(n integer, kind text)");
    run(&mut session, "INSERT INTO eggs VALUES (1, 'white'), (2, 'blue')");
    for language in LANGUAGES {
        let found = rows(&mut session, &format!("SELECT {language}_sum(n, kind) FROM eggs ORDER BY n"));
        assert_eq!(found, ["7", "8"], "{language}");
        assert_eq!(one(&mut session, &format!("SELECT {language}_sum(20, 'xy')")), "42", "{language}");
    }
}

#[test]
fn arrays_rows_json_and_nulls_pass_both_ways() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, "CREATE TYPE hen AS (name text, eggs integer)");
    let doubled = [
        "return [n * 2 for n in v]",
        "return v.map(n => n * 2);",
        "return [ map { $_ * 2 } @{$_[0]} ];",
        "set out {}; foreach n [split [string trim $1 {{}}] ,] { lappend out [expr {$n * 2}] }; return \"{[join $out ,]}\"",
        "local out = {} for i, n in ipairs(v) do out[i] = n * 2 end return out",
    ];
    create(&mut session, "doubled(v integer[]) RETURNS integer[]", doubled);
    let layer = [
        "return {'name': h['name'].upper(), 'eggs': h['eggs'] + 1}",
        "return { name: h.name.toUpperCase(), eggs: h.eggs + 1 };",
        "my ($h) = @_; return { name => uc $h->{name}, eggs => $h->{eggs} + 1 };",
        "return [list name [string toupper $1(name)] eggs [expr {$1(eggs) + 1}]]",
        "return { name = h.name:upper(), eggs = h.eggs + 1 }",
    ];
    create(&mut session, "layer(h hen) RETURNS hen", layer);
    let nothing = ["return None", "return null;", "return undef;", "return_null", "return nil"];
    create(&mut session, "nothing() RETURNS text", nothing);
    for language in LANGUAGES {
        assert_eq!(one(&mut session, &format!("SELECT {language}_doubled(ARRAY[1, 2, 3])")), "{2,4,6}", "{language}");
        assert_eq!(one(&mut session, &format!("SELECT {language}_layer(ROW('ada', 4)::hen)")), "(ADA,5)", "{language}");
        assert_eq!(one(&mut session, &format!("SELECT {language}_nothing() IS NULL")), "t", "{language}");
    }
    run(&mut session, "CREATE FUNCTION first_egg(doc jsonb) RETURNS jsonb LANGUAGE plv8 AS $$ return { egg: doc.eggs[0], n: doc.eggs.length }; $$");
    assert_eq!(one(&mut session, "SELECT first_egg('{\"eggs\": [\"blue\", \"white\"]}')"), "{\"n\": 2, \"egg\": \"blue\"}");
}

#[test]
fn sets_and_tables_come_out_as_rows() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let bodies = [
        "for i in range(n):\n    yield {'id': i, 'label': 'e%d' % i}",
        "for (let i = 0; i < n; i++) plv8.return_next({ id: i, label: 'e' + i });",
        "my ($n) = @_; return_next({ id => $_, label => \"e$_\" }) for (0 .. $n - 1); return undef;",
        "for {set i 0} {$i < $1} {incr i} { return_next [list id $i label e$i] }",
        "for i = 0, n - 1 do coroutine.yield({ id = i, label = 'e' .. i }) end",
    ];
    create(&mut session, "laid(n integer) RETURNS TABLE(id integer, label text)", bodies);
    for language in LANGUAGES {
        let found = rows(&mut session, &format!("SELECT label, id FROM {language}_laid(3) WHERE id > 0 ORDER BY id"));
        assert_eq!(found, ["e1|1", "e2|2"], "{language}");
    }
    run(&mut session, "CREATE FUNCTION loose() RETURNS SETOF record LANGUAGE plperl AS $$ return [ { b => 'x', a => 1 }, { b => 'y', a => 2 } ]; $$");
    assert_eq!(rows(&mut session, "SELECT * FROM loose() AS t(a integer, b text)"), ["1|x", "2|y"]);
}

#[test]
fn scripts_query_and_change_the_database() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, "CREATE TABLE hens(id integer PRIMARY KEY, name text)");
    let bodies = [
        "p = plpy.prepare('INSERT INTO hens VALUES ($1, $2)', ['integer', 'text'])\nplpy.execute(p, [k, 'hen'])\nreturn plpy.execute('SELECT count(*) AS n FROM hens')[0]['n']",
        "plv8.execute('INSERT INTO hens VALUES ($1, $2)', [k, 'hen']); return plv8.execute('SELECT count(*)::integer AS n FROM hens')[0].n;",
        "my ($k) = @_; spi_exec_query(\"INSERT INTO hens VALUES ($k, 'hen')\"); return spi_exec_query('SELECT count(*) AS n FROM hens')->{rows}[0]{n};",
        "spi_exec \"INSERT INTO hens VALUES ($1, 'hen')\"; spi_exec {SELECT count(*) AS n FROM hens}; return $n",
        "server.execute('INSERT INTO hens VALUES ($1, $2)', k, 'hen') return server.execute('SELECT count(*)::integer AS n FROM hens')[1].n",
    ];
    create(&mut session, "add(k integer) RETURNS integer", bodies);
    for (at, language) in LANGUAGES.into_iter().enumerate() {
        assert_eq!(one(&mut session, &format!("SELECT {language}_add({at})")), (at + 1).to_string(), "{language}");
        assert_eq!(state(&mut session, &format!("SELECT {language}_add({at})")), "23505", "{language}");
    }
    assert_eq!(one(&mut session, "SELECT count(*) FROM hens"), "5");
}

#[test]
fn a_caught_failure_undoes_only_its_own_statement() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, "CREATE TABLE hens(id integer PRIMARY KEY)");
    run(
        &mut session,
        "CREATE FUNCTION fill() RETURNS text LANGUAGE plpython3u AS $$
plpy.execute('INSERT INTO hens VALUES (1)')
try:
    plpy.execute('INSERT INTO hens VALUES (2), (1)')
except plpy.spiexceptions.UniqueViolation as e:
    caught = e.sqlstate
try:
    with plpy.subtransaction():
        plpy.execute('INSERT INTO hens VALUES (3)')
        plpy.execute('INSERT INTO hens VALUES (1)')
except plpy.SPIError:
    pass
return caught
$$",
    );
    assert_eq!(one(&mut session, "SELECT fill()"), "23505");
    assert_eq!(rows(&mut session, "SELECT id FROM hens"), ["1"]);
}

#[test]
fn trigger_functions_change_rows_and_leave_them_out() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let bodies = [
        "if TD['new']['n'] < 0:\n    return 'SKIP'\nTD['new']['n'] *= 2\nreturn 'MODIFY'",
        "if (NEW.n < 0) return null; NEW.n *= 2; return NEW;",
        "return 'SKIP' if $_TD->{new}{n} < 0; $_TD->{new}{n} *= 2; return 'MODIFY';",
        "if {$NEW(n) < 0} { return SKIP }; set NEW(n) [expr {$NEW(n) * 2}]; return [array get NEW]",
        "if trigger.new.n < 0 then return nil end trigger.new.n = trigger.new.n * 2 return trigger.new",
    ];
    create(&mut session, "twice() RETURNS trigger", bodies);
    for language in LANGUAGES {
        run(&mut session, &format!("CREATE TABLE {language}_t(n integer, label text)"));
        run(
            &mut session,
            &format!("CREATE TRIGGER t BEFORE INSERT ON {language}_t FOR EACH ROW EXECUTE FUNCTION {language}_twice()"),
        );
        run(&mut session, &format!("INSERT INTO {language}_t VALUES (4, 'a'), (-1, 'b'), (5, NULL)"));
        let found = rows(&mut session, &format!("SELECT n, coalesce(label, '-') FROM {language}_t ORDER BY n"));
        assert_eq!(found, ["8|a", "10|-"], "{language}");
    }
}

#[test]
fn do_runs_a_block_and_the_session_keeps_what_it_shared() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, "CREATE TABLE log(line text)");
    run(&mut session, "DO LANGUAGE plpython3u $$\nGD['x'] = 7\nplpy.execute(\"INSERT INTO log VALUES ('py')\")\n$$");
    run(&mut session, "DO $$ $_SHARED{x} = 8; spi_exec_query(\"INSERT INTO log VALUES ('pl')\"); $$ LANGUAGE plperl");
    run(&mut session, "CREATE FUNCTION kept() RETURNS integer LANGUAGE plpython3u AS $$ return GD['x'] $$");
    run(&mut session, "CREATE FUNCTION kept_too() RETURNS integer LANGUAGE plperl AS $$ return $_SHARED{x}; $$");
    assert_eq!(rows(&mut session, "SELECT line FROM log ORDER BY line"), ["pl", "py"]);
    assert_eq!(one(&mut session, "SELECT kept() + kept_too()"), "15");
    let mut other = Session::new(&store);
    assert_eq!(state(&mut other, "SELECT kept()"), "38000");
}

#[test]
fn mistakes_limits_and_the_catalog_answer_as_other_languages_do() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(state(&mut session, "CREATE FUNCTION f() RETURNS int LANGUAGE plpython3u AS 'return (1'"), "42601");
    assert_eq!(state(&mut session, "CREATE FUNCTION f() RETURNS int LANGUAGE plsh AS 'x'"), "0A000");
    run(&mut session, "CREATE EXTENSION plpython3u");
    run(&mut session, "CREATE EXTENSION IF NOT EXISTS plv8");
    run(&mut session, "CREATE FUNCTION spin() RETURNS int LANGUAGE plv8 AS 'while (true) {}'");
    run(&mut session, "SET eggdb.script_steps = 10000");
    assert_eq!(state(&mut session, "SELECT spin()"), "54000");
    run(&mut session, "CREATE PROCEDURE lay(INOUT n integer) LANGUAGE plpython3u AS 'return {\"n\": n + 1}'");
    assert_eq!(one(&mut session, "CALL lay(4)"), "5");
    assert_eq!(
        one(&mut session, "SELECT l.lanname FROM pg_proc p JOIN pg_language l ON l.oid = p.prolang WHERE p.proname = 'spin'"),
        "plv8"
    );
    assert!(one(&mut session, "SELECT pg_get_functiondef('spin()'::regprocedure)").contains("LANGUAGE plv8"));
}
