use crate::arrays::{ArrayElement, ArrayValue, format_text, parse_text};
use crate::memory_store::MemoryStore;
use crate::tests::{fuzz, render};
use crate::types::Value;
use crate::{Session, SqlError};

fn run(session: &mut Session<'_>, sql: &str) -> Result<String, SqlError> {
    let mut outputs = Vec::new();
    session.execute(sql, &mut |result| outputs.push(render(&result)))?;
    Ok(outputs.pop().unwrap_or_default())
}

fn state(session: &mut Session<'_>, sql: &str) -> String {
    match run(session, sql) {
        Ok(output) => panic!("{sql} succeeded: {output}"),
        Err(error) => error.state().code().to_owned(),
    }
}

const ELEMENTS: [ArrayElement; 10] = [
    ArrayElement::SmallInt,
    ArrayElement::Integer,
    ArrayElement::BigInt,
    ArrayElement::Real,
    ArrayElement::Double,
    ArrayElement::Numeric,
    ArrayElement::Boolean,
    ArrayElement::Text,
    ArrayElement::Varchar,
    ArrayElement::Bpchar,
];

#[test]
fn literals_read_back_as_they_print_for_every_element_type() {
    let cases = [
        (ArrayElement::SmallInt, "{1,-2,NULL}"),
        (ArrayElement::Integer, "{2147483647,-2147483648}"),
        (ArrayElement::BigInt, "{9223372036854775807}"),
        (ArrayElement::Real, "{1.5,NaN,-Infinity,1e+06}"),
        (ArrayElement::Double, "{0.30000000000000004,1e-05}"),
        (ArrayElement::Numeric, "{1.50,-0.001,NaN}"),
        (ArrayElement::Boolean, "{t,f,NULL}"),
        (
            ArrayElement::Text,
            "{a,\"b c\",\"\",\"NULL\",\"\\\"q\\\"\",\"back\\\\slash\",NULL}",
        ),
        (ArrayElement::Varchar, "{x,\"{y}\",\"a,b\"}"),
        (ArrayElement::Bpchar, "{\"a  \",b}"),
        (ArrayElement::Integer, "{}"),
    ];
    for (element, text) in cases {
        let array = parse_text(text, element).unwrap_or_else(|error| panic!("{text}: {error}"));
        assert_eq!(format_text(&array), text, "{element:?}");
    }
}

#[test]
fn malformed_literals_are_22p02_and_unsupported_forms_0a000() {
    let refused = |text: &str| {
        parse_text(text, ArrayElement::Integer)
            .expect_err(text)
            .state()
            .code()
            .to_owned()
    };
    for text in [
        "{1,2", "1,2", "{1,2}x", "{,}", "{1,}", "{\"1\"2}", "{1 2", "", "{\"1}", "{1,\\",
    ] {
        assert_eq!(refused(text), "22P02", "{text}");
    }
    for (text, shown) in [
        ("{{1,2},{3,4}}", "{{1,2},{3,4}}"),
        ("[1:2][1:1]={{1},{2}}", "{{1},{2}}"),
        ("[0:1][2:3]={{1,2},{3,4}}", "[0:1][2:3]={{1,2},{3,4}}"),
        (" { { 1 , NULL } , { \"x\" , 4 } } ", "{{1,NULL},{x,4}}"),
    ] {
        let parsed = parse_text(text, ArrayElement::Text).unwrap_or_else(|error| panic!("{text}: {error}"));
        assert_eq!(format_text(&parsed), shown, "{text}");
    }
    for text in ["{1,{2}}", "{{1},2}", "{{1,2},{3}}", "{{{{{{{1}}}}}}}"] {
        assert!(["22P02", "54000"].contains(&refused(text).as_str()), "{text}");
    }
    for text in [
        "[0:1]={1}",
        "[0:1]={1,2,3}",
        "[1:2]={}",
        "[1:2]{1,2}",
        "[1:2={1,2}",
        "[]={1}",
        "[a:2]={1,2}",
        "[2:1]={1,2}",
    ] {
        assert_eq!(refused(text), "22P02", "{text}");
    }
    assert_eq!(refused("[1:2][1:3]={{1,2},{3,4}}"), "22P02");
    assert_eq!(refused("[0:99999999999]={1}"), "22003");
    assert_eq!(refused("{a}"), "22P02");
    assert_eq!(refused("{99999999999}"), "22003");
}

