//! The `sqlite3` shell's dot commands in `eggdb shell --dialect sqlite`, and `eggdb sqlite`, run
//! as real processes. The expected text is what the `sqlite3` 3.51 shell prints for the same
//! input.

use crate::common::TempPath;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn eggdb(args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_eggdb"))
        .args(args)
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let stdin = stdin.as_bytes().to_vec();
    let writer = std::thread::spawn(move || {
        let _ = input.write_all(&stdin);
    });
    let output = child.wait_with_output().unwrap();
    writer.join().unwrap();
    output
}

fn shown(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[track_caller]
fn shell(file: &Path, script: &str) -> String {
    let ran = eggdb(
        &["shell", shown(file), "--dialect", "sqlite", "--create"],
        script,
    );
    let stderr = String::from_utf8_lossy(&ran.stderr);
    assert_eq!(ran.status.code(), Some(0), "{script}\n{stderr}");
    String::from_utf8(ran.stdout).unwrap()
}

const TABLE: &str = "CREATE TABLE t(id integer primary key, name text, r real, b blob);
INSERT INTO t VALUES(1,'Ada',2.5,x'0102'),(2,NULL,0.0,NULL);
CREATE VIEW v as select id,name from t;
";

fn quiet(script: &str) -> String {
    format!(".mode list\n{TABLE}{script}")
}

#[test]
fn modes_and_schema_print_as_sqlite3_does() {
    let file = TempPath::new("shell-modes");
    let out = shell(
        file.path(),
        &quiet(
            ".tables\n.schema\n.mode quote\nselect * from t;\n.mode insert x\n.headers on\nselect * from t;\n.mode line\nselect id,name from t;\n",
        ),
    );
    assert_eq!(
        out,
        "t  v\n\
        CREATE TABLE t(id integer primary key, name text, r real, b blob);\n\
        CREATE VIEW v as select id,name from t\n/* v(id,name) */;\n\
        1,'Ada',2.5,X'0102'\n2,NULL,0.0,NULL\n\
        INSERT INTO x(id,name,r,b) VALUES(1,'Ada',2.5,X'0102');\n\
        INSERT INTO x(id,name,r,b) VALUES(2,NULL,0.0,NULL);\n\
        \x20  id = 1\n name = Ada\n\n   id = 2\n name = \n"
    );
}

#[test]
fn the_content_hash_is_sqlite3_s() {
    let file = TempPath::new("shell-hash");
    assert_eq!(
        shell(file.path(), &quiet(".sha3sum\n.sha3sum t\n")),
        "c62c92951b1a757520e874af7885a0175f9090f5491385a1fe8bdc14\n\
        c62c92951b1a757520e874af7885a0175f9090f5491385a1fe8bdc14|t\n"
    );
}

#[test]
fn a_dump_makes_the_same_database_again() {
    let first = TempPath::new("shell-dump-from");
    let second = TempPath::new("shell-dump-to");
    let dump = shell(first.path(), &quiet(".dump\n"));
    assert_eq!(
        dump,
        "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\n\
        CREATE TABLE t(id integer primary key, name text, r real, b blob);\n\
        INSERT INTO t VALUES(1,'Ada',2.5,X'0102');\nINSERT INTO t VALUES(2,NULL,0.0,NULL);\n\
        CREATE VIEW v as select id,name from t;\nCOMMIT;\n"
    );
    shell(second.path(), &dump);
    assert_eq!(shell(second.path(), ".mode list\n.dump\n"), dump);
}

#[test]
fn a_csv_file_makes_a_table_and_output_goes_to_a_file() {
    let file = TempPath::new("shell-import");
    let csv = TempPath::new("shell-import-csv");
    let out = TempPath::new("shell-import-out");
    std::fs::write(csv.path(), "city,people\r\n\"Paris, FR\",3\r\nRome\r\n").unwrap();
    let script = format!(
        ".mode csv\n.import {} places\n.output {}\nselect * from places;\n.output\n.print done\n",
        shown(csv.path()),
        shown(out.path())
    );
    assert_eq!(shell(file.path(), &script), "done\n");
    assert_eq!(
        std::fs::read_to_string(out.path()).unwrap(),
        "\"Paris, FR\",3\r\nRome,\r\n"
    );
}

#[test]
fn a_script_is_read_and_another_file_opened_in_the_middle() {
    let first = TempPath::new("shell-open-first");
    let second = TempPath::new("shell-open-second");
    let script = TempPath::new("shell-open-script");
    std::fs::write(
        script.path(),
        "CREATE TRIGGER counted AFTER INSERT ON a BEGIN\n  UPDATE n SET c = c + 1;\nEND;\nINSERT INTO a VALUES(1);\n",
    )
    .unwrap();
    let out = shell(
        first.path(),
        &format!(
            ".mode list\nCREATE TABLE a(x); CREATE TABLE n(c); INSERT INTO n VALUES(0);\n.read {}\nSELECT c FROM n;\n.open {}\nCREATE TABLE only_here(y);\n.tables\n",
            shown(script.path()),
            shown(second.path())
        ),
    );
    assert_eq!(out, "1\nonly_here\n");
}

#[test]
fn parameters_plans_and_suggested_indexes_look_at_one_statement() {
    let file = TempPath::new("shell-parameters");
    let out = shell(
        file.path(),
        &quiet(
            ".parameter set :id 2\nselect id from t where id = :id;\n.eqp on\nselect id from t where name = 'x';\n.eqp off\n.expert\nselect * from t where name = 'x';\n",
        ),
    );
    assert!(out.starts_with("2\nQUERY PLAN\n`--SCAN t\n"), "{out}");
    assert!(out.contains("CREATE INDEX t_idx_"), "{out}");
    assert!(out.contains(" ON t(name);\n"), "{out}");
    let tables = shell(file.path(), ".mode list\n.indexes\n");
    assert_eq!(tables, "", "the suggestion made no index");
}

#[test]
fn a_backup_is_an_sqlite_file_and_restore_replaces_the_content() {
    let file = TempPath::new("shell-backup");
    let copy = TempPath::new("shell-backup-copy");
    let out = shell(
        file.path(),
        &quiet(&format!(
            ".backup {0}\nDELETE FROM t;\nCREATE TABLE later(x);\n.restore {0}\n.tables\nselect count(*) from t;\n",
            shown(copy.path())
        )),
    );
    assert_eq!(out, "t  v\n2\n");
    let bytes = std::fs::read(copy.path()).unwrap();
    assert!(bytes.starts_with(b"SQLite format 3\0"));
}

#[test]
fn an_archive_gives_its_files_back() {
    let directory = std::env::temp_dir().join(format!("eggdb-archive-{}", std::process::id()));
    std::fs::create_dir_all(directory.join("in/below")).unwrap();
    std::fs::create_dir_all(directory.join("out")).unwrap();
    std::fs::write(directory.join("in/a.txt"), "a".repeat(5000)).unwrap();
    std::fs::write(directory.join("in/below/b.txt"), "b").unwrap();
    let file = TempPath::new("shell-archive");
    let out = shell(
        file.path(),
        &format!(
            ".archive -c -C {0} in\n.archive -t\n.archive -x -C {0}/out\n",
            shown(&directory)
        ),
    );
    assert_eq!(out, "in\nin/a.txt\nin/below\nin/below/b.txt\n");
    assert_eq!(
        std::fs::read_to_string(directory.join("out/in/a.txt")).unwrap(),
        "a".repeat(5000)
    );
    assert_eq!(
        std::fs::read_to_string(directory.join("out/in/below/b.txt")).unwrap(),
        "b"
    );
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn testcases_check_the_output_before_them() {
    let file = TempPath::new("shell-testcase");
    let out = shell(
        file.path(),
        ".mode list\n.testcase one\nselect 1, 'x';\n.check 1|?\n",
    );
    assert_eq!(out, "testcase-one ok\n");
    let failed = eggdb(
        &["shell", shown(file.path()), "--dialect", "sqlite"],
        ".mode list\n.testcase two\nselect 2;\n.check 3\n",
    );
    assert_eq!(failed.status.code(), Some(3));
}

#[test]
fn a_live_file_is_copied_by_the_pages_that_differ() {
    let origin = TempPath::new("sqlite-copy-origin");
    let replica = TempPath::new("sqlite-copy-replica");
    let source = TempPath::new("sqlite-copy-source");
    let made = shell(
        source.path(),
        &quiet(&format!(".backup {}\n", shown(origin.path()))),
    );
    assert_eq!(made, "");
    let copy = || {
        let ran = eggdb(
            &[
                "sqlite",
                "copy",
                shown(origin.path()),
                shown(replica.path()),
                "--json",
            ],
            "",
        );
        let stderr = String::from_utf8_lossy(&ran.stderr);
        assert_eq!(ran.status.code(), Some(0), "{stderr}");
        String::from_utf8(ran.stdout).unwrap()
    };
    assert!(!copy().contains("\"sent\":0"));
    assert!(copy().contains("\"sent\":0"));
    let same = eggdb(
        &[
            "sqlite",
            "diff",
            shown(origin.path()),
            shown(replica.path()),
        ],
        "",
    );
    assert_eq!(same.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&same.stdout)
            .matches("INSERT")
            .count(),
        0
    );
}

#[test]
fn a_damaged_file_is_restored_into_a_new_one_and_its_pages_reported() {
    let file = TempPath::new("sqlite-restore-from");
    let source = TempPath::new("sqlite-restore-source");
    let rescued = TempPath::new("sqlite-restore-to");
    shell(
        source.path(),
        &quiet(&format!(".backup {}\n", shown(file.path()))),
    );
    let report = eggdb(
        &["sqlite", "show", shown(file.path()), "--format", "text"],
        "",
    );
    let text = String::from_utf8_lossy(&report.stdout).into_owned();
    assert!(text.contains("*** Table T ***"), "{text}");
    assert!(
        text.contains("INSERT INTO space_used VALUES('t','t',0,2,"),
        "{text}"
    );
    let mut bytes = std::fs::read(file.path()).unwrap();
    bytes[..100].fill(0);
    std::fs::write(file.path(), &bytes).unwrap();
    let ran = eggdb(
        &[
            "sqlite",
            "recover",
            shown(file.path()),
            shown(rescued.path()),
            "--json",
        ],
        "",
    );
    let stderr = String::from_utf8_lossy(&ran.stderr);
    assert_eq!(ran.status.code(), Some(0), "{stderr}");
    assert!(String::from_utf8_lossy(&ran.stdout).contains("\"rows\":2"));
    assert_eq!(
        shell(rescued.path(), ".mode list\nselect id, name from v;\n"),
        "1|Ada\n2|\n"
    );
}
