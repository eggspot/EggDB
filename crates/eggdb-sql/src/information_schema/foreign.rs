//! The views of `information_schema` over foreign data (#360): wrappers, servers, user mappings,
//! foreign tables, and the options each was given.

use super::{CHARACTER_DATA, InformationRelation, InformationRow, SQL_IDENTIFIER, character_data, column, identifier};
use crate::foreign_tables::kind;
use crate::pg_catalog::{CatalogColumn, CatalogSnapshot, server_owner, user_mappings};
use crate::schemas::{base_name, schema_of};
use crate::types::Value;

pub(super) const FOREIGN_DATA_WRAPPERS: &[CatalogColumn] = &[
    column("foreign_data_wrapper_catalog", SQL_IDENTIFIER),
    column("foreign_data_wrapper_name", SQL_IDENTIFIER),
    column("authorization_identifier", SQL_IDENTIFIER),
    column("library_name", CHARACTER_DATA),
    column("foreign_data_wrapper_language", CHARACTER_DATA),
];
pub(super) const FOREIGN_DATA_WRAPPER_OPTIONS: &[CatalogColumn] = &[
    column("foreign_data_wrapper_catalog", SQL_IDENTIFIER),
    column("foreign_data_wrapper_name", SQL_IDENTIFIER),
    column("option_name", SQL_IDENTIFIER),
    column("option_value", CHARACTER_DATA),
];
pub(super) const FOREIGN_SERVERS: &[CatalogColumn] = &[
    column("foreign_server_catalog", SQL_IDENTIFIER),
    column("foreign_server_name", SQL_IDENTIFIER),
    column("foreign_data_wrapper_catalog", SQL_IDENTIFIER),
    column("foreign_data_wrapper_name", SQL_IDENTIFIER),
    column("foreign_server_type", CHARACTER_DATA),
    column("foreign_server_version", CHARACTER_DATA),
    column("authorization_identifier", SQL_IDENTIFIER),
];
pub(super) const FOREIGN_SERVER_OPTIONS: &[CatalogColumn] = &[
    column("foreign_server_catalog", SQL_IDENTIFIER),
    column("foreign_server_name", SQL_IDENTIFIER),
    column("option_name", SQL_IDENTIFIER),
    column("option_value", CHARACTER_DATA),
];
pub(super) const FOREIGN_TABLES: &[CatalogColumn] = &[
    column("foreign_table_catalog", SQL_IDENTIFIER),
    column("foreign_table_schema", SQL_IDENTIFIER),
    column("foreign_table_name", SQL_IDENTIFIER),
    column("foreign_server_catalog", SQL_IDENTIFIER),
    column("foreign_server_name", SQL_IDENTIFIER),
];
pub(super) const FOREIGN_TABLE_OPTIONS: &[CatalogColumn] = &[
    column("foreign_table_catalog", SQL_IDENTIFIER),
    column("foreign_table_schema", SQL_IDENTIFIER),
    column("foreign_table_name", SQL_IDENTIFIER),
    column("option_name", SQL_IDENTIFIER),
    column("option_value", CHARACTER_DATA),
];
pub(super) const USER_MAPPINGS: &[CatalogColumn] = &[
    column("authorization_identifier", SQL_IDENTIFIER),
    column("foreign_server_catalog", SQL_IDENTIFIER),
    column("foreign_server_name", SQL_IDENTIFIER),
];
pub(super) const USER_MAPPING_OPTIONS: &[CatalogColumn] = &[
    column("authorization_identifier", SQL_IDENTIFIER),
    column("foreign_server_catalog", SQL_IDENTIFIER),
    column("foreign_server_name", SQL_IDENTIFIER),
    column("option_name", SQL_IDENTIFIER),
    column("option_value", CHARACTER_DATA),
];
pub(super) const COLUMN_OPTIONS: &[CatalogColumn] = &[
    column("table_catalog", SQL_IDENTIFIER),
    column("table_schema", SQL_IDENTIFIER),
    column("table_name", SQL_IDENTIFIER),
    column("column_name", SQL_IDENTIFIER),
    column("option_name", SQL_IDENTIFIER),
    column("option_value", CHARACTER_DATA),
];

