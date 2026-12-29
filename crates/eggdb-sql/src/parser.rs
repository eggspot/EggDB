mod asof;
mod assigned_parts;
mod column_lists;
mod constraints;
mod copy;
mod create_table_as;
mod cursors;
mod databases;
mod encryption_commands;
mod event_triggers;
mod extended_statistics;
mod foreign_tables;
mod generated;
mod group_concat;
mod grouping_sets;
mod hierarchy;
mod indexes;
mod join_groups;
mod joined_dml;
mod json_constructors;
mod match_recognize;
mod merge;
mod multitable_insert;
mod mysql;
mod mysql_dates;
mod mysql_events;
mod mysql_load;
pub(crate) mod mysql_match;
mod mysql_routines;
mod mysql_sequences;
mod oracle;
mod oracle_outer_joins;
mod oracle_system_triggers;
mod partitions;
mod pg_objects;
mod plpgsql;
mod plsql;
mod plsql_goto;
mod plsql_primary;
mod plsql_routines;
mod plsql_triggers;
mod postgresql;
mod publications;
mod qualify;
mod query;
mod returning;
mod roles;
mod routines;
mod row_security;
mod schemas;
mod select_into;
mod sql_json;
mod sqlite;
mod sqlserver;
mod sqlserver_batch;
mod sqlserver_ddl_triggers;
mod sqlserver_fulltext;
mod sqlserver_functions;
mod sqlserver_keys;
mod sqlserver_logic;
mod sqlserver_partitions;
mod sqlserver_routines;
mod sqlserver_security;
mod sqlserver_xml;
mod subscriptions;
mod system_time;
mod system_versioning;
mod text_search;
mod triggers;
mod two_phase;
mod types;
mod vacuum;
mod windows;
mod xml;
mod xml_table;

pub(crate) use mysql_routines::mysql_program;
pub use oracle::ORACLE_COMPATIBLE_VERSION;
pub(crate) use oracle::{
    database_link_schema, dialect_table_name, is_reserved as is_oracle_reserved, oracle_table_name,
};
pub(crate) use plpgsql::plpgsql_program;
pub(crate) use plsql::{plsql_package_program, plsql_program};
pub(crate) use routines::with_routine_settings_changed;
pub use sqlserver::SQLSERVER_COMPATIBLE_VERSION;
pub(crate) use sqlserver::{
    is_reserved as is_sqlserver_reserved, kept_default as sqlserver_kept_default,
    not_supported as sqlserver_not_supported,
    parameter_declarations as sqlserver_parameter_declarations,
    procedure_routine_name as sqlserver_procedure_routine_name, sqlserver_function_call,
    starts_statement as sqlserver_starts_statement,
};

pub(crate) use schemas::Nesting;
pub use sqlite::SQLITE_COMPATIBLE_VERSION;
pub(crate) use sqlite::affinity_of;

use crate::ast::{
    AggregateFunction, BinaryOperator, ColumnDefinition, CreateTable, Delete, DerivedTable,
    DiscardTarget, Expr, ExprKind, FromClause, IndexSpec, Insert, InsertSource, InsertValue, Join,
    JoinCondition, JoinKind, JoinedTables, Literal, Name, OnDuplicate, Overriding, Query, Select,
    SelectItem, Statement, TableReference, TruthTest, UnaryOperator, Update,
};
use crate::ast::{CharacteristicsTarget, ConflictResolution, TransactionCharacteristics};
use crate::dialect::Dialect;
use crate::encoding::{IndexMethod, SortOptions};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::interval::IntervalFields;
use crate::lexer::{Token, TokenKind, swap_uniform_case};
use crate::session::{NamedParameter, Parameter};
use crate::settings::{SettingScope, Settings};
use crate::types::{NumericModifier, SqlType, Value};
use std::borrow::Cow;

const MAX_NESTING: usize = 64;
const MAX_JOINED_TABLES: usize = 64;

const AGGREGATES: &[&str] = &[
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "bool_and",
    "bool_or",
    "every",
    "string_agg",
    "array_agg",
    "json_agg",
    "jsonb_agg",
    "json_object_agg",
    "jsonb_object_agg",
];

enum SampleMethod {
    Percent,
    Rows,
    Time,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Or,
    And,
    Not,
    Is,
    Comparison,
    Pattern,
    Other,
    Additive,
    Multiplicative,
    Power,
    Unary,
}

pub(crate) enum LiteralToken<'t> {
    Null,
    Boolean(bool),
    Integer(i64),
    Decimal(Cow<'t, str>),
    String(&'t str),
}

pub(crate) struct LiteralRows<'t> {
    pub(crate) table: TableReference,
    pub(crate) width: usize,
    pub(crate) rows: usize,
    tokens: &'t [Token<'t>],
}

impl<'t> LiteralRows<'t> {
    pub(crate) fn first_row(&self) -> usize {
        0
    }

    pub(crate) fn next_row(&self, at: &mut usize, row: &mut Vec<(usize, LiteralToken<'t>)>) {
        row.clear();
        *at += 1;
        while row.len() < self.width {
            let token = &self.tokens[*at];
            let (negative, number) = match &token.kind {
                TokenKind::Operator(_) => (true, &self.tokens[*at + 1]),
                _ => (false, token),
            };
            let value = match (&number.kind, negative) {
                (TokenKind::Integer(digits), false) => match digits.parse::<i64>() {
                    Ok(value) => LiteralToken::Integer(value),
                    Err(_) => LiteralToken::Decimal(Cow::Borrowed(digits)),
                },
                (TokenKind::Integer(digits), true) => match digits.parse::<i64>() {
                    Ok(value) => LiteralToken::Integer(-value),
                    Err(_) if *digits == "9223372036854775808" => LiteralToken::Integer(i64::MIN),
                    Err(_) => LiteralToken::Decimal(Cow::Owned(format!("-{digits}"))),
                },
                (TokenKind::Decimal(text), false) => LiteralToken::Decimal(Cow::Borrowed(text)),
                (TokenKind::Decimal(text), true) => {
                    LiteralToken::Decimal(Cow::Owned(format!("-{text}")))
                }
                (TokenKind::String(text), _) => LiteralToken::String(text),
                (TokenKind::Word(word), _) if word == "true" => LiteralToken::Boolean(true),
                (TokenKind::Word(word), _) if word == "false" => LiteralToken::Boolean(false),
                _ => LiteralToken::Null,
            };
            row.push((token.start, value));
            *at += if negative { 3 } else { 2 };
        }
        *at += 1;
    }
}

fn is_plain_literal(kind: &TokenKind<'_>) -> bool {
    matches!(
        kind,
        TokenKind::Integer(_) | TokenKind::Decimal(_) | TokenKind::String(_)
    ) || matches!(kind, TokenKind::Word(word) if word == "null" || word == "true" || word == "false")
}

const POSTGRESQL_ONLY_FUNCTIONS: [&str; 45] = [
    "convert_from",
    "convert_to",
    "pg_char_to_encoding",
    "set_config",
    "current_schemas",
    "nextval",
    "currval",
    "lastval",
    "setval",
    "current_time",
    "localtime",
    "justify_days",
    "justify_hours",
    "justify_interval",
    "age",
    "gen_random_uuid",
    "encode",
    "decode",
    "get_byte",
    "sha256",
    "sha512",
    "substring",
    "now",
    "transaction_timestamp",
    "statement_timestamp",
    "clock_timestamp",
    "localtimestamp",
    "current_date",
    "current_timestamp",
    "date_part",
    "date_trunc",
    "json_typeof",
    "jsonb_typeof",
    "json_array_length",
    "jsonb_array_length",
    "array_to_string",
    "array_length",
    "array_upper",
    "array_lower",
    "array_ndims",
    "cardinality",
    "generate_series",
    "unnest",
    "quote_ident",
    "btrim",
];

const POSTGRESQL_ONLY_SET_RETURNING: [&str; 3] = [
    "regexp_matches",
    "regexp_split_to_table",
    "generate_subscripts",
];

const POSTGRESQL_FORMAT_FUNCTIONS: [&str; 4] = ["to_char", "to_date", "to_timestamp", "to_number"];

pub(crate) fn like_escape(pattern: Expr, escape: Expr) -> Expr {
    let position = pattern.position;
    Expr {
        kind: ExprKind::Function {
            name: "like_escape".to_owned(),
            arguments: vec![pattern, escape],
        },
        position,
    }
}

fn argument_in_double(expr: Expr) -> Expr {
    let Expr { kind, position } = expr;
    let ExprKind::Aggregate {
        function,
        argument: Some(argument),
        distinct,
    } = kind
    else {
        return Expr { kind, position };
    };
    let ordered = matches!(
        &argument.kind,
        ExprKind::Function { name, .. } if name == crate::aggregate::ORDERED_ARGUMENTS
    );
    let argument = if ordered {
        *argument
    } else {
        let at = argument.position;
        Expr {
            kind: ExprKind::Cast {
                expr: argument,
                sql_type: SqlType::Double,
            },
            position: at,
        }
    };
    Expr {
        kind: ExprKind::Aggregate {
            function,
            argument: Some(Box::new(argument)),
            distinct,
        },
        position,
    }
}

fn is_postgresql_only(name: &str) -> bool {
    POSTGRESQL_ONLY_FUNCTIONS.contains(&name)
        || POSTGRESQL_ONLY_SET_RETURNING.contains(&name)
        || POSTGRESQL_FORMAT_FUNCTIONS.contains(&name)
        || crate::string_functions::FUNCTIONS.contains(&name)
        || crate::regexp_functions::FUNCTIONS.contains(&name)
        || crate::json_functions::FUNCTIONS.contains(&name)
        || crate::json_functions::SET_RETURNING.contains(&name)
        || crate::json_path::FUNCTIONS.contains(&name)
        || crate::json_path::SET_RETURNING.contains(&name)
        || crate::temporal::CONSTRUCTORS.contains(&name)
}

const NAMED_PARAMETERS: [(&str, &[&str]); 5] = [
    (
        "make_interval",
        &["years", "months", "weeks", "days", "hours", "mins", "secs"],
    ),
    ("make_date", &["year", "month", "day"]),
    ("make_time", &["hour", "min", "sec"]),
    (
        "make_timestamp",
        &["year", "month", "mday", "hour", "min", "sec"],
    ),
    (
        "make_timestamptz",
        &["year", "month", "mday", "hour", "min", "sec", "timezone"],
    ),
];

fn time_ordered_pick(name: Name, arguments: Vec<Expr>) -> Expr {
    let position = name.position;
    let last = name.text == "last";
    let mut arguments = arguments.into_iter();
    let (Some(value), Some(time)) = (arguments.next(), arguments.next()) else {
        return Expr {
            kind: ExprKind::Literal(Literal::Null),
            position,
        };
    };
    let order = vec![crate::ast::OrderItem {
        expr: time.clone(),
        descending: false,
        nulls_first: Some(last),
    }];
    let gathered = |column: Expr| Expr {
        kind: ExprKind::Aggregate {
            function: AggregateFunction::ArrayAgg,
            argument: Some(Box::new(crate::aggregate::ordered_arguments(
                column,
                order.clone(),
            ))),
            distinct: false,
        },
        position,
    };
    let picked = if last {
        AggregateFunction::Max
    } else {
        AggregateFunction::Min
    };
    Expr {
        kind: ExprKind::OracleFunction {
            name: "oracle_keep",
            arguments: vec![
                Expr {
                    kind: ExprKind::Literal(Literal::String(picked.name().to_owned())),
                    position,
                },
                Expr {
                    kind: ExprKind::Literal(Literal::Boolean(last)),
                    position,
                },
                gathered(value),
                gathered(time),
            ],
        },
        position,
    }
}

const INTERNAL_FUNCTIONS: [&str; 47] = [
    crate::type_functions::JSON_PRESENT_ARRAY,
    crate::type_functions::JSON_PRESENT_OBJECT,
    crate::merge::MERGE_ACTION,
    crate::assigned_rows::ASSIGNED_FIELD,
    crate::assigned_rows::ROW_OF_VALUES,
    crate::assigned_parts::ASSIGNED_PART,
    crate::assigned_parts::ASSIGNED_STEP,
    crate::grouping_sets::EVERY_PLAIN_ITEM,
    crate::row_values::ROW_ORDERING,
    crate::row_values::ROW_MEMBERSHIP,
    crate::triggers::RAISE_FUNCTION,
    crate::routines::ROUTINE_CALL,
    crate::routines::SET_ROUTINE_CALL,
    crate::set_returning::GIVEN_SET,
    crate::operator_classes::ORDER_BY_OPERATOR,
    crate::operator_classes::ORDER_LABEL,
    "regclass_cast",
    "oracle_nextval",
    "oracle_currval",
    "mysql_curtime",
    "mysql_greatest",
    "mysql_least",
    "mysql_now",
    "mysql_utc_now",
    "mysql_extract",
    "mysql_week",
    "mysql_yearweek",
    "mysql_date_format",
    "oracle_extract",
    "concat_or_null",
    "array_constructor",
    "array_element_cast",
    "array_subscript",
    "array_slice",
    "array_any",
    "array_all",
    "string_agg_arguments",
    "collate",
    "object_agg_arguments",
    "similar_substring_pattern",
    crate::json_functions::WHOLE_ROW,
    crate::json_functions::ROW_OBJECT,
    crate::aggregate::ORDERED_ARGUMENTS,
    crate::aggregate::FILTERED_ARGUMENTS,
    crate::aggregate::ORDERED_SET_ARGUMENTS,
    crate::hypothetical_set::HYPOTHETICAL_ARGUMENTS,
    crate::bivariate_aggregates::PAIRED_ARGUMENTS,
    crate::window::WINDOW_CALL,
    crate::native_functions::AGGREGATE_ARGUMENTS,
    crate::aggregate::MYSQL_ANY_VALUE,
];

pub(crate) fn is_internal_function(name: &str) -> bool {
    INTERNAL_FUNCTIONS.contains(&name)
}

const NOT_IN_MYSQL: [&str; 1] = ["trunc"];

const NOT_IN_SQLITE: [&str; 6] = ["trunc", "ceil", "ceiling", "floor", "greatest", "least"];

pub(crate) struct Parser<'t> {
    text: &'t str,
    tokens: &'t [Token<'t>],
    at: usize,
    depth: usize,
    parameters: Parameters<'t>,
    settings: Option<&'t Settings>,
    dialect: Dialect,
    placeholders_seen: usize,
    query_depth: usize,
    queries: usize,
    setting_changes: Vec<crate::settings::SettingChange>,
    pending_top: Option<Expr>,
    view_query_depth: Option<usize>,
    ignored_view_top: bool,
    batch: Option<&'t crate::tsql::BatchContext>,
    declared_variables: Vec<crate::tsql::ScalarVariable>,
    declared_tables: Vec<String>,
    variables_read: Vec<String>,
    select_targets: Option<Vec<(crate::ast::AssignmentTarget, Vec<String>)>>,
    assigned_per_row: Option<String>,
    select_windows: Option<Vec<(String, crate::window::WindowDefinition)>>,
    trigger_frame: Option<&'t crate::triggers::TriggerFrame>,
    routine_frame: Option<&'t crate::plpgsql::RoutineFrame>,
    returns_values: bool,
    function_body: bool,
    select_into: Option<Option<select_into::SelectIntoTable>>,
    later_set_operand: bool,
    routine_setting_spans: Option<Vec<routines::SettingSpan>>,
    oracle_unaliased_expressions: Vec<usize>,
    mysql_column_check: Option<mysql::MysqlColumnCheck>,
    system_period: Option<(String, String)>,
    system_versioning_on: Option<Option<crate::ast::Name>>,
    system_versioning_retention: Option<String>,
    vector_dimensions: Option<u32>,
    bit_length: Option<u32>,
    geometry_typmod: Option<(String, Option<i64>)>,
    rowversion_column: Option<String>,
    typed_columns: Option<TypedColumns>,
    stored_conditions: bool,
    reserved_names_allowed: bool,
}

enum WrittenPrimaryKey {
    OfTheRows(Option<Name>, Vec<Name>),
    InAnIndex(IndexSpec),
}

fn deferrable_key_of(
    column: &ColumnDefinition,
    name: Option<Name>,
    kind: crate::ast::ConstraintKind,
    deferral: crate::index_expressions::Deferral,
) -> crate::ast::ConstraintSpec {
    crate::ast::ConstraintSpec {
        name,
        kind,
        position: column.name.position,
        column: Some(column.name.clone()),
        using_index: None,
        not_valid: false,
        no_inherit: false,
        not_enforced: false,
        without_overlaps: false,
        nulls_not_distinct: false,
        included: Vec::new(),
        deferral,
    }
}

/// Takes the deferrable keys the columns of a new table declare, as the indexes that back them.
fn deferrable_column_keys(columns: &mut [ColumnDefinition]) -> Vec<IndexSpec> {
    let mut keys = Vec::new();
    for column in columns {
        column.constraints.retain(|spec| match spec.key_index() {
            Some(key) => {
                keys.push(key);
                false
            }
            None => true,
        });
    }
    keys
}

/// Where the columns of the table being read take their types from when they are written
/// without one.
enum TypedColumns {
    OfType(Vec<crate::user_types::Attribute>),
    OfParent,
}

