use crate::memory_store::MemoryStore;
use crate::tests::render;
use crate::{Dialect, Session, SqlError};

fn run(session: &mut Session<'_>, sql: &str) -> Result<Vec<String>, SqlError> {
    let mut outputs = Vec::new();
    session.execute(sql, &mut |result| outputs.push(render(&result)))?;
    Ok(outputs)
}

fn last(session: &mut Session<'_>, sql: &str) -> String {
    match run(session, sql) {
        Ok(outputs) => outputs.last().cloned().unwrap_or_default(),
        Err(error) => panic!("{sql}: {error}"),
    }
}

fn postgresql_tables(store: &MemoryStore) -> Session<'_> {
    let mut session = Session::new(store);
    for sql in [
        "CREATE TABLE tenk1 (unique1 integer PRIMARY KEY, ten integer, four integer, hundred integer)",
        "CREATE TABLE onek (unique1 integer PRIMARY KEY, ten integer, four integer)",
        "INSERT INTO tenk1 VALUES (1, 1, 1, 10), (2, 2, 2, 20), (3, 3, 1, 30)",
        "INSERT INTO onek VALUES (1, 5, 1), (2, 0, 2)",
    ] {
        last(&mut session, sql);
    }
    session
}

fn plan(session: &mut Session<'_>, sql: &str) -> Vec<String> {
    last(session, sql)
        .lines()
        .skip(1)
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_correlated_subquery_is_a_subplan_under_the_scan_that_filters_on_it() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN SELECT * FROM tenk1 t WHERE t.ten < ALL (SELECT o.ten FROM onek o WHERE o.four = t.four)"
        ),
        [
            "Seq Scan on tenk1 t",
            "  Filter: (SubPlan 1)",
            "  SubPlan 1",
            "    ->  Seq Scan on onek o",
            "EXPLAIN",
        ]
    );
}

#[test]
fn an_uncorrelated_scalar_subquery_is_an_initplan_returning_a_parameter() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN SELECT unique1 FROM tenk1 t WHERE t.ten < (SELECT min(o.ten) FROM onek o)"
        ),
        [
            "Seq Scan on tenk1 t",
            "  Filter: (ten < $0)",
            "  InitPlan 1 (returns $0)",
            "    ->  Seq Scan on onek o",
            "EXPLAIN",
        ]
    );
}

#[test]
fn an_uncorrelated_in_is_a_hashed_subplan_and_not_in_negates_it() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN SELECT unique1 FROM tenk1 WHERE hundred IN (SELECT ten FROM onek)"
        )[..3],
        [
            "Seq Scan on tenk1",
            "  Filter: (hashed SubPlan 1)",
            "  SubPlan 1",
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN SELECT unique1 FROM tenk1 WHERE hundred NOT IN (SELECT ten FROM onek)"
        )[1],
        "  Filter: (NOT (hashed SubPlan 1))"
    );
}

#[test]
fn a_subquery_in_the_select_list_and_a_correlated_exists_are_subplans() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN SELECT t.unique1, (SELECT max(o.ten) FROM onek o WHERE o.four = t.four) AS most FROM tenk1 t"
        ),
        [
            "Seq Scan on tenk1 t",
            "  SubPlan 1",
            "    ->  Seq Scan on onek o",
            "EXPLAIN",
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN SELECT unique1 FROM tenk1 t WHERE EXISTS (SELECT 1 FROM onek o WHERE o.four = t.four)"
        ),
        [
            "Seq Scan on tenk1 t",
            "  Filter: (SubPlan 1)",
            "  SubPlan 1",
            "    ->  Seq Scan on onek o",
            "EXPLAIN",
        ]
    );
}

#[test]
fn a_nested_subquery_is_numbered_first_and_drawn_under_the_subplan_that_uses_it() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN SELECT unique1 FROM tenk1 WHERE hundred IN (SELECT ten FROM onek WHERE four > (SELECT min(four) FROM onek))"
        ),
        [
            "Seq Scan on tenk1",
            "  Filter: (hashed SubPlan 2)",
            "  SubPlan 2",
            "    ->  Seq Scan on onek",
            "          Filter: (four > $0)",
            "          InitPlan 1 (returns $0)",
            "            ->  Seq Scan on onek",
            "EXPLAIN",
        ]
    );
}

#[test]
fn a_subplan_under_sort_and_limit_hangs_from_the_scan() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN SELECT unique1 FROM tenk1 t WHERE t.ten < (SELECT max(ten) FROM onek) ORDER BY hundred LIMIT 1"
        ),
        [
            "Limit",
            "  ->  Sort",
            "        ->  Seq Scan on tenk1 t",
            "              Filter: (ten < $0)",
            "              InitPlan 1 (returns $0)",
            "                ->  Seq Scan on onek",
            "EXPLAIN",
        ]
    );
}

fn actual(line: &str) -> Option<(u64, u64)> {
    let group = line.split_once(" (actual time=")?.1.strip_suffix(')')?;
    let (_, counts) = group.split_once(" rows=")?;
    let (rows, loops) = counts.split_once(" loops=")?;
    Some((rows.parse().ok()?, loops.parse().ok()?))
}

#[test]
fn explain_analyze_counts_a_correlated_subplans_loops_and_an_initplans_single_run() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    let lines = plan(
        &mut session,
        "EXPLAIN ANALYZE SELECT unique1 FROM tenk1 t WHERE t.ten < ALL (SELECT o.ten FROM onek o WHERE o.four = t.four)",
    );
    assert!(
        lines[0].starts_with("Seq Scan on tenk1 t (actual time="),
        "{lines:?}"
    );
    assert_eq!(lines[1], "  Filter: (SubPlan 1)", "{lines:?}");
    assert_eq!(lines[2], "  SubPlan 1", "{lines:?}");
    assert!(
        lines[3].starts_with("    ->  Seq Scan on onek o (actual time="),
        "{lines:?}"
    );
    assert_eq!(
        actual(&lines[3]).map(|(_, loops)| loops),
        Some(3),
        "{lines:?}"
    );
    let lines = plan(
        &mut session,
        "EXPLAIN ANALYZE SELECT unique1 FROM tenk1 t WHERE t.ten < (SELECT max(o.ten) FROM onek o)",
    );
    assert_eq!(
        actual(&lines[0]).map(|(rows, _)| rows),
        Some(3),
        "{lines:?}"
    );
    assert_eq!(lines[2], "  InitPlan 1 (returns $0)", "{lines:?}");
    assert_eq!(actual(&lines[3]), Some((1, 1)), "{lines:?}");
}

