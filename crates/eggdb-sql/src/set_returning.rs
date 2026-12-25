use crate::ast::{
    DerivedTable, ExpandedItem, ExpansionKey, Expr, ExprKind, FromClause, GeneratedTable,
    InsertSource, InsertValue, Join, JoinCondition, JoinKind, Literal, Name, Query, Select,
    SelectItem, SelectListExpansion, SetCall, TableFunction, TableReference, ValuesList,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::{Evaluator, Scope, children, first_aggregate};
use crate::memory::{RowBytes, WorkMemory};
use crate::session::{OutputColumn, QueryResult};
use crate::types::{Conversion, SqlType, Value, convert};

pub(crate) type RowSink<'s> = dyn FnMut(Value) -> SqlResult<()> + 's;

pub(crate) struct SetReturningFunction {
    pub(crate) name: &'static str,
    result_type: fn(&[Option<SqlType>]) -> SqlResult<SqlType>,
    rows: fn(&[Value], SqlType, &mut RowSink<'_>) -> SqlResult<()>,
    fields: bool,
}

const FUNCTIONS: [SetReturningFunction; 54] = [
    to_records("read_parquet"),
    to_records("read_orc"),
    to_records("read_zarr"),
    to_records("read_geotiff"),
    to_records("read_netcdf"),
    to_records("read_bam"),
    to_records("read_vcf"),
    to_records("read_arrow"),
    to_records("read_csv"),
    to_records("json_to_record"),
    to_records("jsonb_to_record"),
    to_records("json_to_recordset"),
    to_records("jsonb_to_recordset"),
    populates(crate::sql_json::POPULATE[0]),
    populates(crate::sql_json::POPULATE[1]),
    populates(crate::sql_json::POPULATE[2]),
    populates(crate::sql_json::POPULATE[3]),
    SetReturningFunction {
        name: crate::sql_json::TABLE,
        result_type: crate::sql_json::table_type,
        rows: to_record_rows,
        fields: true,
    },
    SetReturningFunction {
        name: crate::xml_path::TABLE,
        result_type: crate::xml_path::table_type,
        rows: to_record_rows,
        fields: true,
    },
    SetReturningFunction {
        name: "jsonb_path_query",
        result_type: json_path_query_type,
        rows: json_path_query_rows,
        fields: false,
    },
    SetReturningFunction {
        name: "jsonb_path_query_tz",
        result_type: json_path_query_type,
        rows: json_path_query_tz_rows,
        fields: false,
    },
    SetReturningFunction {
        name: "generate_series",
        result_type: series_type,
        rows: series_rows,
        fields: false,
    },
    SetReturningFunction {
        name: "unnest",
        result_type: unnest_type,
        rows: unnest_rows,
        fields: false,
    },
    SetReturningFunction {
        name: "generate_subscripts",
        result_type: subscripts_type,
        rows: subscripts_rows,
        fields: false,
    },
    SetReturningFunction {
        name: "pg_partition_ancestors",
        result_type: crate::pg_catalog::partition_ancestors_type,
        rows: crate::pg_catalog::partition_ancestors_rows,
        fields: false,
    },
    SetReturningFunction {
        name: "regexp_matches",
        result_type: regexp_matches_type,
        rows: regexp_matches_rows,
        fields: false,
    },
    SetReturningFunction {
        name: "regexp_split_to_table",
        result_type: regexp_split_type,
        rows: regexp_split_rows,
        fields: false,
    },
    SetReturningFunction {
        name: "string_to_table",
        result_type: string_to_table_type,
        rows: string_to_table_rows,
        fields: false,
    },
    json_records("json_each", json_record_type, json_each_rows),
    json_records("jsonb_each", jsonb_record_type, jsonb_each_rows),
    json_records("json_each_text", json_record_type, json_each_text_rows),
    json_records("jsonb_each_text", jsonb_record_type, jsonb_each_text_rows),
    json_records("json_array_elements", json_type, json_array_elements_rows),
    json_records(
        "jsonb_array_elements",
        jsonb_type,
        jsonb_array_elements_rows,
    ),
    json_records(
        "json_array_elements_text",
        json_text_type,
        json_array_elements_text_rows,
    ),
    json_records(
        "jsonb_array_elements_text",
        jsonb_text_type,
        jsonb_array_elements_text_rows,
    ),
    SetReturningFunction {
        name: "json_object_keys",
        result_type: json_text_type,
        rows: json_object_keys_rows,
        fields: false,
    },
    SetReturningFunction {
        name: "jsonb_object_keys",
        result_type: jsonb_text_type,
        rows: jsonb_object_keys_rows,
        fields: false,
    },
    SetReturningFunction {
        name: OPENJSON_FUNCTION,
        result_type: openjson_type,
        rows: openjson_rows,
        fields: false,
    },
    SetReturningFunction {
        name: crate::json_functions::OPENJSON_PAIRS,
        result_type: openjson_pairs_type,
        rows: openjson_pair_rows,
        fields: true,
    },
    SetReturningFunction {
        name: STRING_SPLIT_FUNCTION,
        result_type: string_split_type,
        rows: string_split_rows,
        fields: false,
    },
    SetReturningFunction {
        name: "eggdb_foreign",
        result_type: crate::foreign::foreign_type,
        rows: crate::foreign::foreign_rows,
        fields: false,
    },
    SetReturningFunction {
        name: crate::records::EXPAND_ARRAY_FUNCTION,
        result_type: crate::records::expanded_array_type,
        rows: crate::records::expanded_array_rows,
        fields: false,
    },
    SetReturningFunction {
        name: "skeys",
        result_type: hstore_keys_type,
        rows: hstore_keys_rows,
        fields: false,
    },
    SetReturningFunction {
        name: "svals",
        result_type: hstore_values_type,
        rows: hstore_values_rows,
        fields: false,
    },
    SetReturningFunction {
        name: crate::text_search::TOKEN_TYPES_FUNCTION,
        result_type: text_search_type,
        rows: token_type_rows,
        fields: true,
    },
    SetReturningFunction {
        name: crate::text_search::PARSE_FUNCTION,
        result_type: text_search_type,
        rows: parse_rows,
        fields: true,
    },
    SetReturningFunction {
        name: crate::geo_functions::DUMP,
        result_type: text_search_type,
        rows: geo_dump_rows,
        fields: true,
    },
    SetReturningFunction {
        name: crate::geo_functions::DUMP_POINTS,
        result_type: text_search_type,
        rows: geo_dump_points_rows,
        fields: true,
    },
    SetReturningFunction {
        name: crate::text_search::DEBUG_FUNCTION,
        result_type: text_search_type,
        rows: debug_rows,
        fields: true,
    },
    SetReturningFunction {
        name: crate::hstore_functions::EACH,
        result_type: hstore_each_type,
        rows: hstore_each_rows,
        fields: true,
    },
    SetReturningFunction {
        name: crate::pg_catalog::acl::EXPLODE,
        result_type: crate::pg_catalog::acl::explode_type,
        rows: crate::pg_catalog::acl::exploded_rows,
        fields: true,
    },
    SetReturningFunction {
        name: crate::sqlite_json::EACH,
        result_type: crate::sqlite_json::each_type,
        rows: sqlite_json_each_rows,
        fields: true,
    },
    SetReturningFunction {
        name: crate::sqlite_json::TREE,
        result_type: crate::sqlite_json::each_type,
        rows: sqlite_json_tree_rows,
        fields: true,
    },
    SetReturningFunction {
        name: crate::pg_catalog::PARTITION_TREE,
        result_type: crate::pg_catalog::partition_tree_type,
        rows: crate::pg_catalog::partition_tree_rows,
        fields: true,
    },
    SetReturningFunction {
        name: crate::event_triggers::DDL_COMMANDS,
        result_type: ddl_commands_type,
        rows: ddl_commands_rows,
        fields: true,
    },
    SetReturningFunction {
        name: crate::event_triggers::DROPPED_OBJECTS,
        result_type: dropped_objects_type,
        rows: dropped_objects_rows,
        fields: true,
    },
];

fn ddl_commands_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    crate::event_triggers::record_type(crate::event_triggers::DDL_COMMANDS, types)
}

fn dropped_objects_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    crate::event_triggers::record_type(crate::event_triggers::DROPPED_OBJECTS, types)
}

fn ddl_commands_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::event_triggers::record_rows(crate::event_triggers::DDL_COMMANDS, values, sink)
}

fn dropped_objects_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::event_triggers::record_rows(crate::event_triggers::DROPPED_OBJECTS, values, sink)
}

fn hstore_keys_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    crate::hstore_functions::set_result_type("skeys", types)
}

fn hstore_values_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    crate::hstore_functions::set_result_type("svals", types)
}

fn hstore_each_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    crate::hstore_functions::set_result_type(crate::hstore_functions::EACH, types)
}

fn hstore_keys_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::hstore_functions::key_rows(values, sink)
}

fn hstore_values_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::hstore_functions::value_rows(values, sink)
}

fn text_search_type(_: &[Option<SqlType>]) -> SqlResult<SqlType> {
    Ok(SqlType::Text)
}

fn token_type_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::text_search::token_type_rows(values, &mut |record| {
        sink(crate::json_functions::record_text(&record))
    })
}

fn parse_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::text_search::parse_rows(values, &mut |record| {
        sink(crate::json_functions::record_text(&record))
    })
}

fn geo_dump_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::geo_functions::dump_records(crate::geo_functions::DUMP, values, &mut |record| {
        sink(crate::json_functions::record_text(&record))
    })
}

fn geo_dump_points_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::geo_functions::dump_records(crate::geo_functions::DUMP_POINTS, values, &mut |record| {
        sink(crate::json_functions::record_text(&record))
    })
}

fn debug_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::text_search::debug_rows(values, &mut |record| {
        sink(crate::json_functions::record_text(&record))
    })
}

fn hstore_each_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::hstore_functions::each_records(values, &mut |record| {
        sink(crate::json_functions::record_text(&record))
    })
}

fn sqlite_json_each_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::sqlite_json::each_rows(crate::sqlite_json::EACH, values, sink)
}

fn sqlite_json_tree_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::sqlite_json::each_rows(crate::sqlite_json::TREE, values, sink)
}

fn record_columns(name: &str) -> Vec<OutputColumn> {
    if let Some(function) = crate::server_functions::named(name) {
        return function
            .columns()
            .iter()
            .map(|(column, sql_type)| OutputColumn {
                name: (*column).to_owned(),
                sql_type: Some(*sql_type),
            })
            .collect();
    }
    if name == crate::sqlite_json::EACH || name == crate::sqlite_json::TREE {
        return crate::sqlite_json::EACH_COLUMNS
            .iter()
            .map(|(column, sql_type)| OutputColumn {
                name: (*column).to_owned(),
                sql_type: Some(*sql_type),
            })
            .collect();
    }
    if name == crate::pg_catalog::PARTITION_TREE {
        return crate::pg_catalog::PARTITION_TREE_COLUMNS
            .iter()
            .map(|(column, sql_type)| OutputColumn {
                name: (*column).to_owned(),
                sql_type: Some(*sql_type),
            })
            .collect();
    }
    if name == crate::event_triggers::DDL_COMMANDS || name == crate::event_triggers::DROPPED_OBJECTS
    {
        let columns: &[(&str, SqlType)] = if name == crate::event_triggers::DDL_COMMANDS {
            &crate::event_triggers::DDL_COMMANDS_COLUMNS
        } else {
            &crate::event_triggers::DROPPED_OBJECTS_COLUMNS
        };
        return columns
            .iter()
            .map(|(column, sql_type)| OutputColumn {
                name: (*column).to_owned(),
                sql_type: Some(*sql_type),
            })
            .collect();
    }
    if name == crate::pg_catalog::acl::EXPLODE {
        return crate::pg_catalog::acl::EXPLODED_COLUMNS
            .iter()
            .map(|(column, sql_type)| OutputColumn {
                name: (*column).to_owned(),
                sql_type: Some(*sql_type),
            })
            .collect();
    }
    let text_search_columns: Option<&[(&str, SqlType)]> = match name {
        crate::text_search::TOKEN_TYPES_FUNCTION => Some(&crate::text_search::TOKEN_TYPE_COLUMNS),
        crate::text_search::PARSE_FUNCTION => Some(&crate::text_search::PARSE_COLUMNS),
        crate::text_search::DEBUG_FUNCTION => Some(&crate::text_search::DEBUG_COLUMNS),
        crate::geo_functions::DUMP | crate::geo_functions::DUMP_POINTS => {
            Some(&crate::geo_functions::DUMP_COLUMNS)
        }
        _ => None,
    };
    if let Some(columns) = text_search_columns {
        return columns
            .iter()
            .map(|(column, sql_type)| OutputColumn {
                name: (*column).to_owned(),
                sql_type: Some(*sql_type),
            })
            .collect();
    }
    if name == crate::hstore_functions::EACH {
        return crate::hstore_functions::EACH_COLUMNS
            .iter()
            .map(|column| OutputColumn {
                name: (*column).to_owned(),
                sql_type: Some(SqlType::Text),
            })
            .collect();
    }
    crate::json_functions::record_names(name)
        .iter()
        .zip(crate::json_functions::record_types(name))
        .map(|(column, sql_type)| OutputColumn {
            name: (*column).to_owned(),
            sql_type: Some(sql_type),
        })
        .collect()
}