#[test]
fn dimension_decorations_set_the_lower_bound_and_print_back() {
    let bounded = |text: &str| {
        let array = parse_text(text, ArrayElement::Integer).expect(text);
        (array.lower_bound, array.items.len(), format_text(&array))
    };
    assert_eq!(bounded("[0:2]={1,2,3}"), (0, 3, "[0:2]={1,2,3}".to_owned()));
    assert_eq!(
        bounded("  [ -3 : -2 ] = { 7 , 8 } "),
        (-3, 2, "[-3:-2]={7,8}".to_owned())
    );
    assert_eq!(bounded("[1:2]={1,2}"), (1, 2, "{1,2}".to_owned()));
    assert_eq!(bounded("[3]={1,2,3}"), (1, 3, "{1,2,3}".to_owned()));
    assert_eq!(bounded("[+5:5]={NULL}"), (5, 1, "[5:5]={NULL}".to_owned()));
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(
        run(
            &mut session,
            "SELECT array_lower('[0:2]={10,20,30}'::int[], 1) AS l,              array_upper('[0:2]={10,20,30}'::int[], 1) AS u, ('[0:2]={10,20,30}'::int[])[0] AS z,              '[-1:0]={a,b}'::text[] AS t"
        )
        .unwrap(),
        "l|u|z|t
0|2|10|[-1:0]={a,b}
SELECT 1"
    );
    run(
        &mut session,
        "CREATE TABLE shifted (id integer, a integer[])",
    )
    .unwrap();
    run(
        &mut session,
        "INSERT INTO shifted VALUES (1, '[0:1]={5,6}'), (2, '{7}')",
    )
    .unwrap();
    assert_eq!(
        run(
            &mut session,
            "SELECT id, a, array_lower(a, 1) AS l FROM shifted ORDER BY id"
        )
        .unwrap(),
        "id|a|l
1|[0:1]={5,6}|0
2|{7}|1
SELECT 2"
    );
}

#[test]
fn concatenation_past_the_largest_upper_bound_is_refused_with_54000() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for sql in [
        "SELECT '[2147483647:2147483647]={1}'::int[] || 2",
        "SELECT '[2147483647:2147483647]={1}'::int[] || '{2}'::int[]",
        "SELECT 0 || '[2147483647:2147483647]={1}'::int[]",
    ] {
        assert_eq!(state(&mut session, sql), "54000", "{sql}");
    }
    assert_eq!(
        run(
            &mut session,
            "SELECT '[2147483646:2147483646]={1}'::int[] || 2 AS a"
        )
        .unwrap(),
        "a\n[2147483646:2147483647]={1,2}\nSELECT 1"
    );
}

#[test]
fn an_array_larger_than_the_value_limit_is_refused_while_it_is_read() {
    let text = format!("{{{}}}", vec!["123456"; 10_000].join(","));
    let _limit = crate::memory::enter_value_limit(4096);
    let error = parse_text(&text, ArrayElement::Integer).expect_err("limit");
    assert_eq!(error.state().code(), "54000");
}

struct Seeded(u64);