#[derive(Clone, Copy)]
pub(crate) enum Parameters<'t> {
    Absent,
    Values(&'t [Parameter]),
    Types(&'t [Option<SqlType>]),
    Named(&'t [NamedParameter]),
}

const MAX_PARAMETER_NUMBER: u32 = 65535;

pub(crate) fn parameter_number(digits: &str) -> Option<usize> {
    digits
        .parse::<u32>()
        .ok()
        .filter(|number| (1..=MAX_PARAMETER_NUMBER).contains(number))
        .map(|number| number as usize)
}

pub(crate) fn is_reserved(word: &str) -> bool {
    matches!(
        word,
        "all"
            | "and"
            | "any"
            | "array"
            | "as"
            | "asc"
            | "both"
            | "case"
            | "cast"
            | "check"
            | "collate"
            | "column"
            | "constraint"
            | "create"
            | "current_date"
            | "current_time"
            | "current_timestamp"
            | "default"
            | "desc"
            | "distinct"
            | "do"
            | "else"
            | "end"
            | "except"
            | "false"
            | "fetch"
            | "for"
            | "foreign"
            | "from"
            | "grant"
            | "group"
            | "having"
            | "in"
            | "initially"
            | "intersect"
            | "into"
            | "lateral"
            | "leading"
            | "limit"
            | "localtime"
            | "localtimestamp"
            | "not"
            | "null"
            | "offset"
            | "on"
            | "only"
            | "or"
            | "order"
            | "placing"
            | "primary"
            | "references"
            | "returning"
            | "select"
            | "session_user"
            | "some"
            | "symmetric"
            | "table"
            | "then"
            | "to"
            | "trailing"
            | "true"
            | "union"
            | "unique"
            | "user"
            | "using"
            | "variadic"
            | "when"
            | "where"
            | "window"
            | "with"
    )
}

pub(crate) use merge::every_column_of;

impl<'t> Parser<'t> {
    pub(crate) fn new(text: &'t str, tokens: &'t [Token]) -> Self {
        Self {
            text,
            tokens,
            at: 0,
            depth: 0,
            parameters: Parameters::Absent,
            settings: None,
            dialect: Dialect::PostgreSql,
            placeholders_seen: 0,
            query_depth: 0,
            queries: 0,
            setting_changes: Vec::new(),
            pending_top: None,
            view_query_depth: None,
            ignored_view_top: false,
            batch: None,
            declared_variables: Vec::new(),
            declared_tables: Vec::new(),
            variables_read: Vec::new(),
            select_targets: None,
            assigned_per_row: None,
            select_windows: None,
            trigger_frame: None,
            routine_frame: None,
            returns_values: false,
            function_body: false,
            select_into: None,
            later_set_operand: false,
            routine_setting_spans: None,
            oracle_unaliased_expressions: Vec::new(),
            mysql_column_check: None,
            system_period: None,
            system_versioning_on: None,
            system_versioning_retention: None,
            vector_dimensions: None,
            bit_length: None,
            geometry_typmod: None,
            rowversion_column: None,
            typed_columns: None,
            stored_conditions: false,
            reserved_names_allowed: false,
        }
    }

    pub(crate) fn with_batch_context(mut self, batch: &'t crate::tsql::BatchContext) -> Self {
        self.batch = Some(batch);
        self
    }

    pub(crate) fn take_setting_changes(&mut self) -> Vec<crate::settings::SettingChange> {
        std::mem::take(&mut self.setting_changes)
    }

    pub(crate) fn in_dialect(mut self, dialect: Dialect) -> Self {
        self.dialect = dialect;
        self
    }

    /// Reads a row-security condition stored by EggDB, where an Oracle VPD predicate keeps the
    /// Oracle dialect it was written in.
    /// Lets a `CREATE TABLE` make one of SQLite's own tables.
    pub(crate) fn reserved_names_allowed(mut self) -> Self {
        self.reserved_names_allowed = true;
        self
    }

    pub(crate) fn reading_stored_conditions(mut self) -> Self {
        self.stored_conditions = true;
        self
    }

    fn mysql(&self) -> bool {
        self.dialect == Dialect::MySql
    }

    fn sqlite(&self) -> bool {
        self.dialect == Dialect::Sqlite
    }

    fn oracle(&self) -> bool {
        self.dialect == Dialect::Oracle
    }

    fn sqlserver(&self) -> bool {
        self.dialect == Dialect::SqlServer
    }

    fn reserved(&self, word: &str) -> bool {
        match self.dialect {
            Dialect::PostgreSql => is_reserved(word),
            Dialect::MySql => mysql::is_reserved(word),
            Dialect::Sqlite => sqlite::is_reserved(word),
            Dialect::Oracle => oracle::is_reserved(word),
            Dialect::SqlServer => sqlserver::is_reserved(word),
        }
    }

    fn clause_word(&self, word: &str) -> bool {
        is_clause_word(word)
            || self.mysql() && mysql::is_clause_word(word)
            || self.sqlite() && sqlite::is_clause_word(word)
            || self.oracle() && oracle::is_clause_word(word)
            || self.sqlserver() && word == "output"
    }

    pub(crate) fn with_context(
        mut self,
        parameters: Parameters<'t>,
        settings: &'t Settings,
    ) -> Self {
        self.parameters = parameters;
        self.settings = Some(settings);
        self
    }

    pub(crate) fn resuming_at(mut self, (at, placeholders_seen): (usize, usize)) -> Self {
        self.at = at;
        self.placeholders_seen = placeholders_seen;
        self
    }

    pub(crate) fn resume_point(&self) -> (usize, usize) {
        (self.at, self.placeholders_seen)
    }

    pub(crate) fn skip_empty_statements(&mut self) {
        while self.peek_kind() == &TokenKind::Semicolon {
            self.at += 1;
        }
    }

    pub(crate) fn at_end(&self) -> bool {
        self.peek_kind() == &TokenKind::End
    }

    pub(crate) fn position(&self) -> usize {
        self.peek().start
    }

    pub(crate) fn literal_rows(&mut self) -> Option<LiteralRows<'t>> {
        if self.oracle()
            || self.sqlserver()
            || !self.is_word("insert")
            || !self.is_word_at(1, "into")
        {
            return None;
        }
        let start = self.at;
        self.at += 2;
        let found = self.literal_rows_after_into();
        if found.is_none() {
            self.at = start;
        }
        found
    }

    fn literal_rows_after_into(&mut self) -> Option<LiteralRows<'t>> {
        let table = self.table_reference().ok()?;
        if table.alias.is_some() || table.partition_selection.is_some() || !self.is_word("values") {
            return None;
        }
        let first = self.at + 1;
        let tokens = self.tokens;
        let mut at = first;
        let mut width = None;
        let mut rows = 0;
        loop {
            if tokens.get(at)?.kind != TokenKind::LeftParen {
                return None;
            }
            at += 1;
            let mut count = 0;
            loop {
                if matches!(tokens.get(at)?.kind, TokenKind::Operator("-"))
                    && matches!(
                        tokens.get(at + 1)?.kind,
                        TokenKind::Integer(_) | TokenKind::Decimal(_)
                    )
                    && !(self.sqlite() && matches!(tokens.get(at + 1)?.kind, TokenKind::Decimal(_)))
                {
                    at += 2;
                } else if is_plain_literal(&tokens.get(at)?.kind)
                    && !(self.sqlite()
                        && matches!(
                            tokens.get(at)?.kind,
                            TokenKind::Word(_) | TokenKind::Decimal(_)
                        ))
                {
                    at += 1;
                } else {
                    return None;
                }
                count += 1;
                match tokens.get(at)?.kind {
                    TokenKind::Comma => at += 1,
                    TokenKind::RightParen => {
                        at += 1;
                        break;
                    }
                    _ => return None,
                }
            }
            if width.is_some_and(|width| width != count) {
                return None;
            }
            width = Some(count);
            rows += 1;
            match tokens.get(at)?.kind {
                TokenKind::Comma => at += 1,
                TokenKind::Semicolon => {
                    self.at = at + 1;
                    break;
                }
                TokenKind::End => {
                    self.at = at;
                    break;
                }
                _ => return None,
            }
        }
        Some(LiteralRows {
            table,
            width: width?,
            rows,
            tokens: &tokens[first..],
        })
    }

    pub(crate) fn statement(&mut self) -> SqlResult<Statement> {
        let statement = self.statement_body()?;
        if self.oracle() && self.ended_plsql_unit(&statement) {
            return Ok(statement);
        }
        match self.peek_kind() {
            TokenKind::Semicolon => {
                self.at += 1;
                Ok(statement)
            }
            TokenKind::End => Ok(statement),
            TokenKind::Word(word)
                if self.sqlserver()
                    && (sqlserver::starts_statement(word)
                        || sqlserver::ends_a_block(word)
                        || self.at_label()) =>
            {
                Ok(statement)
            }
            _ => Err(self.unexpected()),
        }
    }

    fn peek(&self) -> &'t Token<'t> {
        let index = self.at.min(self.tokens.len().saturating_sub(1));
        &self.tokens[index]
    }

    fn peek_kind(&self) -> &'t TokenKind<'t> {
        &self.peek().kind
    }

    fn peek_kind_at(&self, ahead: usize) -> &'t TokenKind<'t> {
        let index = (self.at + ahead).min(self.tokens.len().saturating_sub(1));
        &self.tokens[index].kind
    }

    fn is_word(&self, word: &str) -> bool {
        matches!(self.peek_kind(), TokenKind::Word(found) if found == word)
    }

    fn is_word_at(&self, ahead: usize, word: &str) -> bool {
        matches!(self.peek_kind_at(ahead), TokenKind::Word(found) if found == word)
    }

    fn take_word(&mut self, word: &str) -> bool {
        if self.is_word(word) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn expect_word(&mut self, word: &str) -> SqlResult<()> {
        if self.take_word(word) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    fn take(&mut self, kind: &TokenKind) -> bool {
        if self.peek_kind() == kind {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, kind: &TokenKind) -> SqlResult<()> {
        if self.take(kind) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    fn is_operator(&self, symbol: &str) -> bool {
        matches!(self.peek_kind(), TokenKind::Operator(found) if *found == symbol)
    }

    fn take_operator(&mut self, symbol: &str) -> bool {
        if self.is_operator(symbol) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    pub(crate) fn unexpected(&self) -> SqlError {
        let token = self.peek();
        if token.kind == TokenKind::End {
            return SqlError::syntax("syntax error at end of input", token.start);
        }
        let text = self.text.get(token.start..token.end).unwrap_or("");
        SqlError::syntax(format!("syntax error at or near \"{text}\""), token.start)
    }

    fn not_supported(&self, what: &str) -> SqlError {
        SqlError::not_supported(format!("{what} is not supported yet")).at(self.position())
    }

    fn name(&mut self) -> SqlResult<Name> {
        let token = self.peek();
        let text = match &token.kind {
            TokenKind::Word(word) if !self.reserved(word) => word.as_ref().to_owned(),
            TokenKind::QuotedIdentifier(name) if name.contains(crate::schemas::QUALIFIER) => {
                return Err(SqlError::new(
                    SqlState::INVALID_NAME,
                    format!("invalid name \"{}\"", name.escape_default()),
                )
                .at(token.start));
            }
            TokenKind::QuotedIdentifier(name) => name.clone(),
            _ => return Err(self.unexpected()),
        };
        self.at += 1;
        Ok(Name {
            text,
            position: token.start,
        })
    }

    fn table_name(&mut self) -> SqlResult<Name> {
        let name = self.name()?;
        if self.mysql() && self.peek_kind() == &TokenKind::Dot {
            self.at += 1;
            let table = self.name()?;
            if name
                .text
                .eq_ignore_ascii_case(crate::schemas::INFORMATION_SCHEMA)
            {
                return Ok(Name {
                    text: crate::schemas::written_qualified(
                        crate::schemas::INFORMATION_SCHEMA,
                        &table.text.to_ascii_lowercase(),
                    ),
                    position: name.position,
                });
            }
            if name
                .text
                .eq_ignore_ascii_case(crate::schemas::CATALOG_SCHEMA)
                && self.check_database(&name).is_err()
            {
                return Ok(Name {
                    text: crate::schemas::written_qualified(
                        crate::schemas::CATALOG_SCHEMA,
                        &table.text.to_ascii_lowercase(),
                    ),
                    position: name.position,
                });
            }
            self.check_database(&name)?;
            return Ok(table);
        }
        if self.sqlite() && self.peek_kind() == &TokenKind::Dot {
            self.at += 1;
            let table = self.name()?;
            if name.text == "temp" {
                return Ok(Name {
                    text: crate::temporary::internal_name(&table.text),
                    position: name.position,
                });
            }
            if crate::attached::is_attached(&name.text) {
                return Ok(Name {
                    text: crate::schemas::written_qualified(
                        &name.text.to_ascii_lowercase(),
                        &table.text,
                    ),
                    position: name.position,
                });
            }
            if name.text != "main" {
                return Err(SqlError::new(
                    SqlState::INVALID_CATALOG_NAME,
                    format!("unknown database {}", name.text),
                )
                .at(name.position));
            }
            return Ok(table);
        }
        if self.oracle() && self.peek_kind() == &TokenKind::Dot {
            self.at += 1;
            let table = self.name()?;
            let own = swap_uniform_case(&name.text) == self.oracle_user();
            if oracle::is_dictionary_name(&table.text) {
                if name.text == "sys" {
                    return Ok(Name {
                        text: crate::schemas::written_qualified("sys", &table.text),
                        position: table.position,
                    });
                }
                if own {
                    return Ok(table);
                }
            }
            let schema = if own {
                self.oracle_user_schema()
            } else {
                name.text.clone()
            };
            return Ok(Name {
                text: crate::schemas::written_qualified(&schema, &table.text),
                position: table.position,
            });
        }
        if self.sqlserver() && self.peek_kind() == &TokenKind::Dot {
            self.at += 1;
            return self.sqlserver_qualified_name(name);
        }
        if self.peek_kind() == &TokenKind::Dot {
            self.at += 1;
            return self.qualified_part(&name);
        }
        if self.sqlserver() {
            return Ok(sqlserver::compatibility_view(name));
        }
        Ok(name)
    }

    fn statement_body(&mut self) -> SqlResult<Statement> {
        if let Some(command) = self.encryption_command()? {
            return Ok(Statement::Encryption(Box::new(command)));
        }
        if let Some(statement) = self.trigger_statement()? {
            return Ok(statement);
        }
        if self.postgresql()
            && let Some(statement) = self.routine_statement()?
        {
            return Ok(statement);
        }
        if self.mysql()
            && let Some(statement) = self.mysql_statement()?
        {
            return Ok(statement);
        }
        if self.sqlite()
            && let Some(statement) = self.sqlite_statement()?
        {
            return Ok(statement);
        }
        if self.oracle()
            && let Some(statement) = self.oracle_statement()?
        {
            return Ok(statement);
        }
        if self.sqlserver()
            && let Some(statement) = self.sqlserver_statement()?
        {
            return Ok(statement);
        }
        if !self.sqlite() && self.peek_kind() == &TokenKind::LeftParen {
            return self.query_or_select_into();
        }
        let TokenKind::Word(word) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        if self.at_two_phase() {
            return self.two_phase();
        }
        match word.as_ref() {
            "refresh" if self.postgresql() && self.is_word_at(1, "materialized") => {
                self.refresh_materialized_view()
            }
            "import"
                if self.postgresql()
                    && self.is_word_at(1, "foreign")
                    && self.is_word_at(2, "schema") =>
            {
                self.import_foreign_schema()
            }
            "create" if self.at_event_trigger() => self.create_event_trigger(),
            "drop" if self.at_event_trigger() => self.drop_event_trigger(),
            "alter" if self.at_event_trigger() => self.alter_event_trigger(),
            "create" if self.at_pg_object() => self.create_pg_object(),
            "drop" if self.postgresql() && self.is_word_at(1, "extension") => self.drop_extension(),
            "alter" if self.postgresql() && self.is_word_at(1, "extension") => {
                self.alter_extension()
            }
            "drop" if self.at_pg_object() => self.drop_pg_object(),
            "security" if self.postgresql() && self.is_word_at(1, "label") => self.security_label(),
            "alter" if self.postgresql() && self.is_word_at(1, "tablespace") => {
                self.alter_tablespace()
            }
            "alter" if self.postgresql() && self.is_word_at(1, "system") => self.alter_system(),
            "alter"
                if self.postgresql()
                    && self.is_word_at(1, "operator")
                    && self.is_word_at(2, "family") =>
            {
                self.alter_operator_family()
            }
            "alter" if self.postgresql() && self.is_word_at(1, "collation") => {
                self.alter_collation()
            }
            "alter" if self.postgresql() && self.at_alter_foreign_data() => {
                self.alter_foreign_data()
            }
            "create" => self.create(),
            "drop" => self.drop(),
            "merge" if self.postgresql() => self.postgresql_merge(),
            "reindex" if self.postgresql() => self.reindex(),
            "insert" => self.insert(),
            "select" | "with" => self.query_or_select_into(),
            "update" => self.update(),
            "delete" => self.delete(),
            "begin" | "start" => self.begin(),
            "commit" | "end" => {
                self.at += 1;
                self.transaction_noise();
                Ok(Statement::Commit)
            }
            "rollback" | "abort" => {
                self.at += 1;
                self.transaction_noise();
                if self.take_word("to") {
                    self.take_word("savepoint");
                    let name = self.name()?;
                    return Ok(Statement::Savepoint(
                        crate::ast::SavepointCommand::RollbackTo(name),
                    ));
                }
                Ok(Statement::Rollback)
            }
            "values" if self.postgresql() || self.mysql() || self.sqlite() => {
                self.query_statement()
            }
            "table" if self.at_table_query_at(0) => self.query_statement(),
            "values" | "table" => Err(self.not_supported("a VALUES or TABLE statement")),
            "set" => self.set(),
            "show" => self.show(),
            "reset" => self.reset(),
            "explain" => self.explain(),
            "alter"
                if self.postgresql()
                    && self.is_word_at(1, "table")
                    && self.alters_row_security() =>
            {
                self.alter_row_security()
            }
            "alter" if self.is_word_at(1, "table") => {
                self.at += 1;
                self.alter_table()
            }
            "alter"
                if self.postgresql()
                    && self.is_word_at(1, "text")
                    && self.is_word_at(2, "search") =>
            {
                self.at += 1;
                self.alter_text_search()
            }
            "alter" if self.postgresql() && self.is_word_at(1, "index") => {
                self.at += 1;
                self.alter_index()
            }
            "alter" if (self.postgresql() || self.mysql()) && self.is_word_at(1, "sequence") => {
                self.at += 1;
                self.alter_sequence()
            }
            "alter" if self.postgresql() && self.is_word_at(1, "publication") => {
                self.at += 1;
                self.alter_publication()
            }
            "alter" if self.postgresql() && self.is_word_at(1, "subscription") => {
                self.at += 1;
                self.alter_subscription()
            }
            "alter" if self.postgresql() && self.is_word_at(1, "schema") => {
                self.at += 1;
                self.alter_schema()
            }
            "alter"
                if self.postgresql()
                    && self.is_word_at(1, "materialized")
                    && self.is_word_at(2, "view") =>
            {
                self.alter_materialized_view()
            }
            "alter" if self.postgresql() && self.is_word_at(1, "view") => {
                self.at += 1;
                self.alter_view()
            }
            "alter" if self.postgresql() && self.is_word_at(1, "type") => {
                self.at += 1;
                self.alter_type()
            }
            "alter" if self.postgresql() && self.is_word_at(1, "domain") => {
                self.at += 1;
                self.alter_domain()
            }
            "alter"
                if self.postgresql()
                    && self.is_word_at(1, "default")
                    && self.is_word_at(2, "privileges") =>
            {
                self.alter_default_privileges()
            }
            "reassign" if self.postgresql() && self.is_word_at(1, "owned") => self.reassign_owned(),
            "drop" if self.postgresql() && self.is_word_at(1, "owned") => self.drop_owned(),
            "grant" if !self.sqlite() => self.grant_or_revoke_privileges(true),
            "deny" if self.sqlserver() => self.sqlserver_deny(),
            "revoke" if !self.sqlite() => self.grant_or_revoke_privileges(false),
            "alter"
                if !self.sqlite() && (self.is_word_at(1, "role") || self.is_word_at(1, "user")) =>
            {
                self.alter_role()
            }
            "alter"
                if self.postgresql()
                    && self.is_word_at(1, "database")
                    && (self.is_word_at(3, "set") || self.is_word_at(3, "reset")) =>
            {
                self.alter_database_setting()
            }
            "comment" if self.postgresql() || self.oracle() => self.comment(),
            "copy" if self.postgresql() || self.oracle() => self.copy(),
            "discard" if self.postgresql() => self.discard(),
            "load" if self.postgresql() => {
                self.at += 1;
                Ok(Statement::Load(self.string_literal()?))
            }
            "deallocate" if self.postgresql() => self.deallocate(),
            "prepare" if self.postgresql() && !self.is_word_at(1, "transaction") => {
                self.prepare_statement()
            }
            "execute" if self.postgresql() => Ok(Statement::Prepared(
                crate::ast::PreparedCommand::Execute(self.execute_prepared()?),
            )),
            "declare" if self.postgresql() => self.declare_cursor(),
            "fetch" | "move" if self.postgresql() => self.fetch_cursor(),
            "close" if self.postgresql() => self.close_cursor(),
            "lock" if self.postgresql() || self.oracle() => self.lock_table(),
            "listen" if self.postgresql() => {
                self.at += 1;
                Ok(Statement::Listen(self.name()?))
            }
            "unlisten" if self.postgresql() => {
                self.at += 1;
                if self.take_operator("*") {
                    return Ok(Statement::Unlisten(None));
                }
                Ok(Statement::Unlisten(Some(self.name()?)))
            }
            "notify" if self.postgresql() => {
                self.at += 1;
                let channel = self.name()?;
                let payload = if self.take(&TokenKind::Comma) {
                    match self.peek_kind() {
                        TokenKind::String(text) => {
                            let text = text.as_ref().to_owned();
                            self.at += 1;
                            Some(text)
                        }
                        _ => return Err(self.unexpected()),
                    }
                } else {
                    None
                };
                Ok(Statement::Notify { channel, payload })
            }
            "analyze" | "analyse" => self.analyze(),
            "vacuum" if self.postgresql() => self.postgresql_vacuum(),
            "savepoint" => {
                self.at += 1;
                let name = self.name()?;
                Ok(Statement::Savepoint(crate::ast::SavepointCommand::Set(
                    name,
                )))
            }
            "release" if !self.sqlserver() => {
                self.at += 1;
                self.take_word("savepoint");
                let name = self.name()?;
                Ok(Statement::Savepoint(crate::ast::SavepointCommand::Release(
                    name,
                )))
            }
            "truncate" if !self.sqlite() => {
                self.at += 1;
                self.take_word("table");
                self.truncate_tables()
            }
            "alter" | "truncate" | "release" | "copy" | "grant" | "revoke" | "prepare"
            | "execute" | "vacuum" | "discard" | "listen" | "notify" | "unlisten"
            | "deallocate" => Err(self.not_supported(&word.to_ascii_uppercase())),
            _ => Err(self.unexpected()),
        }
    }

    fn parameter_name(&mut self) -> SqlResult<String> {
        let mut name = match self.peek_kind() {
            TokenKind::Word(word) => word.as_ref().to_owned(),
            TokenKind::QuotedIdentifier(name) => name.clone(),
            _ => return Err(self.unexpected()),
        };
        self.at += 1;
        while self.take(&TokenKind::Dot) {
            let part = match self.peek_kind() {
                TokenKind::Word(word) => word.as_ref().to_owned(),
                TokenKind::QuotedIdentifier(name) => name.clone(),
                _ => return Err(self.unexpected()),
            };
            self.at += 1;
            name.push('.');
            name.push_str(&part);
        }
        Ok(name)
    }

    /// The value of the parameter `name`. The names of a list such as `search_path` stay quoted
    /// where they need it; a string that is written as such a list already is taken as it is.
    fn setting_value(&mut self, name: &str) -> SqlResult<Option<String>> {
        if self.take_word("default") {
            return Ok(None);
        }
        let of_names = self.postgresql() && crate::settings::is_list_of_names(name);
        let listed = |name: &str| {
            if of_names {
                crate::pg_keywords::quote_ident(name)
            } else {
                name.to_owned()
            }
        };
        let mut parts = Vec::new();
        loop {
            let negative = self.take_operator("-");
            let part = match self.peek_kind() {
                TokenKind::Word(word) => listed(word.as_ref()),
                TokenKind::QuotedIdentifier(name) => listed(name),
                TokenKind::String(text) if text.contains([',', '"']) => text.as_ref().to_owned(),
                TokenKind::String(text) => listed(text.as_ref()),
                TokenKind::Integer(digits) | TokenKind::Decimal(digits) => (*digits).to_owned(),
                _ => return Err(self.unexpected()),
            };
            self.at += 1;
            parts.push(if negative { format!("-{part}") } else { part });
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        Ok(Some(parts.join(", ")))
    }

    fn set(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        let scope = if self.postgresql() && self.take_word("local") {
            SettingScope::Transaction
        } else if self.is_word("local") {
            return Err(self.not_supported("SET LOCAL"));
        } else {
            SettingScope::Session
        };
        let session = scope == SettingScope::Session && self.take_word("session");
        if self.is_word("characteristics") || self.is_word("transaction") {
            return self.set_transaction();
        }
        if self.is_word("role") {
            return self.set_role();
        }
        if self.postgresql() && self.is_word("constraints") {
            return self.set_constraints();
        }
        if session && self.postgresql() && self.is_word("authorization") {
            return self.set_session_authorization();
        }
        if self.is_word("authorization") || self.is_word("constraints") {
            return Err(self.not_supported(&format!(
                "SET {}",
                self.text
                    .get(self.peek().start..self.peek().end)
                    .unwrap_or("")
                    .to_ascii_uppercase()
            )));
        }
        let name = if self.is_word("time") && self.is_word_at(1, "zone") {
            self.at += 2;
            if self.take_word("local") {
                return Ok(Statement::Set {
                    name: "TimeZone".into(),
                    value: None,
                    scope,
                });
            }
            return Ok(Statement::Set {
                name: "TimeZone".into(),
                value: self.setting_value("TimeZone")?,
                scope,
            });
        } else if self.take_word("names") {
            "client_encoding".to_owned()
        } else {
            let name = self.parameter_name()?;
            if !self.take_word("to") && !self.take_operator("=") {
                return Err(self.unexpected());
            }
            name
        };
        let value = self.setting_value(&name)?;
        Ok(Statement::Set { name, value, scope })
    }

    fn set_role(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        let role = match self.peek_kind() {
            TokenKind::String(text) => {
                let text = text.as_ref().to_owned();
                self.at += 1;
                text
            }
            TokenKind::Word(word) if word == "none" => {
                self.at += 1;
                return Ok(Statement::Role(crate::roles::RoleStatement::SetRole {
                    role: None,
                    reset: false,
                }));
            }
            _ => self.name()?.text,
        };
        Ok(Statement::Role(crate::roles::RoleStatement::SetRole {
            role: Some(role),
            reset: false,
        }))
    }

    fn set_session_authorization(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        if self.take_word("default") {
            return Ok(Statement::Ignored {
                tag: "SET",
                notice: None,
            });
        }
        let position = self.position();
        let user = match self.peek_kind() {
            TokenKind::String(text) => {
                let text = text.as_ref().to_owned();
                self.at += 1;
                text
            }
            _ => self.name()?.text,
        };
        self.set_to_the_session_user("SET SESSION AUTHORIZATION", &user, position)
    }

    fn set_to_the_session_user(
        &self,
        statement: &str,
        role: &str,
        position: usize,
    ) -> SqlResult<Statement> {
        let user = self
            .settings
            .and_then(|settings| settings.get("session_authorization").ok());
        if user.is_some_and(|user| user != role) {
            return Err(SqlError::not_supported(format!(
                "{statement} to a role other than the session's user is not supported yet"
            ))
            .at(position));
        }
        Ok(Statement::Ignored {
            tag: "SET",
            notice: None,
        })
    }

    fn set_transaction(&mut self) -> SqlResult<Statement> {
        let characteristics = self.take_word("characteristics");
        if characteristics {
            self.expect_word("as")?;
        }
        self.expect_word("transaction")?;
        if !characteristics && self.postgresql() && self.take_word("snapshot") {
            let TokenKind::String(id) = self.peek_kind() else {
                return Err(self.unexpected());
            };
            let id = id.as_ref().to_owned();
            self.at += 1;
            return Ok(Statement::SetTransaction(TransactionCharacteristics {
                target: CharacteristicsTarget::CurrentTransaction,
                read_only: None,
                isolation: None,
                snapshot: Some(id),
            }));
        }
        let target = if characteristics {
            CharacteristicsTarget::Session
        } else {
            CharacteristicsTarget::CurrentTransaction
        };
        self.transaction_characteristics(target)
            .map(Statement::SetTransaction)
    }

    pub(super) fn transaction_characteristics(
        &mut self,
        target: CharacteristicsTarget,
    ) -> SqlResult<TransactionCharacteristics> {
        let mut read_only = None;
        let mut isolation = None;
        loop {
            if self.take_word("isolation") {
                isolation = Some(self.isolation_level()?);
            } else if self.take_word("read") {
                if self.take_word("only") {
                    read_only = Some(true);
                } else {
                    self.expect_word("write")?;
                    read_only = Some(false);
                }
            } else if self.take_word("not") {
                self.expect_word("deferrable")?;
            } else if self.oracle() && self.take_word("name") {
                if !matches!(self.peek_kind(), TokenKind::String(_)) {
                    return Err(self.unexpected());
                }
                self.at += 1;
            } else if !self.take_word("deferrable") {
                break;
            }
            self.take(&TokenKind::Comma);
        }
        Ok(TransactionCharacteristics {
            target,
            read_only,
            isolation,
            snapshot: None,
        })
    }

    fn analyze(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        if self.peek_kind() == &TokenKind::LeftParen {
            self.skip_parenthesized_options()?;
        }
        self.take_word("verbose");
        if self.mysql() {
            let _ = self.take_word("no_write_to_binlog") || self.take_word("local");
        }
        self.take_word("table");
        let mut tables = Vec::new();
        while matches!(
            self.peek_kind(),
            TokenKind::Word(_) | TokenKind::QuotedIdentifier(_)
        ) && !(self.oracle()
            && ["compute", "estimate", "delete", "validate", "list"]
                .iter()
                .any(|word| self.is_word(word)))
        {
            tables.push(self.table_name()?);
            if self.peek_kind() == &TokenKind::LeftParen {
                self.skip_parenthesized_options()?;
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        if self.oracle() {
            while matches!(self.peek_kind(), TokenKind::Word(_) | TokenKind::Integer(_)) {
                self.at += 1;
            }
        }
        Ok(Statement::Analyze(tables))
    }

    fn skip_parenthesized_options(&mut self) -> SqlResult<()> {
        self.expect(&TokenKind::LeftParen)?;
        let mut depth = 1usize;
        while depth > 0 {
            match self.peek_kind() {
                TokenKind::LeftParen => depth += 1,
                TokenKind::RightParen => depth -= 1,
                TokenKind::End => return Err(self.unexpected()),
                _ => {}
            }
            self.at += 1;
        }
        Ok(())
    }

    fn truncate_tables(&mut self) -> SqlResult<Statement> {
        let mut tables = Vec::new();
        loop {
            let (name, only) = self.only_table_name()?;
            let mut table = TableReference::named(name, None);
            table.only = only;
            tables.push(table);
            if !self.postgresql() || !self.take(&TokenKind::Comma) {
                break;
            }
        }
        let mut restart_identity = !self.postgresql();
        if self.is_word("restart") || self.is_word("continue") {
            restart_identity = self.is_word("restart");
            self.at += 1;
            self.expect_word("identity")?;
        }
        let cascade = self.postgresql() && self.take_word("cascade");
        if !cascade {
            self.take_word("restrict");
        }
        Ok(Statement::Truncate(crate::ast::Truncate {
            tables,
            restart_identity,
            cascade,
        }))
    }

    pub(super) fn only_table_name(&mut self) -> SqlResult<(Name, bool)> {
        let parenthesized = self.peek_kind_at(1) == &TokenKind::LeftParen;
        let only =
            (self.postgresql() || (self.oracle() && parenthesized)) && self.take_word("only");
        if only && self.take(&TokenKind::LeftParen) {
            let name = self.table_name()?;
            self.expect(&TokenKind::RightParen)?;
            return Ok((name, true));
        }
        let name = self.table_name()?;
        if self.postgresql() && !only {
            self.take_operator("*");
        }
        Ok((name, only))
    }

    fn inherited_tables(&mut self) -> SqlResult<Vec<Name>> {
        if !self.postgresql() || !self.take_word("inherits") {
            return Ok(Vec::new());
        }
        self.expect(&TokenKind::LeftParen)?;
        let mut names = Vec::new();
        loop {
            if names.len() >= crate::inheritance::MAX_PARENTS {
                return Err(SqlError::new(
                    SqlState::PROGRAM_LIMIT_EXCEEDED,
                    format!(
                        "a table can inherit from at most {} tables",
                        crate::inheritance::MAX_PARENTS
                    ),
                )
                .at(self.position()));
            }
            names.push(self.table_name()?);
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        Ok(names)
    }

    fn lock_table(&mut self) -> SqlResult<Statement> {
        self.expect_word("lock")?;
        self.take_word("table");
        loop {
            self.only_table_name()?;
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        if self.take_word("in") {
            while !self.take_word("mode") {
                if self.at_end() || !matches!(self.peek_kind(), TokenKind::Word(_)) {
                    return Err(self.unexpected());
                }
                self.at += 1;
            }
        }
        self.take_word("nowait");
        Ok(Statement::Ignored {
            tag: "LOCK TABLE",
            notice: None,
        })
    }

    fn isolation_level(&mut self) -> SqlResult<String> {
        self.expect_word("level")?;
        if self.take_word("serializable") {
            return Ok("serializable".to_owned());
        }
        if self.take_word("repeatable") {
            self.expect_word("read")?;
            return Ok("repeatable read".to_owned());
        }
        if self.take_word("read") {
            if self.take_word("committed") {
                return Ok("read committed".to_owned());
            }
            if self.take_word("uncommitted") {
                return Ok("read uncommitted".to_owned());
            }
        }
        Err(self.unexpected())
    }

    fn show(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        if self.take_word("all") {
            return Ok(Statement::Show { name: None });
        }
        let name = if self.is_word("time") && self.is_word_at(1, "zone") {
            self.at += 2;
            "TimeZone".to_owned()
        } else if self.is_word("transaction") && self.is_word_at(1, "isolation") {
            self.at += 2;
            self.expect_word("level")?;
            "transaction_isolation".to_owned()
        } else if self.is_word("session") && self.is_word_at(1, "authorization") {
            self.at += 2;
            "session_authorization".to_owned()
        } else {
            self.parameter_name()?
        };
        Ok(Statement::Show { name: Some(name) })
    }

    fn discard(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        let target = if self.take_word("all") {
            DiscardTarget::All
        } else if self.take_word("plans") {
            DiscardTarget::Plans
        } else if self.take_word("sequences") {
            DiscardTarget::Sequences
        } else if self.take_word("temp") || self.take_word("temporary") {
            DiscardTarget::Temporary
        } else {
            return Err(self.unexpected());
        };
        Ok(Statement::Discard(target))
    }

    fn deallocate(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        self.take_word("prepare");
        let name = if self.take_word("all") {
            None
        } else {
            Some(self.name()?.text)
        };
        Ok(Statement::Discard(DiscardTarget::PreparedStatement(name)))
    }

    fn reset(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        if self.take_word("all") {
            return Ok(Statement::Reset { name: None });
        }
        let session_authorization = self.is_word("session") && self.is_word_at(1, "authorization");
        if session_authorization {
            self.at += 2;
        }
        if session_authorization {
            return Ok(Statement::Ignored {
                tag: "RESET",
                notice: None,
            });
        }
        if self.take_word("role") {
            return Ok(Statement::Role(crate::roles::RoleStatement::SetRole {
                role: None,
                reset: true,
            }));
        }
        let name = if self.is_word("time") && self.is_word_at(1, "zone") {
            self.at += 2;
            "TimeZone".to_owned()
        } else {
            self.parameter_name()?
        };
        Ok(Statement::Reset { name: Some(name) })
    }

    fn parameter(&mut self, digits: &str, position: usize) -> SqlResult<Expr> {
        self.at += 1;
        let missing = || {
            SqlError::new(
                SqlState::UNDEFINED_PARAMETER,
                format!("there is no parameter ${digits}"),
            )
            .at(position)
        };
        let number = parameter_number(digits).ok_or_else(missing)?;
        let (declared_type, value) = match self.parameters {
            Parameters::Absent | Parameters::Named(_) => return Err(missing()),
            Parameters::Values(values) => {
                let parameter = values.get(number - 1).ok_or_else(missing)?;
                (parameter.declared_type, parameter.value.clone())
            }
            Parameters::Types(types) => (types.get(number - 1).copied().flatten(), None),
        };
        let literal = Expr {
            kind: ExprKind::Literal(match value {
                Some(text) => Literal::String(text),
                None => Literal::Null,
            }),
            position,
        };
        Ok(match (declared_type, literal.kind) {
            (Some(SqlType::Bytea), ExprKind::Literal(Literal::String(text))) => Expr {
                kind: ExprKind::Constant {
                    value: Value::Bytea(
                        crate::bytea::parse(&text).map_err(|error| error.at(position))?,
                    ),
                    sql_type: Some(SqlType::Bytea),
                },
                position,
            },
            (Some(sql_type), kind) => Expr {
                kind: ExprKind::Cast {
                    expr: Box::new(Expr { kind, position }),
                    sql_type,
                },
                position,
            },
            (None, kind) => Expr { kind, position },
        })
    }

    fn session_value(&mut self, name: &'static str, position: usize) -> SqlResult<Expr> {
        let defaults;
        let settings = match self.settings {
            Some(settings) => settings,
            None => {
                defaults = Settings::default();
                &defaults
            }
        };
        let value = match name {
            "version" => format!(
                "PostgreSQL {} compatible (EggDB {})",
                crate::settings::POSTGRESQL_COMPATIBLE_VERSION,
                env!("CARGO_PKG_VERSION")
            ),
            "current_database" | "current_catalog" => settings.database.clone(),
            "current_schema" => "public".to_owned(),
            "current_user" => settings.current_user(),
            _ => settings.get("session_authorization")?,
        };
        Ok(Expr {
            kind: ExprKind::SessionValue { name, value },
            position,
        })
    }

    fn set_config_argument(&mut self) -> SqlResult<Option<String>> {
        let refused = |parser: &Self| {
            parser.not_supported("set_config with arguments other than constants and parameters")
        };
        let value = match self.peek_kind() {
            TokenKind::String(text) => Some(text.as_ref().to_owned()),
            TokenKind::Parameter(digits) if !self.mysql() && !self.sqlite() => {
                let number = parameter_number(digits).ok_or_else(|| refused(self))?;
                match self.parameters {
                    Parameters::Values(values) => Some(
                        values
                            .get(number - 1)
                            .and_then(|parameter| parameter.value.clone())
                            .ok_or_else(|| refused(self))?,
                    ),
                    Parameters::Types(_) => None,
                    Parameters::Absent | Parameters::Named(_) => return Err(refused(self)),
                }
            }
            _ => return Err(refused(self)),
        };
        self.at += 1;
        Ok(value)
    }

    fn set_config(&mut self, position: usize) -> SqlResult<Expr> {
        let setting = self.set_config_argument()?;
        self.expect(&TokenKind::Comma)?;
        let value = self.set_config_argument()?;
        self.expect(&TokenKind::Comma)?;
        let local = match self.peek_kind() {
            TokenKind::Word(word) if word == "true" => true,
            TokenKind::Word(word) if word == "false" => false,
            _ => {
                return Err(self.not_supported(
                    "set_config with arguments other than constants and parameters",
                ));
            }
        };
        self.at += 1;
        self.expect(&TokenKind::RightParen)?;
        if let (Some(setting), Some(value)) = (setting, &value) {
            self.setting_changes.push(crate::settings::SettingChange {
                name: setting,
                value: Some(value.clone()),
                scope: if local {
                    SettingScope::Transaction
                } else {
                    SettingScope::Session
                },
            });
        }
        Ok(Expr {
            kind: ExprKind::SessionValue {
                name: "set_config",
                value: value.unwrap_or_default(),
            },
            position,
        })
    }

    pub(super) fn setting_value_now(
        &self,
        setting: &str,
        missing_ok: bool,
    ) -> SqlResult<Option<String>> {
        let wanted = Settings::name_of(setting);
        if let Some(change) = self
            .setting_changes
            .iter()
            .rev()
            .find(|change| Settings::name_of(&change.name) == wanted)
        {
            return Ok(change.value.clone());
        }
        let defaults;
        let settings = match self.settings {
            Some(settings) => settings,
            None => {
                defaults = Settings::default();
                &defaults
            }
        };
        match settings.get(setting) {
            Ok(value) => Ok(Some(value)),
            Err(_) if missing_ok || setting.contains('.') => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn session_function(&mut self, name: &Name) -> SqlResult<Option<Expr>> {
        let known: &'static str = match name.text.as_str() {
            "version" => "version",
            "current_database" => "current_database",
            "current_schema" => "current_schema",
            "current_user" => "current_user",
            "session_user" => "session_user",
            "current_setting" => "current_setting",
            "current_schemas" if self.postgresql() => "current_schemas",
            "set_config" if self.postgresql() => "set_config",
            "pg_client_encoding" if self.postgresql() => "pg_client_encoding",
            _ => return Ok(None),
        };
        self.expect(&TokenKind::LeftParen)?;
        if known == "current_schemas" {
            let implicit = match self.peek_kind() {
                TokenKind::Word(word) if word == "true" => "true",
                TokenKind::Word(word) if word == "false" => "false",
                _ => {
                    return Err(self.not_supported(
                        "current_schemas with an argument other than true or false",
                    ));
                }
            };
            self.at += 1;
            self.expect(&TokenKind::RightParen)?;
            return Ok(Some(Expr {
                kind: ExprKind::SessionValue {
                    name: "current_schemas",
                    value: implicit.to_owned(),
                },
                position: name.position,
            }));
        }
        if known == "pg_client_encoding" {
            self.expect(&TokenKind::RightParen)?;
            let value = self
                .setting_value_now("client_encoding", false)?
                .unwrap_or_default();
            return Ok(Some(Expr {
                kind: ExprKind::SessionValue {
                    name: "pg_client_encoding",
                    value,
                },
                position: name.position,
            }));
        }
        if known == "set_config" {
            return self.set_config(name.position).map(Some);
        }
        if known == "current_setting" {
            let TokenKind::String(setting) = self.peek_kind() else {
                return Err(
                    self.not_supported("current_setting with an argument other than a constant")
                );
            };
            self.at += 1;
            let missing_ok = if self.take(&TokenKind::Comma) {
                if self.take_word("true") {
                    true
                } else if self.take_word("false") {
                    false
                } else {
                    return Err(self.not_supported(
                        "current_setting with a missing_ok other than true or false",
                    ));
                }
            } else {
                false
            };
            self.expect(&TokenKind::RightParen)?;
            let setting = setting.as_ref().to_owned();
            let parsed = self.setting_value_now(&setting, missing_ok)?;
            return Ok(Some(Expr {
                kind: ExprKind::CurrentSetting {
                    name: setting,
                    missing_ok,
                    parsed,
                },
                position: name.position,
            }));
        }
        self.expect(&TokenKind::RightParen)?;
        self.session_value(known, name.position).map(Some)
    }

    fn transaction_noise(&mut self) {
        let _ = self.take_word("work") || self.take_word("transaction");
    }

    fn begin(&mut self) -> SqlResult<Statement> {
        let start = self.is_word("start");
        self.at += 1;
        if start {
            self.expect_word("transaction")?;
        } else {
            self.transaction_noise();
        }
        let mut read_only = None;
        let mut isolation = None;
        loop {
            if self.take_word("read") {
                if self.take_word("only") {
                    read_only = Some(true);
                } else {
                    self.expect_word("write")?;
                    read_only = Some(false);
                }
            } else if self.take_word("isolation") {
                isolation = Some(self.isolation_level()?);
            } else if self.mysql() && self.take_word("with") {
                self.expect_word("consistent")?;
                self.expect_word("snapshot")?;
            } else if self.postgresql() && self.take_word("deferrable") {
            } else if self.postgresql() && self.is_word("not") && self.is_word_at(1, "deferrable") {
                self.at += 2;
            } else if self.is_word("deferrable") || self.is_word("not") {
                return Err(self.not_supported("DEFERRABLE"));
            } else {
                break;
            }
            self.take(&TokenKind::Comma);
        }
        Ok(Statement::Begin {
            read_only,
            isolation,
        })
    }

    fn create(&mut self) -> SqlResult<Statement> {
        let statement_start = self.peek().start;
        self.at += 1;
        if self.sqlite() && self.is_word("virtual") && self.is_word_at(1, "table") {
            return self.create_virtual_table(statement_start);
        }
        if self.postgresql() && self.is_word("materialized") && self.is_word_at(1, "view") {
            return self.create_materialized_view();
        }
        if !self.sqlite() && self.at_role_definition() {
            return self.create_role();
        }
        if self.at_database_definition() {
            return self.create_database();
        }
        if self.postgresql() && self.is_word("policy") {
            return self.create_policy();
        }
        if self.postgresql() && self.is_word("statistics") {
            return self.create_statistics();
        }
        if self.postgresql() && self.is_word("publication") {
            return self.create_publication();
        }
        if self.postgresql() && self.is_word("subscription") {
            return self.create_subscription();
        }
        if self.postgresql() && self.at_text_search_object() {
            return self.create_text_search();
        }
        if self.postgresql() && self.at_foreign_data_definition() {
            return self.create_foreign_data();
        }
        if self.sqlserver()
            && let Some(refused) = self.sqlserver_special_index()
        {
            return Err(refused);
        }
        if self.at_index_definition() {
            return self.create_index();
        }
        if (self.postgresql() || self.sqlserver()) && self.is_word("schema") {
            return self.create_schema();
        }
        if self.postgresql() && self.is_word("extension") {
            return self.create_extension();
        }
        if self.is_word("or") && self.sqlite() {
            return Err(self.unexpected());
        }
        if self.mysql()
            && self.is_word("or")
            && self.is_word_at(1, "replace")
            && self.is_word_at(2, "sequence")
        {
            self.at += 2;
            let position = self.position();
            let mut statement = self.create_sequence()?;
            if let Statement::CreateSequence(create) = &mut statement {
                if create.if_not_exists {
                    return Err(SqlError::new(
                        SqlState::SYNTAX_ERROR,
                        "OR REPLACE and IF NOT EXISTS cannot be used together",
                    )
                    .at(position));
                }
                create.or_replace = true;
            }
            return Ok(statement);
        }
        if self.is_word("or") && self.is_word_at(1, "replace") {
            self.at += 2;
            return self.create_view(true);
        }
        if self.is_word("view")
            || (self.mysql()
                && (self.is_word("algorithm") || self.is_word("definer") || self.is_word("sql")))
            || (self.oracle()
                && (self.is_word("force")
                    || (self.is_word("no") && self.is_word_at(1, "force"))
                    || self.is_word("editioning")
                    || self.is_word("editionable")
                    || self.is_word("noneditionable")))
            || ((self.is_word("temp") || self.is_word("temporary") || self.is_word("recursive"))
                && self.is_word_at(1, "view"))
            || ((self.is_word("temp") || self.is_word("temporary"))
                && self.is_word_at(1, "recursive")
                && self.is_word_at(2, "view"))
        {
            return self.create_view(false);
        }
        if (self.postgresql() || self.mysql()) && self.is_word("sequence") {
            return self.create_sequence();
        }
        if self.postgresql() && self.is_word("type") {
            return self.create_type();
        }
        if self.postgresql() && self.is_word("domain") {
            return self.create_domain();
        }
        let unlogged = self.postgresql() && self.is_word("unlogged") && self.is_word_at(1, "table");
        if unlogged {
            self.at += 1;
        }
        if self.postgresql()
            && (self.is_word("local") || self.is_word("global"))
            && (self.is_word_at(1, "temp") || self.is_word_at(1, "temporary"))
        {
            self.at += 1;
        }
        let mut temporary = None;
        if (self.postgresql() || self.sqlite() || self.mysql())
            && (self.is_word("temp") || self.is_word("temporary"))
            && self.is_word_at(1, "table")
        {
            self.at += 1;
            temporary = Some(crate::ast::OnCommit::PreserveRows);
        }
        if self.oracle() && self.is_word("global") && self.is_word_at(1, "temporary") {
            return Err(self.not_supported("CREATE GLOBAL TEMPORARY TABLE"));
        }
        if self.is_word("temp") || self.is_word("temporary") || self.is_word("unlogged") {
            return Err(self.not_supported("CREATE TEMPORARY or UNLOGGED TABLE"));
        }
        if !self.take_word("table") {
            if matches!(self.peek_kind(), TokenKind::Word(_)) {
                let TokenKind::Word(word) = self.peek_kind() else {
                    return Err(self.unexpected());
                };
                if matches!(
                    word.as_ref(),
                    "unique"
                        | "bitmap"
                        | "fulltext"
                        | "spatial"
                        | "sequence"
                        | "schema"
                        | "domain"
                        | "function"
                        | "type"
                        | "trigger"
                        | "database"
                        | "extension"
                        | "or"
                        | "materialized"
                ) {
                    return Err(
                        self.not_supported(&format!("CREATE {}", word.to_ascii_uppercase()))
                    );
                }
            }
            return Err(self.unexpected());
        }
        let if_not_exists = if self.take_word("if") {
            self.expect_word("not")?;
            self.expect_word("exists")?;
            true
        } else {
            false
        };
        let name = self.table_name()?;
        let name_start = self.previous_start();
        if self.postgresql() && self.is_word("partition") && self.is_word_at(1, "of") {
            return self.create_partition_of(name, temporary, if_not_exists, unlogged);
        }
        if self.at_create_table_like() {
            return self.create_table_like(name, temporary.is_some(), if_not_exists);
        }
        if self.at_create_table_as() {
            let mut statement =
                self.create_table_as(name, temporary.is_some(), if_not_exists, None)?;
            if let Statement::CreateTableAs(create) = &mut statement {
                create.unlogged = unlogged;
            }
            return Ok(statement);
        }
        let of_type = if self.postgresql() && self.take_word("of") {
            let (type_oid, attributes) = self.composite_type()?;
            self.typed_columns = Some(TypedColumns::OfType(attributes));
            Some(type_oid)
        } else {
            None
        };
        let has_list = of_type.is_none() || self.peek_kind() == &TokenKind::LeftParen;
        if has_list {
            self.expect(&TokenKind::LeftParen)?;
        }
        let mut likes = Vec::new();
        let mut columns = Vec::new();
        let mut primary_key = None;
        let mut primary_key_name = None;
        let mut indexes = Vec::new();
        let mut constraints = Vec::new();
        let mut integer_columns = Vec::new();
        let no_columns =
            !has_list || (self.postgresql() && matches!(self.peek_kind(), TokenKind::RightParen));
        while !no_columns {
            if self.is_word("primary") || self.is_word("constraint") {
                let position = self.position();
                let constraint = if self.take_word("constraint") {
                    if self.mysql()
                        && (self.is_word("primary")
                            || self.at_table_constraint()
                            || self.is_word("unique"))
                    {
                        None
                    } else {
                        Some(self.name()?)
                    }
                } else {
                    None
                };
                if self.is_word("unique") {
                    indexes.push(self.unique_constraint(constraint, position)?);
                    self.oracle_enabled_constraint()?;
                } else if self.take_word("primary") {
                    self.expect_word("key")?;
                    let periods_apart = self.columns_without_overlaps()?;
                    let without_overlaps = periods_apart.is_some();
                    let key = if let Some(columns) = periods_apart {
                        columns
                    } else if self.sqlserver() {
                        self.sqlserver_key_columns()?
                    } else {
                        self.name_list()?
                    };
                    if primary_key.is_some() {
                        return Err(multiple_primary_keys(&name, position));
                    }
                    match self.written_primary_key(constraint, key, without_overlaps, position)? {
                        WrittenPrimaryKey::OfTheRows(name, key) => {
                            primary_key = Some((key, position));
                            primary_key_name = name;
                        }
                        WrittenPrimaryKey::InAnIndex(index) => indexes.push(index),
                    }
                    if self.sqlite() {
                        self.sqlite_conflict_clause()?;
                    }
                    self.oracle_enabled_constraint()?;
                } else if self.at_table_constraint() {
                    constraints.push(self.table_constraint_body(constraint, position)?);
                } else if self.postgresql() && self.is_word("exclude") {
                    indexes.push(self.exclusion_constraint(constraint, position)?);
                } else {
                    return Err(self.table_constraint_not_supported());
                }
            } else if self.at_table_constraint() {
                let position = self.position();
                constraints.push(self.table_constraint_body(None, position)?);
            } else if self.is_word("unique") {
                let position = self.position();
                indexes.push(self.unique_constraint(None, position)?);
                self.oracle_enabled_constraint()?;
            } else if self.mysql()
                && let Some(index) = self.mysql_index_entry()?
            {
                indexes.push(index);
            } else if self.postgresql() && of_type.is_none() && self.take_word("like") {
                likes.push(self.table_like(columns.len())?);
            } else if self.at_exclusion_constraint() {
                let position = self.position();
                indexes.push(self.exclusion_constraint(None, position)?);
            } else if self.is_word("exclude") || self.is_word("like") {
                return Err(self.table_constraint_not_supported());
            } else if (self.sqlserver() || self.mysql()) && self.system_time_period()? {
            } else if self.sqlserver()
                && let Some(refused) = self.sqlserver_table_element_refused()
            {
                return Err(refused);
            } else if self.sqlite() {
                let (column, exact_integer) = self.sqlite_column_definition()?;
                integer_columns.push(exact_integer);
                columns.push(column);
            } else {
                columns.push(self.column_definition()?);
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        if has_list {
            self.expect(&TokenKind::RightParen)?;
        }
        indexes.extend(deferrable_column_keys(&mut columns));
        if let Some(TypedColumns::OfType(attributes)) = self.typed_columns.take() {
            columns = typed_table_columns(attributes, columns, name.position)?;
        }
        let comment = if self.mysql() {
            let comment = self.mysql_table_options()?;
            if self.mysql_with_system_versioning() {
                self.mysql_table_options()?.or(comment)
            } else {
                comment
            }
        } else {
            None
        };
        if self.mysql() && self.at_mysql_table_query() {
            let declared = CreateTable {
                system_versioning: None,
                of_type: None,
                likes: Vec::new(),
                unlogged: false,
                rowversion_column: None,
                lsm_storage: false,
                name: name.clone(),
                temporary,
                if_not_exists,
                columns,
                primary_key,
                primary_key_name,
                indexes,
                constraints,
                comment,
                partition_by: None,
                inherits: Vec::new(),
                partition_of: None,
                sqlite_text: None,
            };
            return self.create_table_as(name, temporary.is_some(), if_not_exists, Some(declared));
        }
        if self.sqlite() {
            self.sqlite_table_finish(&name, &mut columns, &primary_key, &integer_columns)?;
        }
        let partition_scheme = if self.sqlserver() {
            self.sqlserver_table_tail()?
        } else {
            None
        };
        if self.oracle() {
            self.skip_table_physical_properties()?;
        }
        let inherits = self.inherited_tables()?;
        if let Some(action) = self.on_commit_clause(temporary.is_some())? {
            temporary = Some(action);
        }
        if self.sqlserver() && crate::temporary::is_sqlserver_temporary(&name.text) {
            temporary = Some(crate::ast::OnCommit::PreserveRows);
        }
        let partition_by = if self.is_word("partition") && self.is_word_at(1, "by") {
            Some(self.partition_by()?)
        } else {
            partition_scheme.map(|(scheme, column)| crate::ast::PartitionBy {
                strategy: crate::ast::PartitionStrategy::Range,
                key: vec![crate::ast::PartitionKeyPart::Column(column)],
                partitions: Vec::new(),
                hash_partitions: None,
                mysql_integer_key: false,
                subpartition_by: None,
                row_movement: None,
                interval: None,
                position: scheme.position,
                scheme: Some(scheme),
            })
        };
        let mut lsm_storage = false;
        if self.postgresql() {
            self.table_access_method()?;
            lsm_storage = self.storage_parameters()?;
            if let Some(action) = self.on_commit_clause(temporary.is_some())? {
                temporary = Some(action);
            }
            self.table_space()?;
        }
        if self.is_word("partition") || self.is_word("with") {
            return Err(self.not_supported("table options"));
        }
        Ok(Statement::CreateTable(CreateTable {
            system_versioning: self.take_system_versioning()?,
            rowversion_column: self.rowversion_column.take(),
            lsm_storage,
            name,
            temporary,
            if_not_exists,
            columns,
            primary_key,
            primary_key_name,
            indexes,
            constraints,
            comment,
            partition_by,
            inherits,
            of_type,
            likes,
            unlogged,
            partition_of: None,
            sqlite_text: self.sqlite().then(|| {
                format!(
                    "CREATE TABLE {}",
                    self.slice(name_start, self.previous_end())
                )
            }),
        }))
    }

    fn oracle_enabled_constraint(&mut self) -> SqlResult<()> {
        if self.oracle() && !self.oracle_constraint_states()? {
            return Err(self.not_supported("disabled constraints"));
        }
        Ok(())
    }

    fn at_exclusion_constraint(&self) -> bool {
        self.postgresql()
            && self.is_word("exclude")
            && (self.is_word_at(1, "using") || self.peek_kind_at(1) == &TokenKind::LeftParen)
    }

    /// What follows the columns of a table's `PRIMARY KEY`, and where that puts the key.
    fn written_primary_key(
        &mut self,
        name: Option<Name>,
        columns: Vec<Name>,
        without_overlaps: bool,
        position: usize,
    ) -> SqlResult<WrittenPrimaryKey> {
        let mut spec = crate::ast::ConstraintSpec {
            name,
            kind: crate::ast::ConstraintKind::PrimaryKey(Vec::new()),
            position,
            column: None,
            using_index: None,
            not_valid: false,
            no_inherit: false,
            not_enforced: false,
            without_overlaps,
            nulls_not_distinct: false,
            included: self.included_columns(IndexMethod::BTree)?,
            deferral: self.key_deferral("PRIMARY KEY")?,
        };
        if !spec.is_indexed_primary_key() {
            return Ok(WrittenPrimaryKey::OfTheRows(spec.name, columns));
        }
        spec.kind = crate::ast::ConstraintKind::PrimaryKey(columns);
        spec.key_index()
            .map(WrittenPrimaryKey::InAnIndex)
            .ok_or_else(|| self.unexpected())
    }

    fn table_constraint_not_supported(&self) -> SqlError {
        self.not_supported(
            "a table constraint other than PRIMARY KEY, UNIQUE, CHECK and FOREIGN KEY",
        )
    }

    pub(super) fn nulls_distinctness(&mut self) -> SqlResult<bool> {
        if !self.postgresql()
            || !self.is_word("nulls")
            || !(self.is_word_at(1, "not") || self.is_word_at(1, "distinct"))
        {
            return Ok(false);
        }
        self.at += 1;
        let not_distinct = self.take_word("not");
        self.expect_word("distinct")?;
        Ok(not_distinct)
    }

    fn unique_constraint(
        &mut self,
        constraint: Option<Name>,
        position: usize,
    ) -> SqlResult<IndexSpec> {
        self.expect_word("unique")?;
        let mut name = constraint;
        if self.mysql() {
            let _ = self.take_word("key") || self.take_word("index");
            if self.peek_kind() != &TokenKind::LeftParen && !self.is_word("using") {
                name = Some(self.name()?);
            }
            if self.is_word("using") {
                self.at += 1;
                self.label()?;
            }
        }
        let nulls_not_distinct = self.nulls_distinctness()?;
        let periods_apart = self.columns_without_overlaps()?;
        let without_overlaps = periods_apart.is_some();
        let (columns, sort_options) = if let Some(columns) = periods_apart {
            (columns, SortOptions::default())
        } else if self.sqlserver() {
            (self.sqlserver_key_columns()?, SortOptions::default())
        } else {
            let listed = self.ordered_index_column_list(true)?;
            let sort_options = if self.mysql() {
                listed.sort_options
            } else {
                SortOptions::default()
            };
            (listed.names, sort_options)
        };
        if self.sqlite() {
            self.sqlite_conflict_clause()?;
        }
        let included = self.included_columns(IndexMethod::BTree)?;
        let deferral = self.key_deferral("UNIQUE")?;
        let mut index = IndexSpec {
            name,
            unique: true,
            nulls_not_distinct,
            collations: Vec::new(),
            operator_classes: Vec::new(),
            columns,
            position,
            method: IndexMethod::BTree,
            sort_options,
            computed: crate::index_expressions::ComputedSpec {
                included,
                deferral,
                ..Default::default()
            },
        };
        if without_overlaps {
            index.keep_periods_apart();
        }
        Ok(index)
    }

    fn name_list(&mut self) -> SqlResult<Vec<Name>> {
        self.expect(&TokenKind::LeftParen)?;
        let mut names = vec![self.name()?];
        while self.take(&TokenKind::Comma) {
            names.push(self.name()?);
        }
        self.expect(&TokenKind::RightParen)?;
        Ok(names)
    }

    fn column_definition(&mut self) -> SqlResult<ColumnDefinition> {
        let name = self.name()?;
        let untyped =
            (self.sqlserver() && self.is_word("as")) || (self.oracle() && self.starts_generation());
        let given_type = self.given_column_type(&name)?;
        if given_type.is_some() && self.take_word("with") {
            self.expect_word("options")?;
        }
        let serial = if given_type.is_some() {
            None
        } else {
            self.serial_type()
        };
        if self.sqlserver()
            && serial.is_none()
            && !untyped
            && (self.is_word("rowversion") || self.is_word("timestamp"))
        {
            self.rowversion_column = Some(name.text.clone());
        }
        let sql_type = match serial {
            Some(sql_type) => sql_type,
            None if untyped => SqlType::Text,
            None => match given_type {
                Some(sql_type) => sql_type,
                None => self.sql_type()?,
            },
        };
        let implicit_check = if serial.is_none() && !untyped {
            self.mysql_column_check.take()
        } else {
            None
        };
        let vector_dimensions = self.vector_dimensions.take();
        let bit_length = self.bit_length.take();
        let geometry_typmod = self.geometry_typmod.take();
        let mut column = ColumnDefinition {
            name,
            sql_type,
            not_null: serial.is_some(),
            primary_key: false,
            default: None,
            default_dialect: Dialect::PostgreSql,
            auto_increment: serial.is_some(),
            serial: serial.is_some(),
            identity_seed: None,
            generated_always: false,
            identity_on_null: false,
            sequence_identity: None,
            on_update_current_timestamp: false,
            unique: None,
            unique_nulls_not_distinct: false,
            constraints: Vec::new(),
            comment: None,
            generated: None,
            encrypted: None,
        };
        if let Some(check) = implicit_check {
            column.constraints.push(check.constraint(&column.name));
        }
        if let Some(dimensions) = vector_dimensions {
            column
                .constraints
                .push(crate::vector_type::dimensions_check(
                    &column.name,
                    dimensions,
                ));
        }
        if let Some(length) = bit_length
            && crate::bit_strings::is_bit_type(column.sql_type)
        {
            column
                .constraints
                .push(crate::bit_strings::length_check(&column.name, length));
        }
        if let Some((subtype, srid)) = geometry_typmod
            && let Some(check) = crate::geometry_type::typmod_check(&column.name, &subtype, srid)?
        {
            column.constraints.push(check);
        }
        if untyped && self.sqlserver() {
            self.sqlserver_computed_column(&mut column)?;
        }
        loop {
            if self.mysql() && self.generated_row_period_column() {
                continue;
            }
            if (self.mysql() || self.oracle()) && self.starts_generation() {
                self.generation_clause(&mut column, !untyped)?;
                continue;
            }
            if self.mysql() && self.mysql_column_option(&mut column)? {
                continue;
            }
            if self.sqlserver() && self.sqlserver_column_option()? {
                continue;
            }
            if self.oracle() && (self.take_word("visible") || self.take_word("invisible")) {
                continue;
            }
            if self.oracle() && self.take_word("encrypt") {
                column.encrypted = Some(self.oracle_column_encryption()?);
                continue;
            }
            let constraint = if self.take_word("constraint") {
                Some(self.name()?)
            } else {
                None
            };
            if self.column_constraint(&mut column, constraint.clone())? {
            } else if self.take_word("unique") {
                let nulls_not_distinct = self.nulls_distinctness()?;
                let deferral = self.key_deferral("UNIQUE")?;
                if deferral.is_deferrable() {
                    let kind = crate::ast::ConstraintKind::Unique(vec![column.name.clone()]);
                    let mut key = deferrable_key_of(&column, constraint, kind, deferral);
                    key.nulls_not_distinct = nulls_not_distinct;
                    column.constraints.push(key);
                    continue;
                }
                column.unique_nulls_not_distinct = nulls_not_distinct;
                column.unique = Some(constraint);
                if self.sqlserver() {
                    self.skip_clustering();
                    self.skip_key_options()?;
                }
                self.oracle_enabled_constraint()?;
            } else if self.take_word("not") {
                self.expect_word("null")?;
                let states = self
                    .oracle()
                    .then(|| self.oracle_constraint_state_list())
                    .transpose()?;
                column.not_null = states.is_none_or(|states| states.enabled);
                let no_inherit =
                    self.postgresql() && self.is_word("no") && self.is_word_at(1, "inherit");
                if no_inherit {
                    self.at += 2;
                }
                let given = constraint.filter(|_| self.postgresql() || self.oracle());
                if column.not_null && (given.is_some() || no_inherit) {
                    let on = column.name.clone();
                    column.constraints.push(crate::ast::ConstraintSpec {
                        name: given,
                        ..crate::not_null_constraints::named("", on, no_inherit)
                    });
                }
            } else if self.take_word("null") {
                column.not_null = false;
                if self.oracle() {
                    self.oracle_constraint_states()?;
                }
            } else if self.take_word("primary") {
                self.expect_word("key")?;
                let deferral = self.key_deferral("PRIMARY KEY")?;
                if deferral.is_deferrable() {
                    let kind = crate::ast::ConstraintKind::PrimaryKey(vec![column.name.clone()]);
                    let key = deferrable_key_of(&column, constraint, kind, deferral);
                    column.constraints.push(key);
                    continue;
                }
                column.primary_key = true;
                if self.sqlserver() {
                    self.skip_clustering();
                    self.skip_key_options()?;
                }
                self.oracle_enabled_constraint()?;
            } else if self.oracle() && self.take_word("collate") {
                self.oracle_collation()?;
            } else if self.is_word("default") {
                if column.generated.is_some() {
                    return Err(generated::both_default_and_generation(&column.name.text)
                        .at(self.position()));
                }
                self.at += 1;
                let start = self.position();
                let expr = self.binary_operand()?;
                let end = self.tokens[self.at.saturating_sub(1)].end;
                let written = self.text.get(start..end).unwrap_or("");
                let (source, dialect) = if self.sqlserver() {
                    sqlserver::kept_default(&expr, written, column.sql_type)
                        .map_err(|error| error.at(start))?
                } else {
                    (written.to_owned(), Dialect::PostgreSql)
                };
                let (expr, source, dialect) = crate::foreign_expressions::unwrapped(&expr)?
                    .unwrap_or((expr, source, dialect));
                column.default = Some((expr, source));
                column.default_dialect = dialect;
            } else if self.oracle() && self.is_word("generated") {
                self.oracle_identity(&mut column)?;
            } else if self.sqlserver() && self.is_word("identity") {
                self.sqlserver_identity(&mut column)?;
            } else if self.postgresql() && self.is_word("generated") {
                self.postgresql_identity(&mut column)?;
            } else if ["generated", "collate"]
                .iter()
                .any(|word| self.is_word(word))
            {
                return Err(self.not_supported(
                    "a column constraint other than PRIMARY KEY, UNIQUE, NOT NULL, DEFAULT, CHECK and REFERENCES",
                ));
            } else {
                return Ok(column);
            }
        }
    }

    fn given_column_type(&self, name: &Name) -> SqlResult<Option<SqlType>> {
        match &self.typed_columns {
            None => Ok(None),
            Some(TypedColumns::OfParent) => Ok(Some(SqlType::Text)),
            Some(TypedColumns::OfType(attributes)) => attributes
                .iter()
                .find(|attribute| attribute.name == name.text)
                .map(|attribute| Some(attribute.sql_type))
                .ok_or_else(|| {
                    SqlError::new(
                        SqlState::UNDEFINED_COLUMN,
                        format!("column \"{}\" does not exist", name.text),
                    )
                    .at(name.position)
                }),
        }
    }

    fn postgresql(&self) -> bool {
        self.dialect == Dialect::PostgreSql
    }

    fn typed_literal_allowed(&self, word: &str) -> bool {
        match word {
            "numeric" | "decimal" | "timestamptz" | "json" | "jsonb" | "timetz" | "interval"
            | "bytea" | "uuid" | "bpchar" | "char" | "character" => self.postgresql(),
            "time" => self.postgresql() || self.mysql(),
            "date" | "timestamp" => !self.sqlite() && !self.sqlserver(),
            _ => true,
        }
    }

    fn serial_type(&mut self) -> Option<SqlType> {
        if !self.postgresql() {
            return None;
        }
        let TokenKind::Word(word) = self.peek_kind() else {
            return None;
        };
        let sql_type = match word.as_ref() {
            "smallserial" | "serial2" => SqlType::SmallInt,
            "serial" | "serial4" => SqlType::Integer,
            "bigserial" | "serial8" => SqlType::BigInt,
            _ => return None,
        };
        self.at += 1;
        Some(sql_type)
    }

    fn postgresql_identity(&mut self, column: &mut ColumnDefinition) -> SqlResult<()> {
        let position = self.position();
        self.at += 1;
        let always = self.take_word("always");
        if !always {
            self.expect_word("by")?;
            self.expect_word("default")?;
        }
        self.expect_word("as")?;
        let computed = self.peek_kind() == &TokenKind::LeftParen;
        let refused = match &self.typed_columns {
            Some(TypedColumns::OfType(_)) if computed => {
                Some("generated columns are not supported on typed tables")
            }
            Some(TypedColumns::OfType(_)) => {
                Some("identity columns are not supported on typed tables")
            }
            Some(TypedColumns::OfParent) if !computed => {
                Some("identity columns are not supported on partitions")
            }
            _ => None,
        };
        if let Some(message) = refused {
            return Err(SqlError::new(SqlState::FEATURE_NOT_SUPPORTED, message).at(position));
        }
        if computed {
            if !always {
                return Err(SqlError::new(
                    SqlState::SYNTAX_ERROR,
                    "for a generated column, GENERATED ALWAYS must be specified",
                )
                .at(position));
            }
            return self.generation_body(column, true, position);
        }
        self.expect_word("identity")?;
        let options_position = self.position();
        let options = self.identity_options()?;
        if !matches!(
            column.sql_type,
            SqlType::SmallInt | SqlType::Integer | SqlType::BigInt
        ) {
            return Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!(
                    "identity column type must be smallint, integer, or bigint, not {}",
                    column.sql_type.name()
                ),
            )
            .at(position));
        }
        match constraints::postgresql_identity(&options, column.sql_type)
            .map_err(|error| error.at(options_position))?
        {
            constraints::PostgresqlIdentity::Counted(seed) => {
                column.identity_seed = seed;
                column.auto_increment = true;
            }
            constraints::PostgresqlIdentity::OwnedSequence => {
                column.sequence_identity = Some(options);
            }
        }
        column.generated_always = always;
        column.not_null = true;
        Ok(())
    }

    fn numeric_modifier(&mut self, position: usize) -> SqlResult<Option<NumericModifier>> {
        if !self.take(&TokenKind::LeftParen) {
            return Ok(None);
        }
        let precision = self.signed_type_argument()?;
        let scale = if self.take(&TokenKind::Comma) {
            self.signed_type_argument()?
        } else {
            0
        };
        self.expect(&TokenKind::RightParen)?;
        crate::numeric::check_modifier(precision, scale).map_err(|error| error.at(position))?;
        Ok(Some(NumericModifier {
            precision: precision as u16,
            scale: scale as i16,
        }))
    }

    fn signed_type_argument(&mut self) -> SqlResult<i64> {
        let negative = self.take_operator("-");
        let TokenKind::Integer(digits) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        let value: i64 = digits.parse().unwrap_or(i64::MAX);
        self.at += 1;
        Ok(if negative { -value } else { value })
    }

    fn time_precision(&mut self, position: usize, name: &str) -> SqlResult<Option<u8>> {
        match self.type_modifier()? {
            None => Ok(None),
            Some(precision @ 0..=6) => Ok(Some(precision as u8)),
            Some(precision) if precision < 0 => Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("{name}({precision}) precision must not be negative"),
            )
            .at(position)),
            Some(_) => Ok(Some(6)),
        }
    }

    fn typed_literal_with_modifiers(&self, word: &str) -> bool {
        let with_precision = matches!(self.peek_kind_at(1), TokenKind::LeftParen)
            && matches!(self.peek_kind_at(2), TokenKind::Integer(_))
            && matches!(self.peek_kind_at(3), TokenKind::RightParen);
        let zone_at = if with_precision { 4 } else { 1 };
        let zoned = matches!(word, "time" | "timestamp")
            && (self.is_word_at(zone_at, "with") || self.is_word_at(zone_at, "without"))
            && self.is_word_at(zone_at + 1, "time")
            && self.is_word_at(zone_at + 2, "zone");
        let string_at = if zoned { zone_at + 3 } else { zone_at };
        matches!(
            word,
            "time" | "timestamp" | "interval" | "timetz" | "timestamptz"
        ) && self.postgresql()
            && (with_precision || zoned)
            && matches!(self.peek_kind_at(string_at), TokenKind::String(_))
    }

    fn interval_fields(&mut self) -> SqlResult<Option<IntervalFields>> {
        const FIELDS: [&str; 6] = ["year", "month", "day", "hour", "minute", "second"];
        let Some(first) = FIELDS.into_iter().find(|field| self.is_word(field)) else {
            return Ok(None);
        };
        let position = self.position();
        self.at += 1;
        let last = if self.is_word("to") {
            self.at += 1;
            let last = FIELDS.into_iter().find(|field| self.is_word(field));
            if last.is_none() {
                return Err(self.unexpected());
            }
            self.at += 1;
            last
        } else {
            None
        };
        IntervalFields::from_words(first, last)
            .map(Some)
            .ok_or_else(|| SqlError::syntax("syntax error at or near \"to\"", position))
    }

    fn interval_type(&mut self, position: usize) -> SqlResult<SqlType> {
        if self.peek_kind() == &TokenKind::LeftParen {
            let precision = self.time_precision(position, "interval")?;
            return Ok(SqlType::Interval {
                fields: None,
                precision,
            });
        }
        let fields = self.interval_fields()?;
        let precision = if fields.is_none_or(IntervalFields::ends_in_seconds) {
            self.time_precision(position, "interval")?
        } else {
            None
        };
        Ok(SqlType::Interval { fields, precision })
    }

    fn character_length(&mut self, position: usize) -> SqlResult<Option<u32>> {
        match self.type_modifier()? {
            None => Ok(None),
            Some(length @ 1..=10_485_760) => Ok(Some(length as u32)),
            Some(length) if length < 1 => Err(SqlError::new(
                SqlState::INVALID_TEXT_REPRESENTATION,
                "length for type char must be at least 1",
            )
            .at(position)),
            Some(_) => Err(SqlError::new(
                SqlState::INVALID_TEXT_REPRESENTATION,
                "length for type char cannot exceed 10485760",
            )
            .at(position)),
        }
    }

    fn timestamp_type(&mut self, word: &str, position: usize) -> SqlResult<SqlType> {
        let precision = self.time_precision(position, word)?;
        if word == "timestamptz" {
            return Ok(SqlType::TimestampTz(precision));
        }
        if word == "timetz" {
            return Ok(SqlType::TimeTz(precision));
        }
        let zoned = if self.is_word("with") && self.is_word_at(1, "time") {
            self.at += 2;
            self.expect_word("zone")?;
            true
        } else if self.is_word("without") {
            self.at += 1;
            self.expect_word("time")?;
            self.expect_word("zone")?;
            false
        } else {
            false
        };
        Ok(match (word, zoned) {
            ("time", true) => SqlType::TimeTz(precision),
            ("time", false) => SqlType::Time(precision),
            (_, true) => SqlType::TimestampTz(precision),
            (_, false) => SqlType::Timestamp(precision),
        })
    }

    pub(crate) fn sql_type(&mut self) -> SqlResult<SqlType> {
        if self.mysql() {
            return self.mysql_type();
        }
        if self.sqlite() {
            return self.sqlite_cast_type();
        }
        if self.oracle() {
            return self.oracle_type();
        }
        if self.sqlserver() {
            return self.sqlserver_type();
        }
        let position = self.position();
        self.bit_length = None;
        let sql_type = self.element_type()?;
        if self.peek_kind() == &TokenKind::LeftBracket || self.is_word("array") {
            self.bit_length = None;
            return self.array_column_type(sql_type, position);
        }
        Ok(sql_type)
    }

    fn array_column_type(&mut self, element: SqlType, position: usize) -> SqlResult<SqlType> {
        if self.take_word("array") {
            if self.peek_kind() == &TokenKind::LeftBracket {
                self.array_dimension()?;
            }
        } else {
            while self.peek_kind() == &TokenKind::LeftBracket {
                self.array_dimension()?;
            }
        }
        match crate::arrays::ArrayElement::of(element) {
            Some(found)
                if found.is_storable() || found == crate::arrays::ArrayElement::RefCursor =>
            {
                Ok(SqlType::Array(found))
            }
            _ => Err(crate::arrays::unsupported_element(element).at(position)),
        }
    }

    pub(crate) fn cast_type(&mut self) -> SqlResult<SqlType> {
        let position = self.position();
        let (sql_type, array) = self.cast_target()?;
        if !array {
            return Ok(sql_type);
        }
        crate::arrays::ArrayElement::required(sql_type)
            .map(SqlType::Array)
            .map_err(|error| error.at(position))
    }

    fn cast_target(&mut self) -> SqlResult<(SqlType, bool)> {
        if !self.postgresql() {
            return self.sql_type().map(|sql_type| (sql_type, false));
        }
        let sql_type = match self.catalog_cast_type() {
            Some(found) => found,
            None => self.element_type()?,
        };
        let array = if self.take_word("array") {
            if self.peek_kind() == &TokenKind::LeftBracket {
                self.array_dimension()?;
            }
            true
        } else {
            let bracketed = self.peek_kind() == &TokenKind::LeftBracket;
            while self.peek_kind() == &TokenKind::LeftBracket {
                self.array_dimension()?;
            }
            bracketed
        };
        Ok((sql_type, array))
    }

    fn catalog_cast_type(&mut self) -> Option<SqlType> {
        let qualified = self.is_word("pg_catalog") && self.peek_kind_at(1) == &TokenKind::Dot;
        let at = if qualified { 2 } else { 0 };
        let found = match self.peek_kind_at(at) {
            TokenKind::Word(word) => crate::pg_catalog::cast_type_named(word)?,
            TokenKind::QuotedIdentifier(word) => crate::pg_catalog::cast_type_named(word)?,
            _ => return None,
        };
        self.at += at + 1;
        Some(found)
    }

    fn array_dimension(&mut self) -> SqlResult<()> {
        self.expect(&TokenKind::LeftBracket)?;
        if matches!(self.peek_kind(), TokenKind::Integer(_)) {
            self.at += 1;
        }
        self.expect(&TokenKind::RightBracket)
    }

    fn type_schema(&mut self) -> SqlResult<()> {
        let schema = match self.peek_kind() {
            TokenKind::Word(word) => word.as_ref(),
            TokenKind::QuotedIdentifier(name) => name.as_str(),
            _ => return Ok(()),
        };
        if self.peek_kind_at(1) != &TokenKind::Dot
            || !matches!(
                self.peek_kind_at(2),
                TokenKind::Word(_) | TokenKind::QuotedIdentifier(_)
            )
        {
            return Ok(());
        }
        if schema == "pg_catalog" {
            self.at += 2;
            return Ok(());
        }
        let position = self.position();
        let name = match self.peek_kind_at(2) {
            TokenKind::Word(word) => word.as_ref().to_owned(),
            TokenKind::QuotedIdentifier(name) => name.clone(),
            _ => String::new(),
        };
        Err(SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("type \"{schema}.{name}\" does not exist"),
        )
        .at(position))
    }

    fn qualified_user_type(&mut self) -> Option<SqlResult<SqlType>> {
        let part = |kind: &TokenKind<'_>| match kind {
            TokenKind::Word(word) => Some(word.as_ref().to_owned()),
            TokenKind::QuotedIdentifier(name) => Some(name.clone()),
            _ => None,
        };
        let schema = part(self.peek_kind())?;
        if schema == "pg_catalog" || self.peek_kind_at(1) != &TokenKind::Dot {
            return None;
        }
        let name = part(self.peek_kind_at(2))?;
        let position = self.position();
        self.at += 3;
        Some(crate::user_types::resolve_type(
            Some(&schema),
            &name,
            position,
        ))
    }

    fn element_type(&mut self) -> SqlResult<SqlType> {
        if self.postgresql() {
            if let Some(found) = self.qualified_user_type() {
                return found;
            }
            self.type_schema()?;
        }
        let token = self.peek();
        let word: &str = match &token.kind {
            TokenKind::Word(word) => word,
            TokenKind::QuotedIdentifier(name) => name,
            _ => return Err(self.unexpected()),
        };
        self.at += 1;
        let sql_type = match word {
            "smallint" | "int2" => SqlType::SmallInt,
            "integer" | "int" | "int4" => SqlType::Integer,
            "bigint" | "int8" => SqlType::BigInt,
            "real" | "float4" => SqlType::Real,
            "float8" => SqlType::Double,
            "double" => {
                self.expect_word("precision")?;
                SqlType::Double
            }
            "float" => match self.type_modifier()? {
                Some(bits @ 1..=24) if bits > 0 => SqlType::Real,
                Some(25..=53) | None => SqlType::Double,
                Some(_) => {
                    return Err(SqlError::new(
                        SqlState::INVALID_TEXT_REPRESENTATION,
                        "precision for type float must be between 1 and 53 bits",
                    )
                    .at(token.start));
                }
            },
            "boolean" | "bool" => SqlType::Boolean,
            "text" => SqlType::Text,
            "refcursor" if self.postgresql() => {
                SqlType::Catalog(crate::pg_catalog::CatalogType::RefCursor)
            }
            "jsonpath" if self.postgresql() => {
                SqlType::Defined(crate::types::DefinedType::JSONPATH)
            }
            "tsvector" if self.postgresql() => {
                SqlType::Defined(crate::types::DefinedType::TSVECTOR)
            }
            "tsquery" if self.postgresql() => SqlType::Defined(crate::types::DefinedType::TSQUERY),
            "varchar" => SqlType::Varchar(self.varchar_length(token.start)?),
            "character" | "char" if self.is_word("varying") => {
                self.at += 1;
                SqlType::Varchar(self.varchar_length(token.start)?)
            }
            "numeric" | "decimal" | "dec" => SqlType::Numeric(self.numeric_modifier(token.start)?),
            "date" => SqlType::Date,
            "timestamp" | "timestamptz" => self.timestamp_type(word, token.start)?,
            "json" => SqlType::Json,
            "jsonb" => SqlType::Jsonb,
            "time" | "timetz" => self.timestamp_type(word, token.start)?,
            "interval" => self.interval_type(token.start)?,
            "uuid" => SqlType::Uuid,
            "geometry" if self.postgresql() => {
                if self.take(&TokenKind::LeftParen) {
                    let subtype = self.name()?.text;
                    let srid = if self.take(&TokenKind::Comma) {
                        let negative = self.take_operator("-");
                        let TokenKind::Integer(digits) = self.peek_kind() else {
                            return Err(self.unexpected());
                        };
                        let value = digits.parse::<i64>().map_err(|_| self.unexpected())?;
                        self.at += 1;
                        Some(if negative { -value } else { value })
                    } else {
                        None
                    };
                    self.expect(&TokenKind::RightParen)?;
                    self.geometry_typmod = Some((subtype, srid));
                }
                SqlType::Defined(crate::types::DefinedType::GEOMETRY)
            }
            "geography" if self.postgresql() => {
                if self.take(&TokenKind::LeftParen) {
                    let mut depth = 1usize;
                    while depth > 0 {
                        match self.peek_kind() {
                            TokenKind::End => return Err(self.unexpected()),
                            TokenKind::LeftParen => depth += 1,
                            TokenKind::RightParen => depth -= 1,
                            _ => {}
                        }
                        self.at += 1;
                    }
                }
                SqlType::Text
            }
            "vector" if self.postgresql() => {
                self.vector_dimensions = self.varchar_length(token.start)?;
                SqlType::Defined(crate::types::DefinedType::VECTOR)
            }
            "bytea" => SqlType::Bytea,
            "character" | "char" => {
                SqlType::Bpchar(Some(self.character_length(token.start)?.unwrap_or(1)))
            }
            "bpchar" => SqlType::Bpchar(self.character_length(token.start)?),
            "xml" if self.postgresql() => SqlType::Text,
            "inet" if self.postgresql() => SqlType::Defined(crate::types::DefinedType::INET),
            "money" if self.postgresql() => SqlType::Defined(crate::types::DefinedType::MONEY),
            "bit" if self.postgresql() => {
                let varying = self.take_word("varying");
                let length = self.varchar_length(token.start)?;
                self.bit_length = if varying {
                    length
                } else {
                    Some(length.unwrap_or(1))
                };
                SqlType::Defined(if varying {
                    crate::types::DefinedType::VARBIT
                } else {
                    crate::types::DefinedType::BIT
                })
            }
            "point" | "line" | "lseg" | "box" | "path" | "polygon" | "circle"
                if self.postgresql() =>
            {
                SqlType::Defined(
                    crate::types::DefinedType::builtin_base_named(word)
                        .ok_or_else(|| self.unexpected())?,
                )
            }
            "varbit" if self.postgresql() => {
                self.bit_length = self.varchar_length(token.start)?;
                SqlType::Defined(crate::types::DefinedType::VARBIT)
            }
            "cidr" if self.postgresql() => SqlType::Defined(crate::types::DefinedType::CIDR),
            "macaddr" if self.postgresql() => SqlType::Defined(crate::types::DefinedType::MACADDR),
            "macaddr8" if self.postgresql() => {
                SqlType::Defined(crate::types::DefinedType::MACADDR8)
            }
            "money" | "inet" | "cidr" | "xml" | "bit" | "point" => {
                return Err(
                    SqlError::not_supported(format!("type {word} is not supported yet"))
                        .at(token.start),
                );
            }
            _ if self.postgresql() => {
                return crate::user_types::resolve_type(None, word, token.start);
            }
            _ => {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("type \"{word}\" does not exist"),
                )
                .at(token.start));
            }
        };
        Ok(sql_type)
    }

    fn type_modifier(&mut self) -> SqlResult<Option<i64>> {
        if !self.take(&TokenKind::LeftParen) {
            return Ok(None);
        }
        let token = self.peek();
        let TokenKind::Integer(digits) = &token.kind else {
            return Err(self.unexpected());
        };
        self.at += 1;
        self.expect(&TokenKind::RightParen)?;
        Ok(Some(digits.parse().unwrap_or(i64::MAX)))
    }

    fn varchar_length(&mut self, position: usize) -> SqlResult<Option<u32>> {
        match self.type_modifier()? {
            None => Ok(None),
            Some(length @ 1..=10_485_760) => Ok(Some(length as u32)),
            Some(length) if length < 1 => Err(SqlError::new(
                SqlState::INVALID_TEXT_REPRESENTATION,
                "length for type varchar must be at least 1",
            )
            .at(position)),
            Some(_) => Err(SqlError::new(
                SqlState::INVALID_TEXT_REPRESENTATION,
                "length for type varchar cannot exceed 10485760",
            )
            .at(position)),
        }
    }

    fn create_materialized_view(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        let if_not_exists = self.if_not_exists()?;
        let name = self.table_name()?;
        let columns = if self.peek_kind() == &TokenKind::LeftParen {
            self.name_list()?
        } else {
            Vec::new()
        };
        if self.take_word("using") {
            let method = self.name()?;
            if method.text != "heap" {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("access method \"{}\" does not exist", method.text),
                )
                .at(method.position));
            }
        }
        if self.is_word("with") && self.peek_kind_at(1) == &TokenKind::LeftParen {
            self.at += 2;
            let mut depth = 1usize;
            while depth > 0 {
                match self.peek_kind() {
                    TokenKind::LeftParen => depth += 1,
                    TokenKind::RightParen => depth -= 1,
                    TokenKind::End => return Err(self.unexpected()),
                    _ => {}
                }
                self.at += 1;
            }
        }
        if self.take_word("tablespace") {
            let space = self.name()?;
            self.check_tablespace(&space)?;
        }
        self.expect_word("as")?;
        let start = self.peek().start;
        self.query_statement()?;
        let query = self.slice(start, self.previous_end());
        let with_data = if self.take_word("with") {
            let no = self.take_word("no");
            self.expect_word("data")?;
            !no
        } else {
            true
        };
        Ok(Statement::MaterializedView(
            crate::ast::MaterializedViewCommand::Create {
                name,
                columns,
                query,
                with_data,
                if_not_exists,
            },
        ))
    }

    pub(super) fn refresh_materialized_view(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        self.expect_word("materialized")?;
        self.expect_word("view")?;
        let concurrently = self.take_word("concurrently");
        let name = self.table_name()?;
        let with_data = if self.take_word("with") {
            let no = self.take_word("no");
            self.expect_word("data")?;
            !no
        } else {
            true
        };
        if concurrently && !with_data {
            return Err(SqlError::new(
                SqlState::SYNTAX_ERROR,
                "REFRESH options CONCURRENTLY and WITH NO DATA cannot be used together",
            ));
        }
        Ok(Statement::MaterializedView(
            crate::ast::MaterializedViewCommand::Refresh { name, with_data },
        ))
    }

    fn drop(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        if !self.sqlite() && self.at_role_definition() {
            return self.drop_role();
        }
        if self.at_database_definition() {
            return self.drop_database();
        }
        if self.postgresql() && self.is_word("policy") {
            return self.drop_policy();
        }
        if self.postgresql() && self.is_word("statistics") {
            return self.drop_statistics();
        }
        if self.postgresql() && self.is_word("publication") {
            return self.drop_publication();
        }
        if self.postgresql() && self.is_word("subscription") {
            return self.drop_subscription();
        }
        if self.postgresql() && self.at_text_search_object() {
            return self.drop_text_search();
        }
        if self.postgresql() && self.at_foreign_data_definition() {
            return self.drop_foreign_data();
        }
        if self.is_word("index") {
            return self.drop_index();
        }
        if (self.postgresql() || self.sqlserver()) && self.is_word("schema") {
            return self.drop_schema();
        }
        if self.is_word("view") {
            return self.drop_view();
        }
        if self.postgresql() && self.is_word("materialized") && self.is_word_at(1, "view") {
            self.at += 2;
            let if_exists = self.if_exists()?;
            let mut names = vec![self.table_name()?];
            while self.take(&TokenKind::Comma) {
                names.push(self.table_name()?);
            }
            let cascade = self.take_word("cascade");
            if !cascade {
                self.take_word("restrict");
            }
            return Ok(Statement::MaterializedView(
                crate::ast::MaterializedViewCommand::Drop {
                    names,
                    if_exists,
                    cascade,
                },
            ));
        }
        if (self.postgresql() || self.mysql()) && self.is_word("sequence") {
            return self.drop_sequence();
        }
        if self.postgresql() && (self.is_word("type") || self.is_word("domain")) {
            return self.drop_type();
        }
        let only_temporary =
            self.mysql() && self.is_word("temporary") && self.is_word_at(1, "table");
        if only_temporary {
            self.at += 1;
        }
        if !self.take_word("table") {
            return match self.peek_kind() {
                TokenKind::Word(word) => {
                    Err(self.not_supported(&format!("DROP {}", word.to_ascii_uppercase())))
                }
                _ => Err(self.unexpected()),
            };
        }
        let if_exists = if self.take_word("if") {
            self.expect_word("exists")?;
            true
        } else {
            false
        };
        let mut names = vec![self.table_name()?];
        while self.take(&TokenKind::Comma) {
            names.push(self.table_name()?);
        }
        if only_temporary {
            for name in &mut names {
                name.text = crate::temporary::internal_name(&name.text);
            }
        }
        let cascade = !self.sqlite() && self.take_word("cascade");
        if !cascade {
            self.take_word("restrict");
        }
        Ok(Statement::DropTable {
            names,
            if_exists,
            cascade,
        })
    }

    fn table_or_function(&mut self) -> SqlResult<TableReference> {
        if !self.sqlite() && self.is_word("lateral") {
            let position = self.position();
            self.at += 1;
            let mut reference = self.table_or_function()?;
            return match &mut reference.derived {
                Some(derived) => {
                    derived.lateral = true;
                    Ok(reference)
                }
                None if matches!(
                    reference.generated.as_deref(),
                    Some(crate::ast::GeneratedTable::Values(_))
                ) =>
                {
                    self.count_query()?;
                    let mut lateral = self.with_column_names(reference, Vec::new());
                    if let Some(derived) = &mut lateral.derived {
                        derived.lateral = true;
                    }
                    Ok(lateral)
                }
                None if reference.generated.is_some() => Ok(reference),
                None => Err(SqlError::syntax(
                    "LATERAL must be followed by a subquery or a function call",
                    position,
                )),
            };
        }
        if self.at_json_table() {
            return self.json_table();
        }
        if self.at_xml_table() {
            return self.xml_table();
        }
        if self.postgresql()
            && self.is_word("ts_stat")
            && self.peek_kind_at(1) == &TokenKind::LeftParen
        {
            return self.ts_stat();
        }
        if self.postgresql() && self.at_rows_from() {
            return self.rows_from();
        }
        if self.postgresql() && self.at_table_function() {
            return self.table_function();
        }
        if self.sqlite()
            && (self.is_word("json_each") || self.is_word("json_tree"))
            && self.peek_kind_at(1) == &TokenKind::LeftParen
        {
            let tree = self.is_word("json_tree");
            let mut reference = self.table_function()?;
            if let Some(generated) = reference.generated.as_deref_mut()
                && let crate::ast::GeneratedTable::Function(function) = generated
            {
                function.name = if tree {
                    crate::sqlite_json::TREE
                } else {
                    crate::sqlite_json::EACH
                }
                .to_owned();
            }
            return Ok(reference);
        }
        if self.sqlite() && self.at_sqlite_table_function() {
            return self.sqlite_table_function();
        }
        if self.oracle() && self.is_word("table") && self.peek_kind_at(1) == &TokenKind::LeftParen {
            return self.oracle_collection_table();
        }
        if self.sqlserver() && self.at_openjson() {
            return self.sqlserver_openjson();
        }
        if self.sqlserver() && self.at_openrowset_bulk() {
            return self.sqlserver_openrowset_bulk();
        }
        if self.sqlserver() && self.at_string_split() {
            return self.sqlserver_string_split();
        }
        if self.sqlserver() && self.at_sqlserver_table_function() {
            return self.sqlserver_table_function();
        }
        self.table_reference_with(self.postgresql())
    }

    fn table_reference(&mut self) -> SqlResult<TableReference> {
        self.table_reference_with(false)
    }

    fn table_reference_with(&mut self, takes_column_names: bool) -> SqlResult<TableReference> {
        if self.sqlserver()
            && let Some(reference) = self.transition_table_reference()?
        {
            return Ok(reference);
        }
        if self.sqlserver()
            && matches!(self.peek_kind(), TokenKind::Variable(name) if !name.starts_with("@@"))
        {
            return self.table_variable_reference();
        }
        if self.peek_kind() == &TokenKind::LeftParen {
            if self.at_derived_table() {
                let start = self.peek().start;
                let derived = self.derived_table()?;
                if self.at_match_recognize() {
                    let source = self.slice(start, self.previous_end());
                    return self.match_recognize(&source);
                }
                return Ok(derived);
            }
            return Err(self.not_supported("parenthesized joins in FROM"));
        }
        let name_start = self.peek().start;
        let (name, only) = self.only_table_name()?;
        let name = if self.oracle() {
            self.database_link_table(name)?
        } else {
            name
        };
        let name_text = self.slice(name_start, self.previous_end());
        let partition_selection = self.partition_selection()?;
        let system_time = self.system_time_clause()?;
        if self.at_match_recognize() {
            return self.match_recognize(&name_text);
        }
        let alias =
            if !self.is_word("tablesample") && (self.take_word("as") || self.at_bare_alias()) {
                Some(self.name()?.text)
            } else {
                None
            };
        let column_names =
            if takes_column_names && alias.is_some() && self.peek_kind() == &TokenKind::LeftParen {
                self.name_list()?
            } else {
                Vec::new()
            };
        if self.sqlite() {
            self.sqlite_index_choice()?;
        }
        if self.is_word("tablesample") && !self.sqlite() {
            let sampled_alias = alias
                .clone()
                .unwrap_or_else(|| crate::schemas::base_name(&name.text).to_owned());
            let mut sampled = self.table_sample(&name_text, &sampled_alias)?;
            if let Some(derived) = &mut sampled.derived
                && !column_names.is_empty()
            {
                derived.column_names = column_names;
            }
            return Ok(sampled);
        }
        if self.peek_kind() == &TokenKind::LeftParen && alias.is_some() {
            return Err(self.not_supported("column aliases in FROM"));
        }
        let mut reference = TableReference::named(name, alias);
        reference.only = only && self.postgresql();
        reference.partition_selection = partition_selection;
        reference.system_time = system_time;
        if column_names.is_empty() {
            return Ok(reference);
        }
        self.count_query()?;
        Ok(self.with_column_names(reference, column_names))
    }

    fn with_column_names(
        &self,
        mut table: TableReference,
        column_names: Vec<Name>,
    ) -> TableReference {
        let position = table.name.position;
        let alias = table.alias.take();
        let name = Name {
            text: alias.clone().unwrap_or_else(|| table.name.text.clone()),
            position,
        };
        TableReference {
            name,
            alias,
            derived: Some(Box::new(DerivedTable {
                query: Query::of_select(merge::every_column_of(table, position), position),
                column_names,
                dialect: self.dialect,
                lateral: false,
                hierarchy: None,
                barrier: false,
            })),
            generated: None,
            only: false,
            partition_selection: None,
            system_time: None,
        }
    }

    fn table_sample(&mut self, table: &str, alias: &str) -> SqlResult<TableReference> {
        self.at += 1;
        let by_postgresql = matches!(self.dialect, Dialect::PostgreSql);
        let method = if self.take_word("bernoulli") || self.take_word("system") || self.sqlserver()
        {
            SampleMethod::Percent
        } else if by_postgresql && self.take_word("system_rows") {
            SampleMethod::Rows
        } else if by_postgresql && self.take_word("system_time") {
            SampleMethod::Time
        } else {
            return Err(self.not_supported(
                "TABLESAMPLE methods other than BERNOULLI, SYSTEM, SYSTEM_ROWS and SYSTEM_TIME",
            ));
        };
        self.expect(&TokenKind::LeftParen)?;
        let start = self.peek().start;
        self.expression()?;
        let percent = self.slice(start, self.previous_end());
        if self.sqlserver() {
            if self.take_word("rows") {
                return Err(self.not_supported("TABLESAMPLE by ROWS"));
            }
            self.take_word("percent");
        }
        self.expect(&TokenKind::RightParen)?;
        let seed = if self.take_word("repeatable") {
            self.expect(&TokenKind::LeftParen)?;
            let start = self.peek().start;
            self.expression()?;
            let seed = self.slice(start, self.previous_end());
            self.expect(&TokenKind::RightParen)?;
            seed
        } else {
            "NULL".to_owned()
        };
        let quoted = match self.dialect {
            Dialect::MySql => format!("`{}`", alias.replace('`', "``")),
            Dialect::SqlServer => format!("[{}]", alias.replace(']', "]]")),
            _ => format!("\"{}\"", alias.replace('"', "\"\"")),
        };
        let text = match method {
            SampleMethod::Percent => format!(
                "(SELECT * FROM {table} WHERE {}({percent}, {seed}) = 1) {quoted}",
                crate::table_sample::FUNCTION
            ),
            SampleMethod::Rows => format!(
                "(SELECT * FROM {table} ORDER BY {}({seed}) LIMIT {}({percent})) {quoted}",
                crate::table_sample::ORDER_FUNCTION,
                crate::table_sample::ROWS_FUNCTION
            ),
            SampleMethod::Time if seed != "NULL" => {
                return Err(SqlError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "tablesample method system_time does not support REPEATABLE",
                ));
            }
            SampleMethod::Time => format!(
                "(SELECT * FROM {table} WHERE {}({percent}) = 1) {quoted}",
                crate::table_sample::TIME_FUNCTION
            ),
        };
        let tokens = crate::lexer::tokenize_in(&text, self.dialect)?;
        let mut parser = Parser::new(&text, &tokens).in_dialect(self.dialect);
        parser.derived_table()
    }

    fn at_bare_alias(&self) -> bool {
        if self.at_asof_join() || self.at_match_recognize() {
            return false;
        }
        matches!(self.peek_kind(), TokenKind::Word(word) if !self.reserved(word) && !self.clause_word(word))
            || matches!(self.peek_kind(), TokenKind::QuotedIdentifier(_))
    }

    fn insert(&mut self) -> SqlResult<Statement> {
        let replace = self.is_word("replace");
        self.at += 1;
        let mut on_duplicate = if replace {
            OnDuplicate::Replace
        } else {
            OnDuplicate::Fail
        };
        let mut rollback_on_conflict = false;
        let mut keeps_changes_on_conflict = false;
        if self.mysql() {
            if !replace && self.take_word("ignore") {
                on_duplicate = OnDuplicate::Ignore;
            }
            self.take_word("into");
        } else if self.sqlite() {
            if !replace && self.take_word("or") {
                (
                    on_duplicate,
                    rollback_on_conflict,
                    keeps_changes_on_conflict,
                ) = self.sqlite_conflict_resolution()?.into_insert_fields();
            }
            self.expect_word("into")?;
        } else if self.sqlserver() {
            self.take_word("into");
        } else {
            self.expect_word("into")?;
        }
        let start = self.at;
        let table = match self.table_name() {
            Ok(name) if self.postgresql() && self.is_word("overriding") => {
                TableReference::named(name, None)
            }
            Ok(name) if self.postgresql() && self.take_word("as") => {
                let alias = self.name()?.text;
                TableReference::named(name, Some(alias))
            }
            _ => {
                self.at = start;
                self.table_reference()?
            }
        };
        let listed = if self.peek_kind() == &TokenKind::LeftParen
            && !self.is_word_at(1, "select")
            && !self.is_word_at(1, "values")
        {
            Some(self.listed_columns()?)
        } else {
            None
        };
        let output = if self.sqlserver() {
            self.sqlserver_output(sqlserver_functions::OutputStatement::Insert)?
        } else {
            None
        };
        let (output, output_into) = match output {
            Some(clause) => (Some(clause.items), clause.into),
            None => (None, None),
        };
        let overriding = if self.take_word("overriding") {
            if !self.postgresql() {
                return Err(self.not_supported("OVERRIDING"));
            }
            let overriding = if self.take_word("system") {
                Overriding::SystemValue
            } else {
                self.expect_word("user")?;
                Overriding::UserValue
            };
            self.expect_word("value")?;
            Some(overriding)
        } else {
            None
        };
        let source = if self.take_word("default") {
            self.expect_word("values")?;
            InsertSource::DefaultValues
        } else if self.take_word("values") || self.mysql() && self.take_word("value") {
            let mut rows = Vec::new();
            loop {
                self.expect(&TokenKind::LeftParen)?;
                let mut row = Vec::new();
                loop {
                    row.push(self.insert_value()?);
                    if !self.take(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RightParen)?;
                rows.push(row);
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.inserted_rows(rows)
        } else if self.is_word("select")
            || self.is_word("with")
            || self.at_table_query_at(0)
            || self.peek_kind() == &TokenKind::LeftParen
        {
            InsertSource::Query(Box::new(self.insert_query()?))
        } else {
            return Err(self.unexpected());
        };
        let (columns, source) = match listed {
            Some(listed) => {
                let (columns, source) = self.inserted_columns(listed, source)?;
                (Some(columns), source)
            }
            None => (None, source),
        };
        if self.mysql() && self.is_word("on") {
            on_duplicate = self.on_duplicate_key_update(on_duplicate)?;
        }
        let mut conflict_target = None;
        if (self.sqlite() || self.postgresql()) && self.is_word("on") {
            (on_duplicate, conflict_target) = self.sqlite_upsert(&table)?;
        }
        if self.is_word("on") {
            return Err(self.not_supported("ON CONFLICT"));
        }
        let returning = if self.mysql() {
            None
        } else if output.is_some() {
            output
        } else {
            self.returning(&table, Vec::new())?
        };
        let statement = Statement::Insert(Insert {
            row_security: None,
            table,
            columns,
            source,
            returning,
            on_duplicate,
            conflict_target,
            rollback_on_conflict,
            keeps_changes_on_conflict,
            overriding,
        });
        Ok(sqlserver_functions::with_output_into(
            statement,
            output_into,
        ))
    }

    fn insert_value(&mut self) -> SqlResult<InsertValue> {
        if self.take_word("default") {
            Ok(InsertValue::Default)
        } else {
            Ok(InsertValue::Expr(self.expression()?))
        }
    }

    fn update(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        let conflict_resolution = if self.sqlite() && self.take_word("or") {
            self.sqlite_conflict_resolution()?
        } else {
            ConflictResolution::Abort
        };
        let (mut table, listed) = self.update_target()?;
        self.expect_word("set")?;
        let mut assignments = Vec::new();
        let mut written = Vec::new();
        loop {
            if self.peek_kind() == &TokenKind::LeftParen {
                for (column, value) in self.column_list_assignment()? {
                    assignments.push((column.clone(), value));
                    written.push(joined_dml::WrittenColumn {
                        table: None,
                        column,
                    });
                }
                if self.take(&TokenKind::Comma) {
                    continue;
                }
                break;
            }
            let column = self.written_column()?;
            let assigned = assignments.len();
            self.assignment_to(column.column.clone(), &table, &mut assignments)?;
            if assignments.len() > assigned {
                written.push(column);
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        let output = if self.sqlserver() {
            self.sqlserver_output_items()?
        } else {
            None
        };
        let from = match listed {
            Some(tables) => Some(self.listed_update(&mut table, tables, &written)?),
            None if self.is_word("from") && !self.oracle() && !self.mysql() => {
                self.at += 1;
                let tables = self.joined_tables()?;
                Some(self.joined_target(&mut table, tables, &written)?)
            }
            None if self.is_word("from") => return Err(self.not_supported("UPDATE ... FROM")),
            None => {
                self.check_single_target(&table, &written)?;
                None
            }
        };
        let filter = self.changed_rows_filter()?;
        let (returning, output_into) = match output {
            Some(clause) => (
                Some(sqlserver_functions::bound_output(
                    clause.items,
                    sqlserver_functions::OutputStatement::Update,
                    joined_dml::joined_label(&table, from.as_ref()),
                )?),
                clause.into,
            ),
            None => {
                let others = from
                    .as_ref()
                    .map(|joined| returning::labels_in(&joined.tables));
                (self.returning(&table, others.unwrap_or_default())?, None)
            }
        };
        let statement = Statement::Update(Update {
            row_security: None,
            table,
            assignments,
            filter,
            returning,
            from,
            conflict_resolution,
        });
        Ok(sqlserver_functions::with_output_into(
            statement,
            output_into,
        ))
    }

    fn delete(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        if self.mysql()
            && let Some(statement) = self.mysql_multiple_table_delete()?
        {
            return Ok(statement);
        }
        if self.oracle() || self.sqlserver() {
            self.take_word("from");
        } else {
            self.expect_word("from")?;
        }
        let mut table = self.table_reference()?;
        if table.partition_selection.is_none() && table.alias.is_some() {
            table.partition_selection = self.partition_selection()?;
        }
        let mut using = if self.is_word("using") {
            if !self.postgresql() {
                return Err(self.unexpected());
            }
            self.at += 1;
            Some(JoinedTables::beside_target(self.joined_tables()?))
        } else {
            None
        };
        let output = if self.sqlserver() {
            self.sqlserver_output_items()?
        } else {
            None
        };
        if self.sqlserver() && self.take_word("from") {
            let tables = self.joined_tables()?;
            using = Some(self.joined_target(&mut table, tables, &[])?);
        }
        let filter = self.changed_rows_filter()?;
        let (returning, output_into) = match output {
            Some(clause) => (
                Some(sqlserver_functions::bound_output(
                    clause.items,
                    sqlserver_functions::OutputStatement::Delete,
                    joined_dml::joined_label(&table, using.as_ref()),
                )?),
                clause.into,
            ),
            None => {
                let others = using
                    .as_ref()
                    .map(|joined| returning::labels_in(&joined.tables));
                (self.returning(&table, others.unwrap_or_default())?, None)
            }
        };
        let statement = Statement::Delete(Delete {
            row_security: None,
            table,
            filter,
            returning,
            using,
        });
        Ok(sqlserver_functions::with_output_into(
            statement,
            output_into,
        ))
    }

    /// The `WHERE` of an `UPDATE` or `DELETE`, which may be `WHERE CURRENT OF cursor`.
    fn changed_rows_filter(&mut self) -> SqlResult<Option<Expr>> {
        let names_cursor = self.is_word("where")
            && self.is_word_at(1, "current")
            && self.is_word_at(2, "of")
            && (self.postgresql() || self.oracle());
        if !names_cursor {
            return self.filter();
        }
        let position = self.position();
        self.at += 3;
        let cursor = self.name()?.text;
        Ok(Some(crate::current_row::current_of(cursor, position)))
    }

    fn filter(&mut self) -> SqlResult<Option<Expr>> {
        if self.take_word("where") {
            if self.is_word("current") {
                return Err(self.not_supported("WHERE CURRENT OF"));
            }
            let condition = self.expression()?;
            Ok(Some(self.condition(condition)))
        } else {
            Ok(None)
        }
    }

    fn select_clauses(&mut self) -> SqlResult<Select> {
        self.at += 1;
        let distinct = self.take_word("distinct");
        let distinct_on = if distinct && self.is_word("on") {
            self.distinct_on()?
        } else {
            Vec::new()
        };
        let distinct = distinct && distinct_on.is_empty();
        if !distinct && distinct_on.is_empty() {
            self.take_word("all");
        }
        let top = if self.sqlserver() && self.is_word("top") {
            self.sqlserver_top()?
        } else {
            None
        };
        let called = matches!(self.peek_kind(), TokenKind::Word(_))
            && self.peek_kind_at(1) == &TokenKind::LeftParen;
        let items = if self.is_clause_end() && !(self.sqlite() && called) {
            if self.sqlite() || self.oracle() || self.sqlserver() {
                return Err(self.unexpected());
            }
            Vec::new()
        } else {
            self.select_items()?
        };
        if self.is_word("into") {
            self.select_into_table()?;
        }
        let mut items = items;
        let from = if self.take_word("from") {
            if self.oracle() && self.oracle_dual() {
                items = Self::dual_items(items);
                None
            } else if self.mysql() && self.take_word("dual") {
                None
            } else {
                Some(self.joined_tables()?)
            }
        } else if self.oracle() {
            return Err(self.oracle_from_expected());
        } else {
            None
        };
        let (filter, source_row_limit) = if self.oracle() {
            oracle::split_rownum(self.filter()?)?
        } else {
            (self.filter()?, None)
        };
        let hierarchical = if self.oracle() {
            self.hierarchical_clause()?
        } else {
            None
        };
        let (group_by, grouping_sets) = if self.take_word("group") {
            self.expect_word("by")?;
            self.group_by()?
        } else {
            (Vec::new(), None)
        };
        let having = if self.take_word("having") {
            let condition = self.expression()?;
            Some(self.condition(condition))
        } else {
            None
        };
        let windows = if self.take_word("window") {
            self.window_clause()?
        } else {
            Vec::new()
        };
        let qualify = if self.take_word("qualify") {
            let mut condition = self.expression()?;
            crate::window::resolve_references(&mut condition, &windows)?;
            Some(self.condition(condition))
        } else {
            None
        };
        for item in &mut items {
            if let SelectItem::Expr { expr, .. } = item {
                crate::window::resolve_references(expr, &windows)?;
            }
        }
        self.select_windows = Some(windows);
        if self.oracle() {
            oracle::reject_rownum_outside_where(&items, &group_by, having.as_ref(), &[])?;
        }
        if top.is_some() {
            self.pending_top = top;
        }
        let items = if self.postgresql() {
            crate::json_functions::with_whole_rows(items, from.as_ref())
        } else {
            items
        };
        let (from, filter) = if self.oracle() {
            for item in &items {
                if let SelectItem::Expr { expr, .. } = item
                    && oracle_outer_joins::mentions_marker(expr)
                {
                    return Err(SqlError::syntax(
                        "outer join operator (+) is not allowed here",
                        expr.position,
                    )
                    .with_oracle_code(30563));
                }
            }
            oracle_outer_joins::rewrite(from, filter)?
        } else {
            (from, filter)
        };
        let select = Select {
            distinct,
            items,
            from,
            filter,
            group_by,
            having,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            source_row_limit,
            locking: None,
            grouping_sets,
            distinct_on,
        };
        let select = match hierarchical {
            Some(clause) => hierarchy::connect_by(select, clause)?,
            None if self.oracle() => {
                hierarchy::reject_outside_hierarchy(&select)?;
                select
            }
            None => select,
        };
        Ok(match qualify {
            Some(condition) => qualify::wrap(select, condition, self.dialect),
            None => select,
        })
    }

    fn distinct_on(&mut self) -> SqlResult<Vec<Expr>> {
        if !self.postgresql() {
            return Err(self.unexpected());
        }
        self.at += 1;
        self.expect(&TokenKind::LeftParen)?;
        let mut expressions = vec![self.expression()?];
        while self.take(&TokenKind::Comma) {
            expressions.push(self.expression()?);
        }
        self.expect(&TokenKind::RightParen)?;
        Ok(expressions)
    }

    fn natural_join_kind(&mut self) -> SqlResult<JoinKind> {
        let kind = if self.take_word("left") {
            JoinKind::Left
        } else if self.take_word("right") {
            JoinKind::Right
        } else if !self.mysql() && self.take_word("full") {
            JoinKind::Full
        } else {
            self.take_word("inner");
            JoinKind::Inner
        };
        if kind != JoinKind::Inner {
            self.take_word("outer");
        }
        self.expect_word("join")?;
        Ok(kind)
    }

    fn joined_tables(&mut self) -> SqlResult<FromClause> {
        let FromClause { first, mut joins } = self.leading_from_item()?;
        loop {
            if self.sqlserver()
                && (self.is_word("cross") || self.is_word("outer"))
                && self.is_word_at(1, "apply")
            {
                let outer = self.is_word("outer");
                let position = self.position();
                self.check_joined_table_count(joins.len() + 1)?;
                self.at += 2;
                let mut table = if self.at_xml_nodes() {
                    self.sqlserver_xml_nodes()?
                } else {
                    self.table_or_function()?
                };
                if let Some(derived) = &mut table.derived {
                    derived.lateral = true;
                }
                let (kind, condition) = if outer {
                    (
                        JoinKind::Left,
                        JoinCondition::On(Expr {
                            kind: ExprKind::Literal(Literal::Boolean(true)),
                            position,
                        }),
                    )
                } else {
                    (JoinKind::Cross, JoinCondition::Always)
                };
                joins.push(Join {
                    kind,
                    table,
                    condition,
                    lateral_keys: None,
                });
                continue;
            }
            if self.at_asof_join() {
                self.check_joined_table_count(joins.len() + 1)?;
                let left_label =
                    joined_dml::label_of(joins.last().map_or(&first, |join| &join.table))
                        .to_owned();
                let join = self.asof_join(&left_label)?;
                joins.push(join);
                continue;
            }
            let mut natural = false;
            let kind = if self.take(&TokenKind::Comma) {
                JoinKind::Comma
            } else if self.take_word("cross") {
                self.expect_word("join")?;
                JoinKind::Cross
            } else if self.take_word("join") {
                JoinKind::Inner
            } else if self.take_word("inner") {
                self.expect_word("join")?;
                JoinKind::Inner
            } else if self.take_word("left") {
                self.take_word("outer");
                self.expect_word("join")?;
                JoinKind::Left
            } else if self.take_word("right") {
                self.take_word("outer");
                self.expect_word("join")?;
                JoinKind::Right
            } else if !self.mysql() && self.take_word("full") {
                self.take_word("outer");
                self.expect_word("join")?;
                JoinKind::Full
            } else if !self.sqlserver() && self.take_word("natural") {
                natural = true;
                self.natural_join_kind()?
            } else {
                break;
            };
            self.check_joined_table_count(joins.len() + 1)?;
            let item = self.from_item()?;
            let condition = match kind {
                _ if natural => JoinCondition::Natural,
                JoinKind::Comma | JoinKind::Cross => JoinCondition::Always,
                JoinKind::Inner | JoinKind::Left | JoinKind::Right | JoinKind::Full => {
                    if self.take_word("on") {
                        let condition = self.expression()?;
                        JoinCondition::On(self.condition(condition))
                    } else if self.take_word("using") {
                        let names = self.name_list()?;
                        let alias = if self.postgresql() && self.take_word("as") {
                            Some(self.name()?.text)
                        } else {
                            None
                        };
                        JoinCondition::Using { names, alias }
                    } else {
                        return Err(self.unexpected());
                    }
                }
            };
            match item {
                join_groups::FromItem::Table(table) => joins.push(Join {
                    kind,
                    table,
                    condition,
                    lateral_keys: None,
                }),
                join_groups::FromItem::Group { tables, position } => {
                    crate::join_groups::add(&mut joins, kind, tables, condition, position);
                    self.check_joined_table_count(joins.len())?;
                }
            }
        }
        Ok(crate::join_groups::with_separate_items(FromClause {
            first,
            joins,
        }))
    }

    fn is_clause_end(&self) -> bool {
        matches!(
            self.peek_kind(),
            TokenKind::Semicolon | TokenKind::End | TokenKind::RightParen
        ) || matches!(self.peek_kind(), TokenKind::Word(word)
            if (self.clause_word(word) || word == "from")
                && !(matches!(word.as_ref(), "left" | "right")
                    && self.peek_kind_at(1) == &TokenKind::LeftParen))
    }

    fn select_items(&mut self) -> SqlResult<Vec<SelectItem>> {
        let mut items = Vec::new();
        loop {
            items.push(self.select_item()?);
            if !self.take(&TokenKind::Comma) {
                return Ok(items);
            }
        }
    }

    fn select_item(&mut self) -> SqlResult<SelectItem> {
        let position = self.position();
        if self.is_operator("*") {
            self.at += 1;
            return Ok(SelectItem::Wildcard {
                qualifier: None,
                position,
            });
        }
        if (matches!(self.peek_kind(), TokenKind::Word(word) if !self.reserved(word))
            || matches!(self.peek_kind(), TokenKind::QuotedIdentifier(_)))
            && self.peek_kind_at(1) == &TokenKind::Dot
            && matches!(self.peek_kind_at(2), TokenKind::Operator(op) if *op == "*")
        {
            let qualifier = self.name()?.text;
            self.at += 2;
            return Ok(SelectItem::Wildcard {
                qualifier: Some(qualifier),
                position,
            });
        }
        if self.sqlserver() && self.select_targets.is_some() && self.query_depth == 0 {
            return self.sqlserver_assignment_item();
        }
        if self.sqlserver()
            && let Some(alias) = self.sqlserver_assigned_alias()?
        {
            let expr = self.expression()?;
            return Ok(SelectItem::Expr {
                expr,
                alias: Some(alias),
            });
        }
        let first_token = self.at;
        let expr = self.expression()?;
        let alias = if self.take_word("as")
            || matches!(self.peek_kind(), TokenKind::Word(word) if !self.reserved(word) && !self.clause_word(word))
            || matches!(self.peek_kind(), TokenKind::QuotedIdentifier(_))
            || (self.mysql() || self.sqlite() || self.sqlserver())
                && matches!(self.peek_kind(), TokenKind::String(_))
        {
            Some(self.label()?)
        } else if self.mysql()
            && let ExprKind::Literal(Literal::String(text)) = &expr.kind
        {
            Some(text.clone())
        } else if self.oracle() && !matches!(expr.kind, ExprKind::Column { .. }) {
            self.oracle_unaliased_expressions.push(expr.position);
            Some(oracle::label(&self.source_text(first_token)))
        } else if self.sqlserver() && !matches!(expr.kind, ExprKind::Column { .. }) {
            Some(String::new())
        } else if (self.mysql() || self.sqlite()) && !matches!(expr.kind, ExprKind::Column { .. }) {
            Some(self.source_text(first_token))
        } else if self.is_lone_parameter(first_token) {
            Some("?column?".to_owned())
        } else {
            None
        };
        Ok(SelectItem::Expr { expr, alias })
    }

    fn is_lone_parameter(&self, first_token: usize) -> bool {
        self.at == first_token + 1
            && matches!(
                self.tokens.get(first_token).map(|token| &token.kind),
                Some(TokenKind::Parameter(_))
            )
    }

    fn source_text(&self, first_token: usize) -> String {
        let start = self.tokens[first_token].start;
        let end = self.tokens[self.at.saturating_sub(1)].end.max(start);
        self.text.get(start..end).unwrap_or("").to_owned()
    }

    fn label(&mut self) -> SqlResult<String> {
        match self.peek_kind() {
            TokenKind::String(text) if self.mysql() || self.sqlite() || self.sqlserver() => {
                let text = text.as_ref().to_owned();
                self.at += 1;
                Ok(text)
            }
            TokenKind::Word(word) => {
                let word = word.as_ref().to_owned();
                self.at += 1;
                Ok(word)
            }
            TokenKind::QuotedIdentifier(name) => {
                let name = name.clone();
                self.at += 1;
                Ok(name)
            }
            _ => Err(self.unexpected()),
        }
    }

    pub(crate) fn expression(&mut self) -> SqlResult<Expr> {
        self.expression_above(Level::Or)
    }

    fn expression_above(&mut self, least: Level) -> SqlResult<Expr> {
        self.depth += 1;
        let result = if self.depth > MAX_NESTING {
            Err(too_deep(self.position()))
        } else {
            self.expression_from(least)
        };
        self.depth -= 1;
        result
    }

    fn expression_from(&mut self, least: Level) -> SqlResult<Expr> {
        let entry_depth = self.depth;
        let result = self.operator_chain(least);
        self.depth = entry_depth;
        result
    }

    fn operator_chain(&mut self, least: Level) -> SqlResult<Expr> {
        let mut left = self.prefix(least)?;
        while let Some(level) = self.infix_level() {
            if level < least {
                break;
            }
            if !matches!(level, Level::Or | Level::And) {
                self.depth += 1;
                if self.depth > MAX_NESTING {
                    return Err(too_deep(self.position()));
                }
            }
            left = self.infix(left, level)?;
        }
        Ok(left)
    }

    fn row_comparison(
        &self,
        left: Expr,
        operator: BinaryOperator,
        mut right: Expr,
    ) -> SqlResult<Expr> {
        let position = left.position;
        let left_is_row = crate::row_values::constructor_fields(&left).is_some();
        let right_is_row = crate::row_values::constructor_fields(&right).is_some();
        if !(left_is_row || right_is_row) || !crate::row_values::is_row_comparison(operator) {
            return Ok(Self::binary(left, operator, right));
        }
        if self.oracle() && crate::row_values::is_ordering(operator) {
            return Err(crate::row_values::oracle_ordering_refused(position));
        }
        let left = match crate::row_values::into_constructor_fields(left) {
            Ok(left_fields) => match crate::row_values::into_constructor_fields(right) {
                Ok(right_fields) => {
                    if left_fields.len() != right_fields.len() {
                        return Err(crate::row_values::unequal_entries(
                            self.dialect,
                            left_fields.len(),
                            position,
                        ));
                    }
                    return Ok(crate::row_values::compare_constructors(
                        left_fields,
                        operator,
                        right_fields,
                        position,
                    ));
                }
                Err(other) => {
                    right = other;
                    Self::row(left_fields, position)
                }
            },
            Err(other) => other,
        };
        if left_is_row
            && let ExprKind::Subquery(subquery) = &mut right.kind
            && matches!(subquery.test, crate::ast::SubqueryTest::Scalar)
        {
            subquery.test = crate::ast::SubqueryTest::RowCompare {
                expr: left,
                operator,
            };
            right.position = position;
            return Ok(right);
        }
        let mut left = left;
        if right_is_row
            && let ExprKind::Subquery(subquery) = &mut left.kind
            && matches!(subquery.test, crate::ast::SubqueryTest::Scalar)
        {
            subquery.test = crate::ast::SubqueryTest::RowCompare {
                expr: right,
                operator: commuted(operator),
            };
            return Ok(left);
        }
        Ok(Self::binary(left, operator, right))
    }

    pub(super) fn on_commit_clause(
        &mut self,
        temporary: bool,
    ) -> SqlResult<Option<crate::ast::OnCommit>> {
        if !(self.postgresql() && self.is_word("on") && self.is_word_at(1, "commit")) {
            return Ok(None);
        }
        let position = self.position();
        self.at += 2;
        let action = if self.take_word("preserve") {
            self.expect_word("rows")?;
            crate::ast::OnCommit::PreserveRows
        } else if self.take_word("delete") {
            self.expect_word("rows")?;
            crate::ast::OnCommit::DeleteRows
        } else {
            self.expect_word("drop")?;
            crate::ast::OnCommit::Drop
        };
        if !temporary {
            return Err(SqlError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                "ON COMMIT can only be used on temporary tables",
            )
            .at(position));
        }
        Ok(Some(action))
    }

    fn row(fields: Vec<Expr>, position: usize) -> Expr {
        Expr {
            kind: ExprKind::Function {
                name: crate::records::ROW_FUNCTION.to_owned(),
                arguments: fields,
            },
            position,
        }
    }

    fn is_row_list_membership(&self, expr: &Expr, list: &[Expr]) -> SqlResult<bool> {
        let Some(fields) = crate::row_values::constructor_fields(expr) else {
            return Ok(false);
        };
        if let Some(scalar) = list
            .iter()
            .find(|item| crate::row_values::constructor_fields(item).is_none())
        {
            return match crate::row_values::scalar_against_row(self.dialect, scalar, fields) {
                Some(error) => Err(error),
                None => Ok(false),
            };
        }
        for item in list {
            let Some(item_fields) = crate::row_values::constructor_fields(item) else {
                return Ok(false);
            };
            if item_fields.len() != fields.len() {
                return Err(crate::row_values::unequal_entries(
                    self.dialect,
                    fields.len(),
                    item.position,
                ));
            }
        }
        Ok(true)
    }

    fn row_between(
        &self,
        expr: Expr,
        low: Expr,
        high: Expr,
        negated: bool,
        position: usize,
    ) -> SqlResult<Expr> {
        let (above, below) = if negated {
            (BinaryOperator::Less, BinaryOperator::Greater)
        } else {
            (BinaryOperator::GreaterOrEqual, BinaryOperator::LessOrEqual)
        };
        let low = self.row_comparison(expr.clone(), above, low)?;
        let high = self.row_comparison(expr, below, high)?;
        let operands = vec![low, high];
        let kind = if negated {
            ExprKind::Or(operands)
        } else {
            ExprKind::And(operands)
        };
        Ok(Expr { kind, position })
    }

    fn row_list_membership(expr: Expr, list: Vec<Expr>, position: usize) -> Expr {
        let fields = crate::row_values::into_constructor_fields(expr).unwrap_or_default();
        let items = list
            .into_iter()
            .filter_map(|item| crate::row_values::into_constructor_fields(item).ok())
            .collect();
        crate::row_values::membership(fields, items, position)
    }

    fn binary(left: Expr, operator: BinaryOperator, right: Expr) -> Expr {
        let position = left.position;
        Expr {
            kind: ExprKind::Binary(operator, Box::new(left), Box::new(right)),
            position,
        }
    }

    fn joined(left: Expr, right: Expr, level: Level) -> Expr {
        let position = left.position;
        let kind = match (left.kind, level) {
            (ExprKind::Or(mut operands), Level::Or) => {
                operands.push(right);
                ExprKind::Or(operands)
            }
            (ExprKind::And(mut operands), Level::And) => {
                operands.push(right);
                ExprKind::And(operands)
            }
            (kind, _) => {
                let operands = vec![Expr { kind, position }, right];
                if level == Level::Or {
                    ExprKind::Or(operands)
                } else {
                    ExprKind::And(operands)
                }
            }
        };
        Expr { kind, position }
    }

    fn prefix(&mut self, least: Level) -> SqlResult<Expr> {
        let position = self.position();
        if self.mysql() && self.take_operator("!") {
            let operand = self.expression_above(Level::Unary)?;
            return Ok(Expr {
                kind: ExprKind::Unary(UnaryOperator::Not, Box::new(operand)),
                position,
            });
        }
        if self.is_word("not") {
            if least > Level::Not {
                return Err(self.unexpected());
            }
            self.at += 1;
            let operand = self.expression_above(Level::Not)?;
            let operand = self.condition(operand);
            return Ok(Expr {
                kind: ExprKind::Unary(UnaryOperator::Not, Box::new(operand)),
                position,
            });
        }
        if self.postgresql()
            && let Some(function) = self.prefix_operator_function()
        {
            self.at += 1;
            let operand = self.expression_above(Level::Additive)?;
            return Ok(Expr {
                kind: ExprKind::Function {
                    name: function.to_owned(),
                    arguments: vec![operand],
                },
                position,
            });
        }
        if self.postgresql()
            && let TokenKind::Operator(symbol) = self.peek_kind()
            && !matches!(*symbol, "-" | "+" | "*" | "?")
        {
            let symbol = (*symbol).to_owned();
            self.at += 1;
            let operand = self.expression_above(Level::Additive)?;
            return Ok(crate::operator_functions::prefix(
                &symbol, operand, position,
            ));
        }
        if self.postgresql()
            && let Some((schema, symbol)) = self.explicit_prefix_operator()
        {
            let operand = self.expression_above(Level::Additive)?;
            return Ok(
                match schema.is_none_or(|schema| schema == crate::schemas::CATALOG_SCHEMA) {
                    true => crate::operator_functions::prefix(&symbol, operand, position),
                    false => Expr {
                        kind: ExprKind::Function {
                            name: crate::pg_objects::USER_PREFIX_OPERATOR.to_owned(),
                            arguments: vec![
                                Expr {
                                    kind: ExprKind::Literal(Literal::String(symbol)),
                                    position,
                                },
                                operand,
                            ],
                        },
                        position,
                    },
                },
            );
        }
        let operator = if self.take_operator("-") {
            UnaryOperator::Minus
        } else if self.take_operator("+") {
            UnaryOperator::Plus
        } else {
            return self.postfix();
        };
        let operand = self.expression_above(Level::Unary)?;
        if operator == UnaryOperator::Minus
            && let ExprKind::Literal(literal) = &operand.kind
        {
            let negated = match literal {
                Literal::Integer(value) => value.checked_neg().map(Literal::Integer),
                Literal::Decimal(text) if text == "9223372036854775808" => {
                    Some(Literal::Integer(i64::MIN))
                }
                Literal::Decimal(text) if !text.starts_with('-') => {
                    Some(Literal::Decimal(format!("-{text}")))
                }
                _ => None,
            };
            if let Some(literal) = negated {
                return Ok(Expr {
                    kind: ExprKind::Literal(literal),
                    position,
                });
            }
        }
        Ok(Expr {
            kind: ExprKind::Unary(operator, Box::new(operand)),
            position,
        })
    }

    fn infix_level(&self) -> Option<Level> {
        if self.mysql()
            && let Some(level) = self.mysql_infix_level()
        {
            return Some(level);
        }
        if self.sqlite()
            && let Some(level) = self.sqlite_infix_level()
        {
            return Some(level);
        }
        if self.oracle() {
            if let Some(level) = self.oracle_infix_level() {
                return Some(level);
            }
            if self.is_operator("%") {
                return None;
            }
        }
        match self.peek_kind() {
            TokenKind::Word(word) => match word.as_ref() {
                "operator"
                    if self.postgresql() && self.peek_kind_at(1) == &TokenKind::LeftParen =>
                {
                    Some(Level::Other)
                }
                "or" => Some(Level::Or),
                "and" => Some(Level::And),
                "is" | "isnull" | "notnull" => Some(Level::Is),
                "between" | "in" | "like" | "ilike" => Some(Level::Pattern),
                "similar" if self.is_word_at(1, "to") => Some(Level::Pattern),
                "not"
                    if ["between", "in", "like", "ilike"]
                        .iter()
                        .any(|word| self.is_word_at(1, word))
                        || (self.is_word_at(1, "similar") && self.is_word_at(2, "to")) =>
                {
                    Some(Level::Pattern)
                }
                _ => None,
            },
            TokenKind::Operator(symbol) => Some(match *symbol {
                "=" | "<>" | "!=" | "<" | "<=" | ">" | ">=" => Level::Comparison,
                "+" | "-" => Level::Additive,
                "*" | "/" | "%" => Level::Multiplicative,
                "^" => Level::Power,
                _ => Level::Other,
            }),
            _ => None,
        }
    }

    fn infix(&mut self, left: Expr, level: Level) -> SqlResult<Expr> {
        if self.mysql() && self.mysql_infix_level().is_some() {
            return self.mysql_infix(left, level);
        }
        if self.oracle() && self.oracle_infix_level().is_some() {
            return self.oracle_collection_infix(left);
        }
        match level {
            Level::Or => {
                self.at += 1;
                let right = self.expression_above(Level::And)?;
                let (left, right) = (self.condition(left), self.condition(right));
                Ok(Self::joined(left, right, Level::Or))
            }
            Level::And => {
                self.at += 1;
                let right = self.expression_above(Level::Not)?;
                let (left, right) = (self.condition(left), self.condition(right));
                Ok(Self::joined(left, right, Level::And))
            }
            Level::Is => self.is_test(left),
            Level::Comparison => {
                let operator = self
                    .comparison_operator()
                    .ok_or_else(|| self.unexpected())?;
                self.at += 1;
                if self.at_quantified() {
                    return self.quantified_comparison(left, operator);
                }
                let right = self.expression_above(Level::Pattern)?;
                if self.infix_level() == Some(Level::Comparison) {
                    return Err(self.unexpected());
                }
                if operator == BinaryOperator::Equal
                    && self.postgresql()
                    && let Some(tested) = self.compared_with_null(&left, &right)
                {
                    return Ok(tested);
                }
                self.row_comparison(left, operator, right)
            }
            Level::Pattern => self.pattern(left),
            Level::Other => {
                if self.postgresql() && self.is_word("operator") {
                    return self.explicit_operator(left);
                }
                if self.postgresql()
                    && let Some(operator) = self.regex_operator()
                {
                    self.at += 1;
                    let right = self.expression_above(Level::Additive)?;
                    return Ok(Self::binary(left, operator, right));
                }
                if self.mysql()
                    && let Some(
                        operator @ (BinaryOperator::JsonField | BinaryOperator::JsonFieldText),
                    ) = self.json_operator()
                {
                    self.at += 1;
                    let right = self.expression_above(Level::Additive)?;
                    return Ok(Self::binary(left, operator, right));
                }
                if self.postgresql()
                    && let Some(operator) = self.json_operator()
                {
                    self.at += 1;
                    let right = self.expression_above(Level::Additive)?;
                    return Ok(Self::binary(left, operator, right));
                }
                if self.sqlite() && self.take_word("match") {
                    let right = self.expression_above(Level::Additive)?;
                    let position = left.position;
                    return Ok(Expr {
                        kind: ExprKind::Function {
                            name: crate::stored_modules::MATCH_FUNCTION.to_owned(),
                            arguments: vec![left, right],
                        },
                        position,
                    });
                }
                if self.sqlite()
                    && let TokenKind::Operator(symbol) = self.peek_kind()
                    && (*symbol == "->" || *symbol == "->>")
                {
                    let name = if *symbol == "->" {
                        "sqlite_json_arrow"
                    } else {
                        "sqlite_json_arrow_text"
                    };
                    self.at += 1;
                    let right = self.expression_above(Level::Additive)?;
                    let position = left.position;
                    return Ok(Expr {
                        kind: ExprKind::SqliteFunction {
                            name,
                            arguments: vec![left, right],
                        },
                        position,
                    });
                }
                if self.postgresql() && self.take_operator("#=") {
                    let right = self.expression_above(Level::Additive)?;
                    let position = left.position;
                    return Ok(Expr {
                        kind: ExprKind::Function {
                            name: crate::hstore_functions::POPULATE_OPERATOR.to_owned(),
                            arguments: vec![left, right],
                        },
                        position,
                    });
                }
                if self.postgresql()
                    && let TokenKind::Operator(symbol) = self.peek_kind()
                    && *symbol != "||"
                {
                    let symbol = (*symbol).to_owned();
                    self.at += 1;
                    let right = self.expression_above(Level::Additive)?;
                    return Ok(crate::operator_functions::infix(&symbol, left, right));
                }
                if !self.take_operator("||") {
                    let TokenKind::Operator(symbol) = self.peek_kind() else {
                        return Err(self.unexpected());
                    };
                    return Err(SqlError::new(
                        SqlState::UNDEFINED_FUNCTION,
                        format!("operator does not exist: {symbol}"),
                    )
                    .at(self.position()));
                }
                let right = self.expression_above(Level::Additive)?;
                if self.oracle() {
                    return Ok(oracle::concatenation(left, right));
                }
                Ok(Self::binary(left, BinaryOperator::Concat, right))
            }
            Level::Additive => {
                let operator = if self.take_operator("+") {
                    BinaryOperator::Add
                } else {
                    self.at += 1;
                    BinaryOperator::Subtract
                };
                let right = self.expression_above(Level::Multiplicative)?;
                if self.mysql() {
                    return Ok(mysql_dates::with_interval(left, operator, right));
                }
                Ok(Self::binary(left, operator, right))
            }
            Level::Multiplicative => {
                let operator = if self.take_operator("*") {
                    BinaryOperator::Multiply
                } else if self.take_operator("/") {
                    BinaryOperator::Divide
                } else {
                    self.at += 1;
                    BinaryOperator::Modulo
                };
                let right = self.expression_above(Level::Power)?;
                if self.oracle() && operator == BinaryOperator::Divide {
                    return Ok(oracle::division(left, right));
                }
                if self.sqlite() && operator != BinaryOperator::Multiply {
                    return Ok(Self::binary(left, operator, sqlite::null_if_zero(right)));
                }
                Ok(Self::binary(left, operator, right))
            }
            Level::Power => {
                self.at += 1;
                let right = self.expression_above(Level::Unary)?;
                Ok(Self::binary(left, BinaryOperator::Power, right))
            }
            Level::Not | Level::Unary => Err(self.unexpected()),
        }
    }

    fn is_test(&mut self, expr: Expr) -> SqlResult<Expr> {
        let position = expr.position;
        if !self.sqlserver() && (self.is_word("isnull") || self.is_word("notnull")) {
            let negated = self.is_word("notnull");
            self.at += 1;
            return Ok(Expr {
                kind: ExprKind::IsNull {
                    expr: Box::new(expr),
                    negated,
                },
                position,
            });
        }
        self.expect_word("is")?;
        let negated = self.take_word("not");
        let kind = if self.take_word("null") {
            ExprKind::IsNull {
                expr: Box::new(expr),
                negated,
            }
        } else if self.sqlserver() {
            return Err(self.unexpected());
        } else if self.take_word("true") {
            truth(expr, TruthTest::True, negated)
        } else if self.take_word("false") {
            truth(expr, TruthTest::False, negated)
        } else if self.take_word("unknown") {
            truth(expr, TruthTest::Unknown, negated)
        } else if self.take_word("distinct") {
            self.expect_word("from")?;
            let right = self.expression_above(Level::Comparison)?;
            return crate::row_values::distinctness(self.dialect, expr, right, negated, position);
        } else if self.oracle()
            && ((self.is_word("a") && self.is_word_at(1, "set")) || self.is_word("empty"))
        {
            let name = if self.take_word("empty") {
                crate::oracle_collections::IS_EMPTY
            } else {
                self.at += 2;
                crate::oracle_collections::IS_A_SET
            };
            return Ok(Expr {
                kind: ExprKind::Function {
                    name: name.to_owned(),
                    arguments: vec![
                        expr,
                        Expr {
                            kind: ExprKind::Literal(Literal::Boolean(negated)),
                            position,
                        },
                    ],
                },
                position,
            });
        } else if (self.postgresql() || self.oracle()) && self.take_word("json") {
            return Ok(self.is_json_predicate(expr, negated));
        } else if self.sqlite() {
            let right = self.expression_above(Level::Comparison)?;
            return crate::row_values::distinctness(self.dialect, expr, right, !negated, position);
        } else {
            return Err(self.unexpected());
        };
        Ok(Expr { kind, position })
    }

    fn json_operator(&self) -> Option<BinaryOperator> {
        let TokenKind::Operator(symbol) = self.peek_kind() else {
            return None;
        };
        Some(match *symbol {
            "->" => BinaryOperator::JsonField,
            "->>" => BinaryOperator::JsonFieldText,
            "#>" => BinaryOperator::JsonPath,
            "#>>" => BinaryOperator::JsonPathText,
            "@>" => BinaryOperator::JsonContains,
            "<@" => BinaryOperator::JsonContainedIn,
            "?" => BinaryOperator::JsonHasKey,
            "?|" => BinaryOperator::JsonHasAnyKey,
            "?&" => BinaryOperator::JsonHasAllKeys,
            "#-" => BinaryOperator::JsonDeletePath,
            "@?" => BinaryOperator::JsonPathExists,
            "@@" => BinaryOperator::TextSearchMatch,
            "<->" if self.postgresql() => BinaryOperator::VectorL2Distance,
            "<=>" if self.postgresql() => BinaryOperator::VectorCosineDistance,
            "<#>" if self.postgresql() => BinaryOperator::VectorNegativeInnerProduct,
            "<+>" if self.postgresql() => BinaryOperator::VectorL1Distance,
            _ => return None,
        })
    }

    fn compared_with_null(&self, left: &Expr, right: &Expr) -> Option<Expr> {
        let settings = self.settings?;
        settings
            .replaced_value("transform_null_equals")
            .filter(|value| *value == "on")?;
        let is_null = |side: &Expr| matches!(side.kind, ExprKind::Literal(Literal::Null));
        let tested = match (is_null(left), is_null(right)) {
            (_, true) => left,
            (true, false) => right,
            (false, false) => return None,
        };
        Some(Expr {
            kind: ExprKind::IsNull {
                expr: Box::new(tested.clone()),
                negated: false,
            },
            position: left.position,
        })
    }

    fn comparison_operator(&self) -> Option<BinaryOperator> {
        let TokenKind::Operator(symbol) = self.peek_kind() else {
            return None;
        };
        Some(match *symbol {
            "=" => BinaryOperator::Equal,
            "<>" | "!=" => BinaryOperator::NotEqual,
            "<" => BinaryOperator::Less,
            "<=" => BinaryOperator::LessOrEqual,
            ">" => BinaryOperator::Greater,
            ">=" => BinaryOperator::GreaterOrEqual,
            "==" if self.sqlite() => BinaryOperator::Equal,
            _ => return None,
        })
    }

    fn pattern(&mut self, expr: Expr) -> SqlResult<Expr> {
        let position = expr.position;
        let negated = self.take_word("not");
        let kind = if self.take_word("between") {
            if self.is_word("symmetric") || self.is_word("asymmetric") {
                return Err(self.not_supported("BETWEEN SYMMETRIC"));
            }
            let low = self.expression_above(Level::Other)?;
            self.expect_word("and")?;
            let high = self.expression_above(Level::Other)?;
            if [&expr, &low, &high]
                .iter()
                .all(|side| crate::row_values::constructor_fields(side).is_some())
            {
                return self.row_between(expr, low, high, negated, position);
            }
            ExprKind::Between {
                expr: Box::new(expr),
                low: Box::new(low),
                high: Box::new(high),
                negated,
            }
        } else if self.take_word("in") {
            if self.at_subquery() {
                return self
                    .subquery_expression(crate::ast::SubqueryTest::In { expr, negated }, position);
            }
            self.expect(&TokenKind::LeftParen)?;
            let mut list = vec![self.expression()?];
            while self.take(&TokenKind::Comma) {
                list.push(self.expression()?);
            }
            self.expect(&TokenKind::RightParen)?;
            if self.is_row_list_membership(&expr, &list)? {
                let rows = Self::row_list_membership(expr, list, position);
                return Ok(negated_if(rows, negated, position));
            }
            ExprKind::InList {
                expr: Box::new(expr),
                list,
                negated,
            }
        } else if self.sqlite() && self.is_word("glob") {
            self.at += 1;
            let pattern = self.expression_above(Level::Other)?;
            return sqlite::glob(expr, pattern, negated);
        } else if self.is_word("like") || (self.is_word("ilike") && !self.sqlserver()) {
            let case_insensitive = self.is_word("ilike") || self.sqlite();
            self.at += 1;
            let mut pattern = self.expression_above(Level::Other)?;
            let mut escape = None;
            if self.take_word("escape") {
                let mut given = self.expression_above(Level::Other)?;
                if self.sqlite() {
                    given = sqlite::checked_escape(given)?;
                }
                escape = Some(given);
            }
            let plain = matches!(&pattern.kind, ExprKind::Literal(Literal::String(text)) if !text.contains('['));
            if self.sqlserver() && !plain {
                let mut arguments = vec![pattern];
                arguments.extend(escape);
                let converted = Expr {
                    kind: ExprKind::Function {
                        name: "eggdb_tsql_like_regex".to_owned(),
                        arguments,
                    },
                    position,
                };
                let operator = if negated {
                    BinaryOperator::RegexNoMatch
                } else {
                    BinaryOperator::RegexMatch
                };
                return Ok(Self::binary(expr, operator, converted));
            }
            if let Some(escape) = escape {
                pattern = like_escape(pattern, escape);
            }
            ExprKind::Like {
                expr: Box::new(expr),
                pattern: Box::new(pattern),
                negated,
                case_insensitive,
            }
        } else if self.postgresql() && self.take_word("similar") {
            self.expect_word("to")?;
            let pattern = self.expression_above(Level::Other)?;
            let mut arguments = vec![pattern];
            if self.take_word("escape") {
                arguments.push(self.expression_above(Level::Other)?);
            }
            let converted = Expr {
                kind: ExprKind::Function {
                    name: "similar_to_escape".to_owned(),
                    arguments,
                },
                position,
            };
            let operator = if negated {
                BinaryOperator::RegexNoMatch
            } else {
                BinaryOperator::RegexMatch
            };
            return Ok(Self::binary(expr, operator, converted));
        } else {
            return Err(self.not_supported("SIMILAR TO"));
        };
        Ok(Expr { kind, position })
    }

    fn postfix(&mut self) -> SqlResult<Expr> {
        let entry_depth = self.depth;
        let result = self.casts();
        self.depth = entry_depth;
        result
    }

    fn casts(&mut self) -> SqlResult<Expr> {
        let mut expr = self.primary()?;
        if self.oracle()
            && matches!(expr.kind, ExprKind::Column { .. })
            && self.peek_kind() == &TokenKind::LeftParen
            && matches!(self.peek_kind_at(1), TokenKind::Operator("+"))
            && self.peek_kind_at(2) == &TokenKind::RightParen
        {
            self.at += 3;
            expr = oracle_outer_joins::marked(expr);
        }
        loop {
            if self.take(&TokenKind::DoubleColon) {
                self.depth += 1;
                if self.depth > MAX_NESTING {
                    return Err(too_deep(self.position()));
                }
                if self.postgresql() && self.is_regclass_type() {
                    let position = expr.position;
                    expr = regclass_cast(expr, position);
                    continue;
                }
                let type_position = self.position();
                self.bit_length = None;
                let (sql_type, array) = self.cast_target()?;
                let bit_length = self.bit_length.take();
                let position = expr.position;
                if array && crate::arrays::ArrayElement::of(sql_type).is_none() {
                    let Some(cast) = elements_cast(expr, sql_type) else {
                        return Err(crate::arrays::unsupported_element(sql_type).at(type_position));
                    };
                    expr = cast;
                    continue;
                }
                let element_type = sql_type;
                let sql_type = if array {
                    SqlType::Array(
                        crate::arrays::ArrayElement::required(sql_type)
                            .map_err(|error| error.at(type_position))?,
                    )
                } else {
                    sql_type
                };
                expr = Expr {
                    kind: ExprKind::Cast {
                        expr: Box::new(expr),
                        sql_type,
                    },
                    position,
                };
                if array {
                    expr = cast_with_element_modifier(expr, element_type);
                } else if let Some(length) = bit_length
                    && crate::bit_strings::is_bit_type(sql_type)
                {
                    expr = crate::bit_strings::fitted_cast(expr, length);
                }
            } else if self.peek_kind() == &TokenKind::LeftBracket && self.postgresql() {
                self.depth += 1;
                if self.depth > MAX_NESTING {
                    return Err(too_deep(self.position()));
                }
                expr = self.subscript(expr)?;
            } else if self.peek_kind() == &TokenKind::LeftBracket {
                return Err(self.not_supported("array subscripts"));
            } else if self.is_word("collate") && self.postgresql() {
                expr = self.collate(expr)?;
            } else if self.is_word("collate") && self.sqlserver() {
                self.at += 1;
                self.name()?;
            } else if self.is_word("collate") && self.sqlite() {
                expr = self.sqlite_collate(expr)?;
            } else if self.is_word("collate") {
                return Err(self.not_supported("COLLATE"));
            } else if self.is_word("at") && self.is_word_at(1, "time") && self.postgresql() {
                self.at += 2;
                self.expect_word("zone")?;
                self.depth += 1;
                if self.depth > MAX_NESTING {
                    return Err(too_deep(self.position()));
                }
                let zone = self.primary()?;
                let position = expr.position;
                expr = Expr {
                    kind: ExprKind::Function {
                        name: "timezone".to_owned(),
                        arguments: vec![zone, expr],
                    },
                    position,
                };
            } else if self.is_word("at") && self.is_word_at(1, "time") && self.sqlserver() {
                self.at += 2;
                self.expect_word("zone")?;
                self.depth += 1;
                if self.depth > MAX_NESTING {
                    return Err(too_deep(self.position()));
                }
                let zone = self.primary()?;
                let position = expr.position;
                expr = Expr {
                    kind: ExprKind::SqlServerFunction {
                        function: crate::sqlserver_functions::Function::AtTimeZone,
                        arguments: vec![expr, zone],
                    },
                    position,
                };
            } else if self.is_word("at") && self.is_word_at(1, "time") {
                return Err(self.not_supported("AT TIME ZONE"));
            } else {
                return Ok(expr);
            }
        }
    }

    fn primary(&mut self) -> SqlResult<Expr> {
        if let Some(expr) = self.routine_primary()? {
            return Ok(expr);
        }
        if let Some(expr) = self.trigger_primary()? {
            return Ok(expr);
        }
        let token = self.peek();
        let position = token.start;
        if self.mysql()
            && let TokenKind::Word(word) = &token.kind
            && let Some(expr) = self.mysql_primary(word, position)?
        {
            return Ok(expr);
        }
        let literal = |literal| {
            Ok(Expr {
                kind: ExprKind::Literal(literal),
                position,
            })
        };
        if self.sqlite()
            && let TokenKind::Word(word) = &token.kind
            && let Some(expr) = self.sqlite_primary(word, position)?
        {
            return Ok(expr);
        }
        if (self.sqlite() || self.mysql())
            && let TokenKind::Binary(digits) = &token.kind
        {
            self.at += 1;
            return sqlserver_functions::binary_literal(digits, position);
        }
        if self.postgresql() && self.is_word("collation") && self.is_word_at(1, "for") {
            return self.collation_for();
        }
        if self.postgresql()
            && let TokenKind::Binary(bits) = &token.kind
        {
            self.at += 1;
            return Ok(Expr {
                kind: ExprKind::Cast {
                    expr: Box::new(Expr {
                        kind: ExprKind::Literal(Literal::String(bits.as_ref().to_owned())),
                        position,
                    }),
                    sql_type: SqlType::Defined(crate::types::DefinedType::BIT),
                },
                position,
            });
        }
        if self.oracle()
            && let Some(expr) = self.oracle_primary(&token.kind, position)?
        {
            return Ok(expr);
        }
        if self.sqlserver()
            && let Some(expr) = self.sqlserver_primary(&token.kind, position)?
        {
            return Ok(expr);
        }
        match &token.kind {
            TokenKind::Integer(digits) => {
                self.at += 1;
                match digits.parse::<i64>() {
                    Ok(value) => literal(Literal::Integer(value)),
                    Err(_) => literal(Literal::Decimal((*digits).to_owned())),
                }
            }
            TokenKind::Decimal(text) if self.mysql() || self.sqlite() => {
                self.at += 1;
                Ok(Expr {
                    kind: ExprKind::Cast {
                        expr: Box::new(Expr {
                            kind: ExprKind::Literal(Literal::Decimal((*text).to_owned())),
                            position,
                        }),
                        sql_type: SqlType::Double,
                    },
                    position,
                })
            }
            TokenKind::Decimal(text) => {
                self.at += 1;
                literal(Literal::Decimal((*text).to_owned()))
            }
            TokenKind::String(text) => {
                self.at += 1;
                literal(Literal::String(text.as_ref().to_owned()))
            }
            TokenKind::Parameter(digits) if !self.mysql() && !self.sqlite() => {
                self.parameter(digits, position)
            }
            TokenKind::NumberedParameter(number) => self.sqlite_parameter(*number, position),
            TokenKind::Placeholder => {
                self.placeholders_seen += 1;
                let digits = self.placeholders_seen.to_string();
                self.parameter(&digits, position)
            }
            TokenKind::Variable(name) => self.mysql_variable(name, position),
            TokenKind::LeftParen if self.at_subquery() => {
                self.subquery_expression(crate::ast::SubqueryTest::Scalar, position)
            }
            TokenKind::LeftParen => {
                self.at += 1;
                if self.is_word("values") && !self.mysql() {
                    return Err(self.not_supported("a VALUES list in an expression"));
                }
                let mut expr = self.expression()?;
                if self.peek_kind() == &TokenKind::Comma {
                    if self.sqlserver() {
                        return Err(self.not_supported("row constructors"));
                    }
                    let mut fields = vec![expr];
                    while self.take(&TokenKind::Comma) {
                        fields.push(self.expression()?);
                    }
                    self.expect(&TokenKind::RightParen)?;
                    let row = Expr {
                        kind: ExprKind::Function {
                            name: crate::records::ROW_FUNCTION.to_owned(),
                            arguments: fields,
                        },
                        position,
                    };
                    if !self.postgresql() {
                        return Ok(row);
                    }
                    return self.field_selections(row);
                }
                self.expect(&TokenKind::RightParen)?;
                expr.position = position;
                let expr = Expr {
                    kind: expr.kind,
                    position,
                };
                if self.postgresql() {
                    return self.field_selections(expr);
                }
                Ok(expr)
            }
            TokenKind::QuotedIdentifier(_) => self.column_or_function(),
            TokenKind::Word(word) => match word.as_ref() {
                "null" => {
                    self.at += 1;
                    literal(Literal::Null)
                }
                "true" => {
                    self.at += 1;
                    literal(Literal::Boolean(true))
                }
                "false" => {
                    self.at += 1;
                    literal(Literal::Boolean(false))
                }
                "cast" => self.cast(),
                "case" => self.case(),
                "exists" if self.peek_kind_at(1) == &TokenKind::LeftParen => {
                    self.at += 1;
                    self.subquery_expression(crate::ast::SubqueryTest::Exists, position)
                }
                "array"
                    if self.postgresql()
                        && (self.peek_kind_at(1) == &TokenKind::LeftParen
                            || self.peek_kind_at(1) == &TokenKind::LeftBracket) =>
                {
                    self.array_constructor()
                }
                "row"
                    if (self.postgresql() || self.mysql())
                        && self.peek_kind_at(1) == &TokenKind::LeftParen =>
                {
                    self.at += 2;
                    let mut fields = Vec::new();
                    if !self.take(&TokenKind::RightParen) {
                        loop {
                            fields.push(self.expression()?);
                            if !self.take(&TokenKind::Comma) {
                                break;
                            }
                        }
                        self.expect(&TokenKind::RightParen)?;
                    }
                    Ok(Expr {
                        kind: ExprKind::Function {
                            name: crate::records::ROW_FUNCTION.to_owned(),
                            arguments: fields,
                        },
                        position,
                    })
                }
                "array" | "row"
                    if self.peek_kind_at(1) == &TokenKind::LeftParen
                        || self.peek_kind_at(1) == &TokenKind::LeftBracket =>
                {
                    Err(self.not_supported("ARRAY and ROW constructors"))
                }
                "current_date" | "current_timestamp" | "localtimestamp" if self.postgresql() => {
                    self.at += 1;
                    self.clock_function(word, position)
                }
                "current_time" | "localtime" if self.postgresql() => {
                    self.at += 1;
                    self.clock_function(word, position)
                }
                "current_user" | "session_user" | "user" | "current_role" => {
                    self.at += 1;
                    let name = if word == "session_user" {
                        "session_user"
                    } else {
                        "current_user"
                    };
                    self.session_value(name, position)
                }
                "current_catalog" | "current_schema"
                    if self.peek_kind_at(1) != &TokenKind::LeftParen =>
                {
                    self.at += 1;
                    let name = if word == "current_catalog" {
                        "current_catalog"
                    } else {
                        "current_schema"
                    };
                    self.session_value(name, position)
                }
                "interval" | "time"
                    if !self.typed_literal_allowed(word)
                        && matches!(self.peek_kind_at(1), TokenKind::String(_)) =>
                {
                    Err(
                        SqlError::not_supported(format!("type {word} is not supported yet"))
                            .at(position),
                    )
                }
                "inet" | "cidr" | "macaddr" | "macaddr8" | "money" | "varbit" | "point"
                | "line" | "lseg" | "box" | "path" | "polygon" | "circle"
                    if self.postgresql()
                        && matches!(self.peek_kind_at(1), TokenKind::String(_)) =>
                {
                    let sql_type = self.sql_type()?;
                    self.bit_length = None;
                    let TokenKind::String(text) = self.peek_kind() else {
                        return Err(self.unexpected());
                    };
                    let operand = Expr {
                        kind: ExprKind::Literal(Literal::String(text.as_ref().to_owned())),
                        position: self.position(),
                    };
                    self.at += 1;
                    Ok(Expr {
                        kind: ExprKind::Cast {
                            expr: Box::new(operand),
                            sql_type,
                        },
                        position,
                    })
                }
                "integer" | "int" | "int4" | "smallint" | "int2" | "bigint" | "int8" | "real"
                | "float4" | "float8" | "boolean" | "bool" | "text" | "varchar" | "double"
                | "numeric" | "decimal" | "date" | "timestamp" | "timestamptz" | "json"
                | "jsonb" | "time" | "timetz" | "interval" | "bytea" | "uuid" | "bpchar"
                | "char" | "character"
                    if self.typed_literal_allowed(word)
                        && (matches!(self.peek_kind_at(1), TokenKind::String(_))
                            || (word == "double"
                                && self.is_word_at(1, "precision")
                                && matches!(self.peek_kind_at(2), TokenKind::String(_)))
                            || self.typed_literal_with_modifiers(word)) =>
                {
                    let sql_type = if self.mysql() && word == "timestamp" {
                        self.at += 1;
                        SqlType::Timestamp(None)
                    } else {
                        self.sql_type()?
                    };
                    let TokenKind::String(text) = self.peek_kind() else {
                        return Err(self.unexpected());
                    };
                    let operand = Expr {
                        kind: ExprKind::Literal(Literal::String(text.as_ref().to_owned())),
                        position: self.position(),
                    };
                    self.at += 1;
                    if self.oracle()
                        && matches!(sql_type, SqlType::Timestamp(_) | SqlType::TimestampTz(_))
                    {
                        return Ok(oracle::ansi_literal(word == "date", operand, position));
                    }
                    let sql_type = match sql_type {
                        SqlType::Interval {
                            fields: None,
                            precision,
                        } if self.postgresql() => {
                            let fields = self.interval_fields()?;
                            let precision = match fields {
                                Some(fields) if fields.ends_in_seconds() && precision.is_none() => {
                                    self.time_precision(position, "interval")?
                                }
                                _ => precision,
                            };
                            SqlType::Interval { fields, precision }
                        }
                        other => other,
                    };
                    Ok(Expr {
                        kind: ExprKind::Cast {
                            expr: Box::new(operand),
                            sql_type,
                        },
                        position,
                    })
                }
                _ if self.reserved(word) => Err(self.unexpected()),
                _ => self.column_or_function(),
            },
            _ => Err(self.unexpected()),
        }
    }

    fn field_selections(&mut self, mut expr: Expr) -> SqlResult<Expr> {
        while self.peek_kind() == &TokenKind::Dot {
            self.at += 1;
            if self.is_operator("*") {
                return Err(self.not_supported("(expression).* outside FROM"));
            }
            let field = self.name()?;
            self.depth += 1;
            if self.depth > MAX_NESTING {
                return Err(too_deep(field.position));
            }
            let position = expr.position;
            expr = Expr {
                kind: ExprKind::Function {
                    name: crate::records::FIELD_FUNCTION.to_owned(),
                    arguments: vec![
                        expr,
                        Expr {
                            kind: ExprKind::Literal(Literal::String(field.text)),
                            position: field.position,
                        },
                    ],
                },
                position,
            };
        }
        Ok(expr)
    }

    fn is_regclass_type(&mut self) -> bool {
        let qualified = self.is_word("pg_catalog") && self.peek_kind_at(1) == &TokenKind::Dot;
        let at = if qualified { 2 } else { 0 };
        let named = match self.peek_kind_at(at) {
            TokenKind::Word(word) => word == "regclass",
            TokenKind::QuotedIdentifier(word) => word == "regclass",
            _ => false,
        };
        if !named
            || matches!(self.peek_kind_at(at + 1), TokenKind::LeftBracket)
            || self.is_word_at(at + 1, "array")
        {
            return false;
        }
        self.at += at + 1;
        true
    }

    fn column_or_function(&mut self) -> SqlResult<Expr> {
        let first = self.name()?;
        if self.peek_kind() == &TokenKind::LeftParen {
            return self.function(first);
        }
        if self.postgresql()
            && first.text == "pg_catalog"
            && self.peek_kind() == &TokenKind::Dot
            && self.peek_kind_at(2) == &TokenKind::LeftParen
        {
            self.at += 1;
            let name = self.name()?;
            return self.function(name);
        }
        if self.sqlserver()
            && crate::sqlserver_spatial::is_spatial_type(&first.text)
            && self.take(&TokenKind::DoubleColon)
        {
            let method = self.name()?;
            self.expect(&TokenKind::LeftParen)?;
            let mut arguments = Vec::new();
            if !self.take(&TokenKind::RightParen) {
                loop {
                    arguments.push(self.expression()?);
                    if !self.take(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RightParen)?;
            }
            return crate::sqlserver_spatial::static_call(
                &first.text,
                &method.text,
                arguments,
                method.position,
            );
        }
        if self.sqlserver()
            && first.text.eq_ignore_ascii_case("hierarchyid")
            && self.take(&TokenKind::DoubleColon)
        {
            let method = self.name()?;
            let Some(function) = crate::sqlserver_hierarchy::static_function(&method.text) else {
                return Err(self.not_supported(&format!("hierarchyid::{}", method.text)));
            };
            return self.function(Name {
                text: function.to_owned(),
                position: method.position,
            });
        }
        if self.oracle()
            && self.peek_kind() == &TokenKind::Dot
            && (self.is_word_at(1, "nextval") || self.is_word_at(1, "currval"))
            && self.peek_kind_at(2) != &TokenKind::LeftParen
        {
            let function = if self.is_word_at(1, "nextval") {
                "oracle_nextval"
            } else {
                "oracle_currval"
            };
            self.at += 2;
            return Ok(Expr {
                kind: ExprKind::Function {
                    name: function.to_owned(),
                    arguments: vec![Expr {
                        kind: ExprKind::Literal(Literal::String(first.text)),
                        position: first.position,
                    }],
                },
                position: first.position,
            });
        }
        if self.postgresql()
            && first.text == crate::schemas::INFORMATION_SCHEMA
            && self.peek_kind() == &TokenKind::Dot
            && self.is_word_at(1, crate::records::EXPAND_ARRAY_FUNCTION)
            && self.peek_kind_at(2) == &TokenKind::LeftParen
        {
            self.at += 1;
            let name = self.name()?;
            return self.function(name);
        }
        if self.take(&TokenKind::Dot) {
            if self.is_operator("*") {
                return Err(self.not_supported("a qualified * outside the select list"));
            }
            let column = self.name()?;
            if self.sqlserver()
                && !first.text.eq_ignore_ascii_case("dbo")
                && let Some(function) = if self.peek_kind() == &TokenKind::LeftParen {
                    crate::sqlserver_spatial::method_function(&column.text)
                } else {
                    None
                }
            {
                let target = Expr {
                    kind: ExprKind::Column {
                        qualifier: None,
                        name: first.text,
                    },
                    position: first.position,
                };
                return self.hierarchy_method(target, function, column.position);
            }
            if self.sqlserver()
                && self.peek_kind() != &TokenKind::LeftParen
                && self.peek_kind() != &TokenKind::Dot
                && matches!(
                    column.text.to_ascii_lowercase().as_str(),
                    "stx" | "sty" | "stsrid"
                )
                && let Some(function) = crate::sqlserver_spatial::property_function(&column.text)
            {
                let target = Expr {
                    kind: ExprKind::Column {
                        qualifier: None,
                        name: first.text,
                    },
                    position: first.position,
                };
                return Ok(Expr {
                    kind: ExprKind::Function {
                        name: function.to_owned(),
                        arguments: vec![target],
                    },
                    position: column.position,
                });
            }
            if self.sqlserver()
                && self.peek_kind() == &TokenKind::LeftParen
                && !first.text.eq_ignore_ascii_case("dbo")
                && let Some(function) = crate::sqlserver_hierarchy::method_function(&column.text)
            {
                let target = Expr {
                    kind: ExprKind::Column {
                        qualifier: None,
                        name: first.text,
                    },
                    position: first.position,
                };
                return self.hierarchy_method(target, function, column.position);
            }
            if self.sqlserver()
                && self.peek_kind() == &TokenKind::LeftParen
                && !first.text.eq_ignore_ascii_case("dbo")
                && sqlserver_xml::is_xml_method(&column.text)
            {
                let target = Expr {
                    kind: ExprKind::Column {
                        qualifier: None,
                        name: first.text,
                    },
                    position: first.position,
                };
                return self.sqlserver_xml_method(target, &column);
            }
            if self.sqlserver() && self.peek_kind() == &TokenKind::LeftParen {
                return self.sqlserver_user_function(first, column);
            }
            if self.postgresql() && self.peek_kind() == &TokenKind::LeftParen {
                return self.function(Name {
                    text: crate::schemas::written_qualified(&first.text, &column.text),
                    position: first.position,
                });
            }
            if self.oracle()
                && self.peek_kind() == &TokenKind::LeftParen
                && let Some((internal, least, most)) = crate::oracle_packages::internal_name(
                    &first.text.to_ascii_lowercase(),
                    &column.text.to_ascii_lowercase(),
                )
                .or_else(|| {
                    crate::oracle_more_packages::internal_name(
                        &first.text.to_ascii_lowercase(),
                        &column.text.to_ascii_lowercase(),
                    )
                })
            {
                return self.oracle_package_call(internal, least, most, &column);
            }
            if self.oracle()
                && self.peek_kind() != &TokenKind::LeftParen
                && let Some(value) = crate::oracle_more_packages::constant(
                    &first.text.to_ascii_lowercase(),
                    &column.text.to_ascii_lowercase(),
                )
            {
                return Ok(crate::ast::Expr {
                    kind: crate::ast::ExprKind::Literal(crate::ast::Literal::Integer(value)),
                    position: first.position,
                });
            }
            if self.oracle()
                && self.peek_kind() != &TokenKind::LeftParen
                && crate::oracle_more_packages::takes_no_parentheses(
                    &first.text.to_ascii_lowercase(),
                    &column.text.to_ascii_lowercase(),
                )
                && let Some((internal, _, _)) = crate::oracle_more_packages::internal_name(
                    &first.text.to_ascii_lowercase(),
                    &column.text.to_ascii_lowercase(),
                )
            {
                return Ok(crate::ast::Expr {
                    kind: crate::ast::ExprKind::OracleFunction {
                        name: internal,
                        arguments: Vec::new(),
                    },
                    position: first.position,
                });
            }
            if self.oracle() && self.peek_kind() == &TokenKind::LeftParen {
                let qualifier = if swap_uniform_case(&first.text) == self.oracle_user() {
                    self.oracle_user_schema()
                } else {
                    first.text
                };
                return self.function(Name {
                    text: crate::schemas::written_qualified(&qualifier, &column.text),
                    position: first.position,
                });
            }
            if self.peek_kind() == &TokenKind::Dot
                && matches!(
                    self.peek_kind_at(1),
                    TokenKind::Word(_) | TokenKind::QuotedIdentifier(_)
                )
                && !matches!(self.peek_kind_at(2), TokenKind::Dot | TokenKind::LeftParen)
            {
                self.at += 1;
                let table = column;
                let column = self.name()?;
                return Ok(Expr {
                    kind: ExprKind::Column {
                        qualifier: Some(table.text),
                        name: column.text,
                    },
                    position: first.position,
                });
            }
            if self.sqlserver()
                && self.peek_kind() == &TokenKind::Dot
                && let TokenKind::Word(word) = self.peek_kind_at(1)
                && let Some(function) = if self.peek_kind_at(2) == &TokenKind::LeftParen {
                    crate::sqlserver_spatial::method_function(word.as_ref())
                } else if matches!(word.to_ascii_lowercase().as_str(), "stx" | "sty" | "stsrid") {
                    crate::sqlserver_spatial::property_function(word.as_ref())
                } else {
                    None
                }
            {
                let with_arguments = self.peek_kind_at(2) == &TokenKind::LeftParen;
                self.at += 2;
                let target = Expr {
                    kind: ExprKind::Column {
                        qualifier: Some(first.text),
                        name: column.text,
                    },
                    position: first.position,
                };
                if with_arguments {
                    return self.hierarchy_method(target, function, column.position);
                }
                return Ok(Expr {
                    kind: ExprKind::Function {
                        name: function.to_owned(),
                        arguments: vec![target],
                    },
                    position: column.position,
                });
            }
            if self.sqlserver()
                && self.peek_kind() == &TokenKind::Dot
                && self.peek_kind_at(2) == &TokenKind::LeftParen
                && let TokenKind::Word(word) = self.peek_kind_at(1)
                && let Some(function) = crate::sqlserver_hierarchy::method_function(word.as_ref())
            {
                self.at += 2;
                let target = Expr {
                    kind: ExprKind::Column {
                        qualifier: Some(first.text),
                        name: column.text,
                    },
                    position: first.position,
                };
                return self.hierarchy_method(target, function, column.position);
            }
            if self.sqlserver() && self.peek_kind() == &TokenKind::Dot && self.at_xml_method(1) {
                self.at += 1;
                let method = self.name()?;
                let target = Expr {
                    kind: ExprKind::Column {
                        qualifier: Some(first.text),
                        name: column.text,
                    },
                    position: first.position,
                };
                return self.sqlserver_xml_method(target, &method);
            }
            if self.peek_kind() == &TokenKind::Dot || self.peek_kind() == &TokenKind::LeftParen {
                return Err(self.not_supported("names with more than three parts"));
            }
            return Ok(Expr {
                kind: ExprKind::Column {
                    qualifier: Some(first.text),
                    name: column.text,
                },
                position: first.position,
            });
        }
        Ok(Expr {
            kind: ExprKind::Column {
                qualifier: None,
                name: first.text,
            },
            position: first.position,
        })
    }

    fn clock_function(&mut self, word: &str, position: usize) -> SqlResult<Expr> {
        if word != "current_date" && self.take(&TokenKind::LeftParen) {
            let TokenKind::Integer(_) = self.peek_kind() else {
                return Err(self.unexpected());
            };
            self.at += 1;
            self.expect(&TokenKind::RightParen)?;
        }
        Ok(Expr {
            kind: ExprKind::Function {
                name: word.to_owned(),
                arguments: Vec::new(),
            },
            position,
        })
    }

    fn extract(&mut self, name: Name) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let field = match self.peek_kind() {
            TokenKind::Word(word) => word.to_ascii_lowercase(),
            TokenKind::QuotedIdentifier(word) if self.postgresql() => word.clone(),
            TokenKind::String(text) if self.postgresql() => text.to_string(),
            _ => return Err(self.unexpected()),
        };
        let field_position = self.position();
        let internal = if self.mysql() {
            if !crate::datetime::MYSQL_UNITS.contains(&field.as_str()) {
                return Err(self.unexpected());
            }
            "mysql_extract"
        } else if self.oracle() {
            if !crate::datetime::ORACLE_FIELDS.contains(&field.as_str()) {
                return Err(
                    SqlError::new(SqlState::SYNTAX_ERROR, "missing right parenthesis")
                        .with_oracle_code(907)
                        .at(field_position),
                );
            }
            "oracle_extract"
        } else {
            "extract"
        };
        self.at += 1;
        self.expect_word("from")?;
        let source = self.expression()?;
        self.expect(&TokenKind::RightParen)?;
        Ok(Expr {
            kind: ExprKind::Function {
                name: internal.to_owned(),
                arguments: vec![
                    Expr {
                        kind: ExprKind::Literal(Literal::String(field)),
                        position: field_position,
                    },
                    source,
                ],
            },
            position: name.position,
        })
    }

    fn function(&mut self, name: Name) -> SqlResult<Expr> {
        let shown = name.text.clone();
        let mut expr = self.function_call(name)?;
        if self.postgresql()
            && let ExprKind::Function { name, arguments } = &mut expr.kind
            && let Some(overload) = crate::server_functions::overload(name, arguments.len())
        {
            overload.clone_into(name);
        }
        if self.keep_follows() {
            return self.oracle_keep(expr);
        }
        self.call_clauses(expr, &shown)
    }

    fn st_as_mvt(&mut self, name: Name) -> SqlResult<Expr> {
        let position = name.position;
        self.expect(&TokenKind::LeftParen)?;
        let row = self.expression()?;
        let mut options = Vec::new();
        while self.take(&TokenKind::Comma) {
            options.push(self.expression()?);
        }
        self.expect(&TokenKind::RightParen)?;
        if options.len() > 4 {
            return Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                "function st_asmvt takes a row and at most four options",
            )
            .at(position));
        }
        let rows = Expr {
            kind: ExprKind::Aggregate {
                function: AggregateFunction::JsonAgg,
                argument: Some(Box::new(row)),
                distinct: false,
            },
            position,
        };
        let mut arguments = vec![rows];
        arguments.extend(options);
        Ok(Expr {
            kind: ExprKind::Function {
                name: crate::geo_functions::MVT_ENCODE.to_owned(),
                arguments,
            },
            position,
        })
    }

    fn function_call(&mut self, mut name: Name) -> SqlResult<Expr> {
        if self.postgresql() && name.text == "int_array_aggregate" {
            "array_agg".clone_into(&mut name.text);
        }
        if self.stored_conditions && name.text == crate::row_security::ORACLE_PREDICATE {
            return self.stored_oracle_predicate();
        }
        if self.stored_conditions && name.text == crate::row_security::ORACLE_DYNAMIC_PREDICATE {
            return self.stored_oracle_dynamic_predicate(name.position);
        }
        if let Some(expr) = self.grouping_operation(&name)? {
            return Ok(expr);
        }
        if self.postgresql()
            && name.text == "merge_action"
            && self.peek_kind() == &TokenKind::LeftParen
            && self.peek_kind_at(1) == &TokenKind::RightParen
        {
            self.at += 2;
            return Ok(Expr {
                kind: ExprKind::Function {
                    name: crate::merge::MERGE_ACTION.to_owned(),
                    arguments: Vec::new(),
                },
                position: name.position,
            });
        }
        if self.postgresql() && matches!(name.text.as_str(), "first" | "last") {
            return self.first_or_last_by_time(name);
        }
        if name.text == "extract" && !self.sqlite() {
            return self.extract(name);
        }
        if let Some(expr) = self.sql_json_function(&name)? {
            return Ok(expr);
        }
        if let Some(expr) = self.xml_function(&name)? {
            return Ok(expr);
        }
        if (self.postgresql() || self.oracle())
            && let Some(function) = AggregateFunction::hypothetical_named(&name.text)
            && self.within_group_follows_arguments()
        {
            return self.hypothetical_set_aggregate(&name, function);
        }
        if (self.postgresql() || self.oracle())
            && AggregateFunction::hypothetical_named(&name.text).is_some()
            && let Some(error) = self.hypothetical_set_aggregate_without_within_group(&name)
        {
            return Err(error);
        }
        if let Some((function, computed_in_double)) = self.statistical_aggregate(&name.text) {
            if self.is_word_at(1, "distinct")
                && !self.statistical_aggregate_takes_distinct(&name.text)
            {
                self.at += 1;
                return Err(self.distinct_refused());
            }
            let expr = self.aggregate(name, function)?;
            return Ok(if computed_in_double {
                argument_in_double(expr)
            } else {
                expr
            });
        }
        if (self.postgresql() || self.oracle())
            && let Some(function) = AggregateFunction::bivariate_named(&name.text)
            && (self.oracle()
                || !matches!(
                    function,
                    AggregateFunction::CorrS | AggregateFunction::CorrK
                ))
        {
            return self.bivariate_aggregate(&name, function);
        }
        if self.mysql()
            && let Some(expr) = self.mysql_sequence_function(&name)?
        {
            return Ok(expr);
        }
        if self.mysql()
            && let Some(expr) = self.mysql_date_function(&name)?
        {
            return Ok(expr);
        }
        if self.mysql()
            && let Some(expr) = self.mysql_function(&name)?
        {
            return Ok(expr);
        }
        if self.sqlite()
            && let Some(expr) = self.sqlite_function(&name)?
        {
            return Ok(expr);
        }
        if self.oracle()
            && let Some(expr) = self.oracle_function(&name)?
        {
            return Ok(expr);
        }
        if self.sqlserver()
            && let Some(expr) = self.sqlserver_function(&name)?
        {
            return Ok(expr);
        }
        if self.postgresql()
            && let Some(expr) = self.reg_function_cast(&name)?
        {
            return Ok(expr);
        }
        let text = name.text.as_str();
        let postgresql_only = (!self.postgresql() && is_postgresql_only(text))
            || (self.mysql() && NOT_IN_MYSQL.contains(&text))
            || (self.sqlite() && NOT_IN_SQLITE.contains(&text));
        if postgresql_only
            || INTERNAL_FUNCTIONS.contains(&name.text.as_str())
            || crate::square_root::INTERNAL_NAMES.contains(&text)
            || crate::mysql_date_functions::INTERNAL_NAMES.contains(&text)
            || crate::mysql_named_locks::INTERNAL_NAMES.contains(&text)
            || crate::xml_functions::INTERNAL_NAMES.contains(&text)
        {
            return Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!("function {}() does not exist", name.text),
            )
            .with_hint(
                "No function matches the given name and argument types. You might need to add explicit type casts.",
            )
            .at(name.position));
        }
        if text == "substring" && self.postgresql() {
            return self.substring(name);
        }
        if text == "trim" && self.postgresql() {
            return self.postgresql_trim(name);
        }
        if text == "string_agg" && self.postgresql() {
            return self.string_agg(name);
        }
        if text == "match" && self.mysql() && self.peek_kind() == &TokenKind::LeftParen {
            return self.mysql_match(&name);
        }
        if (text.eq_ignore_ascii_case("contains") || text.eq_ignore_ascii_case("freetext"))
            && self.sqlserver()
            && self.peek_kind() == &TokenKind::LeftParen
        {
            let function = if text.eq_ignore_ascii_case("contains") {
                crate::sqlserver_fulltext::CONTAINS_FUNCTION
            } else {
                crate::sqlserver_fulltext::FREETEXT_FUNCTION
            };
            return self.sqlserver_full_text(&name, function);
        }
        if text == "group_concat"
            && (self.sqlite() || self.mysql())
            && self.peek_kind() == &TokenKind::LeftParen
        {
            return self.group_concat(&name);
        }
        if self.sqlite()
            && self.peek_kind() == &TokenKind::LeftParen
            && let Some(expr) = self.sqlite_newer_aggregate(&name)?
        {
            return Ok(expr);
        }
        if text == "total" && self.sqlite() && self.peek_kind() == &TokenKind::LeftParen {
            return self.sqlite_total(&name);
        }
        if (text == "jsonb_group_array" || text == "jsonb_group_object")
            && self.sqlite()
            && self.peek_kind() == &TokenKind::LeftParen
        {
            let plain = Name {
                text: text.replacen("jsonb", "json", 1),
                position: name.position,
            };
            let expr = self.sqlite_json_aggregate(&plain)?;
            return Ok(Expr {
                position: expr.position,
                kind: ExprKind::SqliteFunction {
                    name: "sqlite_jsonb",
                    arguments: vec![expr],
                },
            });
        }
        if (text == "json_group_array" || text == "json_group_object")
            && self.sqlite()
            && self.peek_kind() == &TokenKind::LeftParen
        {
            return self.sqlite_json_aggregate(&name);
        }
        if self.postgresql()
            && let Some(expr) = self.postgresql_function(&name)?
        {
            return Ok(expr);
        }
        if self.mysql()
            && matches!(name.text.as_str(), "json_arrayagg" | "json_objectagg")
            && self.peek_kind() == &TokenKind::LeftParen
        {
            let renamed = Name {
                text: if name.text == "json_arrayagg" {
                    "jsonb_agg"
                } else {
                    "jsonb_object_agg"
                }
                .to_owned(),
                position: name.position,
            };
            if let Some(expr) = self.postgresql_function(&renamed)? {
                return Ok(expr);
            }
        }
        if !self.sqlite()
            && !self.oracle()
            && let Some(expr) = self.session_function(&name)?
        {
            return Ok(expr);
        }
        if self.postgresql() && name.text == "st_asmvt" && self.peek_kind() == &TokenKind::LeftParen
        {
            return self.st_as_mvt(name);
        }
        if self.peek_kind() == &TokenKind::LeftParen
            && crate::native_functions::aggregate_defined(&name.text)
        {
            return self.native_aggregate(name);
        }
        if name.text == "any_value" && self.peek_kind() == &TokenKind::LeftParen {
            if self.mysql() {
                return self.mysql_any_value(name);
            }
            if !self.sqlite() && !self.sqlserver() {
                return self.aggregate(name, AggregateFunction::AnyValue);
            }
        }
        if let Some(function) = AggregateFunction::named(&name.text) {
            let expr = self.aggregate(name, function)?;
            return Ok(if self.sqlite() {
                sqlite::scalar_min_max(expr)
            } else {
                expr
            });
        }
        if self.oracle()
            && name.text.eq_ignore_ascii_case("stats_mode")
            && self.peek_kind() == &TokenKind::LeftParen
        {
            return self.stats_mode(&name);
        }
        if !self.mysql()
            && !self.sqlite()
            && let Some(function) = AggregateFunction::ordered_set_named(&name.text)
        {
            return self.ordered_set_aggregate(name, function);
        }
        if AGGREGATES.contains(&name.text.as_str()) {
            return Err(SqlError::not_supported(format!(
                "aggregate functions such as {}() are not supported yet",
                name.text
            ))
            .at(name.position));
        }
        self.expect(&TokenKind::LeftParen)?;
        let mut arguments = Vec::new();
        let mut named: Vec<(Name, Expr)> = Vec::new();
        if !self.take(&TokenKind::RightParen) {
            if self.is_word("distinct") || self.is_operator("*") {
                return Err(self.not_supported("DISTINCT and * arguments"));
            }
            loop {
                if let Some(parameter) = self.named_argument_name()? {
                    let value = self.expression()?;
                    named.push((parameter, value));
                } else if let Some((parameter, _)) = named.first() {
                    return Err(SqlError::syntax(
                        "positional argument cannot follow named argument",
                        parameter.position,
                    ));
                } else {
                    arguments.push(self.expression()?);
                }
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
        }
        if self.postgresql()
            && named.is_empty()
            && arguments.len() == 2
            && matches!(name.text.as_str(), "first" | "last")
            && !self.is_word("over")
            && !self.is_word("filter")
        {
            return Ok(time_ordered_pick(name, arguments));
        }
        if self.is_word("over")
            && named.is_empty()
            && let Some(function) = crate::window::WindowFunction::named(&name.text)
        {
            return self.window_call(function, arguments, None, &name);
        }
        if self.is_word("filter")
            && self.peek_kind_at(1) == &TokenKind::LeftParen
            && named.is_empty()
            && let Some(function) = crate::window::WindowFunction::named(&name.text)
        {
            let filter = self.aggregate_filter()?;
            return self.window_call(function, arguments, Some(filter), &name);
        }
        if !named.is_empty() {
            if let Some(parameters) = crate::server_functions::parameter_names(&name.text) {
                arguments = placed_arguments(&name, &parameters, arguments, named)?;
                return Ok(Expr {
                    kind: ExprKind::Function {
                        name: name.text,
                        arguments,
                    },
                    position: name.position,
                });
            }
            if self.postgresql()
                && !NAMED_PARAMETERS
                    .iter()
                    .any(|(known, _)| *known == name.text)
            {
                let mut names: Vec<Option<String>> = vec![None; arguments.len()];
                for (parameter, value) in named {
                    names.push(Some(parameter.text));
                    arguments.push(value);
                }
                return Ok(crate::routines::marked_call(
                    name.text,
                    names,
                    arguments,
                    name.position,
                ));
            }
            arguments = named_arguments(&name, arguments, named)?;
        }
        Ok(Expr {
            kind: ExprKind::Function {
                name: name.text,
                arguments,
            },
            position: name.position,
        })
    }

    fn named_argument_name(&mut self) -> SqlResult<Option<Name>> {
        if !(self.postgresql() || self.oracle())
            || self.peek_kind_at(1) != &TokenKind::Operator("=>")
        {
            return Ok(None);
        }
        let parameter = self.name()?;
        self.at += 1;
        Ok(Some(parameter))
    }

    fn substring(&mut self, name: Name) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let mut arguments = vec![self.expression()?];
        if self.take_word("similar") {
            let pattern = self.expression()?;
            self.expect_word("escape")?;
            let escape = self.expression()?;
            self.expect(&TokenKind::RightParen)?;
            let position = pattern.position;
            arguments.push(Expr {
                kind: ExprKind::Function {
                    name: "similar_substring_pattern".to_owned(),
                    arguments: vec![pattern, escape],
                },
                position,
            });
            return Ok(Expr {
                kind: ExprKind::Function {
                    name: name.text,
                    arguments,
                },
                position: name.position,
            });
        }
        if self.take_word("from") {
            arguments.push(self.expression()?);
            if self.take_word("for") {
                arguments.push(self.expression()?);
            }
        } else if self.take_word("for") {
            arguments.push(Expr {
                kind: ExprKind::Literal(Literal::Integer(1)),
                position: name.position,
            });
            arguments.push(self.expression()?);
        } else {
            while self.take(&TokenKind::Comma) {
                arguments.push(self.expression()?);
            }
        }
        self.expect(&TokenKind::RightParen)?;
        Ok(Expr {
            kind: ExprKind::Function {
                name: name.text,
                arguments,
            },
            position: name.position,
        })
    }

    fn aggregate(&mut self, name: Name, function: AggregateFunction) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let (argument, distinct) = if self.is_operator("*") {
            self.at += 1;
            if function != AggregateFunction::Count {
                return Err(SqlError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!(
                        "{}(*) specified, but {} is not a parameterless aggregate function",
                        name.text, name.text
                    ),
                )
                .at(name.position));
            }
            (None, false)
        } else if self.peek_kind() == &TokenKind::RightParen {
            return Err(SqlError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!(
                    "{}(*) must be used to call a parameterless aggregate function",
                    name.text
                ),
            )
            .at(name.position));
        } else {
            let distinct = self.take_word("distinct");
            if !distinct {
                self.take_word("all");
            }
            let first = self.expression()?;
            if self.peek_kind() == &TokenKind::Comma {
                let mut arguments = vec![first];
                while self.take(&TokenKind::Comma) {
                    arguments.push(self.expression()?);
                }
                self.expect(&TokenKind::RightParen)?;
                return Ok(Expr {
                    kind: ExprKind::Function {
                        name: name.text,
                        arguments,
                    },
                    position: name.position,
                });
            }
            (Some(Box::new(self.aggregate_order(first)?)), distinct)
        };
        self.expect(&TokenKind::RightParen)?;
        Ok(Expr {
            kind: ExprKind::Aggregate {
                function,
                argument,
                distinct,
            },
            position: name.position,
        })
    }

    fn native_aggregate(&mut self, name: Name) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let mut inputs = Vec::new();
        let mut distinct = false;
        if self.is_operator("*") {
            self.at += 1;
        } else if self.peek_kind() != &TokenKind::RightParen {
            distinct = self.take_word("distinct");
            if !distinct {
                self.take_word("all");
            }
            loop {
                inputs.push(self.expression()?);
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect(&TokenKind::RightParen)?;
        if distinct && inputs.len() != 1 {
            return Err(SqlError::syntax(
                "DISTINCT aggregates must have exactly one argument",
                name.position,
            )
            .with_sqlite_code(1));
        }
        Ok(Expr {
            kind: ExprKind::Aggregate {
                function: AggregateFunction::Native,
                argument: Some(Box::new(crate::native_functions::aggregate_call(
                    name.text,
                    inputs,
                    name.position,
                ))),
                distinct,
            },
            position: name.position,
        })
    }

    fn mysql_any_value(&mut self, name: Name) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let argument = self.expression()?;
        self.expect(&TokenKind::RightParen)?;
        Ok(Expr {
            kind: ExprKind::Function {
                name: crate::aggregate::MYSQL_ANY_VALUE.to_owned(),
                arguments: vec![argument],
            },
            position: name.position,
        })
    }

    fn statistical_aggregate(&self, name: &str) -> Option<(AggregateFunction, bool)> {
        let function = match (self.dialect, name) {
            (Dialect::PostgreSql, "stddev") => AggregateFunction::Stddev,
            (Dialect::PostgreSql, "variance") => AggregateFunction::Variance,
            (Dialect::Oracle, "stddev") => AggregateFunction::OracleStddev,
            (Dialect::Oracle, "variance") => AggregateFunction::OracleVariance,
            (Dialect::PostgreSql | Dialect::Oracle | Dialect::MySql, "stddev_samp")
            | (Dialect::SqlServer, "stdev") => AggregateFunction::StddevSamp,
            (Dialect::PostgreSql | Dialect::Oracle, "stddev_pop")
            | (Dialect::MySql, "std" | "stddev" | "stddev_pop")
            | (Dialect::SqlServer, "stdevp") => AggregateFunction::StddevPop,
            (Dialect::PostgreSql | Dialect::Oracle | Dialect::MySql, "var_samp")
            | (Dialect::SqlServer, "var") => AggregateFunction::VarSamp,
            (Dialect::PostgreSql | Dialect::Oracle, "var_pop")
            | (Dialect::MySql, "variance" | "var_pop")
            | (Dialect::SqlServer, "varp") => AggregateFunction::VarPop,
            _ => return None,
        };
        Some((
            function,
            matches!(self.dialect, Dialect::MySql | Dialect::SqlServer),
        ))
    }

    fn statistical_aggregate_takes_distinct(&self, name: &str) -> bool {
        match self.dialect {
            Dialect::MySql => false,
            Dialect::Oracle => matches!(name, "stddev" | "variance"),
            _ => true,
        }
    }

    fn distinct_refused(&self) -> SqlError {
        if self.oracle() {
            return SqlError::new(
                SqlState::SYNTAX_ERROR,
                "DISTINCT option not allowed for this function",
            )
            .with_oracle_code(30482)
            .at(self.position());
        }
        self.unexpected()
    }

    fn within_group_follows_arguments(&self) -> bool {
        self.after_arguments().is_some_and(|after| {
            self.is_word_at(after, "within") && self.is_word_at(after + 1, "group")
        })
    }

    fn after_arguments(&self) -> Option<usize> {
        if self.peek_kind() != &TokenKind::LeftParen {
            return None;
        }
        let mut depth = 0usize;
        let mut ahead = 0usize;
        while self.at + ahead < self.tokens.len() {
            match self.peek_kind_at(ahead) {
                TokenKind::LeftParen => depth += 1,
                TokenKind::RightParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(ahead + 1);
                    }
                }
                TokenKind::End => return None,
                _ => {}
            }
            ahead += 1;
        }
        None
    }

    fn hypothetical_set_aggregate_without_within_group(&self, name: &Name) -> Option<SqlError> {
        let after = self.after_arguments()?;
        if after <= 2 || self.is_word_at(after, "over") {
            return None;
        }
        Some(if self.oracle() {
            SqlError::syntax("missing WITHIN keyword", name.position).with_oracle_code(2000)
        } else {
            SqlError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!(
                    "WITHIN GROUP is required for ordered-set aggregate {}",
                    name.text
                ),
            )
            .at(name.position)
        })
    }

    /// TimescaleDB's `first(value, time)` and `last(value, time)`: the value of the row with the
    /// earliest or latest time, as the first element of `array_agg(value ORDER BY time)`.
    fn first_or_last_by_time(&mut self, name: Name) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let value = self.expression()?;
        self.expect(&TokenKind::Comma)?;
        let time = self.expression()?;
        self.expect(&TokenKind::RightParen)?;
        let position = name.position;
        let order = vec![crate::ast::OrderItem {
            expr: time,
            descending: name.text == "last",
            nulls_first: Some(false),
        }];
        let collected = Expr {
            kind: ExprKind::Aggregate {
                function: AggregateFunction::ArrayAgg,
                argument: Some(Box::new(crate::aggregate::ordered_arguments(value, order))),
                distinct: false,
            },
            position,
        };
        Ok(Expr {
            kind: ExprKind::Function {
                name: "array_subscript".to_owned(),
                arguments: vec![
                    collected,
                    Expr {
                        kind: ExprKind::Literal(Literal::Integer(1)),
                        position,
                    },
                ],
            },
            position,
        })
    }

    fn aggregate_order(&mut self, argument: Expr) -> SqlResult<Expr> {
        if !self.take_word("order") {
            return Ok(argument);
        }
        self.expect_word("by")?;
        let order = self.order_items()?;
        Ok(crate::aggregate::ordered_arguments(argument, order))
    }

    fn cast(&mut self) -> SqlResult<Expr> {
        let position = self.position();
        self.at += 1;
        self.expect(&TokenKind::LeftParen)?;
        let expr = self.expression()?;
        self.expect_word("as")?;
        if self.sqlite() {
            let name = self.sqlite_cast_function()?;
            self.expect(&TokenKind::RightParen)?;
            return Ok(Expr {
                kind: ExprKind::SqliteFunction {
                    name,
                    arguments: vec![expr],
                },
                position,
            });
        }
        if self.postgresql() && self.is_regclass_type() {
            self.expect(&TokenKind::RightParen)?;
            return Ok(regclass_cast(expr, position));
        }
        self.bit_length = None;
        let sql_type = self.cast_type()?;
        let bit_length = self.bit_length.take();
        if self.oracle() && self.take_word("default") {
            let fallback = self.expression()?;
            self.expect_word("on")?;
            self.expect_word("conversion")?;
            self.expect_word("error")?;
            if self.peek_kind() == &TokenKind::Comma {
                return Err(SqlError::not_supported(
                    "CAST ... DEFAULT ... ON CONVERSION ERROR with a format model",
                )
                .at(position));
            }
            self.expect(&TokenKind::RightParen)?;
            return Ok(crate::oracle_functions::type_carrying_call(
                crate::oracle_functions::CAST_WITH_DEFAULT,
                vec![expr, fallback],
                sql_type,
                position,
            ));
        }
        self.expect(&TokenKind::RightParen)?;
        let cast = Expr {
            kind: ExprKind::Cast {
                expr: Box::new(expr),
                sql_type,
            },
            position,
        };
        Ok(match bit_length {
            Some(length) if crate::bit_strings::is_bit_type(sql_type) => {
                crate::bit_strings::fitted_cast(cast, length)
            }
            _ => cast,
        })
    }

    fn reg_function_cast(&mut self, name: &Name) -> SqlResult<Option<Expr>> {
        let Some(sql_type @ SqlType::Catalog(crate::pg_catalog::CatalogType::Reg(kind))) =
            crate::pg_catalog::cast_type_named(&name.text)
        else {
            return Ok(None);
        };
        if self.peek_kind_at(1) == &TokenKind::RightParen {
            return Ok(None);
        }
        self.expect(&TokenKind::LeftParen)?;
        let expr = self.expression()?;
        self.expect(&TokenKind::RightParen)?;
        Ok(Some(if kind == crate::pg_catalog::RegKind::Class {
            regclass_cast(expr, name.position)
        } else {
            Expr {
                kind: ExprKind::Cast {
                    expr: Box::new(expr),
                    sql_type,
                },
                position: name.position,
            }
        }))
    }

    fn case(&mut self) -> SqlResult<Expr> {
        let position = self.position();
        self.at += 1;
        let operand = if self.is_word("when") {
            None
        } else {
            Some(Box::new(self.expression()?))
        };
        let mut branches = Vec::new();
        while self.take_word("when") {
            let condition = self.expression()?;
            let condition = if operand.is_none() {
                self.condition(condition)
            } else {
                condition
            };
            self.expect_word("then")?;
            let result = self.expression()?;
            branches.push((condition, result));
        }
        if branches.is_empty() {
            return Err(self.unexpected());
        }
        let otherwise = if self.take_word("else") {
            Some(Box::new(self.expression()?))
        } else {
            None
        };
        self.expect_word("end")?;
        Ok(Expr {
            kind: ExprKind::Case {
                operand,
                branches,
                otherwise,
            },
            position,
        })
    }

    fn binary_operand(&mut self) -> SqlResult<Expr> {
        self.expression_above(Level::Other)
    }
}