fn record_rows(
    name: &str,
    values: &[Value],
    sink: &mut crate::json_functions::RecordSink<'_>,
) -> SqlResult<()> {
    if let Some(written) = crate::server_functions::record_rows(name, values, sink) {
        written
    } else if name == crate::hstore_functions::EACH {
        crate::hstore_functions::each_records(values, sink)
    } else if name == crate::pg_catalog::acl::EXPLODE {
        crate::pg_catalog::acl::exploded_records(values, sink)
    } else if name == crate::pg_catalog::PARTITION_TREE {
        crate::pg_catalog::partition_tree_records(values, sink)
    } else if name == crate::event_triggers::DDL_COMMANDS {
        crate::event_triggers::ddl_command_records(values, sink)
    } else if name == crate::event_triggers::DROPPED_OBJECTS {
        crate::event_triggers::dropped_object_records(values, sink)
    } else if name == crate::sqlite_json::EACH || name == crate::sqlite_json::TREE {
        crate::sqlite_json::each_records(name, values, sink)
    } else if name == crate::geo_functions::DUMP || name == crate::geo_functions::DUMP_POINTS {
        crate::geo_functions::dump_records(name, values, sink)
    } else if name == crate::text_search::TOKEN_TYPES_FUNCTION {
        crate::text_search::token_type_rows(values, sink)
    } else if name == crate::text_search::PARSE_FUNCTION {
        crate::text_search::parse_rows(values, sink)
    } else if name == crate::text_search::DEBUG_FUNCTION {
        crate::text_search::debug_rows(values, sink)
    } else if name == crate::json_functions::OPENJSON_PAIRS {
        crate::json_functions::openjson_pair_rows(values, sink)
    } else {
        crate::json_functions::record_rows(name, values, sink)
    }
}

pub(crate) const OPENJSON_FUNCTION: &str = "*openjson*";
pub(crate) const STRING_SPLIT_FUNCTION: &str = "*string_split*";

fn string_split_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    match types {
        [_, _] => Ok(SqlType::Text),
        _ => Err(does_not_exist("STRING_SPLIT", types)),
    }
}

fn string_split_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::sqlserver_strings::split_rows(values, sink)
}

fn openjson_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    match types {
        [None] => Ok(SqlType::Json),
        [Some(sql_type)] if sql_type.is_character() || *sql_type == SqlType::Json => {
            Ok(SqlType::Json)
        }
        _ => Err(does_not_exist("OPENJSON", types)),
    }
}

fn openjson_pairs_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    openjson_type(types).map(|_| SqlType::Text)
}

fn openjson_pair_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::json_functions::openjson_pair_rows(values, &mut |record| {
        sink(crate::json_functions::record_text(&record))
    })
}

fn openjson_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::json_functions::openjson_rows(values, &mut |record| {
        sink(crate::json_functions::record_text(&record))
    })
}

const fn populates(name: &'static str) -> SetReturningFunction {
    SetReturningFunction {
        name,
        result_type: crate::sql_json::populate_type,
        rows: to_record_rows,
        fields: true,
    }
}

const fn to_records(name: &'static str) -> SetReturningFunction {
    SetReturningFunction {
        name,
        result_type: crate::json_to_record::result_type,
        rows: to_record_rows,
        fields: true,
    }
}

fn to_record_rows(_: &[Value], _: SqlType, _: &mut RowSink<'_>) -> SqlResult<()> {
    Err(crate::json_to_record::definition_list_required())
}

const fn json_records(
    name: &'static str,
    result_type: fn(&[Option<SqlType>]) -> SqlResult<SqlType>,
    rows: fn(&[Value], SqlType, &mut RowSink<'_>) -> SqlResult<()>,
) -> SetReturningFunction {
    SetReturningFunction {
        name,
        result_type,
        rows,
        fields: true,
    }
}

fn one_document_argument(
    name: &str,
    types: &[Option<SqlType>],
    accepted: SqlType,
) -> SqlResult<()> {
    match types {
        [None] => Ok(()),
        [Some(sql_type)] if *sql_type == accepted || sql_type.is_character() => Ok(()),
        _ => Err(does_not_exist(name, types)),
    }
}

fn json_record_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    one_document_argument("json_each", types, SqlType::Json).map(|()| SqlType::Text)
}

fn jsonb_record_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    one_document_argument("jsonb_each", types, SqlType::Jsonb).map(|()| SqlType::Text)
}

fn json_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    one_document_argument("json_array_elements", types, SqlType::Json).map(|()| SqlType::Json)
}

fn jsonb_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    one_document_argument("jsonb_array_elements", types, SqlType::Jsonb).map(|()| SqlType::Jsonb)
}

fn json_text_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    one_document_argument("json_object_keys", types, SqlType::Json).map(|()| SqlType::Text)
}

fn jsonb_text_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    one_document_argument("jsonb_object_keys", types, SqlType::Jsonb).map(|()| SqlType::Text)
}

fn json_rows_of(name: &str, values: &[Value], sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::json_functions::record_rows(name, values, &mut |record| {
        sink(crate::json_functions::record_text(&record))
    })
}

fn json_each_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    json_rows_of("json_each", values, sink)
}

fn jsonb_each_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    json_rows_of("jsonb_each", values, sink)
}

fn json_each_text_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    json_rows_of("json_each_text", values, sink)
}

fn jsonb_each_text_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    json_rows_of("jsonb_each_text", values, sink)
}

fn json_array_elements_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    json_rows_of("json_array_elements", values, sink)
}

fn jsonb_array_elements_rows(
    values: &[Value],
    _: SqlType,
    sink: &mut RowSink<'_>,
) -> SqlResult<()> {
    json_rows_of("jsonb_array_elements", values, sink)
}

fn json_array_elements_text_rows(
    values: &[Value],
    _: SqlType,
    sink: &mut RowSink<'_>,
) -> SqlResult<()> {
    json_rows_of("json_array_elements_text", values, sink)
}

fn jsonb_array_elements_text_rows(
    values: &[Value],
    _: SqlType,
    sink: &mut RowSink<'_>,
) -> SqlResult<()> {
    json_rows_of("jsonb_array_elements_text", values, sink)
}

fn json_object_keys_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    json_rows_of("json_object_keys", values, sink)
}

fn jsonb_object_keys_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    json_rows_of("jsonb_object_keys", values, sink)
}

fn json_path_query_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    let document = |sql_type: &Option<SqlType>| {
        sql_type.is_none_or(|sql_type| {
            matches!(sql_type, SqlType::Jsonb | SqlType::Json) || sql_type.is_character()
        })
    };
    let path = |sql_type: &Option<SqlType>| sql_type.is_none_or(SqlType::is_character);
    let silent =
        |sql_type: &Option<SqlType>| sql_type.is_none_or(|sql_type| sql_type == SqlType::Boolean);
    let accepted = match types {
        [target, path_type] => document(target) && path(path_type),
        [target, path_type, vars] => document(target) && path(path_type) && document(vars),
        [target, path_type, vars, flag] => {
            document(target) && path(path_type) && document(vars) && silent(flag)
        }
        _ => false,
    };
    if accepted {
        Ok(SqlType::Jsonb)
    } else {
        Err(does_not_exist("jsonb_path_query", types))
    }
}

fn json_path_query_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::json_path::query_rows(values, false, sink)
}

fn json_path_query_tz_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::json_path::query_rows(values, true, sink)
}

fn text_arguments(name: &str, types: &[Option<SqlType>]) -> SqlResult<()> {
    let texts = types.iter().all(|sql_type| {
        sql_type.is_none_or(|sql_type| {
            sql_type.is_character() || crate::citext::is_citext_type(sql_type)
        })
    });
    if (2..=3).contains(&types.len()) && texts {
        Ok(())
    } else {
        Err(does_not_exist(name, types))
    }
}

fn regexp_matches_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    text_arguments("regexp_matches", types)
        .map(|()| SqlType::Array(crate::arrays::ArrayElement::Text))
}

fn regexp_split_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    text_arguments("regexp_split_to_table", types).map(|()| SqlType::Text)
}

fn regexp_matches_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::regexp_functions::matches_rows(
        &crate::citext::regexp_arguments("regexp_matches", values),
        sink,
    )
}

fn string_to_table_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    match types.len() {
        2 | 3 => Ok(SqlType::Text),
        _ => Err(does_not_exist("string_to_table", types)),
    }
}

fn string_to_table_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    let Some(text) = values.first().and_then(Value::to_text) else {
        return Ok(());
    };
    let delimiter = values.get(1).and_then(Value::to_text);
    let null_text = values.get(2).and_then(Value::to_text);
    for piece in crate::arrays::split_text(&text, delimiter.as_deref(), null_text.as_deref()) {
        sink(piece)?;
    }
    Ok(())
}

fn regexp_split_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    crate::regexp_functions::split_rows(
        &crate::citext::regexp_arguments("regexp_split_to_table", values),
        sink,
    )
}

pub(crate) const VALUES_LABEL: &str = "*VALUES*";

pub(crate) fn named(name: &str) -> Option<&'static SetReturningFunction> {
    FUNCTIONS
        .iter()
        .chain([&GIVEN, &ROUTINE])
        .find(|function| function.name == name)
        .or_else(|| {
            crate::server_functions::named(name)?;
            server_functions()
                .iter()
                .find(|function| function.name == name)
        })
}

/// The functions of `server_functions.txt` that return rows.
fn server_functions() -> &'static [SetReturningFunction] {
    static DECLARED: std::sync::OnceLock<Vec<SetReturningFunction>> = std::sync::OnceLock::new();
    DECLARED.get_or_init(|| {
        crate::server_functions::every()
            .chain(crate::server_functions::every_of_sqlite())
            .filter(|function| !matches!(function.shape, crate::server_functions::Shape::Scalar(_)))
            .map(|function| SetReturningFunction {
                name: function.name,
                result_type: record_type,
                rows: no_rows,
                fields: matches!(
                    function.shape,
                    crate::server_functions::Shape::Record { .. }
                        | crate::server_functions::Shape::Given
                ),
            })
            .collect()
    })
}

fn record_type(_types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    Ok(SqlType::Defined(crate::types::DefinedType::RECORD))
}

fn no_rows(_values: &[Value], _sql_type: SqlType, _sink: &mut RowSink<'_>) -> SqlResult<()> {
    Ok(())
}

/// A function that returns one value, called in `FROM`: one row of one column.
static SCALAR: SetReturningFunction = SetReturningFunction {
    name: "*scalar*",
    result_type: record_type,
    rows: scalar_rows,
    fields: false,
};

/// The internal call that returns its arguments after the first as rows: what a user function that
/// returns a set gave when it ran before the query. The first is a NULL of their type.
pub(crate) const GIVEN_SET: &str = "*given_set*";

/// The name of the table of functions that run in lock-step, `ROWS FROM (...)`.
pub(crate) const ROWS_FROM: &str = "*rows from*";

static GIVEN: SetReturningFunction = SetReturningFunction {
    name: GIVEN_SET,
    result_type: given_type,
    rows: given_rows_of_set,
    fields: false,
};