#[test]
fn explain_analyze_measures_the_scan_inside_a_correlated_subplan() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    let lines = plan(
        &mut session,
        "EXPLAIN ANALYZE SELECT unique1 FROM tenk1 t WHERE t.ten < (SELECT o.ten FROM onek o WHERE o.four = t.four ORDER BY o.ten LIMIT 1)",
    );
    let subplan = lines
        .iter()
        .position(|line| line == "  SubPlan 1")
        .unwrap_or_else(|| panic!("{lines:?}"));
    assert!(
        lines[subplan + 1].starts_with("    ->  Limit (actual time="),
        "{lines:?}"
    );
    let scan = lines
        .iter()
        .find(|line| line.trim_start().starts_with("->  Seq Scan on onek o"))
        .unwrap_or_else(|| panic!("{lines:?}"));
    assert_eq!(actual(scan).map(|(_, loops)| loops), Some(3), "{lines:?}");
}

#[test]
fn explain_analyze_of_a_subplan_that_never_ran_says_never_executed() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    let lines = plan(
        &mut session,
        "EXPLAIN ANALYZE SELECT unique1 FROM tenk1 t WHERE t.unique1 > 100 AND EXISTS (SELECT 1 FROM onek o WHERE o.four = t.four)",
    );
    let subplan = lines
        .iter()
        .position(|line| line == "  SubPlan 1")
        .unwrap_or_else(|| panic!("{lines:?}"));
    assert_eq!(
        lines.get(subplan + 1).map(String::as_str),
        Some("    ->  Seq Scan on onek o (never executed)"),
        "{lines:?}"
    );
}

#[test]
fn explain_analyze_keeps_the_scan_rows_of_a_statement_whose_correlated_subquery_reads_more_rows() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for sql in [
        "CREATE TABLE outer_rows (a integer, b integer)",
        "CREATE TABLE inner_rows (c1 integer)",
        "INSERT INTO outer_rows VALUES (1, 30), (2, 20), (3, 10)",
        "INSERT INTO inner_rows VALUES (1), (1), (3), (3), (5), (6), (7)",
    ] {
        last(&mut session, sql);
    }
    for test in [
        "EXISTS (SELECT 1 FROM inner_rows WHERE inner_rows.c1 = outer_rows.a)",
        "a IN (SELECT c1 FROM inner_rows WHERE inner_rows.c1 = outer_rows.a)",
        "(SELECT max(c1) FROM inner_rows WHERE inner_rows.c1 = outer_rows.a) IS NOT NULL",
        "(SELECT count(*) FROM inner_rows WHERE inner_rows.c1 = outer_rows.a) > 0",
    ]
    .into_iter()
    .map(|test| {
        (
            format!("SELECT a FROM outer_rows WHERE {test} ORDER BY b"),
            2,
        )
    })
    .chain([
        (
            "SELECT a, (SELECT max(c1) FROM inner_rows WHERE inner_rows.c1 = outer_rows.a) \
             FROM outer_rows"
                .to_owned(),
            3,
        ),
        (
            "SELECT a, (SELECT count(*) FROM inner_rows WHERE inner_rows.c1 = outer_rows.a) \
             FROM outer_rows"
                .to_owned(),
            3,
        ),
    ]) {
        let (query, rows) = test;
        let lines = plan(&mut session, &format!("EXPLAIN ANALYZE {query}"));
        let scan = lines
            .iter()
            .find(|line| {
                line.trim_start()
                    .trim_start_matches("->  ")
                    .starts_with("Seq Scan on outer_rows")
            })
            .unwrap_or_else(|| panic!("{lines:?}"));
        assert_eq!(actual(scan).map(|(rows, _)| rows), Some(rows), "{lines:?}");
    }
    let mut mysql = Session::with_dialect(&store, Dialect::MySql);
    let text = last(
        &mut mysql,
        "EXPLAIN ANALYZE SELECT a FROM outer_rows WHERE EXISTS \
         (SELECT 1 FROM inner_rows WHERE inner_rows.c1 = outer_rows.a) ORDER BY b",
    );
    let filter = text
        .lines()
        .find(|line| line.trim_start().starts_with("-> Filter:"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(filter.ends_with(" rows=2 loops=1)"), "{text}");
    let text = last(
        &mut mysql,
        "EXPLAIN ANALYZE SELECT a, (SELECT max(c1) FROM inner_rows \
         WHERE inner_rows.c1 = outer_rows.a) FROM outer_rows",
    );
    let scan = text
        .lines()
        .find(|line| line.trim_start().starts_with("-> Table scan on outer_rows"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(scan.ends_with(" rows=3 loops=1)"), "{text}");
}

fn mysql_tables(store: &MemoryStore) -> Session<'_> {
    let mut session = Session::with_dialect(store, Dialect::MySql);
    for sql in [
        "CREATE TABLE t1 (id INT PRIMARY KEY, a INT, b INT)",
        "CREATE TABLE t2 (c1 INT, c2 INT)",
        "INSERT INTO t1 VALUES (1, 1, 10), (2, 2, 20), (3, 3, 30)",
        "INSERT INTO t2 VALUES (1, 1), (2, 2), (5, 5)",
    ] {
        last(&mut session, sql);
    }
    session
}

#[test]
fn mysql_format_tree_draws_iterators_four_spaces_per_level_with_their_estimates() {
    let store = MemoryStore::default();
    let mut session = mysql_tables(&store);
    assert_eq!(
        last(
            &mut session,
            "EXPLAIN FORMAT=TREE SELECT * FROM t1 WHERE a > 1"
        ),
        "EXPLAIN\n-> Filter: (t1.a > 1)  (cost=0.55 rows=1)\n    -> Table scan on t1  (cost=0.55 rows=3)\n\nSELECT 1"
    );
    assert_eq!(
        last(
            &mut session,
            "EXPLAIN FORMAT = TREE SELECT * FROM t1 WHERE id = 2"
        ),
        "EXPLAIN\n-> Single-row index lookup on t1 using PRIMARY (id=2)  (cost=0.35 rows=1)\n\nSELECT 1"
    );
    assert_eq!(
        last(
            &mut session,
            "EXPLAIN FORMAT=TREE SELECT a FROM t1 ORDER BY b DESC LIMIT 2"
        ),
        "EXPLAIN\n-> Limit: 2 row(s)  (cost=1.03 rows=2)\n    -> Sort: t1.b DESC, limit input to 2 row(s) per chunk  (cost=1.03 rows=2)\n        -> Table scan on t1  (cost=0.55 rows=3)\n\nSELECT 1"
    );
    assert_eq!(
        last(
            &mut session,
            "EXPLAIN FORMAT=TREE SELECT * FROM t2 JOIN t1 ON t1.id = t2.c1"
        ),
        "EXPLAIN\n-> Nested loop inner join  (cost=1.6 rows=3)\n    -> Table scan on t2  (cost=0.55 rows=3)\n    -> Single-row index lookup on t1 using PRIMARY (id=t2.c1)  (cost=0.35 rows=1)\n\nSELECT 1"
    );
}

#[test]
fn mysql_estimates_follow_the_row_counts_analyze_table_records() {
    let store = MemoryStore::default();
    let mut session = mysql_tables(&store);
    for row in 4..=12 {
        last(
            &mut session,
            &format!("INSERT INTO t1 VALUES ({row}, {row}, {row})"),
        );
    }
    last(&mut session, "ANALYZE TABLE t1");
    last(&mut session, "INSERT INTO t1 VALUES (13, 13, 13)");
    assert_eq!(
        last(&mut session, "EXPLAIN FORMAT=TREE SELECT * FROM t1"),
        "EXPLAIN\n-> Table scan on t1  (cost=1.45 rows=12)\n\nSELECT 1"
    );
}

#[test]
fn mysql_tree_draws_aggregate_group_aggregate_and_stream_results() {
    let store = MemoryStore::default();
    let mut session = mysql_tables(&store);
    assert_eq!(
        last(&mut session, "EXPLAIN FORMAT=TREE SELECT count(*) FROM t1"),
        "EXPLAIN\n-> Aggregate: count(0)  (cost=0.85 rows=1)\n    -> Table scan on t1  (cost=0.55 rows=3)\n\nSELECT 1"
    );
    assert_eq!(
        last(
            &mut session,
            "EXPLAIN FORMAT=TREE SELECT a, sum(b) FROM t1 GROUP BY a ORDER BY a"
        ),
        "EXPLAIN\n-> Sort: t1.a  (cost=0.95 rows=1)\n    -> Stream results  (cost=0.85 rows=1)\n        -> Group aggregate: sum(t1.b)  (cost=0.85 rows=1)\n            -> Table scan on t1  (cost=0.55 rows=3)\n\nSELECT 1"
    );
    let text = last(
        &mut session,
        "EXPLAIN FORMAT=TREE SELECT a FROM t1 GROUP BY a HAVING count(*) > 1",
    );
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[1].starts_with("-> Filter: (count("), "{text}");
    assert!(lines[1].ends_with("  (cost=0.85 rows=0.333)"), "{text}");
    assert_eq!(
        lines[2], "    -> Group aggregate: count(0)  (cost=0.85 rows=1)",
        "{text}"
    );
    assert_eq!(
        lines[3], "        -> Table scan on t1  (cost=0.55 rows=3)",
        "{text}"
    );
    let text = last(
        &mut session,
        "EXPLAIN FORMAT=TREE SELECT a FROM t1 GROUP BY a",
    );
    assert!(
        text.contains("-> Group (no aggregates)  (cost=0.85 rows=1)"),
        "{text}"
    );
    let text = last(
        &mut session,
        "EXPLAIN FORMAT=TREE SELECT * FROM t2 JOIN t1 ON t1.id = t2.c1 ORDER BY t2.c2",
    );
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[1].starts_with("-> Sort: t2.c2  (cost="), "{text}");
    assert!(
        lines[2].starts_with("    -> Stream results  (cost="),
        "{text}"
    );
    assert!(
        lines[3].starts_with("        -> Nested loop inner join  (cost="),
        "{text}"
    );
    let text = last(
        &mut session,
        "EXPLAIN ANALYZE SELECT a, count(*) FROM t1 GROUP BY a",
    );
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[1].starts_with("-> Group aggregate: count(0)  (cost=0.85 rows=1) (actual time="),
        "{text}"
    );
    assert!(lines[1].ends_with(" rows=3 loops=1)"), "{text}");
    assert!(
        lines[2].starts_with("    -> Table scan on t1  (cost=0.55 rows=3) (actual time="),
        "{text}"
    );
    assert!(lines[2].ends_with(" rows=3 loops=1)"), "{text}");
}