fn regclass_cast(expr: Expr, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Function {
            name: "regclass_cast".to_owned(),
            arguments: vec![expr],
        },
        position,
    }
}

fn is_clause_word(word: &str) -> bool {
    matches!(
        word,
        "where"
            | "order"
            | "limit"
            | "offset"
            | "group"
            | "having"
            | "qualify"
            | "join"
            | "inner"
            | "left"
            | "right"
            | "full"
            | "cross"
            | "natural"
            | "set"
            | "returning"
            | "union"
            | "intersect"
            | "except"
            | "fetch"
            | "for"
            | "window"
            | "using"
            | "on"
            | "values"
            | "default"
            | "select"
            | "into"
            | "is"
            | "isnull"
            | "notnull"
            | "between"
            | "like"
            | "ilike"
            | "similar"
            | "escape"
    )
}

fn negated_if(expr: Expr, negated: bool, position: usize) -> Expr {
    if !negated {
        return expr;
    }
    Expr {
        kind: ExprKind::Unary(UnaryOperator::Not, Box::new(expr)),
        position,
    }
}

fn commuted(operator: BinaryOperator) -> BinaryOperator {
    match operator {
        BinaryOperator::Less => BinaryOperator::Greater,
        BinaryOperator::LessOrEqual => BinaryOperator::GreaterOrEqual,
        BinaryOperator::Greater => BinaryOperator::Less,
        BinaryOperator::GreaterOrEqual => BinaryOperator::LessOrEqual,
        other => other,
    }
}

