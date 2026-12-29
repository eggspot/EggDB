use crate::ast::{BinaryOperator, Expr, ExprKind, Literal, UnaryOperator};
use crate::eval::Scope;
use crate::types::SqlType;

fn wider_integer(left: SqlType, right: SqlType) -> SqlType {
    let rank = |sql_type| match sql_type {
        SqlType::SmallInt => 0,
        SqlType::Integer => 1,
        _ => 2,
    };
    if rank(left) >= rank(right) {
        left
    } else {
        right
    }
}

fn is_integer(sql_type: SqlType) -> bool {
    matches!(
        sql_type,
        SqlType::SmallInt | SqlType::Integer | SqlType::BigInt
    )
}

fn is_untyped_literal(expr: &Expr) -> bool {
    matches!(
        expr.kind,
        ExprKind::Literal(Literal::String(_) | Literal::Null)
    )
}

fn is_character_type(sql_type: Option<SqlType>) -> bool {
    matches!(
        sql_type,
        Some(SqlType::Text | SqlType::Varchar(_) | SqlType::Bpchar(_))
    ) || sql_type
        .is_some_and(|sql_type| sql_type == SqlType::Defined(crate::types::DefinedType::CITEXT))
}

fn arithmetic_type(
    operator: BinaryOperator,
    left: &Expr,
    right: &Expr,
    scope: Scope<'_>,
) -> Option<SqlType> {
    let (left_type, right_type) = match (is_untyped_literal(left), is_untyped_literal(right)) {
        (true, false) => {
            let other = static_type(right, scope)?;
            (other, other)
        }
        (false, true) => {
            let other = static_type(left, scope)?;
            (other, other)
        }
        _ => (static_type(left, scope)?, static_type(right, scope)?),
    };
    if let Some(sql_type) = crate::money::arithmetic_type(operator, left_type, right_type) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::geometric_types::arithmetic_type(operator, left_type, right_type)
    {
        return Some(sql_type);
    }
    let is_address = |sql_type: SqlType| {
        sql_type
            .defined()
            .and_then(crate::network_types::kind_of)
            .is_some()
    };
    if is_address(left_type) || is_address(right_type) {
        return crate::operator_functions::symbol_type(
            operator.symbol(),
            &[Some(left_type), Some(right_type)],
        );
    }
    if crate::ranges::multiranges::is_multirange_type(left_type)
        && left_type == right_type
        && matches!(
            operator,
            BinaryOperator::Add | BinaryOperator::Subtract | BinaryOperator::Multiply
        )
    {
        return Some(left_type);
    }
    if operator == BinaryOperator::Subtract
        && left_type.is_datetime()
        && right_type.is_datetime()
        && crate::constraints::current_dialect() == crate::Dialect::Oracle
    {
        let date_like =
            |sql_type: SqlType| matches!(sql_type, SqlType::Timestamp(Some(0)) | SqlType::Date);
        return Some(if date_like(left_type) && date_like(right_type) {
            SqlType::Numeric(None)
        } else {
            crate::oracle_intervals::IntervalKind::DayToSecond
                .sql_type(crate::oracle_intervals::DEFAULT_FRACTION_DIGITS)
        });
    }
    if crate::temporal::is_time_or_interval(left_type)
        || crate::temporal::is_time_or_interval(right_type)
        || (operator == BinaryOperator::Subtract
            && left_type.is_datetime()
            && right_type.is_datetime()
            && (left_type, right_type) != (SqlType::Date, SqlType::Date))
    {
        return crate::temporal::arithmetic_type(operator, left_type, right_type);
    }
    if left_type.is_datetime() || right_type.is_datetime() {
        return match (operator, left_type, right_type) {
            (BinaryOperator::Add, SqlType::Date, other)
            | (BinaryOperator::Add, other, SqlType::Date)
                if is_integer(other) =>
            {
                Some(SqlType::Date)
            }
            (BinaryOperator::Subtract, SqlType::Date, other) if is_integer(other) => {
                Some(SqlType::Date)
            }
            (BinaryOperator::Subtract, SqlType::Date, SqlType::Date) => Some(SqlType::Integer),
            _ => None,
        };
    }
    if !left_type.is_numeric() || !right_type.is_numeric() {
        return None;
    }
    let exact = |sql_type| matches!(sql_type, SqlType::Numeric(_));
    if (exact(left_type) || exact(right_type)) && !left_type.is_float() && !right_type.is_float() {
        if operator == BinaryOperator::Divide
            && crate::constraints::current_dialect() == crate::Dialect::SqlServer
            && let Some(quotient) = crate::sqlserver_numbers::quotient_sql_type(left, right, scope)
        {
            return Some(quotient);
        }
        return Some(SqlType::Numeric(None));
    }
    if operator == BinaryOperator::Power {
        return Some(SqlType::Double);
    }
    if is_integer(left_type) && is_integer(right_type) {
        return Some(wider_integer(left_type, right_type));
    }
    if left_type == SqlType::Real && right_type == SqlType::Real {
        Some(SqlType::Real)
    } else {
        Some(SqlType::Double)
    }
}