impl Seeded {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

#[test]
fn seeded_hostile_literals_never_panic_and_what_reads_prints_back_the_same() {
    const PIECES: [&str; 22] = [
        "{", "}", "\"", "\\", ",", " ", "\t", "a", "1", "-", ".", "e", "NULL", "null", "[", "]",
        ":", "=", "é", "\u{0}", "{}", "\"\"",
    ];
    let mut random = Seeded(0xA77A_75EE_D000_0037);
    for _ in 0..30_000 {
        let mut text = String::new();
        for _ in 0..random.below(14) {
            text.push_str(PIECES[random.below(PIECES.len() as u64) as usize]);
        }
        let element = ELEMENTS[random.below(ELEMENTS.len() as u64) as usize];
        if let Ok(array) = parse_text(&text, element) {
            let printed = format_text(&array);
            let again = parse_text(&printed, element)
                .unwrap_or_else(|error| panic!("{text} printed {printed}: {error}"));
            assert_eq!(again, array, "{text}");
        }
    }
}

#[test]
fn arrays_compare_element_by_element_with_nulls_last() {
    let array = |items: Vec<Value>| ArrayValue::new(ArrayElement::Integer, items);
    let ordering = crate::arrays::compare(
        &array(vec![Value::Integer(1), Value::Null]),
        &array(vec![Value::Integer(1), Value::Integer(9)]),
    );
    assert_eq!(ordering, std::cmp::Ordering::Greater);
    let ordering = crate::arrays::compare(
        &array(vec![Value::Integer(1)]),
        &array(vec![Value::Integer(1), Value::Integer(0)]),
    );
    assert_eq!(ordering, std::cmp::Ordering::Less);
}

#[test]
fn arrays_are_values_of_expressions_columns_views_and_intermediate_results() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(
        run(&mut session, "CREATE TABLE stored (a integer[])").unwrap(),
        "CREATE TABLE"
    );
    assert_eq!(
        run(&mut session, "CREATE TABLE stored_text (a text ARRAY)").unwrap(),
        "CREATE TABLE"
    );
    assert_eq!(
        run(&mut session, "ALTER TABLE stored ADD COLUMN tags text[]").unwrap(),
        "ALTER TABLE"
    );
    assert_eq!(
        state(&mut session, "CREATE TABLE stored_names (a name[])"),
        "42704"
    );
    run(
        &mut session,
        "CREATE TABLE plain (id integer PRIMARY KEY, n integer, t text)",
    )
    .unwrap();
    assert_eq!(
        state(&mut session, "INSERT INTO plain VALUES (1, ARRAY[1], NULL)"),
        "42804"
    );
    run(
        &mut session,
        "INSERT INTO plain VALUES (1, 1, ARRAY['a','b c']::text)",
    )
    .unwrap();
    assert_eq!(
        run(&mut session, "SELECT t FROM plain").unwrap(),
        "t\n{a,\"b c\"}\nSELECT 1"
    );
    assert_eq!(
        run(
            &mut session,
            "CREATE VIEW arrays_view AS SELECT ARRAY[1, 2] AS a"
        )
        .unwrap(),
        "CREATE VIEW"
    );
    assert_eq!(
        run(
            &mut session,
            "WITH w AS (SELECT ARRAY[n, n + 1] AS a FROM plain) SELECT a, a[2] FROM w"
        )
        .unwrap(),
        "a|a\n{1,2}|2\nSELECT 1"
    );
    assert_eq!(
        run(
            &mut session,
            "SELECT a FROM (SELECT ARRAY['x', NULL] AS a UNION ALL SELECT ARRAY['y']) u ORDER BY a"
        )
        .unwrap(),
        "a\n{x,NULL}\n{y}\nSELECT 2"
    );
    assert_eq!(
        run(
            &mut session,
            "SELECT DISTINCT a FROM (VALUES (ARRAY[1]), (ARRAY[1]), (ARRAY[2])) v(a) ORDER BY a"
        )
        .unwrap(),
        "a\n{1}\n{2}\nSELECT 2"
    );
    assert_eq!(run(&mut session, "SELECT '{{1}}'::int[] AS a").unwrap(), "a\n{{1}}\nSELECT 1");
    assert_eq!(run(&mut session, "SELECT ARRAY[ARRAY[1]] AS a").unwrap(), "a\n{{1}}\nSELECT 1");
    assert_eq!(state(&mut session, "SELECT (ARRAY[1, 2])[1:2]"), "0A000");
    assert_eq!(state(&mut session, "SELECT '{1}'::date[]"), "22007");
}

#[test]
fn hostile_statements_with_arrays_regular_expressions_and_values_never_panic() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE TABLE f (id integer PRIMARY KEY, s text)",
    )
    .unwrap();
    run(&mut session, "INSERT INTO f VALUES (1, 'a'), (2, NULL)").unwrap();
    let fragments = [
        "SELECT",
        "ARRAY",
        "[",
        "]",
        "(",
        ")",
        "1",
        "'{1,2}'",
        "'{\"a\"}'",
        "::",
        "int[]",
        "text[]",
        "~",
        "~*",
        "!~",
        "'a.*'",
        "'('",
        "COLLATE",
        "\"C\"",
        "OPERATOR(pg_catalog.~)",
        "VALUES",
        ",",
        "FROM",
        "generate_series(1, 3)",
        "unnest(ARRAY[1])",
        "WITH ORDINALITY",
        "s",
        "f",
        "=",
        "ANY",
        "ALL",
        "||",
        "string_agg(s, ',')",
        "trim(",
        "quote_ident(s)",
        "WHERE",
        "AS",
        "x(a)",
        "NULL",
        "array_to_string(",
        "cardinality(",
        "UNION ALL",
    ];
    fuzz(&mut session, &fragments);
}

