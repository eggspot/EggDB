use crate::memory_store::MemoryStore;
use crate::tests::render;
use crate::{Session, SqlError};

fn run(session: &mut Session<'_>, sql: &str) -> Result<String, SqlError> {
    let mut outputs = Vec::new();
    session.execute(sql, &mut |result| outputs.push(render(&result)))?;
    Ok(outputs.pop().unwrap_or_default())
}

fn answer(session: &mut Session<'_>, sql: &str) -> String {
    match run(session, sql) {
        Ok(output) => output,
        Err(error) => panic!("{sql}: {error}"),
    }
}

fn refused(session: &mut Session<'_>, sql: &str) -> String {
    match run(session, sql) {
        Ok(output) => panic!("{sql} succeeded: {output}"),
        Err(error) => error.state().code().to_owned(),
    }
}

fn holds(session: &mut Session<'_>, condition: &str) {
    let answer = answer(session, &format!("SELECT CASE WHEN {condition} THEN 'yes' ELSE 'no' END"));
    assert!(answer.contains("yes"), "{condition}: {answer}");
}

fn stock_is(session: &mut Session<'_>, expected: &str) {
    holds(
        session,
        &format!("(SELECT string_agg(id || ':' || held, ' ' ORDER BY id) FROM stock) = '{expected}'"),
    );
}

fn with_stock(session: &mut Session<'_>) {
    answer(session, "CREATE TABLE stock (id integer PRIMARY KEY, held integer DEFAULT 9, note text)");
    answer(session, "INSERT INTO stock VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c'), (4, 40, 'd')");
    answer(session, "CREATE TABLE delivery (id integer, amount integer)");
    answer(session, "INSERT INTO delivery VALUES (1, 5), (2, -20), (3, 0), (7, 70), (8, -8), (9, 90)");
}

#[test]
fn the_first_clause_of_each_kind_that_holds_acts() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    let tag = answer(
        &mut session,
        "MERGE INTO stock s USING delivery d ON s.id = d.id \
         WHEN MATCHED AND d.amount = 0 THEN DO NOTHING \
         WHEN MATCHED AND s.held + d.amount <= 0 THEN DELETE \
         WHEN MATCHED AND d.amount > 100 THEN UPDATE SET note = 'big' \
         WHEN MATCHED THEN UPDATE SET (held, note) = (s.held + d.amount, DEFAULT) \
         WHEN NOT MATCHED AND d.amount < 0 THEN DO NOTHING \
         WHEN NOT MATCHED AND d.id = 9 THEN INSERT (id) VALUES (d.id) \
         WHEN NOT MATCHED THEN INSERT VALUES (d.id, d.amount) \
         WHEN NOT MATCHED BY SOURCE AND s.id = 4 THEN UPDATE SET held = DEFAULT \
         WHEN NOT MATCHED BY SOURCE THEN DELETE",
    );
    assert!(tag.contains("MERGE 5"), "{tag}");
    stock_is(&mut session, "1:15 3:30 4:9 7:70 9:9");
    holds(&mut session, "(SELECT note IS NULL FROM stock WHERE id = 1)");
}

#[test]
fn returning_gives_the_source_the_target_and_the_action() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    let returned = answer(
        &mut session,
        "MERGE INTO stock s USING (SELECT * FROM delivery WHERE id IN (1, 2, 7)) d ON s.id = d.id \
         WHEN MATCHED AND d.id = 2 THEN DELETE \
         WHEN MATCHED THEN UPDATE SET held = 11 \
         WHEN NOT MATCHED THEN INSERT (id, held) VALUES (d.id, 77) \
         RETURNING merge_action(), s.id, held, amount, lower(merge_action()) || '!' AS shout",
    );
    for expected in ["merge_action", "UPDATE", "DELETE", "INSERT", "11", "77", "-20", "delete!"] {
        assert!(returned.contains(expected), "{expected}: {returned}");
    }
    assert_eq!(refused(&mut session, "SELECT merge_action()"), "42601");
}