#[test]
fn mysql_explain_analyze_runs_the_select_and_prints_actual_time_rows_and_loops() {
    let store = MemoryStore::default();
    let mut session = mysql_tables(&store);
    let text = last(
        &mut session,
        "EXPLAIN ANALYZE SELECT * FROM t1 JOIN t2 ON (t1.a = t2.c2)",
    );
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "EXPLAIN", "{text}");
    assert!(
        lines[1]
            .starts_with("-> Inner hash join (t1.a = t2.c2)  (cost=1.7 rows=0.9) (actual time="),
        "{text}"
    );
    assert!(lines[1].ends_with(" rows=2 loops=1)"), "{text}");
    assert_eq!(
        lines[2], "    -> Table scan on t1  (cost=0.55 rows=3)",
        "{text}"
    );
    assert_eq!(lines[3], "    -> Hash", "{text}");
    assert_eq!(
        lines[4], "        -> Table scan on t2  (cost=0.55 rows=3)",
        "{text}"
    );
    let text = last(
        &mut session,
        "EXPLAIN ANALYZE SELECT a FROM t1 WHERE a > (SELECT min(c1) FROM t2)",
    );
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[1].starts_with("-> Filter: (t1.a > (select #2))  (cost=0.55 rows=1) (actual time="),
        "{text}"
    );
    assert_eq!(
        lines[2], "    -> Table scan on t1  (cost=0.55 rows=3)",
        "{text}"
    );
    assert_eq!(
        lines[3], "    -> Select #2 (subquery in condition; run only once)",
        "{text}"
    );
    assert!(
        lines[4].starts_with("        -> Aggregate: min(t2.c1)  (cost=0.85 rows=1) (actual time="),
        "{text}"
    );
    assert!(lines[4].ends_with(" rows=1 loops=1)"), "{text}");
    assert_eq!(
        lines[5], "            -> Table scan on t2  (cost=0.55 rows=3)",
        "{text}"
    );
}