fn truth(expr: Expr, test: TruthTest, negated: bool) -> ExprKind {
    ExprKind::IsTruth {
        expr: Box::new(expr),
        test,
        negated,
    }
}

fn cast_with_element_modifier(array_cast: Expr, element_type: SqlType) -> Expr {
    if !matches!(
        element_type,
        SqlType::Varchar(Some(_)) | SqlType::Bpchar(Some(_)) | SqlType::Numeric(Some(_))
    ) {
        return array_cast;
    }
    let position = array_cast.position;
    let element_target = Expr {
        kind: ExprKind::Cast {
            expr: Box::new(Expr {
                kind: ExprKind::Literal(Literal::Null),
                position,
            }),
            sql_type: element_type,
        },
        position,
    };
    Expr {
        kind: ExprKind::Function {
            name: "array_element_cast".to_owned(),
            arguments: vec![array_cast, element_target],
        },
        position,
    }
}

fn elements_cast(expr: Expr, sql_type: SqlType) -> Option<Expr> {
    let position = expr.position;
    let ExprKind::Function { name, arguments } = expr.kind else {
        return None;
    };
    if name != "array_constructor" {
        return None;
    }
    let arguments = arguments
        .into_iter()
        .map(|item| {
            let position = item.position;
            Expr {
                kind: ExprKind::Cast {
                    expr: Box::new(item),
                    sql_type,
                },
                position,
            }
        })
        .collect();
    Some(Expr {
        kind: ExprKind::Function { name, arguments },
        position,
    })
}