fn added_function_type(
    name: &str,
    arguments: &[Expr],
    scope: Scope<'_>,
) -> Option<Option<SqlType>> {
    if let Some(sql_type) = crate::advisory_locks::result_type(name) {
        return Some(Some(sql_type));
    }
    if let Some(sql_type) = crate::advisory_locks::application_function_type(name) {
        return Some(Some(sql_type));
    }
    if let Some(sql_type) = crate::json_path::result_type(name) {
        return Some(Some(sql_type));
    }
    if let Some(sql_type) = crate::sql_json::query_result_type(name, arguments, scope) {
        return Some(Some(sql_type));
    }
    if let Some(sql_type) = crate::sql_json_constructors::result_type(name, arguments, scope) {
        return Some(Some(sql_type));
    }
    if matches!(name, "pg_sleep" | "pg_notify") {
        return Some(Some(SqlType::VOID));
    }
    let argument_type = |at: usize| {
        arguments
            .get(at)
            .and_then(|argument| static_type(argument, scope))
    };
    Some(match name {
        "split_part"
        | "concat"
        | "concat_ws"
        | "replace"
        | "left"
        | "right"
        | "lpad"
        | "rpad"
        | "repeat"
        | "initcap"
        | "translate"
        | "reverse"
        | "chr"
        | "md5"
        | "format"
        | "overlay"
        | "quote_literal"
        | "quote_nullable"
        | "regexp_replace"
        | "regexp_substr"
        | "like_escape"
        | "similar_to_escape"
        | "similar_substring_pattern"
        | "eggdb_tsql_like_regex"
        | "to_char"
        | "jsonb_pretty"
        | "json_extract_path_text"
        | "jsonb_extract_path_text"
        | "ts_headline"
        | "normalize" => Some(SqlType::Text),
        "to_tsvector" | "setweight" | "array_to_tsvector" | "ts_delete" | "ts_filter" => {
            Some(SqlType::Defined(crate::types::DefinedType::TSVECTOR))
        }
        "tsvector_to_array" => Some(SqlType::Array(crate::arrays::ArrayElement::Text)),
        "numnode" => Some(SqlType::Integer),
        "querytree" => Some(SqlType::Text),
        "to_tsquery"
        | "plainto_tsquery"
        | "phraseto_tsquery"
        | "websearch_to_tsquery"
        | "tsquery_phrase" => Some(SqlType::Defined(crate::types::DefinedType::TSQUERY)),
        "ts_rank" | "ts_rank_cd" => Some(SqlType::Real),
        crate::parser::mysql_match::MATCH_FUNCTION => Some(SqlType::Double),
        crate::table_sample::FUNCTION | crate::table_sample::TIME_FUNCTION => {
            Some(SqlType::Integer)
        }
        crate::table_sample::ORDER_FUNCTION => Some(SqlType::Double),
        crate::table_sample::ROWS_FUNCTION => Some(SqlType::BigInt),
        crate::sqlserver_fulltext::CONTAINS_FUNCTION
        | crate::sqlserver_fulltext::FREETEXT_FUNCTION => Some(SqlType::Boolean),
        crate::sqlserver_fulltext::CONTAINS_RANK_FUNCTION
        | crate::sqlserver_fulltext::FREETEXT_RANK_FUNCTION => Some(SqlType::Integer),
        "l2_distance" | "cosine_distance" | "inner_product" | "l1_distance" | "vector_norm"
        | "hamming_distance" | "jaccard_distance" => Some(SqlType::Double),
        "subvector" | "binary_quantize" => Some(SqlType::Text),
        "vector_dims" => Some(SqlType::Integer),
        "eggdb_embed" => Some(SqlType::Text),
        "rrf_score" => Some(SqlType::Double),
        crate::geo_functions::MVT_ENCODE => Some(SqlType::Bytea),
        name if crate::geo_functions::FUNCTIONS.contains(&name) => {
            crate::geo_functions::result_type(name)
        }
        name if crate::standards::FUNCTIONS.contains(&name) => {
            Some(crate::standards::result_type(name))
        }
        name if crate::mfa::FUNCTIONS.contains(&name) => Some(SqlType::Text),
        name if crate::privacy::FUNCTIONS.contains(&name) => {
            Some(crate::privacy::result_type(name))
        }
        name if crate::app_tokens::FUNCTIONS.contains(&name) => {
            Some(crate::app_tokens::result_type(name))
        }
        name if crate::webauthn::FUNCTIONS.contains(&name) => {
            Some(crate::webauthn::result_type(name))
        }
        "eggdb_remote_rerank" => Some(SqlType::Jsonb),
        name if crate::remote_models::FUNCTIONS.contains(&name) => Some(SqlType::Text),
        "l2_normalize" => Some(SqlType::Text),
        "strpos" | "position" | "ascii" | "regexp_count" | "regexp_instr" => Some(SqlType::Integer),
        "starts_with"
        | "regexp_like"
        | "isfinite"
        | "is_normalized"
        | "eggdb_cron_schedule_check" => Some(SqlType::Boolean),
        name if crate::row_values::is_internal_call(name) => Some(SqlType::Boolean),
        "regexp_match" | "regexp_split_to_array" => {
            Some(SqlType::Array(crate::arrays::ArrayElement::Text))
        }
        "substr" => match argument_type(0) {
            Some(SqlType::Bytea) => Some(SqlType::Bytea),
            _ => Some(SqlType::Text),
        },
        "to_date" | "make_date" => Some(SqlType::Date),
        "to_timestamp" | "make_timestamptz" => Some(SqlType::TimestampTz(None)),
        "to_number" => Some(SqlType::Numeric(None)),
        "make_time" => Some(SqlType::Time(None)),
        "make_timestamp" => Some(SqlType::Timestamp(None)),
        "make_interval" => Some(SqlType::INTERVAL),
        "time_bucket" => match argument_type(1) {
            Some(SqlType::Date) => Some(SqlType::Date),
            Some(SqlType::TimestampTz(_)) => Some(SqlType::TimestampTz(None)),
            Some(SqlType::SmallInt) => Some(SqlType::SmallInt),
            Some(SqlType::Integer) => Some(SqlType::Integer),
            Some(SqlType::BigInt) => Some(SqlType::BigInt),
            Some(_) => Some(SqlType::Timestamp(None)),
            None => None,
        },
        "date_bin" => match argument_type(1) {
            Some(SqlType::TimestampTz(_)) => Some(SqlType::TimestampTz(None)),
            Some(_) => Some(SqlType::Timestamp(None)),
            None => None,
        },
        "timezone" => match argument_type(1) {
            Some(SqlType::Timestamp(_) | SqlType::Date) => Some(SqlType::TimestampTz(None)),
            Some(SqlType::Time(_) | SqlType::TimeTz(_)) => Some(SqlType::TimeTz(None)),
            Some(_) => Some(SqlType::Timestamp(None)),
            None => None,
        },
        "to_json"
        | "array_to_json"
        | "row_to_json"
        | "json_build_object"
        | "json_build_array"
        | "json_strip_nulls"
        | "json_extract_path"
        | crate::json_functions::WHOLE_ROW
        | crate::json_functions::ROW_OBJECT => Some(SqlType::Json),
        "to_jsonb" | "jsonb_build_object" | "jsonb_build_array" | "jsonb_set" | "jsonb_set_lax"
        | "jsonb_insert" | "jsonb_strip_nulls" | "jsonb_extract_path" => Some(SqlType::Jsonb),
        _ => return None,
    })
}