fn parsed(sql: &str) -> crate::ast::Expr {
    let tokens = crate::lexer::tokenize_in(sql, crate::dialect::Dialect::PostgreSql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    let mut parser =
        crate::parser::Parser::new(sql, &tokens).in_dialect(crate::dialect::Dialect::PostgreSql);
    let expr = parser
        .expression()
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    assert!(parser.at_end(), "{sql}");
    expr
}

#[test]
fn any_over_an_array_constructor_under_casts_is_parsed_once_into_an_in_list() {
    for sql in [
        "(level)::text = ANY ((ARRAY['debug'::character varying, 'info'::character varying])::text[])",
        "level = ANY (ARRAY['a', 'b'])",
        "level <> ALL (((ARRAY['a', 'b']))::varchar[]::text[])",
        "day = ANY (ARRAY['2024-01-01', '2024-01-02']::date[])",
    ] {
        assert!(
            matches!(parsed(sql).kind, crate::ast::ExprKind::InList { .. }),
            "{sql}"
        );
    }
    for sql in [
        "n = ANY (ARRAY[1, 2] || ARRAY[3])",
        "n = ANY ('{1,2}'::int[])",
        "n + 1 < ANY (ARRAY[1, 2])",
    ] {
        assert!(
            matches!(&parsed(sql).kind, crate::ast::ExprKind::Function { name, .. } if name == "array_any"),
            "{sql}"
        );
    }
}

#[test]
fn nested_any_over_arrays_fails_fast() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let mut nested = "true".to_owned();
    for _ in 0..16 {
        nested = format!("1 = ANY(ARRAY[{nested},{nested}] || ARRAY[true])");
    }
    let started = eggdb_platform_core::time::Instant::now();
    assert_eq!(
        state(&mut session, &format!("SELECT {nested} FROM")),
        "42601"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn concatenation_takes_the_common_element_type_statically_and_at_run_time() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let cases = [
        ("ARRAY[1,2] || 3.5", "{1,2,3.5}"),
        ("ARRAY[1,2] || 3.5::float8", "{1,2,3.5}"),
        ("ARRAY[2147483647] || 2147483648", "{2147483647,2147483648}"),
        ("ARRAY[1] || ARRAY[1::bigint]", "{1,1}"),
        ("ARRAY[1.5,2] || ARRAY[1]", "{1.5,2,1}"),
        ("3.5 || ARRAY[1,2]", "{3.5,1,2}"),
        ("ARRAY[1::smallint] || 70000", "{1,70000}"),
        ("ARRAY[1::real] || 1.5::numeric", "{1,1.5}"),
        ("NULL::int[] || 1", "{1}"),
        ("1 || NULL::int[]", "{1}"),
        ("'a'::text || NULL::text[]", "{a}"),
        ("NULL::int[] || NULL::int", "{NULL}"),
        ("NULL::int[] || 1.5", "{1.5}"),
        ("NULL::int[] || '{1,2}'", "{1,2}"),
        ("ARRAY[1] || NULL::numeric", "{1,NULL}"),
        ("NULL || ARRAY[1]", "{1}"),
    ];
    for (sql, expected) in cases {
        assert_eq!(
            run(&mut session, &format!("SELECT {sql} AS a")).unwrap(),
            format!("a\n{expected}\nSELECT 1"),
            "{sql}"
        );
        let derived = format!("SELECT a FROM (SELECT {sql} AS a) s");
        assert_eq!(
            run(&mut session, &derived).unwrap(),
            format!("a\n{expected}\nSELECT 1"),
            "{derived}"
        );
    }
    let typed = [
        ("ARRAY[1,2] || 3.5", ArrayElement::Numeric),
        ("ARRAY[1::real] || 1.5::numeric", ArrayElement::Real),
        ("ARRAY[1] || ARRAY[1::bigint]", ArrayElement::BigInt),
        ("NULL::int[] || 1.5", ArrayElement::Numeric),
        ("ARRAY['a'::varchar] || 'b'::text", ArrayElement::Varchar),
        ("ARRAY[1] || '{2}'", ArrayElement::Integer),
    ];
    for (sql, element) in typed {
        assert_eq!(
            crate::typing::static_type(&parsed(sql), crate::eval::Scope::empty()),
            Some(crate::types::SqlType::Array(element)),
            "{sql}"
        );
    }
    assert_eq!(
        run(
            &mut session,
            "SELECT NULL::int[] || NULL::int[] IS NULL AS a"
        )
        .unwrap(),
        "a\nt\nSELECT 1"
    );
    for sql in [
        "SELECT ARRAY[1] || true",
        "SELECT ARRAY[1] || ARRAY[true]",
        "SELECT ARRAY['a'] || 1",
    ] {
        assert_eq!(state(&mut session, sql), "42883", "{sql}");
    }
}

#[test]
fn subscripts_outside_the_integer_range_are_22003() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for sql in [
        "SELECT (ARRAY[1,2,3])[2147483648]",
        "SELECT (ARRAY[1,2,3])[-2147483649]",
        "SELECT (ARRAY[1,2,3])[2147483647.6]",
    ] {
        assert_eq!(state(&mut session, sql), "22003", "{sql}");
    }
    assert_eq!(
        run(
            &mut session,
            "SELECT (ARRAY[1,2,3])[2147483647] IS NULL AS a, (ARRAY[1,2,3])[1.6] AS b"
        )
        .unwrap(),
        "a|b\nt|2\nSELECT 1"
    );
}