/// The arguments of a declared server function in the order of its parameters, NULL for each
/// one before the last that the call leaves out.
fn placed_arguments(
    function: &Name,
    parameters: &[&str],
    positional: Vec<Expr>,
    named: Vec<(Name, Expr)>,
) -> SqlResult<Vec<Expr>> {
    let mut slots: Vec<Option<Expr>> = positional.into_iter().map(Some).collect();
    for (parameter, value) in named {
        let Some(at) = parameters.iter().position(|known| *known == parameter.text) else {
            return Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!(
                    "function {}() has no argument named \"{}\"",
                    function.text, parameter.text
                ),
            )
            .at(parameter.position));
        };
        if slots.len() <= at {
            slots.resize(at + 1, None);
        }
        if slots[at].replace(value).is_some() {
            return Err(SqlError::syntax(
                format!("argument name \"{}\" used more than once", parameter.text),
                parameter.position,
            ));
        }
    }
    Ok(slots
        .into_iter()
        .map(|slot| {
            slot.unwrap_or(Expr {
                kind: ExprKind::Literal(Literal::Null),
                position: function.position,
            })
        })
        .collect())
}

fn named_arguments(
    function: &Name,
    positional: Vec<Expr>,
    named: Vec<(Name, Expr)>,
) -> SqlResult<Vec<Expr>> {
    let undefined = || {
        SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("function {}() does not exist", function.text),
        )
        .with_hint(
            "No function matches the given name and argument types. You might need to add explicit argument names or casts.",
        )
        .at(function.position)
    };
    let Some((_, parameters)) = NAMED_PARAMETERS
        .iter()
        .find(|(name, _)| *name == function.text)
    else {
        return Err(undefined());
    };
    if positional.len() > parameters.len() {
        return Err(undefined());
    }
    let mut slots: Vec<Option<Expr>> = positional.into_iter().map(Some).collect();
    slots.resize(parameters.len(), None);
    for (parameter, value) in named {
        let Some(at) = parameters.iter().position(|known| *known == parameter.text) else {
            return Err(undefined());
        };
        if slots[at].is_some() {
            return Err(SqlError::syntax(
                format!("argument name \"{}\" used more than once", parameter.text),
                parameter.position,
            ));
        }
        slots[at] = Some(value);
    }
    let defaulted = function.text == "make_interval";
    let last_given = slots
        .iter()
        .rposition(Option::is_some)
        .map_or(0, |at| at + 1);
    let mut arguments = Vec::with_capacity(slots.len());
    for (at, slot) in slots.into_iter().enumerate() {
        match slot {
            Some(value) => arguments.push(value),
            None if defaulted => arguments.push(Expr {
                kind: ExprKind::Literal(Literal::Integer(0)),
                position: function.position,
            }),
            None if at >= last_given && function.text == "make_timestamptz" && at == 6 => {}
            None => return Err(undefined()),
        }
    }
    Ok(arguments)
}