#[test]
fn clauses_may_hold_subqueries_that_see_the_rows_from_before() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    answer(
        &mut session,
        "MERGE INTO stock s USING delivery d ON s.id = d.id AND EXISTS (SELECT 1 FROM stock o WHERE o.id = d.id) \
         WHEN MATCHED AND d.amount > (SELECT min(amount) FROM delivery) THEN \
           UPDATE SET held = (SELECT sum(held) FROM stock WHERE id <= s.id) \
         WHEN NOT MATCHED AND d.id = 7 THEN INSERT VALUES (d.id, (SELECT max(held) FROM stock))",
    );
    stock_is(&mut session, "1:10 2:20 3:60 4:40 7:40");
    answer(
        &mut session,
        "MERGE INTO stock s USING delivery d ON s.id = d.id \
         WHEN MATCHED THEN UPDATE SET (held, note) = (SELECT x.amount, 'n' || x.id FROM delivery x WHERE x.id = s.id)",
    );
    stock_is(&mut session, "1:5 2:-20 3:0 4:40 7:70");
    holds(&mut session, "(SELECT note FROM stock WHERE id = 3) = 'n3'");
}

#[test]
fn a_row_is_changed_once_and_mistakes_are_refused() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    answer(&mut session, "INSERT INTO delivery VALUES (1, 6)");
    assert_eq!(
        refused(&mut session, "MERGE INTO stock s USING delivery d ON s.id = d.id WHEN MATCHED THEN UPDATE SET held = 0"),
        "21000"
    );
    answer(
        &mut session,
        "MERGE INTO stock s USING delivery d ON s.id = d.id WHEN MATCHED AND d.amount = 6 THEN UPDATE SET id = 100",
    );
    stock_is(&mut session, "2:20 3:30 4:40 100:10");
    for (statement, state) in [
        ("MERGE INTO stock s USING delivery d ON s.id = d.id WHEN MATCHED THEN DELETE WHEN MATCHED THEN DO NOTHING", "42601"),
        ("MERGE INTO stock s USING delivery s ON true WHEN MATCHED THEN DELETE", "42712"),
        ("MERGE INTO stock s USING delivery d ON s.id = d.id WHEN NOT MATCHED THEN INSERT (id, held) VALUES (d.id)", "42601"),
        ("MERGE INTO stock s USING delivery d ON s.id = d.id WHEN NOT MATCHED THEN INSERT (id, id) VALUES (1, 2)", "42701"),
        ("MERGE INTO stock s USING delivery d ON s.id = d.id", "42601"),
    ] {
        assert_eq!(refused(&mut session, statement), state, "{statement}");
    }
}

#[test]
fn partitioned_and_inherited_targets_are_merged_whole() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE stock (id integer, held integer) PARTITION BY RANGE (id)");
    answer(&mut session, "CREATE TABLE stock_low PARTITION OF stock FOR VALUES FROM (0) TO (10)");
    answer(&mut session, "CREATE TABLE stock_high (held integer, id integer)");
    answer(&mut session, "ALTER TABLE stock ATTACH PARTITION stock_high FOR VALUES FROM (10) TO (100)");
    answer(&mut session, "INSERT INTO stock VALUES (1, 1), (2, 2), (11, 11), (12, 12)");
    let tag = answer(
        &mut session,
        "MERGE INTO stock s USING (VALUES (1, 15), (11, 5), (12, 12), (50, 50)) AS d(id, target) ON s.id = d.id \
         WHEN MATCHED AND d.id = 12 THEN DELETE \
         WHEN MATCHED THEN UPDATE SET id = d.target \
         WHEN NOT MATCHED THEN INSERT VALUES (d.id, d.target)",
    );
    assert!(tag.contains("MERGE 4"), "{tag}");
    stock_is(&mut session, "2:2 5:11 15:1 50:50");
    holds(&mut session, "(SELECT count(*) FROM stock_low) = 2");
    answer(&mut session, "CREATE TABLE base (id integer, held integer)");
    answer(&mut session, "CREATE TABLE child (extra text) INHERITS (base)");
    answer(&mut session, "INSERT INTO base VALUES (1, 1)");
    answer(&mut session, "INSERT INTO child VALUES (2, 2, 'kept')");
    answer(
        &mut session,
        "MERGE INTO base b USING (VALUES (1), (2)) AS d(id) ON b.id = d.id WHEN MATCHED THEN UPDATE SET held = b.held + 5",
    );
    holds(&mut session, "(SELECT held || extra FROM child) = '7kept'");
    answer(
        &mut session,
        "MERGE INTO ONLY base b USING (VALUES (1), (2)) AS d(id) ON b.id = d.id WHEN MATCHED THEN DELETE",
    );
    holds(&mut session, "(SELECT count(*) FROM base) = 1");
}

