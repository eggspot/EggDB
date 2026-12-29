use crate::memory_store::MemoryStore;
use crate::tests::render;
use crate::{Dialect, Session, SqlError};

fn try_run(session: &mut Session<'_>, sql: &str) -> Result<String, SqlError> {
    let mut out = Vec::new();
    session.execute(sql, &mut |result| out.push(render(&result)))?;
    Ok(out.join("\n"))
}

fn run(session: &mut Session<'_>, sql: &str) -> String {
    try_run(session, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn value(session: &mut Session<'_>, sql: &str) -> String {
    run(session, sql)
        .lines()
        .nth(1)
        .unwrap_or_default()
        .to_owned()
}

fn with_keys(store: &MemoryStore) -> Session<'_> {
    let mut session = Session::with_dialect(store, Dialect::SqlServer);
    run(
        &mut session,
        "CREATE MASTER KEY ENCRYPTION BY PASSWORD = 'master pass'",
    );
    run(
        &mut session,
        "CREATE CERTIFICATE HRCert WITH SUBJECT = 'Employee numbers'",
    );
    run(
        &mut session,
        "CREATE SYMMETRIC KEY SSN_Key WITH ALGORITHM = AES_256 ENCRYPTION BY CERTIFICATE HRCert",
    );
    session
}

#[test]
fn a_column_is_encrypted_by_an_open_symmetric_key() {
    let store = MemoryStore::default();
    let mut session = with_keys(&store);
    run(
        &mut session,
        "CREATE TABLE staff (id int PRIMARY KEY, ssn varbinary(256))",
    );
    let null = "SELECT ENCRYPTBYKEY(KEY_GUID('SSN_Key'), '078-05-1120')";
    assert_eq!(value(&mut session, null), "NULL");
    run(
        &mut session,
        "OPEN SYMMETRIC KEY SSN_Key DECRYPTION BY CERTIFICATE HRCert",
    );
    run(
        &mut session,
        "INSERT INTO staff VALUES (1, ENCRYPTBYKEY(KEY_GUID('SSN_Key'), '078-05-1120', 1, '1'))",
    );
    let read = "SELECT CONVERT(varchar(20), DECRYPTBYKEY(ssn, 1, '1')) FROM staff";
    assert_eq!(value(&mut session, read), "078-05-1120");
    assert_eq!(
        value(&mut session, "SELECT DECRYPTBYKEY(ssn, 1, '2') FROM staff"),
        "NULL"
    );
    assert_eq!(
        value(&mut session, "SELECT KEY_NAME(ssn) FROM staff"),
        "ssn_key"
    );
    assert_eq!(
        value(&mut session, "SELECT COUNT(*) FROM sys.openkeys"),
        "1"
    );
    run(&mut session, "CLOSE SYMMETRIC KEY SSN_Key");
    assert_eq!(value(&mut session, read), "NULL");
    let by_itself = "SELECT CONVERT(varchar(20), DECRYPTBYKEYAUTOCERT(CERT_ID('HRCert'), NULL, ssn, 1, '1')) FROM staff";
    assert_eq!(value(&mut session, by_itself), "078-05-1120");
    assert!(try_run(&mut session, "CLOSE SYMMETRIC KEY SSN_Key").is_err());
}

#[test]
fn a_passphrase_and_a_key_pair_encrypt_and_sign() {
    let store = MemoryStore::default();
    let mut session = with_keys(&store);
    let passphrase = "SELECT CONVERT(varchar(20), DECRYPTBYPASSPHRASE('open', ENCRYPTBYPASSPHRASE('open', 'text')))";
    assert_eq!(value(&mut session, passphrase), "text");
    assert_eq!(
        value(
            &mut session,
            "SELECT DECRYPTBYPASSPHRASE('shut', ENCRYPTBYPASSPHRASE('open', 'text'))"
        ),
        "NULL"
    );
    run(
        &mut session,
        "CREATE ASYMMETRIC KEY Seal WITH ALGORITHM = RSA_2048 ENCRYPTION BY PASSWORD = 'seal pass'",
    );
    let sealed = "ENCRYPTBYASYMKEY(ASYMKEY_ID('Seal'), 'text')";
    assert_eq!(
        value(
            &mut session,
            &format!(
                "SELECT CONVERT(varchar(20), DECRYPTBYASYMKEY(ASYMKEY_ID('Seal'), {sealed}, 'seal pass'))"
            )
        ),
        "text"
    );
    assert_eq!(
        value(
            &mut session,
            &format!("SELECT DECRYPTBYASYMKEY(ASYMKEY_ID('Seal'), {sealed}, 'wrong')")
        ),
        "NULL"
    );
    let signature = "SIGNBYCERT(CERT_ID('HRCert'), 'contract')";
    assert_eq!(
        value(
            &mut session,
            &format!("SELECT VERIFYSIGNEDBYCERT(CERT_ID('HRCert'), 'contract', {signature})")
        ),
        "1"
    );
    assert_eq!(
        value(
            &mut session,
            &format!("SELECT VERIFYSIGNEDBYCERT(CERT_ID('HRCert'), 'forgery', {signature})")
        ),
        "0"
    );
}

#[test]
fn a_certificate_travels_to_another_database() {
    let store = MemoryStore::default();
    let mut session = with_keys(&store);
    let certificate = value(
        &mut session,
        "SELECT CONVERT(varchar(max), CERTENCODED(CERT_ID('HRCert')), 1)",
    );
    let private = value(
        &mut session,
        "SELECT CONVERT(varchar(max), CERTPRIVATEKEY(CERT_ID('HRCert'), 'travel'), 1)",
    );
    let signature = value(
        &mut session,
        "SELECT CONVERT(varchar(max), SIGNBYCERT(CERT_ID('HRCert'), 'contract'), 1)",
    );
    let elsewhere = MemoryStore::default();
    let mut other = Session::with_dialect(&elsewhere, Dialect::SqlServer);
    run(
        &mut other,
        "CREATE MASTER KEY ENCRYPTION BY PASSWORD = 'other pass'",
    );
    let wrong = format!(
        "CREATE CERTIFICATE HRCert FROM BINARY = {certificate} WITH PRIVATE KEY (BINARY = {private}, DECRYPTION BY PASSWORD = 'no')"
    );
    assert_eq!(
        try_run(&mut other, &wrong).unwrap_err().vendor_code(),
        Some(15468)
    );
    run(&mut other, &wrong.replace("'no'", "'travel'"));
    assert_eq!(
        value(
            &mut other,
            &format!("SELECT VERIFYSIGNEDBYCERT(CERT_ID('HRCert'), 'contract', {signature})")
        ),
        "1"
    );
    assert_eq!(
        value(&mut other, "SELECT subject FROM sys.certificates"),
        "Employee numbers"
    );
}

#[test]
fn keys_are_dropped_only_when_nothing_needs_them() {
    let store = MemoryStore::default();
    let mut session = with_keys(&store);
    assert_eq!(
        try_run(&mut session, "DROP CERTIFICATE HRCert")
            .unwrap_err()
            .vendor_code(),
        Some(15352)
    );
    assert_eq!(
        try_run(&mut session, "DROP MASTER KEY")
            .unwrap_err()
            .vendor_code(),
        Some(15580)
    );
    assert_eq!(
        try_run(
            &mut session,
            "CREATE SYMMETRIC KEY SSN_Key WITH ALGORITHM = AES_128 ENCRYPTION BY PASSWORD = 'p'"
        )
        .unwrap_err()
        .vendor_code(),
        Some(15232)
    );
    run(
        &mut session,
        "OPEN SYMMETRIC KEY SSN_Key DECRYPTION BY CERTIFICATE HRCert",
    );
    run(
        &mut session,
        "ALTER SYMMETRIC KEY SSN_Key ADD ENCRYPTION BY PASSWORD = 'second'",
    );
    run(
        &mut session,
        "ALTER SYMMETRIC KEY SSN_Key DROP ENCRYPTION BY CERTIFICATE HRCert",
    );
    run(&mut session, "CLOSE ALL SYMMETRIC KEYS");
    assert!(
        try_run(
            &mut session,
            "OPEN SYMMETRIC KEY SSN_Key DECRYPTION BY CERTIFICATE HRCert"
        )
        .is_err()
    );
    run(
        &mut session,
        "OPEN SYMMETRIC KEY SSN_Key DECRYPTION BY PASSWORD = 'second'",
    );
    run(&mut session, "DROP CERTIFICATE HRCert");
    run(&mut session, "DROP MASTER KEY");
}

#[test]
fn a_role_needs_a_grant_to_use_a_key_and_a_signed_procedure_lends_its_rights() {
    let store = MemoryStore::default();
    let mut owner = with_keys(&store);
    run(
        &mut owner,
        "CREATE TABLE salaries (id int PRIMARY KEY, amount int)",
    );
    run(&mut owner, "INSERT INTO salaries VALUES (1, 90000)");
    run(&mut owner, "CREATE USER clerk WITHOUT LOGIN");
    run(&mut owner, "CREATE USER signer FROM CERTIFICATE HRCert");
    run(&mut owner, "GRANT SELECT ON salaries TO signer");
    run(
        &mut owner,
        "CREATE PROCEDURE total AS EXEC('SELECT SUM(amount) AS total FROM salaries')",
    );
    run(&mut owner, "GRANT EXECUTE ON total TO clerk");
    let mut clerk = Session::with_dialect(&store, Dialect::SqlServer);
    clerk.identify_role("clerk", "eggdb");
    assert!(try_run(&mut clerk, "EXEC total").is_err());
    assert!(
        try_run(
            &mut clerk,
            "OPEN SYMMETRIC KEY SSN_Key DECRYPTION BY CERTIFICATE HRCert"
        )
        .is_err()
    );
    run(&mut owner, "ADD SIGNATURE TO total BY CERTIFICATE HRCert");
    assert_eq!(value(&mut clerk, "EXEC total"), "90000");
    assert!(try_run(&mut clerk, "SELECT amount FROM salaries").is_err());
    run(&mut owner, "GRANT CONTROL ON CERTIFICATE::HRCert TO clerk");
    run(
        &mut owner,
        "GRANT VIEW DEFINITION ON SYMMETRIC KEY::SSN_Key TO clerk",
    );
    run(
        &mut clerk,
        "OPEN SYMMETRIC KEY SSN_Key DECRYPTION BY CERTIFICATE HRCert",
    );
    run(
        &mut owner,
        "ALTER PROCEDURE total AS EXEC('SELECT SUM(amount) + 0 AS total FROM salaries')",
    );
    assert!(try_run(&mut clerk, "EXEC total").is_err());
    assert_eq!(
        value(
            &mut owner,
            "SELECT crypt_type_desc FROM sys.crypt_properties"
        ),
        "SIGNATURE BY CERTIFICATE"
    );
}