#[test]
fn a_long_concatenation_chain_with_null_operands_is_typed_once_per_node() {
    for dialect in [crate::Dialect::PostgreSql, crate::Dialect::Sqlite] {
        let store = MemoryStore::default();
        let mut session = Session::with_dialect(&store, dialect);
        let columns: Vec<String> = (1..=40).map(|index| format!("c{index}")).collect();
        let definitions: Vec<String> = columns.iter().map(|name| format!("{name} text")).collect();
        run(
            &mut session,
            &format!(
                "CREATE TABLE wide (id integer PRIMARY KEY, {})",
                definitions.join(", ")
            ),
        )
        .unwrap();
        for id in 1..=20 {
            let values: Vec<String> = (1..=40)
                .map(|column| {
                    if id % 2 == 0 && column == 20 {
                        "NULL".to_owned()
                    } else {
                        format!("'{column}'")
                    }
                })
                .collect();
            run(
                &mut session,
                &format!("INSERT INTO wide VALUES ({id}, {})", values.join(", ")),
            )
            .unwrap();
        }
        let chain = columns.join(" || ");
        let started = eggdb_platform_core::time::Instant::now();
        let joined = run(
            &mut session,
            &format!("SELECT {chain} AS joined FROM wide WHERE id = 1"),
        )
        .unwrap();
        let counted = run(
            &mut session,
            &format!("SELECT count(*) AS n FROM wide WHERE ({chain}) IS NULL"),
        )
        .unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{dialect:?}: {:?}",
            started.elapsed()
        );
        let expected: String = (1..=40).map(|column| column.to_string()).collect();
        assert_eq!(
            joined,
            format!("joined\n{expected}\nSELECT 1"),
            "{dialect:?}"
        );
        assert_eq!(counted, "n\n10\nSELECT 1", "{dialect:?}");
    }
}

#[test]
fn concatenation_results_carry_their_array_type_to_the_enclosing_concatenation() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let numbers: Vec<String> = (1..=40).map(|number| number.to_string()).collect();
    let started = eggdb_platform_core::time::Instant::now();
    assert_eq!(
        run(
            &mut session,
            &format!("SELECT NULL::int[] || {} AS a", numbers.join(" || "))
        )
        .unwrap(),
        format!("a\n{{{}}}\nSELECT 1", numbers.join(","))
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    let cases = [
        ("(NULL::int[] || NULL::int[]) || 1", "{1}"),
        ("1 || (NULL::int[] || NULL::int[])", "{1}"),
        ("(NULL::text || NULL) || ARRAY['a']", "{NULL,a}"),
    ];
    for (sql, expected) in cases {
        assert_eq!(
            run(&mut session, &format!("SELECT {sql} AS a")).unwrap(),
            format!("a\n{expected}\nSELECT 1"),
            "{sql}"
        );
    }
    assert_eq!(
        state(&mut session, "SELECT ARRAY[1] || (NULL::text || 'a')"),
        "42883"
    );
}