fn given_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    Ok(types.first().copied().flatten().unwrap_or(SqlType::Text))
}

fn given_rows_of_set(
    values: &[Value],
    _sql_type: SqlType,
    sink: &mut RowSink<'_>,
) -> SqlResult<()> {
    values.iter().skip(1).cloned().try_for_each(sink)
}

/// A user function that returns a set, called for each row of a query.
static ROUTINE: SetReturningFunction = SetReturningFunction {
    name: crate::routines::SET_ROUTINE_CALL,
    result_type: given_type,
    rows: no_rows,
    fields: false,
};

fn scalar_rows(values: &[Value], _sql_type: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    values.iter().cloned().try_for_each(sink)
}

impl SetReturningFunction {
    fn type_for(&self, types: &[Option<SqlType>]) -> SqlResult<SqlType> {
        match crate::server_functions::named(self.name) {
            Some(function) => function.output_type(types),
            None => (self.result_type)(types),
        }
    }

    fn write_rows(
        &self,
        values: &[Value],
        sql_type: SqlType,
        sink: &mut RowSink<'_>,
    ) -> SqlResult<()> {
        crate::server_functions::value_rows(self.name, values, sink)
            .unwrap_or_else(|| (self.rows)(values, sql_type, sink))
    }
}

fn type_list(types: &[Option<SqlType>]) -> String {
    types
        .iter()
        .map(|sql_type| sql_type.map_or_else(|| "unknown".to_owned(), SqlType::name))
        .collect::<Vec<_>>()
        .join(", ")
}

fn does_not_exist(name: &str, types: &[Option<SqlType>]) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_FUNCTION,
        format!("function {name}({}) does not exist", type_list(types)),
    )
    .with_hint(
        "No function matches the given name and argument types. You might need to add explicit type casts.",
    )
}

fn not_unique(name: &str, types: &[Option<SqlType>]) -> SqlError {
    SqlError::new(
        SqlState::AMBIGUOUS_FUNCTION,
        format!("function {name}({}) is not unique", type_list(types)),
    )
    .with_hint(
        "Could not choose a best candidate function. You might need to add explicit type casts.",
    )
}

/// The type of a series over numbers with a fraction or over points in time; `None` for one
/// over whole numbers.
fn wide_series_type(types: &[Option<SqlType>]) -> Option<SqlResult<SqlType>> {
    let known = || types.iter().flatten();
    if known().any(|sql_type| matches!(sql_type, SqlType::Numeric(_))) {
        let numbers = known().all(|sql_type| {
            matches!(
                sql_type,
                SqlType::Numeric(_) | SqlType::SmallInt | SqlType::Integer | SqlType::BigInt
            )
        });
        return Some(if numbers {
            Ok(SqlType::Numeric(None))
        } else {
            Err(does_not_exist("generate_series", types))
        });
    }
    let ends = types.get(..2)?;
    let zoned = ends
        .iter()
        .flatten()
        .any(|sql_type| matches!(sql_type, SqlType::TimestampTz(_)));
    let timed = zoned
        || ends
            .iter()
            .flatten()
            .any(|sql_type| matches!(sql_type, SqlType::Timestamp(_) | SqlType::Date));
    if !timed {
        return None;
    }
    let fits = ends.iter().flatten().all(|sql_type| {
        matches!(
            sql_type,
            SqlType::Timestamp(_) | SqlType::TimestampTz(_) | SqlType::Date
        )
    }) && matches!(types.get(2), Some(None | Some(SqlType::Interval(_))));
    Some(if !fits {
        Err(does_not_exist("generate_series", types))
    } else if zoned {
        Ok(SqlType::TimestampTz(None))
    } else if ends
        .iter()
        .flatten()
        .all(|sql_type| matches!(sql_type, SqlType::Date))
    {
        Ok(SqlType::TimestampTz(None))
    } else {
        Ok(SqlType::Timestamp(None))
    })
}

/// The type of a series' argument: the series' own, except that points in time are an interval
/// apart.
fn series_argument_type(series: SqlType, index: usize) -> SqlType {
    match series {
        SqlType::Timestamp(_) | SqlType::TimestampTz(_) if index == 2 => SqlType::INTERVAL,
        _ => series,
    }
}

fn zero_step() -> SqlError {
    SqlError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        "step size cannot equal zero",
    )
}

/// A series whose values are found with SQL's own operators: each is the one before plus the
/// step.
fn stepped_rows(values: &[Value], sql_type: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    let numeric = matches!(sql_type, SqlType::Numeric(_));
    let end = |value: &Value| conformed(value.clone(), sql_type);
    let (start, stop, step) = match values {
        [start, stop] => (
            end(start)?,
            end(stop)?,
            Value::Numeric(crate::numeric::Numeric::from_i64(1)),
        ),
        [start, stop, step] if numeric => (end(start)?, end(stop)?, end(step)?),
        [start, stop, step] => (
            end(start)?,
            end(stop)?,
            conformed(step.clone(), SqlType::INTERVAL)?,
        ),
        _ => return Ok(()),
    };
    if start.is_null() || stop.is_null() || step.is_null() {
        return Ok(());
    }
    let zero = if numeric {
        Value::Numeric(crate::numeric::Numeric::from_i64(0))
    } else {
        Value::Interval(crate::interval::Interval::default())
    };
    let past = crate::types::compare_values(&step, &zero);
    if past == std::cmp::Ordering::Equal {
        return Err(zero_step());
    }
    let mut current = start;
    loop {
        if crate::types::compare_values(&current, &stop) == past {
            return Ok(());
        }
        crate::cancel::check()?;
        sink(current.clone())?;
        let next = crate::eval::arithmetic(crate::ast::BinaryOperator::Add, &current, &step)?;
        if crate::types::compare_values(&next, &current) == std::cmp::Ordering::Equal {
            return Ok(());
        }
        current = next;
    }
}

fn series_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    if !(2..=3).contains(&types.len()) {
        return Err(does_not_exist("generate_series", types));
    }
    if let Some(found) = wide_series_type(types) {
        return found;
    }
    let mut widest: Option<SqlType> = None;
    for sql_type in types.iter().flatten() {
        match sql_type {
            SqlType::SmallInt | SqlType::Integer | SqlType::BigInt => {
                widest = Some(match (widest, sql_type) {
                    (Some(SqlType::BigInt), _) | (_, SqlType::BigInt) => SqlType::BigInt,
                    (Some(SqlType::Integer), _) | (_, SqlType::Integer) => SqlType::Integer,
                    _ => SqlType::SmallInt,
                });
            }
            _ => return Err(does_not_exist("generate_series", types)),
        }
    }
    match widest {
        Some(SqlType::SmallInt) | None => Err(not_unique("generate_series", types)),
        Some(found) => Ok(found),
    }
}

fn series_rows(values: &[Value], sql_type: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    if matches!(
        sql_type,
        SqlType::Numeric(_) | SqlType::Timestamp(_) | SqlType::TimestampTz(_)
    ) {
        return stepped_rows(values, sql_type, sink);
    }
    let number = |value: &Value| value.as_integer().map(i128::from);
    let (start, stop, step) = match values {
        [start, stop] => (number(start), number(stop), Some(1)),
        [start, stop, step] => (number(start), number(stop), number(step)),
        _ => return Ok(()),
    };
    let (Some(start), Some(stop), Some(step)) = (start, stop, step) else {
        return Ok(());
    };
    if step == 0 {
        return Err(zero_step());
    }
    let mut current = start;
    while (step > 0 && current <= stop) || (step < 0 && current >= stop) {
        let value = i64::try_from(current).map_err(|_| crate::types::out_of_range(sql_type))?;
        sink(crate::types::integer_value(value, sql_type)?)?;
        current += step;
    }
    Ok(())
}

fn unnests_vector(name: &str, types: &[Option<SqlType>]) -> bool {
    name == "unnest"
        && matches!(types, [Some(SqlType::Defined(defined))] if *defined == crate::types::DefinedType::TSVECTOR)
}

fn unnest_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    match types {
        [Some(SqlType::Array(element))] => Ok(element.sql_type()),
        _ if unnests_vector("unnest", types) => Ok(SqlType::Text),
        [None] => Err(not_unique("unnest", types)),
        _ => Err(does_not_exist("unnest", types)),
    }
}

fn unnest_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    if let [Value::Array(array)] = values {
        for item in crate::array_dimensions::leaves(array) {
            sink(item.clone())?;
        }
    }
    Ok(())
}

fn subscripts_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    match types {
        [Some(SqlType::Array(_)), _] | [Some(SqlType::Array(_)), _, _] => Ok(SqlType::Integer),
        [None, _] | [None, _, _] => Err(not_unique("generate_subscripts", types)),
        _ => Err(does_not_exist("generate_subscripts", types)),
    }
}

fn subscripts_rows(values: &[Value], _: SqlType, sink: &mut RowSink<'_>) -> SqlResult<()> {
    let (Some(Value::Array(array)), Some(dimension)) = (values.first(), values.get(1)) else {
        return Ok(());
    };
    let shape = crate::array_dimensions::dimensions(array);
    let Some(&(lower, count)) = dimension
        .as_integer()
        .and_then(|dimension| usize::try_from(dimension).ok())
        .and_then(|dimension| dimension.checked_sub(1))
        .and_then(|at| shape.get(at))
    else {
        return Ok(());
    };
    let reverse = matches!(values.get(2), Some(Value::Boolean(true)));
    let lower = i64::from(lower);
    let count = count as i64;
    let mut emit = |offset: i64| match i32::try_from(lower + offset) {
        Ok(subscript) => sink(Value::Integer(subscript)),
        Err(_) => Ok(()),
    };
    if reverse {
        for offset in (0..count).rev() {
            emit(offset)?;
        }
    } else {
        for offset in 0..count {
            emit(offset)?;
        }
    }
    Ok(())
}

fn is_unknown_literal(expr: &Expr) -> bool {
    matches!(
        expr.kind,
        ExprKind::Literal(Literal::String(_) | Literal::Null)
    )
}

fn argument_types(arguments: &[Expr], scope: Scope<'_>) -> Vec<Option<SqlType>> {
    arguments
        .iter()
        .map(|argument| {
            if is_unknown_literal(argument) {
                None
            } else {
                crate::typing::static_type(argument, scope)
            }
        })
        .collect()
}

fn value_types(values: &[Value], declared: &[Option<SqlType>]) -> Vec<Option<SqlType>> {
    values
        .iter()
        .zip(declared)
        .map(|(value, declared)| declared.or_else(|| value.sql_type()))
        .collect()
}

pub(crate) fn returns_a_set_in_expressions(name: &str) -> bool {
    named(name).is_some() && !crate::sql_json::SCALAR_POPULATE.contains(&name)
}

pub(crate) fn mentions_set_returning(expr: &Expr) -> bool {
    matches!(&expr.kind, ExprKind::Function { name, .. } if returns_a_set_in_expressions(name))
        || children(expr).into_iter().any(mentions_set_returning)
}

/// The source of an `INSERT ... VALUES`: a single row that calls a set-returning function gives as
/// many rows as the function does, so it is a `SELECT` of the row's expressions.
pub(crate) fn inserted_rows(mut rows: Vec<Vec<InsertValue>>) -> InsertSource {
    let calls_a_set = |value: &InsertValue| matches!(value, InsertValue::Expr(expr) if mentions_set_returning(expr));
    let is_expression = |value: &InsertValue| matches!(value, InsertValue::Expr(_));
    let [row] = rows.as_slice() else {
        return InsertSource::Values(rows);
    };
    if !row.iter().any(calls_a_set) || !row.iter().all(is_expression) {
        return InsertSource::Values(rows);
    }
    let items: Vec<Expr> = rows
        .drain(..)
        .flatten()
        .filter_map(|value| match value {
            InsertValue::Expr(expr) => Some(expr),
            InsertValue::Default => None,
        })
        .collect();
    let position = items.first().map_or(0, |expr| expr.position);
    InsertSource::Query(Box::new(Query::of_select(
        crate::triggers::constant_select(items),
        position,
    )))
}