fn text_of(row: &[(String, Value)], name: &str) -> String {
    row.iter().find(|(column, _)| column == name).and_then(|(_, value)| value.to_text()).unwrap_or_default()
}

fn wrappers(snapshot: &CatalogSnapshot) -> Vec<String> {
    let mut names: Vec<String> = snapshot
        .foreign_servers
        .iter()
        .map(|server| text_of(server, "wrapper"))
        .chain(snapshot.foreign_objects(kind::WRAPPER).map(|(name, _)| name.to_owned()))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// One row for each of `options`, each made from a row `described` starts.
fn optioned(options: &[(String, String)], described: impl Fn() -> InformationRow) -> Vec<Vec<Value>> {
    options
        .iter()
        .map(|(name, value)| described().set("option_name", identifier(name)).set("option_value", character_data(value)).done())
        .collect()
}

fn role_shown(role: &str) -> Value {
    identifier(if role.is_empty() { "PUBLIC" } else { role })
}

pub(super) fn rows(snapshot: &CatalogSnapshot, relation: InformationRelation) -> Vec<Vec<Value>> {
    let database = || identifier(&snapshot.database);
    let row = || InformationRow::new(relation);
    let wrapper = |name: &str| {
        row().set("foreign_data_wrapper_catalog", database()).set("foreign_data_wrapper_name", identifier(name))
    };
    let server = |name: &str| row().set("foreign_server_catalog", database()).set("foreign_server_name", identifier(name));
    let table = |prefix: &str, name: &str| {
        row()
            .set(&format!("{prefix}_catalog"), database())
            .set(&format!("{prefix}_schema"), identifier(schema_of(name)))
            .set(&format!("{prefix}_name"), identifier(base_name(name)))
    };
    match relation {
        InformationRelation::ForeignDataWrappers => wrappers(snapshot)
            .iter()
            .map(|name| {
                wrapper(name)
                    .set("authorization_identifier", identifier(&snapshot.user))
                    .set("foreign_data_wrapper_language", character_data("c"))
                    .done()
            })
            .collect(),
        InformationRelation::ForeignDataWrapperOptions => {
            snapshot.foreign_objects(kind::WRAPPER).flat_map(|(name, options)| optioned(options, || wrapper(name))).collect()
        }
        InformationRelation::ForeignServers => snapshot
            .foreign_servers
            .iter()
            .map(|known| {
                let name = text_of(known, "name");
                server(&name)
                    .set("foreign_data_wrapper_catalog", database())
                    .set("foreign_data_wrapper_name", identifier(&text_of(known, "wrapper")))
                    .set("authorization_identifier", identifier(server_owner(snapshot, &name)))
                    .done()
            })
            .collect(),
        InformationRelation::ForeignServerOptions => {
            snapshot.foreign_objects(kind::SERVER).flat_map(|(name, options)| optioned(options, || server(name))).collect()
        }
        InformationRelation::ForeignTables => snapshot
            .foreign_tables
            .iter()
            .map(|known| {
                table("foreign_table", &text_of(known, "name"))
                    .set("foreign_server_catalog", database())
                    .set("foreign_server_name", identifier(&text_of(known, "server")))
                    .done()
            })
            .collect(),
        InformationRelation::ForeignTableOptions => snapshot
            .foreign_objects(kind::TABLE)
            .flat_map(|(name, options)| optioned(options, || table("foreign_table", name)))
            .collect(),
        InformationRelation::UserMappings => user_mappings(snapshot)
            .iter()
            .map(|mapping| server(mapping.server).set("authorization_identifier", role_shown(mapping.role)).done())
            .collect(),
        InformationRelation::UserMappingOptions => user_mappings(snapshot)
            .iter()
            .flat_map(|mapping| {
                optioned(mapping.options, || {
                    server(mapping.server).set("authorization_identifier", role_shown(mapping.role))
                })
            })
            .collect(),
        InformationRelation::ColumnOptions => snapshot
            .foreign_objects(kind::COLUMN)
            .filter_map(|(object, options)| object.split_once('\n').map(|(name, column)| (name, column, options)))
            .flat_map(|(name, column, options)| {
                optioned(options, || table("table", name).set("column_name", identifier(column)))
            })
            .collect(),
        _ => Vec::new(),
    }
}