fn json_of(session: &mut Session<'_>, sql: &str) -> String {
    let text = last(session, sql);
    text.strip_prefix("EXPLAIN\n")
        .and_then(|rest| rest.strip_suffix("\nSELECT 1"))
        .unwrap_or_else(|| panic!("{sql}: {text}"))
        .to_owned()
}

#[test]
fn mysql_format_json_answers_mysql_8s_query_block() {
    let store = MemoryStore::default();
    let mut session = mysql_tables(&store);
    assert_eq!(
        json_of(
            &mut session,
            "EXPLAIN FORMAT=JSON SELECT * FROM t1 WHERE a > 1"
        ),
        r#"{
  "query_block": {
    "select_id": 1,
    "cost_info": {
      "query_cost": "0.55"
    },
    "table": {
      "table_name": "t1",
      "access_type": "ALL",
      "rows_examined_per_scan": 3,
      "rows_produced_per_join": 1,
      "filtered": "33.33",
      "cost_info": {
        "read_cost": "0.45",
        "eval_cost": "0.10",
        "prefix_cost": "0.55"
      },
      "attached_condition": "(t1.a > 1)"
    }
  }
}"#
    );
    assert_eq!(
        json_of(
            &mut session,
            "EXPLAIN FORMAT = JSON SELECT * FROM t1 WHERE id = 2"
        ),
        r#"{
  "query_block": {
    "select_id": 1,
    "cost_info": {
      "query_cost": "0.35"
    },
    "table": {
      "table_name": "t1",
      "access_type": "const",
      "possible_keys": [
        "PRIMARY"
      ],
      "key": "PRIMARY",
      "used_key_parts": [
        "id"
      ],
      "key_length": "4",
      "ref": [
        "const"
      ],
      "rows_examined_per_scan": 1,
      "rows_produced_per_join": 1,
      "filtered": "100.00",
      "cost_info": {
        "read_cost": "0.25",
        "eval_cost": "0.10",
        "prefix_cost": "0.35"
      }
    }
  }
}"#
    );
    assert_eq!(
        json_of(&mut session, "EXPLAIN FORMAT=JSON SELECT 1"),
        "{\n  \"query_block\": {\n    \"select_id\": 1,\n    \"message\": \"No tables used\"\n  }\n}"
    );
}

#[test]
fn mysql_format_json_nests_joins_ordering_and_grouping() {
    let store = MemoryStore::default();
    let mut session = mysql_tables(&store);
    let json = json_of(
        &mut session,
        "EXPLAIN FORMAT=JSON SELECT t2.c2, count(*) FROM t2 JOIN t1 ON t1.id = t2.c1 GROUP BY t2.c2 ORDER BY t2.c2",
    );
    let ordering = json.find("\"ordering_operation\": {").unwrap_or(usize::MAX);
    let grouping = json.find("\"grouping_operation\": {").unwrap_or(usize::MAX);
    let nested = json.find("\"nested_loop\": [").unwrap_or(usize::MAX);
    assert!(
        ordering < grouping && grouping < nested && nested < json.len(),
        "{json}"
    );
    assert!(json.contains("\"using_filesort\": true"), "{json}");
    assert!(json.contains("\"using_temporary_table\": true"), "{json}");
    assert!(json.contains("\"access_type\": \"eq_ref\""), "{json}");
    assert!(json.contains("\"prefix_cost\": \"1.60\""), "{json}");
    let json = json_of(
        &mut session,
        "EXPLAIN FORMAT=JSON SELECT * FROM t1 JOIN t2 ON t1.a = t2.c2",
    );
    assert!(
        json.contains("\"using_join_buffer\": \"hash join\""),
        "{json}"
    );
    assert!(
        json.contains("\"attached_condition\": \"(t1.a = t2.c2)\""),
        "{json}"
    );
}

#[test]
fn mysql_explain_of_writes_marks_the_written_table_and_runs_nothing() {
    let store = MemoryStore::default();
    let mut session = mysql_tables(&store);
    assert_eq!(
        last(
            &mut session,
            "EXPLAIN FORMAT=TREE UPDATE t1 SET b = 0 WHERE id = 1"
        ),
        "EXPLAIN\n-> <not executable by iterator executor>\n\nSELECT 1"
    );
    let json = json_of(
        &mut session,
        "EXPLAIN FORMAT=JSON DELETE FROM t1 WHERE a > 1",
    );
    assert!(
        json.contains("\"delete\": true,\n      \"table_name\": \"t1\""),
        "{json}"
    );
    assert!(!json.contains("cost_info"), "{json}");
    let text = last(
        &mut session,
        "EXPLAIN FORMAT=TREE UPDATE t1 JOIN t2 ON t1.id = t2.c1 SET t1.b = 0",
    );
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[1], "-> Update t1 (buffered)", "{text}");
    assert!(lines[2].starts_with("    -> "), "{text}");
    let json = json_of(
        &mut session,
        "EXPLAIN FORMAT=JSON DELETE t1, t2 FROM t1 JOIN t2 ON t1.id = t2.c1",
    );
    assert_eq!(json.matches("\"delete\": true").count(), 2, "{json}");
    assert!(json.contains("\"query_cost\""), "{json}");
    assert!(last(&mut session, "SELECT b FROM t1 ORDER BY id").ends_with("\n10\n20\n30\nSELECT 3"));
}

#[test]
fn mysql_explain_analyze_runs_a_multi_table_update_and_delete() {
    let store = MemoryStore::default();
    let mut session = mysql_tables(&store);
    let text = last(
        &mut session,
        "EXPLAIN ANALYZE UPDATE t1 JOIN t2 ON t1.id = t2.c1 SET t1.b = 0",
    );
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[1].starts_with("-> Update t1 (buffered)  (actual time="),
        "{text}"
    );
    assert!(lines[1].ends_with(" rows=0 loops=1)"), "{text}");
    assert!(lines[2].starts_with("    -> "), "{text}");
    assert!(last(&mut session, "SELECT b FROM t1 ORDER BY id").ends_with("\n0\n0\n30\nSELECT 3"));
    let text = last(
        &mut session,
        "EXPLAIN ANALYZE DELETE t1 FROM t1 JOIN t2 ON t1.id = t2.c1 WHERE t2.c2 = 2",
    );
    assert!(
        text.lines()
            .nth(1)
            .is_some_and(|line| line.starts_with("-> Delete from t1 (buffered)  (actual time=")),
        "{text}"
    );
    assert!(last(&mut session, "SELECT count(*) FROM t1").ends_with("\n2\nSELECT 1"));
}