fn first_set_returning(expr: &Expr) -> Option<&Expr> {
    if matches!(&expr.kind, ExprKind::Function { name, .. } if returns_a_set_in_expressions(name)) {
        return Some(expr);
    }
    children(expr).into_iter().find_map(first_set_returning)
}

fn is_set_call(expr: &Expr) -> bool {
    matches!(&expr.kind, ExprKind::Function { name, .. } if returns_a_set_in_expressions(name))
}

fn refuse_in(expr: &Expr, clause: &str) -> SqlResult<()> {
    match first_set_returning(expr) {
        Some(found) => Err(SqlError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("set-returning functions are not allowed in {clause}"),
        )
        .at(found.position)),
        None => Ok(()),
    }
}

const MOVE_TO_FROM: &str =
    "You might be able to move the set-returning function into a LATERAL FROM item.";

fn refuse_sets_within(expr: &Expr, message: &str) -> SqlResult<()> {
    match first_set_returning(expr) {
        Some(found) => Err(
            SqlError::new(SqlState::FEATURE_NOT_SUPPORTED, message.to_owned())
                .with_hint(MOVE_TO_FROM)
                .at(found.position),
        ),
        None => Ok(()),
    }
}

pub(crate) fn select_mentions_set_returning(select: &Select) -> bool {
    select.items.iter().any(|item| match item {
        SelectItem::Expr { expr, .. } => mentions_set_returning(expr),
        SelectItem::Wildcard { .. } => false,
    }) || select.filter.iter().any(mentions_set_returning)
        || select.group_by.iter().any(mentions_set_returning)
        || select.having.iter().any(mentions_set_returning)
        || select
            .order_by
            .iter()
            .any(|item| mentions_set_returning(&item.expr))
        || select.distinct_on.iter().any(mentions_set_returning)
        || select.from.as_ref().is_some_and(|from| {
            from.joins.iter().any(|join| {
                matches!(&join.condition, JoinCondition::On(on) if mentions_set_returning(on))
            })
        })
}

pub(crate) fn select_mentions_window(select: &Select) -> bool {
    let mentions = |expr: &Expr| crate::window::first_call(expr).is_some();
    select.items.iter().any(|item| match item {
        SelectItem::Expr { expr, .. } => mentions(expr),
        SelectItem::Wildcard { .. } => false,
    }) || select.filter.iter().any(mentions)
        || select.group_by.iter().any(mentions)
        || select.having.iter().any(mentions)
        || select.order_by.iter().any(|item| mentions(&item.expr))
        || select.distinct_on.iter().any(mentions)
}

pub(crate) fn select_needs_expansion(select: &Select) -> bool {
    select_mentions_set_returning(select) || select_mentions_window(select)
}

fn forbid_window(expr: &Expr, clause: &str) -> SqlResult<()> {
    match crate::window::first_call(expr) {
        Some(found) => Err(SqlError::new(
            SqlState::WINDOWING_ERROR,
            format!("window functions are not allowed in {clause}"),
        )
        .at(found.position)),
        None => Ok(()),
    }
}

fn check_calls(expr: &Expr) -> SqlResult<()> {
    if crate::window::is_call(expr) {
        crate::window::check_call(expr)?;
        return children(expr).into_iter().try_for_each(|child| {
            refuse_sets_within(
                child,
                "window function calls cannot contain set-returning function calls",
            )
        });
    }
    match &expr.kind {
        ExprKind::Aggregate {
            argument: Some(argument),
            ..
        } => {
            refuse_sets_within(
                argument,
                "aggregate function calls cannot contain set-returning function calls",
            )?;
            return match crate::window::first_call(argument) {
                Some(found) => Err(SqlError::new(
                    SqlState::GROUPING_ERROR,
                    "aggregate function calls cannot contain window function calls",
                )
                .at(found.position)),
                None => Ok(()),
            };
        }
        ExprKind::Case { .. } => {
            refuse_sets_within(expr, "set-returning functions are not allowed in CASE")?
        }
        ExprKind::Function { name, .. } if name == "coalesce" => {
            refuse_sets_within(expr, "set-returning functions are not allowed in COALESCE")?;
        }
        _ => {}
    }
    children(expr).into_iter().try_for_each(check_calls)
}

fn check_placement(select: &Select) -> SqlResult<()> {
    let listed = select.items.iter().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr),
        SelectItem::Wildcard { .. } => None,
    });
    listed
        .chain(select.order_by.iter().map(|item| &item.expr))
        .chain(select.distinct_on.iter())
        .try_for_each(check_calls)?;
    if let Some(filter) = &select.filter {
        refuse_in(filter, "WHERE")?;
        forbid_window(filter, "WHERE")?;
    }
    for key in &select.group_by {
        forbid_window(key, "GROUP BY")?;
    }
    if let Some(having) = &select.having {
        refuse_in(having, "HAVING")?;
        forbid_window(having, "HAVING")?;
    }
    for expr in select.limit.iter().chain(select.offset.iter()) {
        refuse_in(expr, "LIMIT")?;
        forbid_window(expr, "LIMIT")?;
    }
    if let Some(from) = &select.from {
        for join in &from.joins {
            if let JoinCondition::On(on) = &join.condition {
                refuse_in(on, "JOIN conditions")?;
                forbid_window(on, "JOIN conditions")?;
            }
        }
    }
    Ok(())
}

/// Puts the select-list items that `GROUP BY` names by position, or by the name of an item with a
/// set-returning call, in their place, since the expansion moves the items.
fn settle_group_keys(select: &mut Select) -> SqlResult<()> {
    let Select {
        items, group_by, ..
    } = select;
    for key in group_by {
        let item = match &key.kind {
            ExprKind::Literal(Literal::Integer(number)) => {
                let at = usize::try_from(*number)
                    .ok()
                    .and_then(|number| number.checked_sub(1))
                    .filter(|&at| at < items.len());
                let has_star = items
                    .iter()
                    .take(at.unwrap_or(items.len()).saturating_add(1))
                    .any(|item| matches!(item, SelectItem::Wildcard { .. }));
                match at {
                    _ if has_star => None,
                    Some(at) => items.get(at),
                    None => {
                        return Err(SqlError::new(
                            SqlState::INVALID_COLUMN_REFERENCE,
                            format!("GROUP BY position {number} is not in select list"),
                        )
                        .at(key.position));
                    }
                }
            }
            ExprKind::Column {
                qualifier: None,
                name,
            } => items.iter().find(|item| match item {
                SelectItem::Expr { expr, alias } => {
                    mentions_set_returning(expr)
                        && match alias {
                            Some(alias) => alias == name,
                            None => crate::eval::output_name(expr) == *name,
                        }
                }
                SelectItem::Wildcard { .. } => false,
            }),
            _ => None,
        };
        let Some(SelectItem::Expr { expr, .. }) = item else {
            continue;
        };
        *key = match &expr.kind {
            ExprKind::Literal(Literal::Integer(_)) => Expr {
                kind: ExprKind::Cast {
                    expr: Box::new(expr.clone()),
                    sql_type: SqlType::BigInt,
                },
                position: expr.position,
            },
            _ => expr.clone(),
        };
    }
    Ok(())
}

const GROUPED_SETS: &str = "\u{1}grouped sets";

struct GroupedSet {
    shape: Expr,
    column: String,
}

fn with_grouped_sets(expr: &Expr, sets: &[GroupedSet]) -> SqlResult<Expr> {
    if !mentions_set_returning(expr) {
        return Ok(expr.clone());
    }
    let shape = crate::aggregate::shape_of(expr);
    match sets.iter().find(|set| set.shape == shape) {
        Some(set) => Ok(Expr {
            kind: ExprKind::Column {
                qualifier: Some(GROUPED_SETS.to_owned()),
                name: set.column.clone(),
            },
            position: expr.position,
        }),
        None => crate::aggregate::rebuild(expr, &mut |child| with_grouped_sets(child, sets)),
    }
}

/// Moves the `GROUP BY` keys that call set-returning functions into a `LATERAL` item, so the rows
/// are multiplied before they are grouped, all of the keys in lock-step.
fn expand_grouped_sets(select: &mut Select) -> SqlResult<()> {
    let mut sets: Vec<GroupedSet> = Vec::new();
    let mut items = Vec::new();
    let mut names = Vec::new();
    let mut position = 0;
    for key in &select.group_by {
        let Some(call) = first_set_returning(key) else {
            continue;
        };
        if let Some(aggregate) = first_aggregate(key) {
            return Err(SqlError::new(
                SqlState::GROUPING_ERROR,
                "aggregate functions are not allowed in GROUP BY",
            )
            .at(aggregate.position));
        }
        forbid_window(key, "GROUP BY")?;
        let shape = crate::aggregate::shape_of(key);
        if sets.iter().any(|set| set.shape == shape) {
            continue;
        }
        position = call.position;
        let column = format!(
            "{}grouped set {}",
            crate::temp_tables::HIDDEN_COLUMN_MARKER,
            sets.len()
        );
        items.push(SelectItem::Expr {
            expr: key.clone(),
            alias: Some(format!("set {}", sets.len())),
        });
        names.push(Name {
            text: column.clone(),
            position,
        });
        sets.push(GroupedSet { shape, column });
    }
    if sets.is_empty() {
        return Ok(());
    }
    for item in &mut select.items {
        if let SelectItem::Expr { expr, alias } = item
            && mentions_set_returning(expr)
        {
            alias.get_or_insert_with(|| crate::eval::output_name(expr));
            *expr = with_grouped_sets(expr, &sets)?;
        }
    }
    let others = select
        .group_by
        .iter_mut()
        .chain(select.having.iter_mut())
        .chain(select.distinct_on.iter_mut())
        .chain(select.order_by.iter_mut().map(|item| &mut item.expr));
    for expr in others {
        *expr = with_grouped_sets(expr, &sets)?;
    }
    let query = Query::of_select(
        Select {
            distinct: false,
            items,
            from: None,
            filter: None,
            group_by: Vec::new(),
            having: None,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            source_row_limit: None,
            locking: None,
            grouping_sets: None,
            distinct_on: Vec::new(),
        },
        position,
    );
    let table = TableReference {
        name: Name {
            text: GROUPED_SETS.to_owned(),
            position,
        },
        alias: Some(GROUPED_SETS.to_owned()),
        derived: Some(Box::new(DerivedTable {
            query,
            column_names: names,
            dialect: crate::constraints::current_dialect(),
            lateral: select.from.is_some(),
            hierarchy: None,
            barrier: false,
        })),
        generated: None,
        only: false,
        partition_selection: None,
        system_time: None,
    };
    match &mut select.from {
        Some(from) => from.joins.push(Join {
            kind: JoinKind::Cross,
            table,
            condition: JoinCondition::Always,
            lateral_keys: None,
        }),
        None => {
            select.from = Some(FromClause {
                first: table,
                joins: Vec::new(),
            });
        }
    }
    Ok(())
}

const VOLATILE_FUNCTIONS: [&str; 9] = [
    "random",
    "random_normal",
    "gen_random_uuid",
    "uuidv4",
    "uuidv7",
    "clock_timestamp",
    "timeofday",
    "nextval",
    "pg_sleep",
];

fn mentions_volatile(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Aggregate { .. } | ExprKind::Subquery(_) => false,
        ExprKind::Function { name, .. } if VOLATILE_FUNCTIONS.contains(&name.as_str()) => true,
        _ => children(expr).into_iter().any(mentions_volatile),
    }
}

fn computed_at(expr: &Expr) -> Option<usize> {
    first_set_returning(expr)
        .or_else(|| crate::window::first_call(expr))
        .map(|call| call.position)
}

const WINDOW_SLOTS: usize = usize::MAX / 2;
const SET_SLOTS: usize = usize::MAX / 4 * 3;

fn lost_window(position: usize) -> SqlError {
    SqlError::new(
        SqlState::INTERNAL_ERROR,
        "a window call lost its definition",
    )
    .at(position)
}

fn slot(index: usize, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Slot {
            index,
            sql_type: None,
        },
        position,
    }
}

#[derive(Default)]
struct Decomposition {
    inputs: Vec<Expr>,
    windows: Vec<(crate::window::WindowSpec, Vec<Expr>)>,
    sets: Vec<SetCall>,
    runs_volatile_per_row: bool,
}

