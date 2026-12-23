//! The extensions `CREATE EXTENSION` takes (#360), in one list: those whose types and functions
//! are part of the engine, where installing one only records it for `pg_extension`, and those
//! that EggDB brings as a script, which creates their schema.

use crate::error::{SqlError, SqlResult, SqlState};

/// An extension whose types and functions every database has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BuiltInExtension {
    pub(crate) name: &'static str,
    pub(crate) version: &'static str,
    pub(crate) comment: &'static str,
}

/// An extension that a script creates in its own schema.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScriptExtension {
    pub(crate) name: &'static str,
    pub(crate) schema: &'static str,
    pub(crate) script: &'static str,
}

const SCRIPT_VERSION: &str = "1.0";
const FIRST_BUILT_IN_OID: u32 = 9_100;
const PLPGSQL_OID: u32 = 13_581;
const FIRST_SCRIPT_OID: u32 = 9_300;
/// The built-in extensions `pg_extension` lists whether or not anyone installed them.
const ALWAYS_LISTED: [&str; 4] = ["plpgsql", "citext", "hstore", "vector"];

const fn built_in(name: &'static str, version: &'static str, comment: &'static str) -> BuiltInExtension {
    BuiltInExtension { name, version, comment }
}

const fn script(name: &'static str, schema: &'static str, script: &'static str) -> ScriptExtension {
    ScriptExtension { name, schema, script }
}

/// Whether EggDB has the extension `name` built in.
pub(crate) fn is_built_in(name: &str) -> bool {
    built_in_named(name).is_some()
}

pub(crate) const BUILT_IN: [BuiltInExtension; 53] = [
    built_in("citext", "1.6", "data type for case-insensitive character strings"),
    built_in("hstore", "1.8", "data type for storing sets of (key, value) pairs"),
    built_in("vector", "0.8.0", "vector data type and ivfflat and hnsw access methods"),
    built_in("plpgsql", "1.0", "PL/pgSQL procedural language"),
    built_in("postgis", "3.5.0", "geometry and geography types and functions"),
    built_in("pgcrypto", "1.3", "hashing, encryption and random bytes"),
    built_in("uuid-ossp", "1.1", "universally unique identifiers"),
    built_in("unaccent", "1.1", "text search dictionary that removes accents"),
    built_in("fuzzystrmatch", "1.2", "similarity and distance between strings"),
    built_in("pg_trgm", "1.6", "text similarity by trigrams"),
    built_in("tsm_system_rows", "1.0", "TABLESAMPLE by a number of rows"),
    built_in("tsm_system_time", "1.0", "TABLESAMPLE by a time limit"),
    built_in("ltree", "1.3", "labels of a tree and queries over them"),
    built_in("intarray", "1.5", "functions and operators for integer arrays"),
    built_in("isn", "1.2", "product and book numbers"),
    built_in("cube", "1.5", "multidimensional cubes"),
    built_in("earthdistance", "1.2", "great-circle distances on the Earth"),
    built_in("amcheck", "1.4", "checks of an index against its table"),
    built_in("pg_prewarm", "1.2", "reads a relation into the page cache"),
    built_in("pg_buffercache", "1.5", "what the page cache holds"),
    built_in("pageinspect", "1.12", "the bytes of database pages"),
    built_in("tablefunc", "1.0", "cross tabulations, trees and random numbers as tables"),
    built_in("dblink", "1.2", "queries on other PostgreSQL-compatible servers"),
    built_in("postgres_fdw", "1.1", "foreign tables on other PostgreSQL-compatible servers"),
    built_in("file_fdw", "1.0", "foreign tables over files on the server"),
    built_in("btree_gin", "1.3", "ordinary types in GIN indexes"),
    built_in("btree_gist", "1.7", "ordinary types in GiST indexes"),
    built_in("bloom", "1.0", "the bloom index method"),
    built_in("dict_int", "1.0", "text search dictionary for integers"),
    built_in("dict_xsyn", "1.0", "text search dictionary for lists of synonyms"),
    built_in("intagg", "1.1", "integer arrays from rows and rows from integer arrays"),
    built_in("lo", "1.1", "upkeep of the large objects a table names"),
    built_in("seg", "1.4", "intervals of numbers with their precision"),
    built_in("autoinc", "1.0", "a trigger that numbers rows"),
    built_in("insert_username", "1.0", "a trigger that records who changed a row"),
    built_in("moddatetime", "1.0", "a trigger that records when a row changed"),
    built_in("refint", "1.0", "triggers that check references between tables"),
    built_in("sslinfo", "1.2", "the TLS certificate of the session's client"),
    built_in("tcn", "1.0", "a trigger that notifies listeners of changed rows"),
    built_in("xml2", "1.1", "XPath queries and XSLT"),
    built_in("pgrowlocks", "1.2", "the rows of a table that are locked"),
    built_in("pgstattuple", "1.5", "how full a relation's pages are"),
    built_in("pg_freespacemap", "1.2", "the free space in each page of a relation"),
    built_in("pg_visibility", "1.2", "which pages hold only rows everyone sees"),
    built_in("pg_walinspect", "1.1", "the records of the write-ahead log"),
    built_in("plpython3u", "1.0", "PL/Python procedural language"),
    built_in("plperl", "1.0", "PL/Perl procedural language"),
    built_in("plperlu", "1.0", "PL/Perl procedural language, sandboxed like plperl"),
    built_in("pltcl", "1.0", "PL/Tcl procedural language"),
    built_in("pltclu", "1.0", "PL/Tcl procedural language, sandboxed like pltcl"),
    built_in("plv8", "3.2.3", "PL/JavaScript procedural language"),
    built_in("pllua", "2.0", "PL/Lua procedural language"),
    built_in("plluau", "2.0", "PL/Lua procedural language, sandboxed like pllua"),
];