#[test]
fn mysql_explain_and_explain_analyze_accept_table_statements() {
    let store = MemoryStore::default();
    let mut session = mysql_tables(&store);
    assert_eq!(
        last(
            &mut session,
            "EXPLAIN FORMAT=TREE TABLE t1 ORDER BY b LIMIT 2"
        ),
        last(
            &mut session,
            "EXPLAIN FORMAT=TREE SELECT * FROM t1 ORDER BY b LIMIT 2"
        )
    );
    let text = last(&mut session, "EXPLAIN ANALYZE TABLE t1");
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[1].starts_with("-> Table scan on t1  (cost=0.55 rows=3) (actual time="),
        "{text}"
    );
    assert!(lines[1].ends_with(" rows=3 loops=1)"), "{text}");
    assert!(
        last(&mut session, "EXPLAIN TABLE t1").contains("|SIMPLE|t1|NULL|ALL|"),
        "EXPLAIN TABLE t1"
    );
    let json = json_of(&mut session, "EXPLAIN FORMAT=JSON TABLE t1");
    assert!(json.contains("\"table_name\": \"t1\""), "{json}");
}

#[test]
fn mysql_refuses_explain_analyze_of_single_table_writes_and_other_formats() {
    let store = MemoryStore::default();
    let mut session = mysql_tables(&store);
    for sql in [
        "EXPLAIN ANALYZE DELETE FROM t1 WHERE id = 1",
        "EXPLAIN ANALYZE UPDATE t1 SET b = 0",
    ] {
        match run(&mut session, sql) {
            Err(error) => {
                assert_eq!(error.vendor_code(), Some(1235), "{sql}: {error}");
                assert!(
                    error
                        .message()
                        .contains("doesn't yet support 'EXPLAIN ANALYZE for this statement'"),
                    "{sql}: {error}"
                );
            }
            Ok(outputs) => panic!("{sql}: {outputs:?}"),
        }
    }
    for sql in [
        "EXPLAIN ANALYZE FORMAT=JSON SELECT * FROM t1",
        "EXPLAIN ANALYZE FORMAT=TRADITIONAL SELECT * FROM t1",
        "EXPLAIN FORMAT=XML SELECT * FROM t1",
    ] {
        assert!(run(&mut session, sql).is_err(), "{sql}");
    }
    assert!(last(&mut session, "SELECT count(*) FROM t1").ends_with("\n3\nSELECT 1"));
    assert!(
        last(
            &mut session,
            "EXPLAIN FORMAT=TRADITIONAL SELECT * FROM t1 WHERE id = 2"
        )
        .contains("|const|PRIMARY|PRIMARY|")
    );
}

#[test]
fn postgresql_explains_a_table_statement_as_its_select() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    assert_eq!(
        plan(&mut session, "EXPLAIN TABLE onek"),
        ["Seq Scan on onek", "EXPLAIN"]
    );
}

#[test]
fn update_and_delete_show_the_subplans_of_their_conditions_and_assignments() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN DELETE FROM tenk1 WHERE hundred IN (SELECT ten FROM onek)"
        )[..4],
        [
            "Delete on tenk1",
            "  ->  Seq Scan on tenk1",
            "        Filter: (hashed SubPlan 1)",
            "        SubPlan 1",
        ]
    );
    let update = plan(
        &mut session,
        "EXPLAIN UPDATE tenk1 t SET ten = 1 WHERE t.ten = 2",
    );
    assert_eq!(update[0], "Update on tenk1 t");
    assert!(
        update[1].starts_with("  ->  ") && update[1].ends_with("on tenk1 t"),
        "{update:?}"
    );
    assert!(plan(&mut session, "EXPLAIN SELECT * FROM tenk1")[0].starts_with("Seq Scan"));
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN INSERT INTO onek (unique1) VALUES (1)"
        ),
        ["Insert on onek", "  ->  Result", "EXPLAIN"]
    );
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN INSERT INTO onek (unique1) VALUES (1), (2)"
        ),
        [
            "Insert on onek",
            "  ->  Values Scan on \"*VALUES*\"",
            "EXPLAIN"
        ]
    );
    assert_eq!(
        plan(&mut session, "EXPLAIN INSERT INTO onek SELECT * FROM onek"),
        ["Insert on onek", "  ->  Seq Scan on onek", "EXPLAIN"]
    );
    let joined = plan(
        &mut session,
        "EXPLAIN UPDATE tenk1 t SET ten = o.ten FROM onek o WHERE o.unique1 = t.unique1",
    );
    assert_eq!(joined[0], "Update on tenk1 t");
    assert!(joined[1].starts_with("  ->  "), "{joined:?}");
    assert!(
        joined.iter().any(|line| line.contains("on onek o")),
        "{joined:?}"
    );
    let deleted = plan(
        &mut session,
        "EXPLAIN DELETE FROM tenk1 t USING onek o WHERE o.unique1 = t.unique1",
    );
    assert_eq!(deleted[0], "Delete on tenk1 t");
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN UPDATE tenk1 t SET ten = (SELECT max(o.ten) FROM onek o WHERE o.four = t.four) WHERE t.unique1 < 10"
        )
        .iter()
        .filter(|line| line.trim_start().starts_with("SubPlan"))
        .count(),
        1
    );
}

#[test]
fn mysql_tabular_explain_lists_subqueries_as_their_own_selects() {
    let store = MemoryStore::default();
    let mut session = mysql_tables(&store);
    let text = last(
        &mut session,
        "EXPLAIN SELECT a FROM t1 WHERE a IN (SELECT c2 FROM t2) AND b > (SELECT min(c1) FROM t2 WHERE t2.c2 = t1.a)",
    );
    let lines: Vec<&str> = text.lines().skip(1).collect();
    assert!(lines[0].starts_with("1|PRIMARY|t1|"), "{text}");
    assert!(
        lines.iter().any(|line| line.contains("|SUBQUERY|t2|")),
        "{text}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("|DEPENDENT SUBQUERY|t2|")),
        "{text}"
    );
    assert!(
        last(&mut session, "EXPLAIN SELECT a FROM t1").contains("|SIMPLE|t1|"),
        "a query without subqueries stays SIMPLE"
    );
}