fn level_above(arguments: &[Expr], sets: &[SetCall]) -> usize {
    fn highest(expr: &Expr, sets: &[SetCall]) -> usize {
        if let ExprKind::Slot { index, .. } = &expr.kind {
            return index
                .checked_sub(SET_SLOTS)
                .and_then(|at| sets.get(at))
                .map_or(0, |set| set.level + 1);
        }
        children(expr)
            .into_iter()
            .map(|child| highest(child, sets))
            .max()
            .unwrap_or(0)
    }
    arguments
        .iter()
        .map(|argument| highest(argument, sets))
        .max()
        .unwrap_or(0)
}

fn decompose(expr: &Expr, parts: &mut Decomposition) -> SqlResult<Expr> {
    let at = expr.position;
    if crate::window::is_call(expr) {
        let (spec, keys) = crate::window::split(expr.clone()).ok_or_else(|| lost_window(at))?;
        parts.windows.push((spec, keys));
        return Ok(slot(WINDOW_SLOTS + parts.windows.len() - 1, at));
    }
    if let ExprKind::Function { name, arguments } = &expr.kind
        && returns_a_set_in_expressions(name)
    {
        let arguments = arguments
            .iter()
            .map(|argument| decompose(argument, parts))
            .collect::<SqlResult<Vec<_>>>()?;
        let level = level_above(&arguments, &parts.sets);
        parts.sets.push(SetCall {
            function: name.clone(),
            arguments,
            level,
            position: at,
        });
        return Ok(slot(SET_SLOTS + parts.sets.len() - 1, at));
    }
    if matches!(
        expr.kind,
        ExprKind::Literal(_)
            | ExprKind::Constant { .. }
            | ExprKind::SessionValue { .. }
            | ExprKind::CurrentSetting { .. }
    ) {
        return Ok(expr.clone());
    }
    let stays_whole =
        computed_at(expr).is_none() && !(parts.runs_volatile_per_row && mentions_volatile(expr));
    if stays_whole {
        parts.inputs.push(expr.clone());
        return Ok(slot(parts.inputs.len() - 1, at));
    }
    crate::aggregate::rebuild(expr, &mut |child| decompose(child, parts))
}

fn renumbered(expr: &Expr, inputs: usize, windows: usize) -> SqlResult<Expr> {
    if let ExprKind::Slot { index, sql_type } = &expr.kind {
        let index = match (
            index.checked_sub(SET_SLOTS),
            index.checked_sub(WINDOW_SLOTS),
        ) {
            (Some(set), _) => inputs + windows + set,
            (None, Some(window)) => inputs + window,
            (None, None) => *index,
        };
        return Ok(Expr {
            kind: ExprKind::Slot {
                index,
                sql_type: *sql_type,
            },
            position: expr.position,
        });
    }
    crate::aggregate::rebuild(expr, &mut |child| renumbered(child, inputs, windows))
}

fn typed_slots(expr: &Expr, types: &[Option<SqlType>]) -> SqlResult<Expr> {
    if let ExprKind::Slot { index, .. } = &expr.kind {
        return Ok(Expr {
            kind: ExprKind::Slot {
                index: *index,
                sql_type: types.get(*index).copied().flatten(),
            },
            position: expr.position,
        });
    }
    crate::aggregate::rebuild(expr, &mut |child| typed_slots(child, types))
}

const RUN_END: &str = "\u{1}end of *";

struct Output {
    name: String,
    shape: Option<Expr>,
    key: ExpansionKey,
}

#[derive(Default)]
struct ExpansionBuilder {
    inner_items: Vec<SelectItem>,
    items: Vec<ExpandedItem>,
    label: Option<String>,
    run: Option<usize>,
    star_ends: Vec<usize>,
    outputs: Vec<Output>,
    multiplies_rows: bool,
    keeps_shapes: bool,
}

impl ExpansionBuilder {
    fn close_run(&mut self) {
        if let Some(width) = self.run.take() {
            self.items.push(ExpandedItem::Columns(Some(width)));
        }
    }

    fn is_computed(&self, expr: &Expr) -> bool {
        computed_at(expr).is_some() || self.multiplies_rows && mentions_volatile(expr)
    }

    fn push_window(&mut self, expr: Expr, output_name: String) -> SqlResult<()> {
        let at = expr.position;
        let (spec, keys) = crate::window::split(expr).ok_or_else(|| lost_window(at))?;
        self.items.push(ExpandedItem::Window {
            keys: keys.len(),
            spec,
            output_name,
        });
        self.inner_items
            .extend(keys.into_iter().map(|key| SelectItem::Expr {
                expr: key,
                alias: None,
            }));
        Ok(())
    }

    fn push_computed(&mut self, expr: Expr, output_name: String) -> SqlResult<()> {
        if crate::window::is_call(&expr) {
            return self.push_window(expr, output_name);
        }
        let mut parts = Decomposition {
            runs_volatile_per_row: self.multiplies_rows,
            ..Decomposition::default()
        };
        let decomposed = decompose(&expr, &mut parts)?;
        let (inputs, window_count) = (parts.inputs.len(), parts.windows.len());
        let expr = renumbered(&decomposed, inputs, window_count)?;
        let mut windows = Vec::with_capacity(window_count);
        let mut keys_of_windows = Vec::new();
        for (spec, keys) in parts.windows {
            windows.push((spec, keys.len()));
            keys_of_windows.extend(keys);
        }
        let mut sets = parts.sets;
        for set in &mut sets {
            for argument in &mut set.arguments {
                *argument = renumbered(argument, inputs, window_count)?;
            }
        }
        self.inner_items.extend(
            parts
                .inputs
                .into_iter()
                .chain(keys_of_windows)
                .map(|expr| SelectItem::Expr { expr, alias: None }),
        );
        self.items.push(ExpandedItem::Computed {
            expr,
            inputs,
            windows,
            sets,
            output_name,
        });
        Ok(())
    }

    fn add(&mut self, item: SelectItem) -> SqlResult<()> {
        let (expr, alias) = match item {
            SelectItem::Expr { expr, alias } => (expr, alias),
            star => {
                self.close_run();
                self.items.push(ExpandedItem::Columns(None));
                self.inner_items.push(star);
                self.star_ends.push(self.inner_items.len());
                return Ok(());
            }
        };
        let name = alias
            .clone()
            .unwrap_or_else(|| crate::eval::output_name(&expr));
        let computed = self.is_computed(&expr);
        if computed {
            self.close_run();
            self.label.get_or_insert_with(|| name.clone());
        }
        let offset = self.run.unwrap_or(0);
        self.outputs.push(Output {
            name: name.clone(),
            shape: self.keeps_shapes.then(|| crate::aggregate::shape_of(&expr)),
            key: ExpansionKey::Output {
                item: self.items.len(),
                offset,
            },
        });
        if computed {
            return self.push_computed(expr, name);
        }
        self.run = Some(offset + 1);
        self.inner_items.push(SelectItem::Expr { expr, alias });
        Ok(())
    }

    fn named_output(&self, expr: &Expr) -> Option<ExpansionKey> {
        match &expr.kind {
            ExprKind::Literal(Literal::Integer(number)) => Some(ExpansionKey::Ordinal {
                number: *number,
                position: expr.position,
            }),
            ExprKind::Column {
                qualifier: None,
                name,
            } => self
                .outputs
                .iter()
                .find(|output| output.name == *name)
                .map(|output| output.key),
            _ => None,
        }
    }

    fn key_for(&mut self, expr: Expr) -> SqlResult<ExpansionKey> {
        if let Some(named) = self.named_output(&expr) {
            return Ok(named);
        }
        let shape = crate::aggregate::shape_of(&expr);
        if let Some(output) = self
            .outputs
            .iter()
            .find(|output| output.shape.as_ref() == Some(&shape))
        {
            return Ok(output.key);
        }
        let key = ExpansionKey::Output {
            item: self.items.len(),
            offset: 0,
        };
        self.outputs.push(Output {
            name: String::new(),
            shape: Some(shape),
            key,
        });
        if self.is_computed(&expr) {
            self.push_computed(expr, String::new())?;
        } else {
            self.items.push(ExpandedItem::Columns(Some(1)));
            self.inner_items
                .push(SelectItem::Expr { expr, alias: None });
        }
        Ok(key)
    }

    fn inner_items(self) -> (Vec<SelectItem>, Vec<ExpandedItem>) {
        let mut inner = self.inner_items;
        if self.star_ends.len() > 1 {
            for &at in self.star_ends.iter().rev() {
                inner.insert(
                    at,
                    SelectItem::Expr {
                        expr: Expr {
                            kind: ExprKind::Literal(Literal::Null),
                            position: 0,
                        },
                        alias: Some(RUN_END.to_owned()),
                    },
                );
            }
        }
        (inner, self.items)
    }
}

/// Turns a select list with window or set-returning calls into a query for what the calls need
/// and an expansion of its rows, which also sorts them and drops duplicates by `DISTINCT ON` when
/// the keys are not all output columns.
pub(crate) fn expand_select_list(select: &mut Select) -> SqlResult<()> {
    settle_group_keys(select)?;
    expand_grouped_sets(select)?;
    check_placement(select)?;
    let position = select
        .items
        .iter()
        .find_map(|item| match item {
            SelectItem::Expr { expr, .. } => computed_at(expr),
            SelectItem::Wildcard { .. } => None,
        })
        .or_else(|| {
            select
                .order_by
                .iter()
                .map(|item| &item.expr)
                .chain(select.distinct_on.iter())
                .find_map(computed_at)
        });
    let Some(position) = position else {
        return Ok(());
    };
    let mut builder = ExpansionBuilder {
        multiplies_rows: select_mentions_set_returning(select),
        keeps_shapes: !select.order_by.is_empty() || !select.distinct_on.is_empty(),
        ..ExpansionBuilder::default()
    };
    let sorts_here = select_mentions_window(select) || !select.distinct_on.is_empty();
    for item in std::mem::take(&mut select.items) {
        builder.add(item)?;
    }
    builder.close_run();
    let visible = builder.items.len();
    let sorts_here = sorts_here
        || select
            .order_by
            .iter()
            .any(|item| builder.named_output(&item.expr).is_none());
    let mut order = Vec::new();
    let mut distinct_on = Vec::new();
    if sorts_here {
        for item in std::mem::take(&mut select.order_by) {
            let direction = crate::types::SortDirection::of(&item);
            let at = item.expr.position;
            order.push((builder.key_for(item.expr)?, direction));
            if select.distinct && builder.items.len() > visible {
                return Err(SqlError::new(
                    SqlState::INVALID_COLUMN_REFERENCE,
                    "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
                )
                .at(at));
            }
        }
        for expr in std::mem::take(&mut select.distinct_on) {
            if matches!(&expr.kind, ExprKind::Literal(literal) if !matches!(literal, Literal::Integer(_) | Literal::Null))
            {
                return Err(SqlError::syntax(
                    "non-integer constant in DISTINCT ON",
                    expr.position,
                ));
            }
            distinct_on.push(builder.key_for(expr)?);
        }
    }
    let hidden = builder.items.len() - visible;
    let label = builder.label.take().unwrap_or_default();
    let (inner_items, items) = builder.inner_items();
    let inner = Select {
        distinct: false,
        items: inner_items,
        from: select.from.take(),
        filter: select.filter.take(),
        group_by: std::mem::take(&mut select.group_by),
        having: select.having.take(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        source_row_limit: select.source_row_limit.take(),
        locking: select.locking.take(),
        grouping_sets: select.grouping_sets.take(),
        distinct_on: Vec::new(),
    };
    select.items = vec![SelectItem::Wildcard {
        qualifier: None,
        position,
    }];
    select.from = Some(FromClause {
        first: TableReference {
            name: Name {
                text: label,
                position,
            },
            alias: None,
            derived: None,
            generated: Some(Box::new(GeneratedTable::Expansion(Box::new(
                SelectListExpansion {
                    query: Query::of_select(inner, position),
                    items,
                    order,
                    distinct_on,
                    hidden,
                    position,
                },
            )))),
            only: false,
            partition_selection: None,
            system_time: None,
        },
        joins: Vec::new(),
    });
    Ok(())
}

fn conformed(value: Value, sql_type: SqlType) -> SqlResult<Value> {
    if value.is_null() || value.sql_type() == Some(sql_type) {
        return Ok(value);
    }
    if sql_type.is_string() && matches!(value, Value::Text(_)) {
        return Ok(value);
    }
    convert(value, sql_type, Conversion::Explicit)
}

pub(crate) struct GeneratedRows {
    pub(crate) columns: Vec<OutputColumn>,
    pub(crate) rows: Vec<Vec<Value>>,
    pub(crate) charge: WorkMemory,
}

impl GeneratedRows {
    pub(crate) fn empty(columns: Vec<OutputColumn>) -> Self {
        Self {
            columns,
            rows: Vec::new(),
            charge: WorkMemory::new(),
        }
    }

    pub(crate) fn of(columns: Vec<OutputColumn>, rows: Vec<Vec<Value>>) -> SqlResult<Self> {
        let mut charge = WorkMemory::new();
        for row in &rows {
            charge.charge_row(row)?;
        }
        Ok(Self {
            columns,
            rows,
            charge,
        })
    }
}

struct RowCollector {
    rows: Vec<Vec<Value>>,
    memory: WorkMemory,
}

impl RowCollector {
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            memory: WorkMemory::new(),
        }
    }

    fn push(&mut self, row: Vec<Value>) -> SqlResult<()> {
        let mut held = RowBytes::default();
        for value in &row {
            held.add(value)?;
        }
        self.memory.charge_row(&row)?;
        self.rows.push(row);
        Ok(())
    }

    fn finish(self) -> (Vec<Vec<Value>>, WorkMemory) {
        (self.rows, self.memory)
    }
}