pub(crate) const SCRIPTS: [ScriptExtension; 36] = [
    script("pg_cron", "cron", crate::jobs::PG_CRON_SCRIPT),
    script("eggdb_cdc", "eggdb_cdc", crate::cdc::CDC_SCRIPT),
    script("eggdb_tenancy", "eggdb_tenancy", crate::tenancy::TENANCY_SCRIPT),
    script("eggdb_ledger", "eggdb_ledger", crate::ledger::LEDGER_SCRIPT),
    script("eggdb_console", "eggdb_console", crate::console::CONSOLE_SCRIPT),
    script("eggdb_bi", "eggdb_bi", crate::reports::BI_SCRIPT),
    script("eggdb_catalog", "eggdb_catalog", crate::catalog::CATALOG_SCRIPT),
    script("eggdb_privacy", "eggdb_privacy", crate::privacy::PRIVACY_SCRIPT),
    script("eggdb_retention", "eggdb_retention", crate::retention::RETENTION_SCRIPT),
    script("eggdb_coordination", "eggdb_coordination", crate::coordination::COORDINATION_SCRIPT),
    script("eggdb_migration", "eggdb_migration", crate::migration::MIGRATION_SCRIPT),
    script("timescaledb", "_timescaledb_catalog", crate::timescale::TIMESCALE_SCRIPT),
    script("eggdb_ai", "eggdb_ai", crate::ai_memory::AI_SCRIPT),
    script("eggdb_features", "eggdb_features", crate::features::FEATURES_SCRIPT),
    script("eggdb_pipelines", "eggdb_pipelines", crate::pipelines::PIPELINES_SCRIPT),
    script("eggdb_secrets", "eggdb_secrets", crate::secrets::SECRETS_SCRIPT),
    script("eggdb_temporal", "eggdb_temporal", crate::temporal_tables::TEMPORAL_SCRIPT),
    script("eggdb_finance", "eggdb_finance", crate::finance::FINANCE_SCRIPT),
    script("eggdb_cleanroom", "eggdb_cleanroom", crate::cleanroom::CLEANROOM_SCRIPT),
    script("eggdb_metering", "eggdb_metering", crate::metering::METERING_SCRIPT),
    script("eggdb_compliance", "eggdb_compliance", crate::compliance::COMPLIANCE_SCRIPT),
    script("eggdb_marketplace", "eggdb_marketplace", crate::marketplace::MARKETPLACE_SCRIPT),
    script("eggdb_sheets", "eggdb_sheets", crate::sheets::SHEETS_SCRIPT),
    script("eggdb_streams", "eggdb_streams", crate::streams::STREAMS_SCRIPT),
    script("eggdb_dictionaries", "eggdb_dictionaries", crate::dictionaries::DICTIONARIES_SCRIPT),
    script("eggdb_etl", "eggdb_etl", crate::etl::ETL_SCRIPT),
    script("eggdb_app_auth", "eggdb_app_auth", crate::app_auth::APP_AUTH_SCRIPT),
    script("eggdb_api_keys", "eggdb_api_keys", crate::api_keys::API_KEYS_SCRIPT),
    script("eggdb_mfa", "eggdb_mfa", crate::mfa::MFA_SCRIPT),
    script("eggdb_shredding", "eggdb_shredding", crate::shredding::SHREDDING_SCRIPT),
    script("eggdb_iot", "eggdb_iot", crate::iot::IOT_SCRIPT),
    script("eggdb_advisor", "eggdb_advisor", crate::advisor::ADVISOR_SCRIPT),
    script("eggdb_multi_primary", "eggdb_mp", crate::multi_primary::MULTI_PRIMARY_SCRIPT),
    script("eggdb_placement", "eggdb_placement", crate::placement::PLACEMENT_SCRIPT),
    script("eggdb_sync", "eggdb_sync", crate::sync_tables::SYNC_TABLES_SCRIPT),
    script("pgrouting", "pgrouting", crate::pgrouting::PGROUTING_SCRIPT),
];