#[test]
fn a_key_compared_with_an_initplan_is_shown_read_by_the_key() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    let lines = plan(
        &mut session,
        "EXPLAIN SELECT ten FROM tenk1 t WHERE t.unique1 = (SELECT max(o.unique1) FROM onek o)",
    );
    assert_eq!(lines[0], "Index Scan using tenk1_pkey on tenk1 t");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("InitPlan 1 (returns $0)")),
        "{lines:?}"
    );
    assert_eq!(
        last(
            &mut session,
            "SELECT ten FROM tenk1 t WHERE t.unique1 = (SELECT max(o.unique1) FROM onek o)"
        ),
        "ten\n2\nSELECT 1"
    );
}

#[test]
fn explain_analyze_counts_each_join_steps_rows_and_loops() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    let lines = plan(
        &mut session,
        "EXPLAIN ANALYZE SELECT t.unique1 FROM tenk1 t JOIN onek o ON o.unique1 = t.four",
    );
    let join = lines
        .iter()
        .position(|line| line.starts_with("Nested Loop") || line.starts_with("Hash Join"))
        .unwrap();
    assert!(lines[join].contains("(actual time="), "{lines:?}");
    assert_eq!(
        actual(&lines[join]).map(|(rows, _)| rows),
        Some(3),
        "{lines:?}"
    );
    let outer = lines
        .iter()
        .find(|line| line.contains("Seq Scan on tenk1 t"))
        .unwrap();
    assert_eq!(actual(outer), Some((3, 1)), "{lines:?}");
    if let Some(inner) = lines
        .iter()
        .find(|line| line.contains("Index Scan using onek_pkey on onek o"))
    {
        assert_eq!(actual(inner), Some((1, 3)), "{lines:?}");
    }
}

#[test]
fn explain_costs_prints_postgresqls_estimates_in_every_format() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    last(
        &mut session,
        "CREATE TABLE costed (id integer PRIMARY KEY, amount bigint)",
    );
    last(
        &mut session,
        "INSERT INTO costed SELECT n, n * 10 FROM generate_series(1, 20) AS n",
    );
    let plan = last(&mut session, "EXPLAIN (COSTS) SELECT * FROM costed");
    assert!(
        plan.contains("Seq Scan on costed  (cost=0.00..2.25 rows=20 width=12)"),
        "{plan}"
    );
    let plain = last(&mut session, "EXPLAIN SELECT * FROM costed");
    assert!(!plain.contains("cost="), "{plain}");
    let json = last(
        &mut session,
        "EXPLAIN (COSTS, FORMAT JSON) SELECT * FROM costed",
    );
    assert!(
        json.contains("\"Total Cost\": 2.25") && json.contains("\"Plan Rows\": 20"),
        "{json}"
    );
}

#[test]
fn explain_analyze_times_the_sort_and_join_inside_a_subplan() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    let sorted = last(
        &mut session,
        "EXPLAIN ANALYZE SELECT (SELECT unique1 FROM tenk1 ORDER BY hundred DESC LIMIT 1) AS top",
    );
    let sort_line = sorted
        .lines()
        .find(|line| line.trim_start().starts_with("->  Sort"))
        .unwrap_or_default();
    assert!(
        sort_line.contains("(actual time=") && sort_line.contains("rows=1 loops=1"),
        "{sorted}"
    );
    let joined = last(
        &mut session,
        "EXPLAIN ANALYZE SELECT (SELECT count(*) FROM tenk1 t JOIN onek o ON o.ten = t.ten) AS pairs",
    );
    let join_line = joined
        .lines()
        .find(|line| line.contains("Nested Loop") || line.contains("Hash Join"))
        .unwrap_or_default();
    assert!(join_line.contains("(actual time="), "{joined}");
}

#[test]
fn explain_shows_derived_tables_with_tables_and_set_operations() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN SELECT * FROM (SELECT ten FROM tenk1 ORDER BY ten) AS d"
        ),
        [
            "Subquery Scan on d",
            "  ->  Sort",
            "        ->  Seq Scan on tenk1",
            "EXPLAIN"
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN WITH w AS (SELECT four FROM tenk1) SELECT * FROM w"
        ),
        [
            "CTE Scan on w",
            "  CTE w",
            "    ->  Seq Scan on tenk1",
            "EXPLAIN"
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN SELECT ten FROM tenk1 UNION SELECT ten FROM onek"
        ),
        [
            "HashAggregate",
            "  ->  Append",
            "        ->  Seq Scan on tenk1",
            "        ->  Seq Scan on onek",
            "EXPLAIN"
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN SELECT ten FROM tenk1 INTERSECT SELECT ten FROM onek"
        ),
        [
            "HashSetOp Intersect",
            "  ->  Append",
            "        ->  Subquery Scan on \"*SELECT* 1\"",
            "              ->  Seq Scan on tenk1",
            "        ->  Subquery Scan on \"*SELECT* 2\"",
            "              ->  Seq Scan on onek",
            "EXPLAIN",
        ]
    );
}

#[test]
fn explain_shows_recursive_with_tables_and_subqueries_beside_derived_tables() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 3) SELECT * FROM n",
        ),
        [
            "CTE Scan on n",
            "  CTE n",
            "    ->  Recursive Union",
            "          ->  Result",
            "          ->  WorkTable Scan on n",
            "EXPLAIN"
        ]
    );
    let with_subquery = plan(
        &mut session,
        "EXPLAIN SELECT * FROM (SELECT ten FROM tenk1) AS d WHERE d.ten IN (SELECT ten FROM onek)",
    );
    assert_eq!(
        with_subquery.first().map(String::as_str),
        Some("Subquery Scan on d"),
        "{with_subquery:?}"
    );
    assert!(
        with_subquery.iter().any(|line| line.contains("SubPlan")),
        "{with_subquery:?}"
    );
}

#[test]
fn explain_insert_shows_the_query_it_reads_and_how_it_settles_conflicts() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN INSERT INTO onek SELECT ten, ten, four FROM tenk1 ORDER BY ten"
        ),
        [
            "Insert on onek",
            "  ->  Sort",
            "        ->  Seq Scan on tenk1",
            "EXPLAIN"
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN INSERT INTO onek WITH w AS (SELECT * FROM onek) SELECT * FROM w"
        ),
        [
            "Insert on onek",
            "  ->  CTE Scan on w",
            "        CTE w",
            "          ->  Seq Scan on onek",
            "EXPLAIN",
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN INSERT INTO onek SELECT * FROM onek UNION ALL SELECT * FROM onek"
        ),
        [
            "Insert on onek",
            "  ->  Append",
            "        ->  Seq Scan on onek",
            "        ->  Seq Scan on onek",
            "EXPLAIN",
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN INSERT INTO onek VALUES (1, 1, 1) ON CONFLICT DO NOTHING"
        ),
        [
            "Insert on onek",
            "  Conflict Resolution: NOTHING",
            "  ->  Result",
            "EXPLAIN"
        ]
    );
    let upsert = plan(
        &mut session,
        "EXPLAIN INSERT INTO onek VALUES (1, 1, 1) ON CONFLICT (unique1) DO UPDATE SET ten = 2 WHERE onek.four = 1",
    );
    assert_eq!(
        upsert[..3],
        [
            "Insert on onek",
            "  Conflict Resolution: UPDATE",
            "  Conflict Arbiter Indexes: onek_pkey"
        ]
    );
    assert!(upsert[3].starts_with("  Conflict Filter: ("), "{upsert:?}");
    assert_eq!(upsert[4], "  ->  Result");
    assert_eq!(
        last(&mut session, "SELECT count(*) FROM onek"),
        "count\n2\nSELECT 1"
    );
}