#[test]
fn a_merge_fires_the_triggers_of_each_action_once() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    answer(&mut session, "CREATE TABLE seen (what text)");
    answer(
        &mut session,
        "CREATE FUNCTION note_it() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
           INSERT INTO seen VALUES (TG_LEVEL || ' ' || TG_OP); RETURN NULL; END $$",
    );
    answer(&mut session, "CREATE TRIGGER r AFTER INSERT OR UPDATE OR DELETE ON stock FOR EACH ROW EXECUTE FUNCTION note_it()");
    answer(&mut session, "CREATE TRIGGER s AFTER INSERT OR UPDATE OR DELETE ON stock FOR EACH STATEMENT EXECUTE FUNCTION note_it()");
    answer(
        &mut session,
        "MERGE INTO stock s USING delivery d ON s.id = d.id \
         WHEN MATCHED AND d.id = 1 THEN UPDATE SET held = 1 \
         WHEN MATCHED AND d.id = 2 THEN UPDATE SET note = 'x' \
         WHEN MATCHED THEN DELETE \
         WHEN NOT MATCHED AND d.id = 7 THEN INSERT (id) VALUES (7) \
         WHEN NOT MATCHED THEN INSERT (id, note) VALUES (d.id, 'new')",
    );
    for (what, times) in [
        ("ROW UPDATE", 2),
        ("ROW DELETE", 1),
        ("ROW INSERT", 3),
        ("STATEMENT UPDATE", 1),
        ("STATEMENT DELETE", 1),
        ("STATEMENT INSERT", 1),
    ] {
        holds(&mut session, &format!("(SELECT count(*) FROM seen WHERE what = '{what}') = {times}"));
    }
}

#[test]
fn a_merge_follows_row_security() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE notes (id integer PRIMARY KEY, owner text, body text)");
    answer(&mut session, "INSERT INTO notes VALUES (1, 'ann', 'a'), (2, 'bob', 'b'), (3, 'ann', 'locked')");
    answer(&mut session, "CREATE ROLE ann");
    answer(&mut session, "GRANT SELECT, INSERT, UPDATE, DELETE ON notes TO ann");
    answer(&mut session, "ALTER TABLE notes ENABLE ROW LEVEL SECURITY");
    answer(&mut session, "CREATE POLICY sees ON notes FOR SELECT USING (owner = current_user)");
    answer(&mut session, "CREATE POLICY edits ON notes FOR UPDATE USING (body <> 'locked') WITH CHECK (owner = current_user)");
    answer(&mut session, "CREATE POLICY adds ON notes FOR INSERT WITH CHECK (owner = current_user)");
    answer(&mut session, "SET ROLE ann");
    answer(
        &mut session,
        "MERGE INTO notes n USING (VALUES (1, 'new'), (4, 'four')) AS d(id, body) ON n.id = d.id \
         WHEN MATCHED THEN UPDATE SET body = d.body WHEN NOT MATCHED THEN INSERT VALUES (d.id, 'ann', d.body)",
    );
    for statement in [
        "MERGE INTO notes n USING (VALUES (3)) AS d(id) ON n.id = d.id WHEN MATCHED THEN UPDATE SET body = 'x'",
        "MERGE INTO notes n USING (VALUES (1)) AS d(id) ON n.id = d.id WHEN MATCHED THEN UPDATE SET owner = 'bob'",
        "MERGE INTO notes n USING (VALUES (1)) AS d(id) ON n.id = d.id WHEN MATCHED THEN DELETE",
        "MERGE INTO notes n USING (VALUES (9)) AS d(id) ON n.id = d.id WHEN NOT MATCHED THEN INSERT VALUES (9, 'bob', 'x')",
    ] {
        assert_eq!(refused(&mut session, statement), "42501", "{statement}");
    }
    let tag = answer(
        &mut session,
        "MERGE INTO notes n USING (VALUES (2)) AS d(id) ON n.id = d.id WHEN MATCHED THEN UPDATE SET body = 'taken'",
    );
    assert!(tag.contains("MERGE 0"), "{tag}");
    answer(&mut session, "RESET ROLE");
    holds(&mut session, "(SELECT string_agg(body, ',' ORDER BY id) FROM notes) = 'new,b,locked,four'");
}