pub(crate) fn built_in_named(name: &str) -> Option<&'static BuiltInExtension> {
    BUILT_IN.iter().find(|extension| extension.name == name)
}

pub(crate) fn script_named(name: &str) -> Option<&'static ScriptExtension> {
    SCRIPTS.iter().find(|extension| extension.name == name)
}

/// The refusal of an extension EggDB does not have, naming those it does.
pub(crate) fn unknown(name: &str) -> SqlError {
    let known: Vec<&str> = every().iter().map(|extension| extension.name).collect();
    SqlError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        format!("extension \"{name}\" is not available"),
    )
    .with_hint(format!("The extensions EggDB has are {}.", known.join(", ")))
}

/// What `pg_available_extensions` and `pg_extension` say of an extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Described {
    pub(crate) name: &'static str,
    pub(crate) version: &'static str,
    pub(crate) comment: &'static str,
    /// The schema its script creates; `None` for a built-in one.
    pub(crate) schema: Option<&'static str>,
    pub(crate) oid: u32,
}

/// Every extension, the built-in ones first.
pub(crate) fn every() -> Vec<Described> {
    let built_in = BUILT_IN.iter().zip(0u32..).map(|(extension, at)| Described {
        name: extension.name,
        version: extension.version,
        comment: extension.comment,
        schema: None,
        oid: if extension.name == "plpgsql" { PLPGSQL_OID } else { FIRST_BUILT_IN_OID + at },
    });
    let scripts = SCRIPTS.iter().zip(0u32..).map(|(extension, at)| Described {
        name: extension.name,
        version: SCRIPT_VERSION,
        comment: "tables and functions that EggDB brings as a script",
        schema: Some(extension.schema),
        oid: FIRST_SCRIPT_OID + at,
    });
    built_in.chain(scripts).collect()
}

/// Whether the extension is installed in a database that recorded `recorded` and has the
/// schemas `has_schema` answers for.
pub(crate) fn is_installed(extension: &Described, recorded: &[String], has_schema: &dyn Fn(&str) -> bool) -> bool {
    match extension.schema {
        Some(schema) => has_schema(schema),
        None => ALWAYS_LISTED.contains(&extension.name) || recorded.iter().any(|name| name == extension.name),
    }
}

/// Whether every database lists the extension `name`, so that dropping it removes only the
/// record that someone installed it.
pub(crate) fn is_always_listed(name: &str) -> bool {
    ALWAYS_LISTED.contains(&name)
}

/// The refusal to drop an extension whose script made a schema.
pub(crate) fn cannot_drop_script(extension: &ScriptExtension) -> SqlError {
    SqlError::not_supported(format!("the extension {} cannot be dropped as a whole", extension.name))
        .with_hint(format!("DROP SCHEMA {} CASCADE removes its tables and functions.", extension.schema))
}

/// Checks that `ALTER EXTENSION ... UPDATE TO` names the one version there is.
pub(crate) fn check_update(name: &str, version: Option<&str>) -> SqlResult<()> {
    let Some(found) = every().into_iter().find(|extension| extension.name == name) else {
        return Err(SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("extension \"{name}\" does not exist"),
        ));
    };
    match version {
        Some(version) if version != found.version => Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!(
                "extension \"{name}\" has no update path from version \"{}\" to version \"{version}\"",
                found.version
            ),
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_extension_has_its_own_name_and_oid() {
        let every = every();
        let mut names: Vec<&str> = every.iter().map(|extension| extension.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), every.len());
        let mut oids: Vec<u32> = every.iter().map(|extension| extension.oid).collect();
        oids.sort_unstable();
        oids.dedup();
        assert_eq!(oids.len(), every.len());
    }

    #[test]
    fn an_update_to_another_version_is_refused() {
        assert!(check_update("pg_trgm", None).is_ok());
        assert!(check_update("pg_trgm", Some("1.6")).is_ok());
        assert!(check_update("pg_trgm", Some("9.9")).is_err());
        assert!(check_update("no_such", None).is_err());
    }
}