#[test]
fn explain_of_a_write_refuses_what_the_statement_itself_refuses() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    for (sql, state) in [
        ("EXPLAIN INSERT INTO onek (nothing) VALUES (1)", "42703"),
        ("EXPLAIN UPDATE onek SET nothing = 1", "42703"),
        ("EXPLAIN UPDATE onek SET ten = nothing", "42703"),
        ("EXPLAIN DELETE FROM nowhere", "42P01"),
        ("EXPLAIN CREATE TABLE made (a integer)", "0A000"),
        ("EXPLAIN EXECUTE unknown", "26000"),
    ] {
        let error = run(&mut session, sql).unwrap_err();
        assert_eq!(error.state().code(), state, "{sql}: {error}");
    }
}

#[test]
fn explain_lists_every_partition_and_inheriting_table_a_write_reaches() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    for sql in [
        "CREATE TABLE parts (k integer, v integer) PARTITION BY RANGE (k)",
        "CREATE TABLE parts_low PARTITION OF parts FOR VALUES FROM (0) TO (10)",
        "CREATE TABLE parts_high PARTITION OF parts FOR VALUES FROM (10) TO (20)",
        "CREATE TABLE animals (legs integer)",
        "CREATE TABLE birds (wings integer) INHERITS (animals)",
    ] {
        last(&mut session, sql);
    }
    assert_eq!(
        plan(&mut session, "EXPLAIN DELETE FROM parts"),
        [
            "Delete on parts",
            "  Delete on parts_low parts_1",
            "  Delete on parts_high parts_2",
            "  ->  Append",
            "        ->  Seq Scan on parts_low parts_1",
            "        ->  Seq Scan on parts_high parts_2",
            "EXPLAIN",
        ]
    );
    let pruned = plan(
        &mut session,
        "EXPLAIN UPDATE parts p SET v = 1 WHERE k = 12",
    );
    assert_eq!(
        pruned[..3],
        [
            "Update on parts p",
            "  Update on parts_high p_1",
            "  ->  Seq Scan on parts_high p_1"
        ]
    );
    let animals = plan(&mut session, "EXPLAIN UPDATE animals SET legs = 2");
    assert_eq!(
        animals[..3],
        [
            "Update on animals",
            "  Update on animals animals_1",
            "  Update on birds animals_2"
        ]
    );
    assert_eq!(
        plan(&mut session, "EXPLAIN DELETE FROM ONLY animals"),
        ["Delete on animals", "  ->  Seq Scan on animals", "EXPLAIN"]
    );
}

#[test]
fn explain_shows_a_write_to_a_view_on_its_table_or_over_the_rows_its_triggers_get() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    for sql in [
        "CREATE VIEW small AS SELECT unique1, ten FROM tenk1 WHERE ten < 3",
        "CREATE VIEW per_four AS SELECT four, count(*) AS n FROM tenk1 GROUP BY four",
        "CREATE TABLE changes (note text)",
        "CREATE FUNCTION note_change() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
           INSERT INTO changes VALUES (TG_OP || ' ' || OLD.four); \
           IF TG_OP = 'DELETE' THEN RETURN OLD; END IF; RETURN NEW; END $$",
        "CREATE TRIGGER changed INSTEAD OF UPDATE OR DELETE ON per_four FOR EACH ROW EXECUTE FUNCTION note_change()",
    ] {
        last(&mut session, sql);
    }
    for sql in [
        "EXPLAIN UPDATE small SET ten = 1",
        "EXPLAIN DELETE FROM small",
        "EXPLAIN INSERT INTO small VALUES (9, 1)",
    ] {
        let lines = plan(&mut session, sql);
        assert!(lines[0].contains(" on tenk1"), "{sql}: {lines:?}");
    }
    for (sql, line) in [
        (
            "EXPLAIN UPDATE per_four SET n = 5 WHERE four = 1",
            "Update on per_four",
        ),
        ("EXPLAIN DELETE FROM per_four", "Delete on per_four"),
    ] {
        let lines = plan(&mut session, sql);
        assert_eq!(
            lines[..2],
            [line, "  ->  Subquery Scan on per_four"],
            "{sql}"
        );
        assert!(
            lines.iter().any(|line| line.contains("Seq Scan on tenk1")),
            "{lines:?}"
        );
    }
    assert_eq!(
        last(&mut session, "SELECT count(*) FROM changes"),
        "count\n0\nSELECT 1"
    );
    assert_eq!(
        last(&mut session, "UPDATE per_four SET n = 5 WHERE four = 1"),
        "UPDATE 1"
    );
    assert_eq!(last(&mut session, "DELETE FROM per_four"), "DELETE 2");
    assert_eq!(
        last(&mut session, "SELECT note FROM changes ORDER BY note"),
        "note\nDELETE 1\nDELETE 2\nUPDATE 1\nSELECT 3"
    );
}

#[test]
fn explain_merge_joins_the_source_with_the_target() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    let merge = "MERGE INTO tenk1 t USING onek o ON t.unique1 = o.unique1 \
                 WHEN MATCHED THEN UPDATE SET ten = o.ten \
                 WHEN NOT MATCHED THEN INSERT VALUES (o.unique1, o.ten, o.four, 0)";
    let lines = plan(&mut session, &format!("EXPLAIN {merge}"));
    assert_eq!(lines[0], "Merge on tenk1 t");
    assert!(
        lines[1].contains("Join") || lines[1].contains("Nested Loop"),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("on onek o")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("on tenk1 t")),
        "{lines:?}"
    );
    let json = last(&mut session, &format!("EXPLAIN (FORMAT JSON) {merge}"));
    assert!(
        json.contains("ModifyTable") && json.contains("\"Merge\""),
        "{json}"
    );
    assert_eq!(
        last(&mut session, "SELECT ten FROM tenk1 WHERE unique1 = 1"),
        "ten\n1\nSELECT 1"
    );
}