fn function_of(function: &TableFunction) -> &'static SetReturningFunction {
    named(&function.name).unwrap_or(&SCALAR)
}

fn scalar_call(function: &TableFunction) -> Expr {
    Expr {
        kind: ExprKind::Function {
            name: function.name.clone(),
            arguments: function.arguments.clone(),
        },
        position: function.position,
    }
}

fn is_scalar(found: &SetReturningFunction) -> bool {
    found.name == SCALAR.name
}

fn function_columns(
    function: &TableFunction,
    found: &SetReturningFunction,
    label: &str,
    alias_given: bool,
    sql_type: SqlType,
    types: &[Option<SqlType>],
) -> Vec<OutputColumn> {
    let mut columns: Vec<OutputColumn> = if crate::json_to_record::is_to_record(found.name) {
        crate::json_to_record::columns(&defined_names(function), types)
    } else if !function.column_types.is_empty() {
        function
            .column_names
            .iter()
            .zip(&function.column_types)
            .map(|(name, sql_type)| OutputColumn {
                name: name.text.clone(),
                sql_type: Some(*sql_type),
            })
            .collect()
    } else if crate::sql_json::defines_columns(found.name) {
        crate::sql_json::columns(found.name, &defined_names(function), types)
    } else if found.name == crate::xml_path::TABLE {
        crate::xml_path::columns(&defined_names(function), types)
    } else if unnests_vector(found.name, types) {
        crate::text_search::UNNEST_COLUMNS
            .iter()
            .map(|(column, sql_type)| OutputColumn {
                name: (*column).to_owned(),
                sql_type: Some(*sql_type),
            })
            .collect()
    } else if found.fields {
        record_columns(found.name)
    } else {
        vec![OutputColumn {
            name: if alias_given {
                label.to_owned()
            } else {
                function.name.clone()
            },
            sql_type: Some(sql_type),
        }]
    };
    if function.ordinality {
        columns.push(OutputColumn {
            name: "ordinality".to_owned(),
            sql_type: Some(SqlType::BigInt),
        });
    }
    columns
}

pub(crate) fn table_function_columns(
    function: &TableFunction,
    label: &str,
    alias_given: bool,
    scope: Scope<'_>,
) -> SqlResult<Vec<OutputColumn>> {
    let found = function_of(function);
    check_given_columns(function, found)?;
    let types = argument_types(&function.arguments, scope);
    let sql_type = if is_scalar(found) {
        crate::typing::static_type(&scalar_call(function), scope).unwrap_or(SqlType::Text)
    } else {
        found
            .type_for(&types)
            .map_err(|error| error.at_if_unplaced(function.position))?
    };
    Ok(function_columns(
        function,
        found,
        label,
        alias_given,
        sql_type,
        &types,
    ))
}

fn check_given_columns(function: &TableFunction, found: &SetReturningFunction) -> SqlResult<()> {
    if function.column_types.is_empty() || crate::server_functions::takes_columns(found.name) {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::SYNTAX_ERROR,
        "a column definition list is only allowed for functions returning \"record\"",
    )
    .at(function.position))
}

fn defined_names(function: &TableFunction) -> Vec<String> {
    function
        .column_names
        .iter()
        .map(|name| name.text.clone())
        .collect()
}

pub(crate) struct BoundFunction {
    found: &'static SetReturningFunction,
    values: Vec<Value>,
    types: Vec<Option<SqlType>>,
    defined_names: Vec<String>,
    defined_types: Vec<SqlType>,
    sql_type: SqlType,
    ordinality: bool,
    position: usize,
}

fn bind_scalar(function: &TableFunction, evaluator: &Evaluator<'_>) -> SqlResult<BoundFunction> {
    let call = scalar_call(function);
    let value = evaluator.eval(&call, None)?;
    let sql_type = crate::typing::static_type(&call, evaluator.scope)
        .or_else(|| value.sql_type())
        .unwrap_or(SqlType::Text);
    Ok(BoundFunction {
        found: &SCALAR,
        values: vec![value],
        types: vec![Some(sql_type)],
        defined_names: defined_names(function),
        defined_types: Vec::new(),
        sql_type,
        ordinality: function.ordinality,
        position: function.position,
    })
}

pub(crate) fn bind_function(
    function: &TableFunction,
    evaluator: &Evaluator<'_>,
) -> SqlResult<BoundFunction> {
    let found = function_of(function);
    check_given_columns(function, found)?;
    if is_scalar(found) {
        return bind_scalar(function, evaluator);
    }
    let declared = argument_types(&function.arguments, evaluator.scope);
    let series_type = (found.name == "generate_series")
        .then(|| found.type_for(&declared).ok())
        .flatten();
    let mut values = Vec::with_capacity(function.arguments.len());
    let mut held = RowBytes::default();
    for (index, argument) in function.arguments.iter().enumerate() {
        let hint = series_type
            .map(|series| series_argument_type(series, index))
            .or_else(|| declared.get(index).copied().flatten());
        let value = evaluator.eval(argument, hint)?;
        held.add(&value)?;
        values.push(value);
    }
    let types: Vec<Option<SqlType>> = function
        .arguments
        .iter()
        .zip(&values)
        .zip(&declared)
        .map(|((argument, value), declared)| {
            if is_unknown_literal(argument) {
                None
            } else {
                declared.or_else(|| value.sql_type())
            }
        })
        .collect();
    let sql_type = found
        .type_for(&types)
        .map_err(|error| error.at_if_unplaced(function.position))?;
    Ok(BoundFunction {
        found,
        values,
        types,
        defined_names: defined_names(function),
        defined_types: function.column_types.clone(),
        sql_type,
        ordinality: function.ordinality,
        position: function.position,
    })
}

impl BoundFunction {
    /// Reads what the function needs from the store before it makes its rows.
    pub(crate) fn prepare(&self, reader: &dyn crate::store::KeyValueRead) -> SqlResult<()> {
        crate::server_functions::prepare(self.found.name, &self.values, reader)
            .map_err(|error| error.at_if_unplaced(self.position))
    }

    pub(crate) fn columns(
        &self,
        function: &TableFunction,
        label: &str,
        alias_given: bool,
    ) -> Vec<OutputColumn> {
        function_columns(
            function,
            self.found,
            label,
            alias_given,
            self.sql_type,
            &self.types,
        )
    }

    /// Generates the rows from the `skip`-th on, at most `take` of them, as one window of a
    /// query run over its function's rows in windows; answers whether the function has no
    /// rows after the window.
    pub(crate) fn generate_window(
        &self,
        skip: u64,
        take: u64,
        store: &mut dyn FnMut(Vec<Value>) -> SqlResult<()>,
    ) -> SqlResult<bool> {
        let mut seen: u64 = 0;
        let mut past_window = false;
        let generated = self.generate(&mut |row| {
            seen += 1;
            if seen <= skip {
                return Ok(());
            }
            if seen > skip.saturating_add(take) {
                past_window = true;
                return Err(SqlError::new(
                    SqlState::QUERY_CANCELED,
                    "the window has all its rows",
                ));
            }
            store(row)
        });
        match generated {
            Err(_) if past_window => Ok(false),
            Err(error) => Err(error),
            Ok(()) => Ok(true),
        }
    }

    pub(crate) fn generate_at_most(
        &self,
        most_rows: Option<u64>,
        store: &mut dyn FnMut(Vec<Value>) -> SqlResult<()>,
    ) -> SqlResult<()> {
        let Some(most_rows) = most_rows else {
            return self.generate(store);
        };
        if most_rows == 0 {
            return Ok(());
        }
        let mut stored: u64 = 0;
        let mut enough = false;
        let generated = self.generate(&mut |row| {
            store(row)?;
            stored += 1;
            if stored < most_rows {
                return Ok(());
            }
            enough = true;
            Err(SqlError::new(
                SqlState::QUERY_CANCELED,
                "the outer LIMIT has all its rows",
            ))
        });
        match generated {
            Err(_) if enough => Ok(()),
            generated => generated,
        }
    }

    pub(crate) fn generate(
        &self,
        store: &mut dyn FnMut(Vec<Value>) -> SqlResult<()>,
    ) -> SqlResult<()> {
        let mut ordinal: i64 = 0;
        if self.found.fields || unnests_vector(self.found.name, &self.types) {
            let mut numbered = |mut record: Vec<Value>| {
                ordinal += 1;
                if self.ordinality {
                    record.push(Value::BigInt(ordinal));
                }
                store(record)
            };
            let produced = if crate::json_to_record::is_to_record(self.found.name) {
                crate::json_to_record::rows(
                    self.found.name,
                    &self.values,
                    &self.defined_names,
                    &self.types,
                    &mut numbered,
                )
            } else if !self.defined_types.is_empty() {
                crate::server_functions::given_rows(
                    self.found.name,
                    &self.values,
                    &self.defined_types,
                    &mut numbered,
                )
            } else if crate::sql_json::defines_columns(self.found.name) {
                crate::sql_json::rows(
                    self.found.name,
                    &self.values,
                    &self.defined_names,
                    &self.types,
                    &mut numbered,
                )
            } else if self.found.name == crate::xml_path::TABLE {
                crate::xml_path::rows(
                    &self.values,
                    &self.defined_names,
                    &self.types,
                    &mut numbered,
                )
            } else if unnests_vector(self.found.name, &self.types) {
                crate::text_search::unnest_rows(&self.values, &mut numbered)
            } else {
                record_rows(self.found.name, &self.values, &mut numbered)
            };
            return produced.map_err(|error| error.at_if_unplaced(self.position));
        }
        self.found
            .write_rows(&self.values, self.sql_type, &mut |value| {
                ordinal += 1;
                let value = conformed(value, self.sql_type)?;
                store(if self.ordinality {
                    vec![value, Value::BigInt(ordinal)]
                } else {
                    vec![value]
                })
            })
            .map_err(|error| error.at_if_unplaced(self.position))
    }
}

fn values_mismatch(left: SqlType, right: SqlType, position: usize) -> SqlError {
    SqlError::new(
        SqlState::DATATYPE_MISMATCH,
        format!(
            "VALUES types {} and {} cannot be matched",
            left.name(),
            right.name()
        ),
    )
    .at(position)
}