#[test]
fn array_casts_apply_the_element_types_length_and_scale() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let cases = [
        ("ARRAY['abc']::varchar(1)[]", "{a}"),
        ("ARRAY[1,2]::numeric(5,2)[]", "{1.00,2.00}"),
        ("'{abc,de}'::char(2)[]", "{ab,de}"),
        ("'{1.234,NULL}'::numeric(5,2)[]", "{1.23,NULL}"),
        ("(ARRAY['abc']::varchar(2)[])[1]", "ab"),
        ("NULL::varchar(1)[] IS NULL", "t"),
    ];
    for (sql, expected) in cases {
        assert_eq!(
            run(&mut session, &format!("SELECT {sql} AS a")).unwrap(),
            format!("a\n{expected}\nSELECT 1"),
            "{sql}"
        );
    }
    assert_eq!(
        run(&mut session, "SELECT ARRAY['abc']::varchar(1)[]").unwrap(),
        "array\n{a}\nSELECT 1"
    );
    assert_eq!(
        state(&mut session, "SELECT ARRAY[1234.5]::numeric(3,1)[]"),
        "22003"
    );
    assert_eq!(
        state(&mut session, "SELECT array_element_cast(ARRAY[1], 1)"),
        "42883"
    );
}

#[test]
fn arrays_of_different_element_types_unify_in_union_and_values() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(
        run(
            &mut session,
            "SELECT ARRAY[1] AS a UNION SELECT ARRAY[1.5] ORDER BY 1"
        )
        .unwrap(),
        "a\n{1}\n{1.5}\nSELECT 2"
    );
    assert_eq!(
        run(&mut session, "VALUES (ARRAY[1]), (ARRAY[1.5])").unwrap(),
        "column1\n{1}\n{1.5}\nSELECT 2"
    );
    assert_eq!(
        run(
            &mut session,
            "SELECT ARRAY['a'::varchar] AS a UNION ALL SELECT ARRAY['b'::text]"
        )
        .unwrap(),
        "a\n{a}\n{b}\nSELECT 2"
    );
    assert_eq!(
        crate::set_operations::common_type(
            crate::types::SqlType::Array(ArrayElement::Integer),
            crate::types::SqlType::Array(ArrayElement::Boolean)
        ),
        None
    );
}

#[test]
fn any_with_a_parameter_on_the_left_keeps_the_general_form() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let sql = "SELECT $1 = ANY(ARRAY[1,2]) AS a, $1 <> ALL(ARRAY[3]) AS b";
    let description = session.describe(sql, &[None]).unwrap();
    assert_eq!(description.columns.map(|columns| columns.len()), Some(2));
    let parameter = crate::Parameter {
        declared_type: None,
        value: Some("1".to_owned()),
    };
    let mut outputs = Vec::new();
    session
        .execute_prepared(sql, &[parameter], &mut |result| {
            outputs.push(render(&result));
            true
        })
        .unwrap();
    assert_eq!(outputs, vec!["a|b\nt|t\nSELECT 1".to_owned()]);
}

#[test]
fn slices_take_a_range_of_elements_clamped_to_the_array() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, "CREATE TABLE series (id int PRIMARY KEY, points int[])").unwrap();
    run(&mut session, "INSERT INTO series VALUES (1, ARRAY[10, 20, 30, 40])").unwrap();
    assert_eq!(run(&mut session, "SELECT points[2:3] FROM series").unwrap(), "points\n{20,30}\nSELECT 1");
    assert_eq!(run(&mut session, "SELECT points[:2] AS head, points[3:] AS tail FROM series").unwrap(), "head|tail\n{10,20}|{30,40}\nSELECT 1");
    assert_eq!(run(&mut session, "SELECT points[0:9] AS whole, points[5:6] AS outside FROM series").unwrap(), "whole|outside\n{10,20,30,40}|{}\nSELECT 1");
    assert_eq!(run(&mut session, "SELECT points[NULL:2] IS NULL AS nothing FROM series").unwrap(), "nothing\nt\nSELECT 1");
}