#[test]
fn returning_names_the_old_and_the_new_row_and_runs_subqueries_on_the_rows_from_before() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    assert_eq!(
        answer(
            &mut session,
            "MERGE INTO stock s USING delivery d ON s.id = d.id \
             WHEN MATCHED AND d.amount = 0 THEN DELETE \
             WHEN MATCHED AND d.id = 1 THEN UPDATE SET held = s.held + d.amount \
             WHEN NOT MATCHED AND d.id = 7 THEN INSERT (id, held) VALUES (id, amount) \
             RETURNING d.id, old.held AS was, new.held AS now, (SELECT sum(held) FROM stock) AS before, \
               (SELECT count(*) FROM delivery x WHERE x.id <= d.id) AS earlier"
        ),
        "id|was|now|before|earlier\n3|30|NULL|100|3\n1|10|15|100|1\n7|NULL|70|100|4\nMERGE 3"
    );
    assert_eq!(
        answer(
            &mut session,
            "MERGE INTO stock s USING delivery d ON s.id = d.id AND d.id = 1 WHEN MATCHED THEN UPDATE SET note = 'z' \
             RETURNING old.*, new.note AS renamed"
        ),
        "id|held|note|renamed\n1|15|a|z\nMERGE 1"
    );
}

#[test]
fn a_clause_reads_only_the_side_that_has_a_row() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    answer(
        &mut session,
        "MERGE INTO stock USING delivery ON stock.id = delivery.id \
         WHEN NOT MATCHED AND id = 9 THEN INSERT VALUES (id, amount, 'new') \
         WHEN NOT MATCHED BY SOURCE AND id = 4 THEN UPDATE SET held = id",
    );
    stock_is(&mut session, "1:10 2:20 3:30 4:4 9:90");
    for (statement, state) in [
        ("MERGE INTO stock s USING delivery d ON s.id = d.id WHEN NOT MATCHED THEN INSERT (id) VALUES (s.id)", "42P01"),
        ("MERGE INTO stock s USING delivery d ON s.id = d.id WHEN NOT MATCHED THEN INSERT (id) VALUES (held)", "42703"),
        ("MERGE INTO stock s USING delivery d ON s.id = d.id WHEN NOT MATCHED BY SOURCE THEN UPDATE SET held = d.amount", "42P01"),
    ] {
        assert_eq!(refused(&mut session, statement), state, "{statement}");
    }
}