fn defined_function_type(
    name: &str,
    arguments: &[Expr],
    scope: Scope<'_>,
) -> Option<Option<SqlType>> {
    let first = || {
        arguments
            .first()
            .and_then(|argument| static_type(argument, scope))
    };
    match name {
        crate::records::ROW_FUNCTION
        | crate::records::EXPAND_ARRAY_FUNCTION
        | crate::assigned_rows::ROW_OF_VALUES => {
            return Some(Some(SqlType::Defined(crate::types::DefinedType::RECORD)));
        }
        crate::assigned_parts::ASSIGNED_PART => return Some(first()),
        crate::records::FIELD_FUNCTION => {
            let Some(ExprKind::Literal(Literal::String(field))) =
                arguments.get(1).map(|field| &field.kind)
            else {
                return Some(None);
            };
            let record = arguments.first()?;
            if let ExprKind::Function {
                name,
                arguments: inner,
            } = &record.kind
                && name == crate::records::EXPAND_ARRAY_FUNCTION
            {
                let array = inner.first().and_then(|array| static_type(array, scope));
                return Some(crate::records::expanded_field_type(array, field));
            }
            return Some(crate::records::field_type(
                static_type(record, scope),
                field,
            ));
        }
        _ => {}
    }
    if crate::enums::FUNCTIONS.contains(&name) {
        return Some(crate::enums::result_type(name, first()));
    }
    let second = arguments
        .get(1)
        .and_then(|argument| static_type(argument, scope));
    if let Some(sql_type) = crate::contrib_types::result_type(name, first(), second) {
        return Some(Some(sql_type));
    }
    crate::ranges::function_type(name, first(), second)
}

/// The type of an operator the grammar writes as a call.
fn operator_type(name: &str, arguments: &[Expr], scope: Scope<'_>) -> Option<SqlType> {
    let types = |operands: &[Expr]| -> Vec<Option<SqlType>> {
        operands
            .iter()
            .map(|operand| static_type(operand, scope).filter(|_| !is_untyped_literal(operand)))
            .collect()
    };
    if name == crate::pg_objects::USER_OPERATOR || name == crate::pg_objects::USER_PREFIX_OPERATOR {
        let ExprKind::Literal(Literal::String(symbol)) = &arguments.first()?.kind else {
            return None;
        };
        return crate::operator_functions::symbol_type(symbol, &types(arguments.get(1..)?));
    }
    let symbol = crate::ranges::symbol_of(name)?;
    let operands = types(arguments);
    if !operands
        .iter()
        .any(|operand| matches!(operand, Some(SqlType::Defined(_))))
    {
        return None;
    }
    crate::operator_functions::symbol_type(symbol, &operands)
}