#[test]
fn explain_shows_the_statements_of_a_with_that_changes_rows() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    assert_eq!(
        plan(
            &mut session,
            "EXPLAIN WITH added AS (INSERT INTO onek VALUES (9, 9, 9) RETURNING unique1) SELECT * FROM added"
        ),
        [
            "CTE Scan on added",
            "  CTE added",
            "    ->  Insert on onek",
            "          ->  Result",
            "EXPLAIN",
        ]
    );
    let moved = plan(
        &mut session,
        "EXPLAIN WITH gone AS (DELETE FROM onek RETURNING *) INSERT INTO tenk1 SELECT unique1 + 100, ten, four, 0 FROM gone",
    );
    assert_eq!(
        moved,
        [
            "Insert on tenk1",
            "  CTE gone",
            "    ->  Delete on onek",
            "          ->  Seq Scan on onek",
            "  ->  CTE Scan on gone",
            "EXPLAIN",
        ]
    );
    let within = plan(
        &mut session,
        "EXPLAIN WITH gone AS (DELETE FROM onek RETURNING ten) DELETE FROM tenk1 WHERE ten IN (SELECT ten FROM gone)",
    );
    assert!(
        within
            .iter()
            .any(|line| line.ends_with("->  CTE Scan on gone")),
        "{within:?}"
    );
    assert_eq!(
        last(&mut session, "SELECT count(*) FROM onek"),
        "count\n2\nSELECT 1"
    );
}

#[test]
fn explain_plans_what_execute_declare_and_create_table_as_would_run() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    last(
        &mut session,
        "PREPARE gone (integer) AS DELETE FROM tenk1 WHERE hundred = $1",
    );
    last(&mut session, "PREPARE every_row AS SELECT * FROM onek");
    assert_eq!(
        plan(&mut session, "EXPLAIN EXECUTE gone(10)")[..2],
        ["Delete on tenk1", "  ->  Seq Scan on tenk1"]
    );
    for sql in [
        "EXPLAIN EXECUTE every_row",
        "EXPLAIN DECLARE c CURSOR FOR SELECT * FROM onek",
        "EXPLAIN CREATE TABLE copied AS SELECT * FROM onek",
        "EXPLAIN CREATE TABLE copied AS EXECUTE every_row",
    ] {
        assert_eq!(
            plan(&mut session, sql),
            ["Seq Scan on onek", "EXPLAIN"],
            "{sql}"
        );
    }
    assert!(run(&mut session, "SELECT * FROM copied").is_err());
    assert_eq!(
        last(&mut session, "SELECT count(*) FROM tenk1"),
        "count\n3\nSELECT 1"
    );
}

#[test]
fn explain_shows_the_rows_functions_values_and_catalogs_make() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    for (sql, line) in [
        ("EXPLAIN VALUES (1), (2)", "Values Scan on \"*VALUES*\""),
        (
            "EXPLAIN SELECT * FROM (VALUES (1), (2)) AS v(a)",
            "Values Scan on \"*VALUES*\"",
        ),
        (
            "EXPLAIN SELECT * FROM generate_series(1, 3) AS g",
            "Function Scan on generate_series g",
        ),
        (
            "EXPLAIN SELECT relname FROM pg_class c",
            "Seq Scan on pg_class c",
        ),
    ] {
        let lines = plan(&mut session, sql);
        assert!(
            lines.iter().any(|shown| shown.ends_with(line)),
            "{sql}: {lines:?}"
        );
    }
}

#[test]
fn explain_plans_subqueries_with_their_own_with_tables_and_set_operations() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    let lines = plan(
        &mut session,
        "EXPLAIN SELECT * FROM tenk1 WHERE ten IN (SELECT ten FROM onek UNION ALL SELECT four FROM onek)",
    );
    assert_eq!(lines[0], "Seq Scan on tenk1");
    assert!(
        lines.iter().any(|line| line.ends_with("->  Append")),
        "{lines:?}"
    );
    for (sql, wanted) in [
        (
            "EXPLAIN SELECT * FROM tenk1 t WHERE EXISTS (SELECT 1 FROM onek o WHERE o.ten = t.ten LIMIT 1)",
            "SubPlan 1",
        ),
        (
            "EXPLAIN SELECT (SELECT max(d.four) FROM (SELECT four FROM onek o WHERE o.ten = t.ten) d) FROM tenk1 t",
            "SubPlan 1",
        ),
        (
            "EXPLAIN SELECT * FROM tenk1 t WHERE ten IN (SELECT ten FROM onek WHERE four = t.four UNION ALL SELECT 1)",
            "->  Append",
        ),
        (
            "EXPLAIN WITH few AS (SELECT ten FROM onek) SELECT * FROM tenk1 WHERE ten IN (SELECT ten FROM few)",
            "CTE Scan on few",
        ),
    ] {
        let lines = plan(&mut session, sql);
        assert!(
            lines.iter().any(|line| line.ends_with(wanted)),
            "{sql}: {lines:?}"
        );
    }
}

#[test]
fn explain_analyze_runs_the_write_and_costs_give_the_write_no_rows() {
    let store = MemoryStore::default();
    let mut session = postgresql_tables(&store);
    let quiet = plan(
        &mut session,
        "EXPLAIN ANALYZE INSERT INTO onek VALUES (7, 7, 7)",
    );
    assert!(
        quiet[0].starts_with("Insert on onek (actual time=") && quiet[0].contains(" rows=0 "),
        "{quiet:?}"
    );
    let returning = plan(
        &mut session,
        "EXPLAIN ANALYZE UPDATE onek SET ten = 0 RETURNING unique1",
    );
    assert!(returning[0].contains(" rows=3 "), "{returning:?}");
    assert_eq!(
        last(&mut session, "SELECT count(*) FROM onek WHERE ten = 0"),
        "count\n3\nSELECT 1"
    );
    let costs = plan(&mut session, "EXPLAIN (COSTS ON) DELETE FROM tenk1");
    assert!(
        costs[0].contains("(cost=") && costs[0].ends_with("rows=0 width=0)"),
        "{costs:?}"
    );
    assert!(costs[1].contains("rows=3 "), "{costs:?}");
}