fn too_deep(position: usize) -> SqlError {
    SqlError::new(
        SqlState::STATEMENT_TOO_COMPLEX,
        "stack depth limit exceeded",
    )
    .with_hint("The statement nests expressions, or chains operators, more than 64 levels deep.")
    .at(position)
}

/// Every column of a table made `OF` a type, in the type's order: as `declared` when the
/// statement gave it options, and plain otherwise.
fn typed_table_columns(
    attributes: Vec<crate::user_types::Attribute>,
    mut declared: Vec<ColumnDefinition>,
    position: usize,
) -> SqlResult<Vec<ColumnDefinition>> {
    let mut columns = Vec::with_capacity(attributes.len());
    for attribute in attributes {
        let written = declared
            .iter()
            .position(|column| column.name.text == attribute.name);
        columns.push(match written {
            Some(at) => declared.remove(at),
            None => ColumnDefinition::plain(
                Name {
                    text: attribute.name,
                    position,
                },
                attribute.sql_type,
            ),
        });
    }
    match declared.first() {
        Some(again) => Err(SqlError::new(
            SqlState::DUPLICATE_COLUMN,
            format!("column \"{}\" specified more than once", again.name.text),
        )
        .at(again.name.position)),
        None => Ok(columns),
    }
}

fn multiple_primary_keys(table: &Name, position: usize) -> SqlError {
    SqlError::new(
        SqlState::INVALID_TABLE_DEFINITION,
        format!(
            "multiple primary keys for table \"{}\" are not allowed",
            table.text
        ),
    )
    .at(position)
}