#[test]
fn arrays_are_built_edited_and_searched_as_postgresql_does() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(
        run(&mut session, "SELECT array_append(ARRAY[1, 2], 3), array_prepend(0, ARRAY[1]), array_cat(ARRAY[1], ARRAY[2, 3])").unwrap(),
        "array_append|array_prepend|array_cat\n{1,2,3}|{0,1}|{1,2,3}\nSELECT 1"
    );
    assert_eq!(
        run(&mut session, "SELECT array_remove(ARRAY[1, 2, 1, NULL], 1), array_replace(ARRAY[1, 2, 1], 1, 9), array_position(ARRAY['a', 'b', 'a'], 'a', 2), array_positions(ARRAY[1, 2, 1], 1)").unwrap(),
        "array_remove|array_replace|array_position|array_positions\n{2,NULL}|{9,2,9}|3|{1,3}\nSELECT 1"
    );
    assert_eq!(
        run(&mut session, "SELECT string_to_array('a,b,,c', ',', ''), string_to_array('xyz', NULL), trim_array(ARRAY[1, 2, 3], 2), array_dims(ARRAY[4, 5])").unwrap(),
        "string_to_array|string_to_array|trim_array|array_dims\n{a,b,NULL,c}|{x,y,z}|{1}|[1:2]\nSELECT 1"
    );
    assert_eq!(state(&mut session, "SELECT trim_array(ARRAY[1], 2)"), "2202E");
    assert_eq!(run(&mut session, "SELECT array_position(ARRAY[1], 5)").unwrap(), "array_position\nNULL\nSELECT 1");
}

#[test]
fn bit_lengths_null_counts_and_uuid_ossp_names() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(
        run(&mut session, "SELECT bit_length('ab'), bit_count('\\x0f01'::bytea), num_nulls(1, NULL, NULL), num_nonnulls(1, NULL, 'x')").unwrap(),
        "bit_length|bit_count|num_nulls|num_nonnulls\n16|5|2|2\nSELECT 1"
    );
    assert_eq!(run(&mut session, "SELECT length(uuid_generate_v4()::text)").unwrap(), "length\n36\nSELECT 1");
}

#[test]
fn string_to_table_gives_a_row_per_piece() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(
        run(&mut session, "SELECT * FROM string_to_table('a,b,,c', ',', '') WITH ORDINALITY").unwrap(),
        "string_to_table|ordinality\na|1\nb|2\nNULL|3\nc|4\nSELECT 4"
    );
}

#[test]
fn date_add_and_date_subtract_shift_instants_in_a_zone() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(
        run(
            &mut session,
            "SELECT date_add(TIMESTAMPTZ '2021-10-31 00:00:00+00', INTERVAL '1 day', 'UTC') AS a, \
             date_subtract(TIMESTAMPTZ '2021-11-01 00:00:00+00', INTERVAL '1 day') AS s"
        )
        .unwrap(),
        "a|s\n2021-11-01 00:00:00+00|2021-10-31 00:00:00+00\nSELECT 1"
    );
}

#[test]
fn pg_trigger_depth_counts_the_triggers_running() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE TABLE eggs (id integer PRIMARY KEY, depth integer); \
         CREATE FUNCTION note_depth() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN NEW.depth := pg_trigger_depth(); RETURN NEW; END $$; \
         CREATE TRIGGER noted BEFORE INSERT ON eggs FOR EACH ROW EXECUTE FUNCTION note_depth()",
    )
    .unwrap();
    run(&mut session, "INSERT INTO eggs (id) VALUES (1)").unwrap();
    assert_eq!(
        run(&mut session, "SELECT depth, pg_trigger_depth() AS outside FROM eggs").unwrap(),
        "depth|outside\n1|0\nSELECT 1"
    );
}

#[test]
fn shuffled_and_sampled_arrays_keep_their_elements() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(
        run(&mut session, "SELECT cardinality(array_shuffle(ARRAY[1, 2, 3])), cardinality(array_sample(ARRAY[1, 2, 3], 2)), (SELECT sum(x) FROM unnest(array_shuffle(ARRAY[1, 2, 3])) AS x)").unwrap(),
        "cardinality|cardinality|sum\n3|2|6\nSELECT 1"
    );
    assert_eq!(state(&mut session, "SELECT array_sample(ARRAY[1], 2)"), "22023");
}