fn values_column_types(list: &ValuesList, scope: Scope<'_>) -> SqlResult<Vec<Option<SqlType>>> {
    let width = list.rows.first().map_or(0, Vec::len);
    let mut types = Vec::with_capacity(width);
    for column in 0..width {
        let mut common: Option<SqlType> = None;
        let mut undetermined = false;
        for row in &list.rows {
            let Some(expr) = row.get(column) else {
                continue;
            };
            if is_unknown_literal(expr) {
                continue;
            }
            match crate::typing::static_type(expr, scope) {
                Some(found) => {
                    common = Some(match common {
                        None => found,
                        Some(known) => crate::set_operations::common_type(known, found)
                            .ok_or_else(|| values_mismatch(known, found, expr.position))?,
                    });
                }
                None => undetermined = true,
            }
        }
        types.push(if undetermined {
            None
        } else {
            Some(common.unwrap_or(SqlType::Text))
        });
    }
    Ok(types)
}

pub(crate) fn values_columns(list: &ValuesList, scope: Scope<'_>) -> SqlResult<Vec<OutputColumn>> {
    Ok(values_column_types(list, scope)?
        .into_iter()
        .enumerate()
        .map(|(index, sql_type)| OutputColumn {
            name: format!("column{}", index + 1),
            sql_type: Some(sql_type.unwrap_or(SqlType::Text)),
        })
        .collect())
}

pub(crate) fn values_rows(
    list: &ValuesList,
    evaluator: &Evaluator<'_>,
) -> SqlResult<GeneratedRows> {
    let types = values_column_types(list, evaluator.scope)?;
    let mut collector = RowCollector::new();
    for row in &list.rows {
        let mut values = Vec::with_capacity(row.len());
        for (expr, sql_type) in row.iter().zip(&types) {
            values.push(evaluator.eval(expr, *sql_type)?);
        }
        collector.push(values)?;
    }
    let (mut rows, charge) = collector.finish();
    let mut columns = Vec::with_capacity(types.len());
    for (index, declared) in types.iter().enumerate() {
        let sql_type = match declared {
            Some(sql_type) => *sql_type,
            None => {
                let mut common: Option<SqlType> = None;
                for row in &rows {
                    if let Some(found) = row.get(index).and_then(Value::sql_type) {
                        common = Some(match common {
                            None => found,
                            Some(known) => crate::set_operations::common_type(known, found)
                                .ok_or_else(|| values_mismatch(known, found, list.position))?,
                        });
                    }
                }
                common.unwrap_or(SqlType::Text)
            }
        };
        columns.push(OutputColumn {
            name: format!("column{}", index + 1),
            sql_type: Some(sql_type),
        });
    }
    for row in &mut rows {
        for (value, column) in row.iter_mut().zip(&columns) {
            if let Some(sql_type) = column.sql_type {
                let original = std::mem::replace(value, Value::Null);
                *value = conformed(original, sql_type)?;
            }
        }
    }
    Ok(GeneratedRows {
        columns,
        rows,
        charge,
    })
}

fn input_width(item: &ExpandedItem) -> Option<usize> {
    match item {
        ExpandedItem::Columns(width) => *width,
        ExpandedItem::Window { keys, .. } => Some(*keys),
        ExpandedItem::Computed {
            inputs, windows, ..
        } => Some(inputs + windows.iter().map(|(_, keys)| keys).sum::<usize>()),
    }
}

fn item_spans(items: &[ExpandedItem], columns: &[OutputColumn]) -> Vec<std::ops::Range<usize>> {
    let total = columns.len();
    let known: usize = items.iter().filter_map(input_width).sum();
    let marked = items
        .iter()
        .filter(|item| input_width(item).is_none())
        .count()
        > 1;
    let mut spans = Vec::with_capacity(items.len());
    let mut at = 0usize;
    for item in items {
        let known_width = input_width(item);
        let width = match known_width {
            Some(width) => width,
            None if marked => columns
                .iter()
                .skip(at)
                .position(|column| column.name == RUN_END)
                .unwrap_or(total.saturating_sub(at)),
            None => total.saturating_sub(known),
        };
        let end = at.saturating_add(width).min(total);
        spans.push(at..end);
        at = end + usize::from(marked && known_width.is_none());
    }
    spans
}

struct PreparedSet {
    found: &'static SetReturningFunction,
    arguments: Vec<Expr>,
    declared: Vec<Option<SqlType>>,
    sql_type: std::cell::Cell<Option<SqlType>>,
    level: usize,
    position: usize,
}

impl PreparedSet {
    fn of(
        call: &SetCall,
        types: &[Option<SqlType>],
        correlation: &crate::subquery::Correlation<'_>,
    ) -> SqlResult<Self> {
        let found = named(&call.function).ok_or_else(|| {
            SqlError::not_supported(format!(
                "the set-returning function {}() is not supported yet",
                call.function
            ))
        })?;
        let arguments = call
            .arguments
            .iter()
            .map(|argument| typed_slots(argument, types))
            .collect::<SqlResult<Vec<_>>>()?;
        let declared = argument_types(&arguments, Scope::empty());
        let is_known = arguments
            .iter()
            .zip(&declared)
            .all(|(argument, declared)| declared.is_some() || is_unknown_literal(argument));
        let sql_type = if found.name == crate::routines::SET_ROUTINE_CALL {
            crate::routines::called_name_in_full(&arguments)
                .map(|name| correlation.set_routine_type(&name))
                .transpose()?
                .flatten()
        } else if is_known {
            Some(
                found
                    .type_for(&declared)
                    .map_err(|error| error.at_if_unplaced(call.position))?,
            )
        } else {
            None
        };
        Ok(Self {
            found,
            arguments,
            declared,
            sql_type: std::cell::Cell::new(sql_type),
            level: call.level,
            position: call.position,
        })
    }

    fn values(
        &self,
        local: &[Value],
        correlation: &crate::subquery::Correlation<'_>,
        pending: &mut WorkMemory,
    ) -> SqlResult<Vec<Value>> {
        let evaluator = Evaluator {
            scope: Scope::empty(),
            row: local,
            correlation: Some(correlation),
        };
        if self.found.name == crate::routines::SET_ROUTINE_CALL {
            let values = crate::routines::evaluate_set(&evaluator, &self.arguments)
                .map_err(|error| error.at_if_unplaced(self.position))?;
            for value in &values {
                pending.charge(crate::memory::held_bytes(value).saturating_add(16))?;
            }
            if self.sql_type.get().is_none() {
                self.sql_type.set(values.iter().find_map(Value::sql_type));
            }
            return Ok(values);
        }
        let mut arguments = Vec::with_capacity(self.arguments.len());
        for argument in &self.arguments {
            arguments.push(evaluator.eval(argument, None)?);
        }
        let output_type = match self.sql_type.get() {
            Some(known) => known,
            None => {
                let types: Vec<Option<SqlType>> = value_types(&arguments, &self.declared)
                    .into_iter()
                    .zip(&self.arguments)
                    .map(|(sql_type, argument)| {
                        if is_unknown_literal(argument) {
                            None
                        } else {
                            sql_type
                        }
                    })
                    .collect();
                let resolved = self
                    .found
                    .type_for(&types)
                    .map_err(|error| error.at_if_unplaced(self.position))?;
                self.sql_type.set(Some(resolved));
                resolved
            }
        };
        if self.found.name == "generate_series" {
            for (index, value) in arguments.iter_mut().enumerate() {
                let given = std::mem::replace(value, Value::Null);
                *value = conformed(given, series_argument_type(output_type, index))?;
            }
        }
        crate::server_functions::prepare(self.found.name, &arguments, correlation.reader())
            .map_err(|error| error.at_if_unplaced(self.position))?;
        let mut values = Vec::new();
        self.found
            .write_rows(&arguments, output_type, &mut |value| {
                let value = conformed(value, output_type)?;
                pending.charge(crate::memory::held_bytes(&value).saturating_add(16))?;
                values.push(value);
                Ok(())
            })
            .map_err(|error| error.at_if_unplaced(self.position))?;
        Ok(values)
    }
}

struct ComputedItem {
    expr: Expr,
    inputs: usize,
    windows: Vec<crate::window::WindowResult>,
    sets: Vec<PreparedSet>,
    types: Vec<Option<SqlType>>,
}

impl ComputedItem {
    fn set_slot(&self, set: usize) -> usize {
        self.inputs + self.windows.len() + set
    }

    /// The values the item's expression reads for one row, with NULL where its set-returning
    /// calls put theirs.
    fn local(&self, inputs: &[Value], row_at: usize) -> Vec<Value> {
        let mut local = Vec::with_capacity(self.set_slot(self.sets.len()));
        local.extend_from_slice(inputs.get(..self.inputs).unwrap_or(&[]));
        local.extend(
            self.windows
                .iter()
                .map(|result| result.values.get(row_at).cloned().unwrap_or(Value::Null)),
        );
        local.resize(self.set_slot(self.sets.len()), Value::Null);
        local
    }

    fn sql_type(&self) -> SqlResult<Option<SqlType>> {
        let mut types = self.types.clone();
        for (at, set) in self.sets.iter().enumerate() {
            if let Some(known) = types.get_mut(self.set_slot(at)) {
                *known = set.sql_type.get();
            }
        }
        if let ExprKind::Function { name, arguments } = &self.expr.kind
            && name == crate::records::FIELD_FUNCTION
            && let [record, field] = arguments.as_slice()
            && let ExprKind::Slot { index, .. } = &record.kind
            && let ExprKind::Literal(Literal::String(field)) = &field.kind
            && let Some(set) = index
                .checked_sub(self.set_slot(0))
                .and_then(|at| self.sets.get(at))
            && set.found.name == crate::records::EXPAND_ARRAY_FUNCTION
        {
            return Ok(crate::records::expanded_field_type(
                set.declared.first().copied().flatten(),
                field,
            ));
        }
        if let ExprKind::Slot { index, .. } = &self.expr.kind {
            return Ok(types.get(*index).copied().flatten());
        }
        let typed = typed_slots(&self.expr, &types)?;
        Ok(crate::typing::static_type(&typed, Scope::empty()))
    }
}

enum PreparedItem {
    Columns,
    Window(crate::window::WindowResult),
    Computed(ComputedItem),
}

fn span_rows(rows: &[Vec<Value>], span: &std::ops::Range<usize>) -> Vec<Vec<Value>> {
    rows.iter()
        .map(|row| row.get(span.clone()).unwrap_or(&[]).to_vec())
        .collect()
}

fn span_types(columns: &[OutputColumn], span: &std::ops::Range<usize>) -> Vec<Option<SqlType>> {
    columns
        .get(span.clone())
        .unwrap_or(&[])
        .iter()
        .map(|column| column.sql_type)
        .collect()
}

fn prepare_item(
    item: &ExpandedItem,
    span: &std::ops::Range<usize>,
    columns: &[OutputColumn],
    rows: &[Vec<Value>],
    correlation: &crate::subquery::Correlation<'_>,
) -> SqlResult<PreparedItem> {
    Ok(match item {
        ExpandedItem::Columns(_) => PreparedItem::Columns,
        ExpandedItem::Window { spec, .. } => PreparedItem::Window(crate::window::evaluate_with(
            spec,
            &span_rows(rows, span),
            &span_types(columns, span),
            Some(correlation),
        )?),
        ExpandedItem::Computed {
            expr,
            inputs,
            windows,
            sets,
            ..
        } => {
            let mut types = span_types(columns, &(span.start..span.start + inputs));
            types.resize(*inputs, None);
            let mut results = Vec::with_capacity(windows.len());
            let mut at = span.start + inputs;
            for (spec, keys) in windows {
                let window_span = at..at + keys;
                let result = crate::window::evaluate_with(
                    spec,
                    &span_rows(rows, &window_span),
                    &span_types(columns, &window_span),
                    Some(correlation),
                )?;
                types.push(result.sql_type);
                results.push(result);
                at += keys;
            }
            let mut prepared = Vec::with_capacity(sets.len());
            for call in sets {
                let set = PreparedSet::of(call, &types, correlation)?;
                types.push(set.sql_type.get());
                prepared.push(set);
            }
            PreparedItem::Computed(ComputedItem {
                expr: typed_slots(expr, &types)?,
                inputs: *inputs,
                windows: results,
                sets: prepared,
                types,
            })
        }
    })
}