#[test]
fn a_merge_into_a_view_changes_the_table_under_it() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    answer(&mut session, "CREATE VIEW low (code, amount_held, twice) AS SELECT id, held, held * 2 FROM stock WHERE held <= 30");
    answer(&mut session, "CREATE VIEW lower AS SELECT code, amount_held FROM low WHERE code < 100 WITH CHECK OPTION");
    assert_eq!(
        answer(
            &mut session,
            "MERGE INTO low USING delivery d ON code = d.id \
             WHEN MATCHED AND amount > 0 THEN UPDATE SET amount_held = amount_held + amount \
             WHEN MATCHED AND amount = 0 THEN DELETE \
             WHEN NOT MATCHED AND amount > 80 THEN INSERT VALUES (id, amount) \
             RETURNING merge_action() AS act, code, old.twice AS was, twice"
        ),
        "act|code|was|twice\nUPDATE|1|20|30\nDELETE|3|60|60\nINSERT|9|NULL|180\nMERGE 3"
    );
    stock_is(&mut session, "1:15 2:20 4:40 9:90");
    answer(
        &mut session,
        "MERGE INTO lower USING stock ON code = stock.id AND code = 2 \
         WHEN MATCHED THEN UPDATE SET amount_held = stock.held - 1",
    );
    stock_is(&mut session, "1:15 2:19 4:40 9:90");
    for (statement, state) in [
        ("MERGE INTO lower v USING delivery d ON v.code = d.id WHEN MATCHED AND d.id = 1 THEN UPDATE SET amount_held = 31", "44000"),
        ("MERGE INTO lower v USING delivery d ON v.code = d.id WHEN NOT MATCHED AND d.id = 7 THEN INSERT VALUES (7, 31)", "44000"),
        ("MERGE INTO low v USING delivery d ON v.code = d.id WHEN MATCHED THEN UPDATE SET twice = 1", "0A000"),
        ("MERGE INTO low v USING delivery d ON v.held = d.id WHEN MATCHED THEN DELETE", "42703"),
        ("MERGE INTO low v USING delivery d ON held = d.id WHEN MATCHED THEN DELETE", "42703"),
    ] {
        assert_eq!(refused(&mut session, statement), state, "{statement}");
    }
    stock_is(&mut session, "1:15 2:19 4:40 9:90");
    answer(&mut session, "CREATE VIEW totals AS SELECT id, sum(held) AS held FROM stock GROUP BY id");
    assert_eq!(
        refused(&mut session, "MERGE INTO totals t USING delivery d ON t.id = d.id WHEN MATCHED THEN DELETE"),
        "55000"
    );
}

#[test]
fn instead_of_triggers_carry_out_a_merge_into_their_view() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    answer(&mut session, "CREATE VIEW totals AS SELECT id, sum(held) AS held FROM stock GROUP BY id");
    answer(
        &mut session,
        "CREATE FUNCTION change_totals() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF TG_OP = 'DELETE' THEN
             DELETE FROM stock WHERE id = OLD.id;
             RETURN OLD;
           ELSIF NEW.held < 0 THEN
             RETURN NULL;
           ELSIF TG_OP = 'UPDATE' THEN
             UPDATE stock SET held = NEW.held WHERE id = OLD.id;
           ELSE
             NEW.held := NEW.held + 1;
             INSERT INTO stock VALUES (NEW.id, NEW.held);
           END IF;
           RETURN NEW;
         END $$",
    );
    answer(
        &mut session,
        "CREATE TRIGGER totals_change INSTEAD OF INSERT OR UPDATE ON totals FOR EACH ROW EXECUTE FUNCTION change_totals()",
    );
    let merge = "MERGE INTO totals t USING delivery d ON t.id = d.id \
         WHEN MATCHED AND amount = 0 THEN DELETE \
         WHEN MATCHED THEN UPDATE SET held = t.held + amount - 5 \
         WHEN NOT MATCHED THEN INSERT VALUES (d.id, amount) \
         RETURNING merge_action() AS act, t.id, old.held AS was, new.held AS now";
    assert_eq!(refused(&mut session, merge), "0A000");
    answer(
        &mut session,
        "CREATE TRIGGER totals_delete INSTEAD OF DELETE ON totals FOR EACH ROW EXECUTE FUNCTION change_totals()",
    );
    assert_eq!(
        answer(&mut session, merge),
        "act|id|was|now\nDELETE|3|30|NULL\nUPDATE|1|10|10\nINSERT|7|NULL|71\nINSERT|9|NULL|91\nMERGE 4"
    );
    stock_is(&mut session, "1:10 2:20 4:40 7:71 9:91");
    assert_eq!(
        answer(&mut session, "INSERT INTO totals VALUES (5, 50), (6, -1) RETURNING id, held, (SELECT count(*) FROM stock) AS n"),
        "id|held|n\n5|51|5\nINSERT 0 1"
    );
    assert_eq!(
        answer(&mut session, "UPDATE totals SET held = 52 WHERE id = 5 RETURNING old.held AS was, *"),
        "was|id|held\n51|5|52\nUPDATE 1"
    );
    assert_eq!(
        answer(&mut session, "DELETE FROM totals WHERE id = 5 RETURNING id"),
        "id\n5\nDELETE 1"
    );
}