#[test]
fn jsonb_set_lax_treats_a_null_value_as_asked() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(
        run(
            &mut session,
            "SELECT jsonb_set_lax('{\"a\": 1, \"b\": 2}', '{a}', NULL)::text AS j, \
             jsonb_set_lax('{\"a\": 1, \"b\": 2}', '{a}', NULL, true, 'delete_key')::text AS d, \
             jsonb_set_lax('{\"a\": 1}', '{a}', '3')::text AS s"
        )
        .unwrap(),
        "j|d|s\n{\"a\": null, \"b\": 2}|{\"b\": 2}|{\"a\": 3}\nSELECT 1"
    );
    assert_eq!(state(&mut session, "SELECT jsonb_set_lax('{}', '{a}', NULL, true, 'raise_exception')"), "22004");
}

#[test]
fn array_fill_repeats_a_value_from_a_lower_bound() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(
        run(&mut session, "SELECT array_fill(7, ARRAY[3]) AS f, array_lower(array_fill(0, ARRAY[2], ARRAY[5]), 1) AS l").unwrap(),
        "f|l\n{7,7,7}|5\nSELECT 1"
    );
    assert_eq!(state(&mut session, "SELECT array_fill(1, NULL)"), "22004");
}

#[test]
fn multidimensional_arrays_build_read_slice_and_describe_themselves() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let answer = |session: &mut Session<'_>, sql: &str| run(session, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    assert_eq!(answer(&mut session, "SELECT ARRAY[[1,2,3],[4,5,6]] AS m"), "m\n{{1,2,3},{4,5,6}}\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT ARRAY[ARRAY[1,2],ARRAY[3,4]] AS m"), "m\n{{1,2},{3,4}}\nSELECT 1");
    assert_eq!(
        answer(&mut session, "SELECT m[2][3] AS e, m[2] AS row_alone, m[1:2][2:3] AS s, m[2:2] AS r FROM (SELECT ARRAY[[1,2,3],[4,5,6]] AS m) t"),
        "e|row_alone|s|r\n6||{{2,3},{5,6}}|{{4,5,6}}\nSELECT 1"
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT array_ndims(m) AS n, array_dims(m) AS d, array_length(m, 2) AS l2, array_upper(m, 1) AS u1, cardinality(m) AS c FROM (SELECT '[0:1][1:3]={{1,2,3},{4,5,6}}'::int[] AS m) t"
        ),
        "n|d|l2|u1|c\n2|[0:1][1:3]|3|1|6\nSELECT 1"
    );
    assert_eq!(answer(&mut session, "SELECT unnest(ARRAY[[1,2],[3,4]]) AS x"), "x\n1\n2\n3\n4\nSELECT 4");
    assert_eq!(answer(&mut session, "SELECT array_to_string(ARRAY[[1,2],[3,NULL]], ',', '*') AS t"), "t\n1,2,3,*\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT array_fill(7, ARRAY[2,2]) AS f"), "f\n{{7,7},{7,7}}\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT array_cat(ARRAY[[1,2]], ARRAY[3,4]) AS c"), "c\n{{1,2},{3,4}}\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT ARRAY[[1,2],[3,4]] = '{{1,2},{3,4}}'::int[] AS same"), "same\nt\nSELECT 1");
    answer(&mut session, "CREATE TABLE grids (id integer PRIMARY KEY, cells integer[])");
    answer(&mut session, "INSERT INTO grids VALUES (1, '[0:1][0:1]={{1,2},{3,4}}')");
    assert_eq!(answer(&mut session, "SELECT cells, cells[1][0] AS c FROM grids"), "cells|c\n[0:1][0:1]={{1,2},{3,4}}|3\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT array_agg(r) AS a FROM (VALUES (ARRAY[1,2]), (ARRAY[3,4])) v(r)"), "a\n{{1,2},{3,4}}\nSELECT 1");
    for (sql, code) in [
        ("SELECT ARRAY[[1,2],[3]]", "2202E"),
        ("SELECT array_append(ARRAY[[1,2]], 3)", "22000"),
        ("SELECT '{{1},2}'::int[]", "22P02"),
    ] {
        assert_eq!(state(&mut session, sql), code, "{sql}");
    }
}