/// Makes the output rows of one row of the inner query. The set-returning calls whose arguments
/// call none run in lock-step first, the shorter ones padded with NULL; the calls around them
/// run the same way for each of the rows that makes, and so on outwards.
struct Expander<'e> {
    items: &'e [PreparedItem],
    spans: &'e [std::ops::Range<usize>],
    levels: usize,
    correlation: &'e crate::subquery::Correlation<'e>,
}

impl Expander<'_> {
    fn expand(
        &self,
        level: usize,
        (row, row_at): (&[Value], usize),
        locals: &mut [Vec<Value>],
        collector: &mut RowCollector,
    ) -> SqlResult<()> {
        if level >= self.levels {
            return collector.push(self.output(row, row_at, locals)?);
        }
        let mut pending = WorkMemory::new();
        let mut produced: Vec<(usize, usize, std::vec::IntoIter<Value>)> = Vec::new();
        let mut longest = 0;
        for (item_at, item) in self.items.iter().enumerate() {
            let PreparedItem::Computed(item) = item else {
                continue;
            };
            for (set_at, set) in item.sets.iter().enumerate() {
                if set.level != level {
                    continue;
                }
                let local = locals.get(item_at).map_or(&[][..], Vec::as_slice);
                let values = set.values(local, self.correlation, &mut pending)?;
                longest = longest.max(values.len());
                produced.push((item_at, item.set_slot(set_at), values.into_iter()));
            }
        }
        for _ in 0..longest {
            crate::cancel::check()?;
            for (item_at, slot, values) in &mut produced {
                if let Some(held) = locals
                    .get_mut(*item_at)
                    .and_then(|local| local.get_mut(*slot))
                {
                    *held = values.next().unwrap_or(Value::Null);
                }
            }
            self.expand(level + 1, (row, row_at), locals, collector)?;
        }
        Ok(())
    }

    fn output(&self, row: &[Value], row_at: usize, locals: &[Vec<Value>]) -> SqlResult<Vec<Value>> {
        let mut output = Vec::with_capacity(row.len().max(self.items.len()));
        for ((item, span), local) in self.items.iter().zip(self.spans).zip(locals) {
            match item {
                PreparedItem::Columns => {
                    output.extend_from_slice(row.get(span.clone()).unwrap_or(&[]));
                }
                PreparedItem::Window(result) => {
                    output.push(result.values.get(row_at).cloned().unwrap_or(Value::Null));
                }
                PreparedItem::Computed(item) => output.push(match &item.expr.kind {
                    ExprKind::Slot { index, .. } => {
                        local.get(*index).cloned().unwrap_or(Value::Null)
                    }
                    _ => Evaluator {
                        scope: Scope::empty(),
                        row: local,
                        correlation: Some(self.correlation),
                    }
                    .eval(&item.expr, None)?,
                }),
            }
        }
        Ok(output)
    }
}

fn output_starts(items: &[ExpandedItem], spans: &[std::ops::Range<usize>]) -> Vec<usize> {
    let mut starts = Vec::with_capacity(items.len());
    let mut at = 0;
    for (item, span) in items.iter().zip(spans) {
        starts.push(at);
        at += match item {
            ExpandedItem::Columns(_) => span.len(),
            _ => 1,
        };
    }
    starts
}

fn key_column(
    key: &ExpansionKey,
    clause: &str,
    starts: &[usize],
    visible: usize,
    expansion_at: usize,
) -> SqlResult<usize> {
    match *key {
        ExpansionKey::Ordinal { number, position } => usize::try_from(number)
            .ok()
            .filter(|&number| number >= 1 && number <= visible)
            .map(|number| number - 1)
            .ok_or_else(|| {
                SqlError::new(
                    SqlState::INVALID_COLUMN_REFERENCE,
                    format!("{clause} position {number} is not in select list"),
                )
                .at(position)
            }),
        ExpansionKey::Output { item, offset } => starts
            .get(item)
            .map(|start| start + offset)
            .ok_or_else(|| lost_window(expansion_at)),
    }
}

fn sorted_by_columns(
    columns: &[usize],
    directions: &[crate::types::SortDirection],
    rows: Vec<Vec<Value>>,
) -> Vec<Vec<Value>> {
    let mut keyed: Vec<(Vec<Value>, Vec<Value>)> = rows
        .into_iter()
        .map(|row| {
            let keys = columns
                .iter()
                .map(|&column| row.get(column).cloned().unwrap_or(Value::Null))
                .collect();
            (keys, row)
        })
        .collect();
    keyed.sort_by(|left, right| crate::types::compare_in_directions(directions, &left.0, &right.0));
    keyed.into_iter().map(|(_, row)| row).collect()
}

fn first_of_each(columns: &[usize], rows: &mut Vec<Vec<Value>>) {
    let mut seen = std::collections::HashSet::new();
    rows.retain(|row| {
        let mut key = Vec::new();
        for &column in columns {
            crate::types::equality_key(&mut key, row.get(column).unwrap_or(&Value::Null));
        }
        seen.insert(key)
    });
}

/// Whether the columns of `DISTINCT ON` are the leading columns of `ORDER BY`, in any order.
fn leads_the_order(distinct_on: &[usize], order: &[usize]) -> bool {
    let leading = order
        .iter()
        .take_while(|column| distinct_on.contains(column))
        .count();
    leading == order.len()
        || distinct_on
            .iter()
            .all(|column| order.iter().take(leading).any(|ordered| ordered == column))
}

fn arranged(
    expansion: &SelectListExpansion,
    starts: &[usize],
    visible: usize,
    mut rows: Vec<Vec<Value>>,
) -> SqlResult<Vec<Vec<Value>>> {
    let mut order = Vec::with_capacity(expansion.order.len());
    let mut directions = Vec::with_capacity(expansion.order.len());
    for (key, direction) in &expansion.order {
        order.push(key_column(
            key,
            "ORDER BY",
            starts,
            visible,
            expansion.position,
        )?);
        directions.push(*direction);
    }
    let distinct_on = expansion
        .distinct_on
        .iter()
        .map(|key| key_column(key, "DISTINCT ON", starts, visible, expansion.position))
        .collect::<SqlResult<Vec<usize>>>()?;
    if !distinct_on.is_empty() && !leads_the_order(&distinct_on, &order) {
        return Err(SqlError::new(
            SqlState::INVALID_COLUMN_REFERENCE,
            "SELECT DISTINCT ON expressions must match initial ORDER BY expressions",
        )
        .at(expansion.position));
    }
    if order.is_empty() && !distinct_on.is_empty() {
        order.clone_from(&distinct_on);
        directions.resize(
            order.len(),
            crate::types::SortDirection {
                descending: false,
                nulls_first: false,
            },
        );
    }
    if !order.is_empty() {
        rows = sorted_by_columns(&order, &directions, rows);
    }
    if !distinct_on.is_empty() {
        first_of_each(&distinct_on, &mut rows);
    }
    Ok(rows)
}

pub(crate) fn expanded(
    expansion: &SelectListExpansion,
    inner: QueryResult,
    correlation: &crate::subquery::Correlation<'_>,
) -> SqlResult<GeneratedRows> {
    let inner_columns = inner.columns.unwrap_or_default();
    let spans = item_spans(&expansion.items, &inner_columns);
    let mut prepared: Vec<PreparedItem> = Vec::with_capacity(expansion.items.len());
    for (item, span) in expansion.items.iter().zip(&spans) {
        prepared.push(prepare_item(
            item,
            span,
            &inner_columns,
            &inner.rows,
            correlation,
        )?);
    }
    let levels = prepared
        .iter()
        .filter_map(|item| match item {
            PreparedItem::Computed(item) => item.sets.iter().map(|set| set.level + 1).max(),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let expander = Expander {
        items: &prepared,
        spans: &spans,
        levels,
        correlation,
    };
    let mut collector = RowCollector::new();
    for (row_at, row) in inner.rows.iter().enumerate() {
        let mut locals: Vec<Vec<Value>> = prepared
            .iter()
            .zip(&spans)
            .map(|(item, span)| match item {
                PreparedItem::Computed(item) => {
                    item.local(row.get(span.clone()).unwrap_or(&[]), row_at)
                }
                _ => Vec::new(),
            })
            .collect();
        expander.expand(0, (row, row_at), &mut locals, &mut collector)?;
    }
    let mut columns: Vec<OutputColumn> = Vec::with_capacity(inner_columns.len());
    for ((item, span), prepared) in expansion.items.iter().zip(&spans).zip(&prepared) {
        match (item, prepared) {
            (ExpandedItem::Window { output_name, .. }, PreparedItem::Window(result)) => {
                columns.push(OutputColumn {
                    name: output_name.clone(),
                    sql_type: result.sql_type,
                });
            }
            (ExpandedItem::Computed { output_name, .. }, PreparedItem::Computed(item)) => {
                columns.push(OutputColumn {
                    name: output_name.clone(),
                    sql_type: item.sql_type()?,
                });
            }
            _ => columns.extend(
                inner_columns
                    .get(span.clone())
                    .unwrap_or(&[])
                    .iter()
                    .cloned(),
            ),
        }
    }
    let (rows, charge) = collector.finish();
    let visible = columns.len().saturating_sub(expansion.hidden);
    let mut rows = arranged(
        expansion,
        &output_starts(&expansion.items, &spans),
        visible,
        rows,
    )?;
    if expansion.hidden > 0 {
        for row in &mut rows {
            row.truncate(visible);
        }
        columns.truncate(visible);
    }
    Ok(GeneratedRows {
        columns,
        rows,
        charge,
    })
}

pub(crate) fn expressions(generated: &GeneratedTable) -> Vec<&Expr> {
    match generated {
        GeneratedTable::Values(list) => list.rows.iter().flatten().collect(),
        GeneratedTable::Function(function) => function
            .arguments
            .iter()
            .chain(function.together.iter().flat_map(|other| &other.arguments))
            .collect(),
        GeneratedTable::Expansion(_)
        | GeneratedTable::Catalog(_)
        | GeneratedTable::Variable(_)
        | GeneratedTable::Sequence(_)
        | GeneratedTable::SystemColumns(_)
        | GeneratedTable::SystemColumnsAt(..) => Vec::new(),
    }
}

pub(crate) fn expressions_mut(generated: &mut GeneratedTable) -> Vec<&mut Expr> {
    match generated {
        GeneratedTable::Values(list) => list.rows.iter_mut().flatten().collect(),
        GeneratedTable::Function(function) => function
            .arguments
            .iter_mut()
            .chain(
                function
                    .together
                    .iter_mut()
                    .flat_map(|other| &mut other.arguments),
            )
            .collect(),
        GeneratedTable::Expansion(_)
        | GeneratedTable::Catalog(_)
        | GeneratedTable::Variable(_)
        | GeneratedTable::Sequence(_)
        | GeneratedTable::SystemColumns(_)
        | GeneratedTable::SystemColumnsAt(..) => Vec::new(),
    }
}

pub(crate) fn refuse_nested_in_from(generated: &GeneratedTable) -> SqlResult<()> {
    let message = match generated {
        GeneratedTable::Values(_) => "set-returning functions are not allowed in VALUES",
        _ => "set-returning functions must appear at top level of FROM",
    };
    match expressions(generated)
        .into_iter()
        .find_map(first_set_returning)
    {
        Some(found) => {
            Err(SqlError::new(SqlState::FEATURE_NOT_SUPPORTED, message).at(found.position))
        }
        None => Ok(()),
    }
}

pub(crate) fn generate_rows(
    generated: &GeneratedTable,
    evaluator: &Evaluator<'_>,
    store: &mut dyn FnMut(Vec<Value>) -> SqlResult<()>,
) -> SqlResult<()> {
    match generated {
        GeneratedTable::Values(list) => values_rows(list, evaluator)?
            .rows
            .into_iter()
            .try_for_each(store),
        GeneratedTable::Function(function) => {
            let bound = bind_function(function, evaluator)?;
            if let Some(correlation) = evaluator.correlation {
                bound.prepare(correlation.reader())?;
            }
            bound.generate(store)
        }
        GeneratedTable::Expansion(_)
        | GeneratedTable::Catalog(_)
        | GeneratedTable::Variable(_)
        | GeneratedTable::Sequence(_)
        | GeneratedTable::SystemColumns(_)
        | GeneratedTable::SystemColumnsAt(..) => Ok(()),
    }
}