/// The type of a call to a function PostgreSQL's catalog keeps for a type or an operator.
fn catalog_function_type(name: &str, arguments: &[Expr], scope: Scope<'_>) -> Option<SqlType> {
    let of_type = crate::type_functions::is_function(name);
    if !of_type && !crate::operator_functions::is_function(name) {
        return None;
    }
    let operands: Vec<Option<SqlType>> = arguments
        .iter()
        .map(|argument| static_type(argument, scope).filter(|_| !is_untyped_literal(argument)))
        .collect();
    match of_type {
        true => crate::type_functions::result_type(name, &operands),
        false => crate::operator_functions::result_type(name, &operands),
    }
}

fn function_type(name: &str, arguments: &[Expr], scope: Scope<'_>) -> Option<SqlType> {
    if name == crate::pg_objects::USER_CAST {
        return arguments.get(2).and_then(|cast| static_type(cast, scope));
    }
    if name == crate::user_aggregates::FOLD_FUNCTION {
        return crate::user_aggregates::static_type(arguments);
    }
    if name == crate::user_expressions::BUILT_IN_CHOICE {
        let original = arguments.get(3)?;
        let built_in = crate::eval::children(original).into_iter().all(|operand| {
            static_type(operand, scope).is_some_and(|own| !matches!(own, SqlType::Defined(_)))
        });
        return built_in.then(|| static_type(original, scope)).flatten();
    }
    if let Some(sql_type) = operator_type(name, arguments, scope) {
        return Some(sql_type);
    }
    if name == crate::bit_strings::FIT_FUNCTION {
        return Some(crate::bit_strings::fitted_type(arguments));
    }
    if let Some(sql_type) = crate::bit_strings::result_type(
        name,
        arguments
            .first()
            .and_then(|argument| static_type(argument, scope)),
    ) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::geometric_types::result_type(
        name,
        arguments
            .first()
            .and_then(|argument| static_type(argument, scope)),
    ) {
        return Some(sql_type);
    }
    if crate::geometric_types::OPERATORS
        .iter()
        .any(|(_, function)| *function == name)
    {
        return Some(SqlType::Boolean);
    }
    if let Some(sql_type) = crate::ranges::multiranges::function_type(
        name,
        arguments
            .first()
            .and_then(|argument| static_type(argument, scope)),
    ) {
        return Some(sql_type);
    }
    if name == crate::oracle_collections::IS_A_SET || name == crate::oracle_collections::IS_EMPTY {
        return Some(SqlType::Boolean);
    }
    if name == crate::sql_json::POPULATE_VALID {
        return Some(SqlType::Boolean);
    }
    if let Some(sql_type) = crate::query_functions::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::xml_functions::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::sqlserver_hierarchy::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::standards_build::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::dictionaries::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::jsonlogic::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::learning::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::xml_path::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::fuzzy_functions::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::pgcrypto::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::large_objects::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::diagnostics::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::uuid_ossp::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::unaccent::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::network_types::result_type(name) {
        return Some(sql_type);
    }
    if name == "cash_words" {
        return Some(SqlType::Text);
    }
    if let Some(sql_type) = crate::mysql_set::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::mysql_named_locks::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::mysql_date_functions::result_type(name, arguments, |argument| {
        static_type(argument, scope)
    }) {
        return sql_type;
    }
    if let Some(sql_type) = crate::sequences::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = defined_function_type(name, arguments, scope) {
        return sql_type;
    }
    if let Some(sql_type) = added_function_type(name, arguments, scope) {
        return sql_type;
    }
    if let Some(sql_type) = crate::pg_catalog::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::pg_catalog::monitoring_result_type(name) {
        return Some(sql_type);
    }
    if name == crate::masked_outputs::MASK_VALUE {
        return arguments
            .get(1)
            .and_then(|argument| static_type(argument, scope));
    }
    if name == crate::sqlserver_security::BLOCK_VIOLATION_FUNCTION {
        return Some(SqlType::Boolean);
    }
    if name == crate::system_columns::ROW_VERSION_FUNCTION {
        return Some(crate::system_columns::ROW_VERSION_TYPE);
    }
    if name == crate::system_columns::ROW_ADDRESS_FUNCTION {
        return Some(crate::system_columns::ROW_ADDRESS_TYPE);
    }
    if name == crate::system_columns::SQLITE_ROWID_FUNCTION {
        return Some(SqlType::BigInt);
    }
    if name == crate::system_columns::ORACLE_ROWID_FUNCTION {
        return Some(SqlType::Text);
    }
    if name == crate::sqlserver_ddl_triggers::EVENT_DATA_FUNCTION {
        return Some(SqlType::Text);
    }
    if name == crate::oracle_system_triggers::ATTRIBUTE_FUNCTION
        || name == crate::oracle_system_triggers::SERVER_ERROR_MESSAGE
    {
        return Some(SqlType::Text);
    }
    if name == crate::oracle_system_triggers::SERVER_ERROR {
        return Some(SqlType::Integer);
    }
    if let Some(sql_type) = crate::arrays::function_type(name, arguments, scope) {
        return sql_type;
    }
    if let Some(sql_type) = crate::math_functions::result_type(
        name,
        arguments
            .first()
            .and_then(|argument| static_type(argument, scope)),
    ) {
        return Some(sql_type);
    }
    if crate::constraints::current_dialect() == crate::Dialect::MySql
        && let Some(sql_type) = crate::mysql_strings::result_type(name)
            .or_else(|| crate::mysql_encryption::result_type(name))
    {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::sqlserver_keys::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::mysql_json::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::server_functions::scalar_type(name) {
        return Some(sql_type);
    }
    if name == "age"
        && let [argument] = arguments
        && static_type(argument, scope)
            == Some(SqlType::Catalog(crate::pg_catalog::CatalogType::Xid))
    {
        return Some(SqlType::Integer);
    }
    if let Some(sql_type) = crate::pg_administration::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::vendor_scalars::result_type(
        name,
        arguments
            .first()
            .and_then(|argument| static_type(argument, scope)),
    ) {
        return Some(sql_type);
    }
    if crate::hstore_functions::is_populate(name)
        || crate::sql_json::SCALAR_POPULATE.contains(&name)
    {
        if matches!(arguments.first().map(|argument| &argument.kind), Some(ExprKind::Function { name: marker, .. }) if marker == crate::sql_json::ROW_TYPE)
        {
            return Some(SqlType::Defined(crate::types::DefinedType::RECORD));
        }
        return arguments
            .first()
            .and_then(|argument| static_type(argument, scope));
    }
    if let Some(sql_type) = crate::hstore_functions::result_type(name, arguments.len()) {
        return Some(sql_type);
    }
    match (name, arguments) {
        ("btrim" | "ltrim" | "rtrim" | "quote_ident", [_, ..]) => Some(SqlType::Text),
        ("collate", [argument, ..]) => static_type(argument, scope),
        ("set_masklen", [argument, _]) => static_type(argument, scope),
        ("length" | "char_length" | "character_length", [_]) => Some(SqlType::Integer),
        ("lower" | "upper", [_]) => Some(SqlType::Text),
        ("abs", [argument]) => static_type(argument, scope)
            .filter(|sql_type| sql_type.is_numeric())
            .map(SqlType::without_modifier),
        (crate::square_root::POSTGRESQL, [argument]) => match static_type(argument, scope) {
            Some(SqlType::Numeric(_)) => Some(SqlType::Numeric(None)),
            _ => Some(SqlType::Double),
        },
        (crate::square_root::MYSQL | crate::square_root::SQLSERVER, [_]) => Some(SqlType::Double),
        (
            "now"
            | "current_timestamp"
            | "transaction_timestamp"
            | "statement_timestamp"
            | "clock_timestamp",
            [],
        ) => Some(SqlType::TimestampTz(None)),
        ("localtimestamp" | "mysql_now" | "mysql_utc_now", []) => Some(SqlType::Timestamp(None)),
        ("current_date", []) => Some(SqlType::Date),
        ("extract" | "oracle_extract", [_, _]) => Some(SqlType::Numeric(None)),
        ("mysql_extract" | "mysql_week" | "mysql_yearweek", [_, _]) => Some(SqlType::BigInt),
        ("mysql_date_format", [_, _]) => Some(SqlType::Text),
        ("date_part", [_, _]) => Some(SqlType::Double),
        ("date_trunc", [_, argument]) => match static_type(argument, scope)? {
            SqlType::Timestamp(_) => Some(SqlType::Timestamp(None)),
            SqlType::Date | SqlType::TimestampTz(_) => Some(SqlType::TimestampTz(None)),
            SqlType::Interval { .. } => Some(SqlType::INTERVAL),
            _ => None,
        },
        ("json_typeof" | "jsonb_typeof", [_]) => Some(SqlType::Text),
        ("justify_days" | "justify_hours" | "justify_interval" | "age", _) => {
            Some(SqlType::INTERVAL)
        }
        ("current_time", []) => Some(SqlType::TimeTz(None)),
        ("localtime" | "mysql_curtime", []) => Some(SqlType::Time(None)),
        ("gen_random_uuid" | "uuid_generate_v4" | "uuidv4" | "uuidv7", []) => Some(SqlType::Uuid),
        ("uuid_extract_version", [_]) => Some(SqlType::SmallInt),
        ("parse_ident", [_] | [_, _]) => Some(SqlType::Array(crate::arrays::ArrayElement::Text)),
        ("uuid_extract_timestamp", [_]) => Some(SqlType::TimestampTz(None)),
        ("date_add" | "date_subtract", [_, _] | [_, _, _]) => Some(SqlType::TimestampTz(None)),
        ("inet_server_addr" | "inet_client_addr", []) => Some(SqlType::Text),
        ("inet_server_port" | "inet_client_port", []) => Some(SqlType::Integer),
        ("timeofday", []) => Some(SqlType::Text),
        ("bit_length" | "num_nulls" | "num_nonnulls", _) => Some(SqlType::Integer),
        ("bit_count", [_]) => Some(SqlType::BigInt),
        ("encode" | "convert_from", [_, _]) => Some(SqlType::Text),
        ("convert_to", [_, _]) | ("convert", [_, _, _]) => Some(SqlType::Bytea),
        ("length", [_, _]) => Some(SqlType::Integer),
        ("pg_char_to_encoding" | "pg_encoding_max_length", [_]) => Some(SqlType::Integer),
        ("sha256" | "sha512" | "sha224" | "sha384", [_]) => Some(SqlType::Bytea),
        ("decode", [_, _]) => Some(SqlType::Bytea),
        ("get_byte", [_, _]) | ("octet_length", [_]) => Some(SqlType::Integer),
        ("substring", [argument, ..]) => match static_type(argument, scope)? {
            SqlType::Bytea => Some(SqlType::Bytea),
            sql_type if sql_type.is_character() => Some(SqlType::Text),
            _ => None,
        },
        ("json_array_length" | "jsonb_array_length", [_]) => Some(SqlType::Integer),
        ("scale" | "min_scale", [_]) => Some(SqlType::Integer),
        ("trim_scale", [_]) => Some(SqlType::Numeric(None)),
        ("round" | "trunc" | "ceil" | "ceiling" | "floor", [argument, ..]) => {
            match static_type(argument, scope)? {
                SqlType::Numeric(_) => Some(SqlType::Numeric(None)),
                sql_type if sql_type.is_numeric() && arguments.len() == 1 => Some(SqlType::Double),
                sql_type if is_integer(sql_type) => Some(SqlType::Numeric(None)),
                _ => None,
            }
        }
        ("nullif", [left, _]) => static_type(left, scope),
        ("coalesce" | "greatest" | "least" | "mysql_greatest" | "mysql_least", [_, ..]) => {
            let mut common: Option<SqlType> = None;
            for argument in arguments {
                if is_untyped_literal(argument) {
                    continue;
                }
                let found = static_type(argument, scope)?;
                common = Some(match common {
                    None => found,
                    Some(known) => crate::set_operations::common_type(known, found)?,
                });
            }
            common
        }
        _ => None,
    }
}

fn concatenation_type(left: &Expr, right: &Expr, scope: Scope<'_>) -> SqlType {
    let operand_type = |expr: &Expr| {
        if is_untyped_literal(expr) {
            None
        } else {
            static_type(expr, scope)
        }
    };
    let (left_type, right_type) = (operand_type(left), operand_type(right));
    let jsonb = |sql_type: Option<SqlType>| sql_type == Some(SqlType::Jsonb);
    if (jsonb(left_type) && (jsonb(right_type) || is_untyped_literal(right)))
        || (jsonb(right_type) && is_untyped_literal(left))
    {
        return SqlType::Jsonb;
    }
    if left_type.is_some_and(crate::bit_strings::is_bit_type)
        && right_type.is_some_and(crate::bit_strings::is_bit_type)
    {
        return SqlType::Defined(crate::types::DefinedType::VARBIT);
    }
    for searched in [
        crate::types::DefinedType::TSVECTOR,
        crate::types::DefinedType::TSQUERY,
    ] {
        let searched = Some(SqlType::Defined(searched));
        if left_type == searched && right_type.is_none_or(|_| right_type == searched)
            || right_type == searched && left_type.is_none()
        {
            return searched.unwrap_or(SqlType::Text);
        }
    }
    let hstore = crate::hstore_functions::is_hstore_type;
    if (hstore(left_type) && (hstore(right_type) || is_untyped_literal(right)))
        || (hstore(right_type) && (hstore(left_type) || is_untyped_literal(left)))
    {
        return SqlType::Defined(crate::types::DefinedType::HSTORE);
    }
    if let Some(array) = crate::arrays::concat_type(left_type, right_type) {
        return array;
    }
    let bytes = |sql_type: Option<SqlType>| sql_type == Some(SqlType::Bytea);
    let bytes_concatenation = (bytes(left_type)
        && (bytes(right_type) || is_untyped_literal(right)))
        || (bytes(right_type) && is_untyped_literal(left));
    if bytes_concatenation {
        SqlType::Bytea
    } else {
        SqlType::Text
    }
}

fn oracle_function_type(name: &str, arguments: &[Expr]) -> Option<SqlType> {
    if let Some(sql_type) = crate::oracle_more_packages::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::oracle_packages::result_type(name) {
        return Some(sql_type);
    }
    if name == crate::oracle_functions::CAST_WITH_DEFAULT {
        return match arguments.last().map(|argument| &argument.kind) {
            Some(ExprKind::Cast { sql_type, .. }) => Some(*sql_type),
            _ => None,
        };
    }
    if name == crate::oracle_functions::VALIDATE_CONVERSION {
        return Some(SqlType::Integer);
    }
    if name == crate::oracle_functions::WITH_DEFAULT {
        let (Some(ExprKind::Literal(Literal::String(inner))), Some(rest)) = (
            arguments.first().map(|argument| &argument.kind),
            arguments.get(1..),
        ) else {
            return None;
        };
        return oracle_function_type(inner, rest);
    }
    match name {
        "oracle_to_date" | "oracle_date_literal" | "oracle_add_months" | "oracle_last_day" => {
            Some(SqlType::Timestamp(Some(0)))
        }
        "oracle_to_timestamp" | "oracle_sys_extract_utc" => Some(SqlType::Timestamp(Some(6))),
        "oracle_next_day" => Some(SqlType::Timestamp(Some(0))),
        "oracle_to_timestamp_tz" | "oracle_from_tz" => Some(SqlType::TimestampTz(Some(6))),
        "oracle_months_between" => Some(SqlType::Numeric(None)),
        crate::oracle_collections::MEMBER_OF | crate::oracle_collections::SUBMULTISET_OF => {
            Some(SqlType::Boolean)
        }
        "oracle_hextoraw" => Some(SqlType::Bytea),
        "oracle_rawtohex" => Some(SqlType::Text),
        "oracle_tz_offset"
        | "oracle_listagg"
        | "oracle_regexp_substr"
        | "oracle_regexp_replace" => Some(SqlType::Text),
        "oracle_regexp_like" => Some(SqlType::Boolean),
        "oracle_numtodsinterval" | "oracle_to_dsinterval" => Some(
            crate::oracle_intervals::IntervalKind::DayToSecond
                .sql_type(crate::oracle_intervals::DEFAULT_FRACTION_DIGITS),
        ),
        "oracle_numtoyminterval" | "oracle_to_yminterval" => Some(
            crate::oracle_intervals::IntervalKind::YearToMonth
                .sql_type(crate::oracle_intervals::DEFAULT_FRACTION_DIGITS),
        ),
        "oracle_timestamp_literal" => match arguments.first().map(|argument| &argument.kind) {
            Some(ExprKind::Literal(Literal::String(text)))
                if crate::oracle_datetime::literal_has_offset(text) =>
            {
                Some(SqlType::TimestampTz(Some(6)))
            }
            _ => Some(SqlType::Timestamp(Some(6))),
        },
        _ => None,
    }
}

pub(crate) fn static_type(expr: &Expr, scope: Scope<'_>) -> Option<SqlType> {
    match &expr.kind {
        ExprKind::Literal(Literal::Integer(number)) => Some(if i32::try_from(*number).is_ok() {
            SqlType::Integer
        } else {
            SqlType::BigInt
        }),
        ExprKind::Literal(Literal::Boolean(_)) => Some(SqlType::Boolean),
        ExprKind::Literal(Literal::String(_)) => Some(SqlType::Text),
        ExprKind::Literal(Literal::Decimal(_)) => Some(SqlType::Numeric(None)),
        ExprKind::Literal(Literal::Null) => None,
        ExprKind::Column { qualifier, name } => scope
            .column(qualifier.as_deref(), name, expr.position)
            .ok()
            .and_then(|offset| scope.column_type(offset))
            .filter(|sql_type| !sql_type.is_dynamic()),
        ExprKind::Slot { sql_type, .. }
        | ExprKind::Constant { sql_type, .. }
        | ExprKind::OuterColumn { sql_type, .. } => *sql_type,
        ExprKind::Subquery(subquery) => crate::subquery::result_type(subquery),
        ExprKind::Cast { sql_type, .. } => Some(crate::user_types::storable_base(*sql_type)),
        ExprKind::SessionValue { .. } | ExprKind::CurrentSetting { .. } => Some(SqlType::Text),
        ExprKind::Unary(UnaryOperator::Not, _)
        | ExprKind::And(_)
        | ExprKind::Or(_)
        | ExprKind::IsNull { .. }
        | ExprKind::IsTruth { .. }
        | ExprKind::IsDistinctFrom { .. }
        | ExprKind::Between { .. }
        | ExprKind::InList { .. }
        | ExprKind::Like { .. } => Some(SqlType::Boolean),
        ExprKind::Unary(UnaryOperator::Minus | UnaryOperator::Plus, operand) => {
            static_type(operand, scope).filter(|sql_type| {
                sql_type.is_numeric() || matches!(sql_type, SqlType::Interval { .. })
            })
        }
        ExprKind::Binary(operator, left, right) => match operator {
            BinaryOperator::Modulo
                if is_character_type(static_type(left, scope))
                    || is_character_type(static_type(right, scope)) =>
            {
                Some(SqlType::Boolean)
            }
            BinaryOperator::VectorL2Distance
                if is_character_type(static_type(left, scope))
                    || is_character_type(static_type(right, scope)) =>
            {
                Some(SqlType::Real)
            }
            BinaryOperator::Add | BinaryOperator::Subtract
                if crate::intarray::arithmetic_type(*operator, static_type(left, scope))
                    .is_some() =>
            {
                crate::intarray::arithmetic_type(*operator, static_type(left, scope))
            }
            BinaryOperator::Add | BinaryOperator::Subtract
                if crate::log_positions::arithmetic_type(
                    *operator == BinaryOperator::Subtract,
                    static_type(left, scope),
                    static_type(right, scope),
                )
                .is_some() =>
            {
                crate::log_positions::arithmetic_type(
                    *operator == BinaryOperator::Subtract,
                    static_type(left, scope),
                    static_type(right, scope),
                )
            }
            BinaryOperator::JsonField
                if crate::contrib_types::kind_of_type(static_type(left, scope))
                    == Some(crate::contrib_types::ContribKind::Cube) =>
            {
                Some(SqlType::Double)
            }
            BinaryOperator::Concat
                if [static_type(left, scope), static_type(right, scope)]
                    .into_iter()
                    .any(|side| {
                        crate::contrib_types::kind_of_type(side)
                            == Some(crate::contrib_types::ContribKind::Ltree)
                    }) =>
            {
                Some(SqlType::Defined(
                    crate::contrib_types::ContribKind::Ltree.defined_type(),
                ))
            }
            BinaryOperator::Equal
            | BinaryOperator::NotEqual
            | BinaryOperator::Less
            | BinaryOperator::LessOrEqual
            | BinaryOperator::Greater
            | BinaryOperator::GreaterOrEqual
            | BinaryOperator::RegexMatch
            | BinaryOperator::RegexMatchFolded
            | BinaryOperator::RegexNoMatch
            | BinaryOperator::RegexNoMatchFolded
            | BinaryOperator::JsonHasKey
            | BinaryOperator::JsonHasAnyKey
            | BinaryOperator::JsonHasAllKeys => Some(SqlType::Boolean),
            BinaryOperator::JsonDeletePath => Some(SqlType::Jsonb),
            BinaryOperator::TextSearchMatch | BinaryOperator::JsonPathExists => {
                Some(SqlType::Boolean)
            }
            BinaryOperator::VectorL2Distance
            | BinaryOperator::VectorCosineDistance
            | BinaryOperator::VectorNegativeInnerProduct
            | BinaryOperator::VectorL1Distance => Some(SqlType::Double),
            BinaryOperator::Subtract if static_type(left, scope) == Some(SqlType::Jsonb) => {
                Some(SqlType::Jsonb)
            }
            BinaryOperator::Subtract
                if crate::hstore_functions::is_hstore_type(static_type(left, scope)) =>
            {
                static_type(left, scope)
            }
            BinaryOperator::JsonField
                if crate::hstore_functions::is_hstore_type(static_type(left, scope)) =>
            {
                Some(crate::hstore_functions::fetch_type(static_type(
                    right, scope,
                )))
            }
            BinaryOperator::Concat => Some(concatenation_type(left, right, scope)),
            BinaryOperator::JsonFieldText | BinaryOperator::JsonPathText => Some(SqlType::Text),
            BinaryOperator::JsonContains | BinaryOperator::JsonContainedIn => {
                Some(SqlType::Boolean)
            }
            BinaryOperator::JsonField | BinaryOperator::JsonPath => {
                static_type(left, scope).filter(|sql_type| sql_type.is_json())
            }
            _ => arithmetic_type(*operator, left, right, scope),
        },
        ExprKind::Case {
            branches,
            otherwise,
            ..
        } => {
            let mut results = branches
                .iter()
                .map(|(_, result)| result)
                .chain(otherwise.as_deref())
                .filter(|result| !matches!(result.kind, ExprKind::Literal(Literal::Null)));
            let first = results.next()?;
            let first_type = static_type(first, scope)?;
            results
                .all(|result| static_type(result, scope) == Some(first_type))
                .then_some(first_type)
        }
        ExprKind::Function { name, arguments } => function_type(name, arguments, scope)
            .or_else(|| catalog_function_type(name, arguments, scope)),
        ExprKind::OracleFunction { name, arguments } => oracle_function_type(name, arguments),
        ExprKind::SqliteFunction { name, .. } => match *name {
            "sqlite_cast_integer" => Some(SqlType::BigInt),
            "sqlite_cast_real" => Some(SqlType::Double),
            "sqlite_cast_text" => Some(SqlType::Text),
            _ => None,
        },
        ExprKind::SqlServerFunction {
            function,
            arguments,
        } => {
            let first = match function {
                crate::sqlserver_functions::Function::DateAdd(_) => arguments.get(1),
                _ => arguments.first(),
            };
            function.result_type(first.and_then(|first| static_type(first, scope)))
        }
        ExprKind::Aggregate { .. } => None,
    }
}
