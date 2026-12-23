use crate::arrays::ArrayElement;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::{Conversion, SqlType, Value};

const MAX_NAME_BYTES: usize = 63;

/// A type of PostgreSQL's system catalog: a type of expressions and of the catalog's rows,
/// never the type of a column of a stored table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogType {
    /// `oid`: an object identifier, an unsigned 32-bit number.
    Oid,
    /// `name`: an identifier; a cast to it keeps at most 63 bytes.
    Name,
    /// `"char"`: the one-character codes of the catalog's kind columns.
    InternalChar,
    /// `pg_node_tree`: a stored expression, shown as its text.
    NodeTree,
    /// `xid`: a transaction identifier, an unsigned 32-bit number.
    Xid,
    /// `cid`: a command identifier within a transaction, an unsigned 32-bit number.
    Cid,
    /// `tid`: a tuple identifier, shown as `(block,offset)`.
    Tid,
    /// `aclitem`: one item of an access control list, held as PostgreSQL's
    /// `grantee=privileges/grantor` text.
    AclItem,
    /// `anyarray`: an array of any type; always NULL in EggDB's catalog, and a polymorphic
    /// parameter or result type of a routine.
    AnyArray,
    /// Another polymorphic pseudo-type of a routine's parameters and result.
    Pseudo(PseudoType),
    /// `void`: the result of a function that returns nothing, an empty value.
    Void,
    /// A `reg*` type: an object identifier shown as the name of the object it identifies.
    Reg(RegKind),
    /// `refcursor`: the name of a cursor (a portal), held as text.
    RefCursor,
}

/// A polymorphic pseudo-type a PostgreSQL routine declares for a parameter or its result,
/// resolved on each call from the types of the arguments it is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum PseudoType {
    /// `anyelement`: any type, the same for every `anyelement` argument.
    AnyElement,
    /// `anynonarray`: like `anyelement`, but never an array.
    AnyNonArray,
    /// `anyenum`: like `anyelement`, but always an enum type.
    AnyEnum,
    /// `anycompatible`: the common type of every `anycompatible` argument.
    AnyCompatible,
    /// `anycompatiblearray`: an array of the `anycompatible` type.
    AnyCompatibleArray,
    /// `anycompatiblenonarray`: like `anycompatible`, but never an array.
    AnyCompatibleNonArray,
}

impl PseudoType {
    pub(crate) const ALL: [Self; 6] = [
        Self::AnyElement,
        Self::AnyNonArray,
        Self::AnyEnum,
        Self::AnyCompatible,
        Self::AnyCompatibleArray,
        Self::AnyCompatibleNonArray,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::AnyElement => "anyelement",
            Self::AnyNonArray => "anynonarray",
            Self::AnyEnum => "anyenum",
            Self::AnyCompatible => "anycompatible",
            Self::AnyCompatibleArray => "anycompatiblearray",
            Self::AnyCompatibleNonArray => "anycompatiblenonarray",
        }
    }

    pub(crate) fn oid(self) -> u32 {
        match self {
            Self::AnyElement => 2283,
            Self::AnyNonArray => 2776,
            Self::AnyEnum => 3500,
            Self::AnyCompatible => 5077,
            Self::AnyCompatibleArray => 5078,
            Self::AnyCompatibleNonArray => 5079,
        }
    }
}

pub(crate) fn polymorphic_type_named(word: &str) -> Option<SqlType> {
    if word == "anyarray" {
        return Some(SqlType::Catalog(CatalogType::AnyArray));
    }
    PseudoType::ALL
        .into_iter()
        .find(|pseudo| pseudo.name() == word)
        .map(|pseudo| SqlType::Catalog(CatalogType::Pseudo(pseudo)))
}

/// The kind of object a `reg*` value identifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RegKind {
    /// `regclass`: a table, view, sequence or index.
    Class,
    /// `regtype`: a data type.
    Type,
    /// `regnamespace`: a schema.
    Namespace,
    /// `regrole`: a role.
    Role,
    /// `regproc`: a function.
    Proc,
    /// `regprocedure`: a function named with its argument types.
    Procedure,
    /// `regoper`: an operator.
    Oper,
    /// `regoperator`: an operator named with its operands' types.
    Operator,
    /// `regcollation`: a collation.
    Collation,
    /// `regconfig`: a text search configuration.
    Config,
    /// `regdictionary`: a text search dictionary.
    Dictionary,
}

/// A `reg*` value: an object identifier with the name its type shows for it.
#[derive(Debug, Clone, PartialEq)]
pub struct RegValue {
    /// The kind of object identified.
    pub kind: RegKind,
    /// The object identifier.
    pub oid: u32,
    /// The name shown: qualified with its schema only when the object is not visible on the
    /// search path, or the number itself when no object has the identifier.
    pub name: String,
}

impl RegKind {
    pub(crate) fn type_name(self) -> &'static str {
        match self {
            Self::Class => "regclass",
            Self::Type => "regtype",
            Self::Namespace => "regnamespace",
            Self::Role => "regrole",
            Self::Proc => "regproc",
            Self::Procedure => "regprocedure",
            Self::Oper => "regoper",
            Self::Operator => "regoperator",
            Self::Collation => "regcollation",
            Self::Config => "regconfig",
            Self::Dictionary => "regdictionary",
        }
    }
}

impl CatalogType {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Oid => "oid",
            Self::Name => "name",
            Self::InternalChar => "\"char\"",
            Self::NodeTree => "pg_node_tree",
            Self::Xid => "xid",
            Self::Cid => "cid",
            Self::Tid => "tid",
            Self::AclItem => "aclitem",
            Self::AnyArray => "anyarray",
            Self::Void => "void",
            Self::Pseudo(pseudo) => pseudo.name(),
            Self::Reg(kind) => kind.type_name(),
            Self::RefCursor => "refcursor",
        }
    }

    pub(crate) fn internal_name(self) -> &'static str {
        match self {
            Self::InternalChar => "char",
            other => other.name(),
        }
    }

    pub(crate) fn is_text_like(self) -> bool {
        matches!(
            self,
            Self::Name | Self::InternalChar | Self::NodeTree | Self::RefCursor
        )
    }

    pub(crate) fn is_identifier(self) -> bool {
        matches!(self, Self::Oid | Self::Xid | Self::Cid | Self::Reg(_))
    }
}

pub(crate) fn cast_type_named(word: &str) -> Option<SqlType> {
    Some(match word {
        "oid" | "lo" => SqlType::Catalog(CatalogType::Oid),
        "name" => SqlType::Catalog(CatalogType::Name),
        "pg_node_tree" => SqlType::Catalog(CatalogType::NodeTree),
        "xid" => SqlType::Catalog(CatalogType::Xid),
        "cid" => SqlType::Catalog(CatalogType::Cid),
        "tid" => SqlType::Catalog(CatalogType::Tid),
        "aclitem" => SqlType::Catalog(CatalogType::AclItem),
        "void" => SqlType::Catalog(CatalogType::Void),
        "regclass" => SqlType::Catalog(CatalogType::Reg(RegKind::Class)),
        "regtype" => SqlType::Catalog(CatalogType::Reg(RegKind::Type)),
        "regnamespace" => SqlType::Catalog(CatalogType::Reg(RegKind::Namespace)),
        "regrole" => SqlType::Catalog(CatalogType::Reg(RegKind::Role)),
        "regproc" => SqlType::Catalog(CatalogType::Reg(RegKind::Proc)),
        "regprocedure" => SqlType::Catalog(CatalogType::Reg(RegKind::Procedure)),
        "regoper" => SqlType::Catalog(CatalogType::Reg(RegKind::Oper)),
        "regoperator" => SqlType::Catalog(CatalogType::Reg(RegKind::Operator)),
        "regcollation" => SqlType::Catalog(CatalogType::Reg(RegKind::Collation)),
        "regconfig" => SqlType::Catalog(CatalogType::Reg(RegKind::Config)),
        "regdictionary" => SqlType::Catalog(CatalogType::Reg(RegKind::Dictionary)),
        "int2vector" => SqlType::Array(ArrayElement::Int2Vector),
        "oidvector" => SqlType::Array(ArrayElement::OidVector),
        _ => return None,
    })
}

pub(crate) fn read_only(name: &str) -> SqlError {
    SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied for table {name}"),
    )
}

pub(crate) fn system_catalog(name: &str) -> SqlError {
    SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied: \"{name}\" is a system catalog"),
    )
}

pub(crate) fn oid_number(value: &Value) -> Option<i64> {
    match value {
        Value::Oid(oid) => Some(i64::from(*oid)),
        Value::Reg(reg) => Some(i64::from(reg.oid)),
        other => other.as_integer(),
    }
}

fn invalid_input(text: &str, sql_type: &str) -> SqlError {
    SqlError::new(
        SqlState::INVALID_TEXT_REPRESENTATION,
        format!("invalid input syntax for type {sql_type}: \"{text}\""),
    )
}

pub(crate) fn parse_identifier(text: &str, sql_type: &str) -> SqlResult<u32> {
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace());
    let (negative, unsigned) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let (radix, digits) = match unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        Some(hexadecimal) => (16, hexadecimal),
        None => match unsigned.strip_prefix('0') {
            Some(octal) if !octal.is_empty() => (8, octal),
            _ => (10, unsigned),
        },
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return Err(invalid_input(text, sql_type));
    }
    let out_of_range = || {
        SqlError::new(
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            format!("value \"{text}\" is out of range for type {sql_type}"),
        )
    };
    let magnitude = u64::from_str_radix(digits, radix)
        .ok()
        .filter(|magnitude| *magnitude <= u64::from(u32::MAX))
        .ok_or_else(out_of_range)?;
    let number = i64::try_from(magnitude).map_err(|_| out_of_range())?;
    identifier_of(if negative { -number } else { number }).ok_or_else(out_of_range)
}

fn identifier_of(number: i64) -> Option<u32> {
    if (i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&number) {
        Some(number as u32)
    } else {
        None
    }
}

pub(crate) fn truncated_name(mut text: String) -> String {
    if text.len() > MAX_NAME_BYTES {
        let mut end = MAX_NAME_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

fn first_character(text: &str) -> String {
    text.chars().next().map(String::from).unwrap_or_default()
}

fn always_null(kind: CatalogType) -> SqlError {
    SqlError::not_supported(format!(
        "values of type {} are not supported yet",
        kind.name()
    ))
}

pub(crate) fn parse_input(text: &str, kind: CatalogType) -> SqlResult<Value> {
    match kind {
        CatalogType::Oid => parse_identifier(text, "oid").map(Value::Oid),
        CatalogType::Xid => parse_identifier(text, "xid").map(Value::Oid),
        CatalogType::Cid => parse_identifier(text, "cid").map(Value::Oid),
        CatalogType::Tid => crate::system_columns::parse_tid(text),
        CatalogType::Name => Ok(Value::Text(truncated_name(text.to_owned()))),
        CatalogType::RefCursor => Ok(Value::Text(text.to_owned())),
        CatalogType::InternalChar => Ok(Value::Text(first_character(text))),
        CatalogType::NodeTree => Err(node_tree_input()),
        CatalogType::AclItem => super::acl::item_input(text),
        CatalogType::AnyArray | CatalogType::Pseudo(_) => Err(always_null(kind)),
        CatalogType::Void => Ok(Value::Text(String::new())),
        CatalogType::Reg(reg) => super::snapshot::reg_from_text(reg, text).map(boxed),
    }
}

fn node_tree_input() -> SqlError {
    SqlError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        "cannot accept a value of type pg_node_tree",
    )
}

pub(crate) fn check_expression_tree_argument(
    function: &str,
    arguments: &[crate::ast::Expr],
    scope: crate::eval::Scope<'_>,
) -> SqlResult<()> {
    let Some(first) = arguments.first() else {
        return Ok(());
    };
    if matches!(
        first.kind,
        crate::ast::ExprKind::Literal(crate::ast::Literal::String(_))
    ) {
        return Err(node_tree_input().at(first.position));
    }
    match crate::typing::static_type(first, scope) {
        None | Some(SqlType::Catalog(CatalogType::NodeTree)) => Ok(()),
        Some(_) => {
            let types: Vec<String> = arguments
                .iter()
                .map(|argument| {
                    crate::typing::static_type(argument, scope)
                        .map_or_else(|| "unknown".to_owned(), |sql_type| sql_type.name())
                })
                .collect();
            Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!("function {function}({}) does not exist", types.join(", ")),
            )
            .with_hint(
                "No function matches the given name and argument types. You might need to add explicit type casts.",
            ))
        }
    }
}

fn boxed(reg: RegValue) -> Value {
    Value::Reg(Box::new(reg))
}

fn cannot_cast(value: &Value, target: &str) -> SqlError {
    SqlError::new(
        SqlState::CANNOT_COERCE,
        format!("cannot cast type {} to {target}", value.type_name()),
    )
}

pub(crate) fn reg_value(kind: RegKind, value: Value) -> SqlResult<Value> {
    match value {
        Value::Null => Ok(Value::Null),
        Value::Text(text) | Value::Bpchar(text) => parse_input(&text, CatalogType::Reg(kind)),
        Value::Reg(reg) if reg.kind == kind => Ok(Value::Reg(reg)),
        Value::Reg(reg) => Err(SqlError::new(
            SqlState::CANNOT_COERCE,
            format!(
                "cannot cast type {} to {}",
                reg.kind.type_name(),
                kind.type_name()
            ),
        )),
        other => match oid_number(&other).and_then(identifier_of) {
            Some(oid) => Ok(boxed(super::snapshot::reg_from_oid(kind, oid))),
            None if other.as_integer().is_some() => Err(SqlError::new(
                SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                "OID out of range",
            )),
            None => Err(cannot_cast(&other, kind.type_name())),
        },
    }
}

pub(crate) fn convert(value: Value, kind: CatalogType, conversion: Conversion) -> SqlResult<Value> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    match kind {
        CatalogType::Name
        | CatalogType::InternalChar
        | CatalogType::NodeTree
        | CatalogType::RefCursor => {
            let text = match value {
                Value::Text(text) => text,
                Value::Bpchar(text) => crate::types::without_trailing_spaces(&text).to_owned(),
                Value::Defined(defined) if matches!(defined.as_ref(), crate::types::DefinedValue::RefCursor(_)) => {
                    defined.to_text()
                }
                other if conversion == Conversion::Explicit && kind != CatalogType::NodeTree => {
                    other.to_text().unwrap_or_default()
                }
                other => return Err(cannot_cast(&other, kind.name())),
            };
            match kind {
                CatalogType::Name => Ok(Value::Text(truncated_name(text))),
                CatalogType::InternalChar => Ok(Value::Text(first_character(&text))),
                CatalogType::RefCursor => Ok(Value::Text(text)),
                _ if conversion == Conversion::Assignment => Ok(Value::Text(text)),
                _ => Err(SqlError::new(
                    SqlState::CANNOT_COERCE,
                    "cannot cast type text to pg_node_tree",
                )),
            }
        }
        CatalogType::Tid => match value {
            Value::Text(text) | Value::Bpchar(text) => crate::system_columns::parse_tid(&text),
            other => Err(cannot_cast(&other, kind.name())),
        },
        CatalogType::Oid | CatalogType::Xid | CatalogType::Cid => match value {
            Value::Text(text) | Value::Bpchar(text) if conversion == Conversion::Explicit => {
                parse_input(&text, kind)
            }
            other if kind == CatalogType::Xid
                && conversion == Conversion::Explicit
                && crate::contrib_types::of_kind(&other, crate::contrib_types::ContribKind::Xid8).is_some() =>
            {
                let id = crate::contrib_types::contrib_of(&other).and_then(crate::contrib_types::ordering_number);
                Ok(Value::Oid(crate::transaction_ids::short(id.unwrap_or(0))))
            }
            other => match oid_number(&other) {
                Some(number) => identifier_of(number).map(Value::Oid).ok_or_else(|| {
                    SqlError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "OID out of range")
                }),
                None => Err(cannot_cast(&other, kind.name())),
            },
        },
        CatalogType::Reg(reg) => reg_value(reg, value),
        CatalogType::Void => match value {
            Value::Text(_) => Ok(Value::Text(String::new())),
            other => Err(cannot_cast(&other, kind.name())),
        },
        CatalogType::AclItem => match value {
            Value::Text(text) | Value::Bpchar(text) => super::acl::item_input(&text),
            other => Err(cannot_cast(&other, kind.name())),
        },
        CatalogType::AnyArray | CatalogType::Pseudo(_) => Err(always_null(kind)),
    }
}

pub(crate) fn convert_from(
    value: &Value,
    target: SqlType,
    _conversion: Conversion,
) -> Option<SqlResult<Value>> {
    let number = match value {
        Value::Oid(oid) => *oid,
        Value::Reg(reg) => reg.oid,
        _ => return None,
    };
    Some(match target {
        SqlType::BigInt => Ok(Value::BigInt(i64::from(number))),
        SqlType::Integer => Ok(Value::Integer(number as i32)),
        SqlType::SmallInt => i16::try_from(number)
            .map(Value::SmallInt)
            .map_err(|_| crate::types::out_of_range(target)),
        SqlType::Numeric(_) => Ok(Value::Numeric(crate::numeric::Numeric::from_i64(
            i64::from(number),
        ))),
        _ => Err(cannot_cast(value, &target.name())),
    })
}

const MOST_NAME_PARTS: usize = 16;

fn invalid_name() -> SqlError {
    SqlError::new(SqlState::INVALID_NAME, "invalid name syntax")
}

pub(crate) fn name_parts(text: &str) -> SqlResult<Vec<String>> {
    let mut parts: Vec<String> = Vec::new();
    let mut chars = text.trim().chars().peekable();
    loop {
        let mut part = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            loop {
                match chars.next() {
                    Some('"') if chars.peek() == Some(&'"') => {
                        chars.next();
                        part.push('"');
                    }
                    Some('"') => break,
                    Some(c) => part.push(c),
                    None => return Err(invalid_name()),
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c == '.' || c == '"' || c.is_whitespace() {
                    break;
                }
                part.push(c.to_ascii_lowercase());
                chars.next();
            }
        }
        if part.is_empty() || parts.len() >= MOST_NAME_PARTS {
            return Err(invalid_name());
        }
        parts.push(truncated_name(part));
        match chars.next() {
            None => break,
            Some('.') => {}
            Some(_) => return Err(invalid_name()),
        }
    }
    Ok(parts)
}

pub(crate) fn split_qualified(text: &str) -> SqlResult<(Option<String>, String)> {
    let mut parts = name_parts(text)?.into_iter();
    match (parts.next(), parts.next(), parts.next()) {
        (Some(name), None, None) => Ok((None, name)),
        (Some(schema), Some(name), None) => Ok((Some(schema), name)),
        _ => Err(SqlError::not_supported(
            "cross-database references are not implemented",
        )),
    }
}

pub(crate) fn split_object_name(text: &str, kind: RegKind) -> SqlResult<(Option<String>, String)> {
    let parts = name_parts(text)?;
    let joined = || parts.join(".");
    match (kind, parts.len()) {
        (RegKind::Namespace | RegKind::Role, count) if count > 1 => Err(invalid_name()),
        (_, 1 | 2) => split_qualified(text),
        (RegKind::Class, 3) => Err(SqlError::not_supported(format!(
            "cross-database references are not implemented: \"{}\"",
            joined()
        ))),
        (_, 3) => Err(SqlError::not_supported(format!(
            "cross-database references are not implemented: {}",
            joined()
        ))),
        (RegKind::Class, _) => Err(SqlError::new(
            SqlState::SYNTAX_ERROR,
            format!(
                "improper relation name (too many dotted names): {}",
                joined()
            ),
        )),
        _ => Err(SqlError::new(
            SqlState::SYNTAX_ERROR,
            format!(
                "improper qualified name (too many dotted names): {}",
                joined()
            ),
        )),
    }
}

const MODIFIABLE_TYPES: [u32; 8] = [1042, 1043, 1083, 1114, 1184, 1186, 1266, 1700];

fn missing_type(name: &str) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("type \"{name}\" does not exist"),
    )
}

fn syntax_error_near(token: &str) -> SqlError {
    if token.is_empty() {
        SqlError::new(SqlState::SYNTAX_ERROR, "syntax error at end of input")
    } else {
        SqlError::new(
            SqlState::SYNTAX_ERROR,
            format!("syntax error at or near \"{token}\""),
        )
    }
}

fn plain_type_oid(name: &str) -> SqlResult<Option<u32>> {
    if let Some(found) = super::oids::builtin_type_named(name) {
        return Ok(Some(found.oid));
    }
    if let Some(fields) = name.strip_prefix("interval ")
        && fields.split_whitespace().all(|word| {
            matches!(
                word,
                "year" | "month" | "day" | "hour" | "minute" | "second" | "to"
            )
        })
    {
        return Ok(Some(1186));
    }
    let (schema, base) = split_object_name(name, RegKind::Type)?;
    let in_catalog = schema
        .as_deref()
        .is_none_or(|schema| schema == crate::schemas::CATALOG_SCHEMA);
    let builtin = in_catalog
        .then(|| {
            super::oids::builtin_type_named(&base)
                .map(|found| found.oid)
                .or_else(|| super::oids::listed_type_named(&base))
        })
        .flatten();
    Ok(builtin.or_else(|| {
        super::snapshot::current()
            .and_then(|snapshot| snapshot.type_named(schema.as_deref(), &base))
            .or_else(|| crate::user_types::oid_named(schema.as_deref(), &base))
    }))
}

fn modifiers_are_numbers(inside: &str) -> SqlResult<()> {
    for argument in inside.split(',') {
        let argument = argument.trim();
        if argument.is_empty() || !argument.bytes().all(|byte| byte.is_ascii_digit()) {
            let token = argument
                .split(|c: char| c.is_whitespace())
                .next()
                .unwrap_or_default();
            return Err(syntax_error_near(if token.is_empty() {
                ")"
            } else {
                token
            }));
        }
    }
    Ok(())
}

fn starts_with_number(name: &str) -> SqlResult<()> {
    if !name.starts_with(|c: char| c.is_ascii_digit()) {
        return Ok(());
    }
    let token = name
        .split(|c: char| c.is_whitespace() || matches!(c, '(' | '['))
        .next()
        .unwrap_or_default();
    if token.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(syntax_error_near(token));
    }
    Err(SqlError::new(
        SqlState::SYNTAX_ERROR,
        format!("trailing junk after numeric literal at or near \"{token}\""),
    ))
}

fn first_token(text: &str) -> &str {
    let text = text.trim_start();
    let word_end = text
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(text.len());
    if word_end > 0 {
        return text.get(..word_end).unwrap_or(text);
    }
    text.chars()
        .next()
        .and_then(|first| text.get(..first.len_utf8()))
        .unwrap_or_default()
}

fn without_array_bounds(name: &str) -> SqlResult<(&str, bool)> {
    let Some((element, bounds)) = name.split_once('[') else {
        return Ok((name, false));
    };
    let mut rest = bounds;
    loop {
        let Some((inside, after)) = rest.split_once(']') else {
            return Err(syntax_error_near(""));
        };
        let inside = inside.trim();
        if !inside.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(syntax_error_near(first_token(inside)));
        }
        let after = after.trim_start();
        if after.is_empty() {
            return Ok((element.trim_end(), true));
        }
        match after.strip_prefix('[') {
            Some(next) => rest = next,
            None => return Err(syntax_error_near(first_token(after))),
        }
    }
}

fn type_modifiers(inside: &str) -> SqlResult<Vec<i64>> {
    modifiers_are_numbers(inside)?;
    inside
        .split(',')
        .map(|argument| {
            let argument = argument.trim();
            argument
                .parse::<i64>()
                .ok()
                .filter(|value| i32::try_from(*value).is_ok())
                .ok_or_else(|| {
                    SqlError::new(
                        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                        format!("value \"{argument}\" is out of range for type integer"),
                    )
                })
        })
        .collect()
}

fn invalid_modifier(message: String) -> SqlError {
    SqlError::new(SqlState::INVALID_PARAMETER_VALUE, message)
}

fn one_modifier(modifiers: &[i64]) -> SqlResult<i64> {
    match modifiers {
        [only] => Ok(*only),
        _ => Err(syntax_error_near(",")),
    }
}

fn float_oid(modifiers: &[i64]) -> SqlResult<u32> {
    match one_modifier(modifiers)? {
        bits if bits < 1 => Err(invalid_modifier(
            "precision for type float must be at least 1 bit".to_owned(),
        )),
        bits if bits <= 24 => Ok(700),
        bits if bits <= 53 => Ok(701),
        _ => Err(invalid_modifier(
            "precision for type float must be less than 54 bits".to_owned(),
        )),
    }
}

const MOST_CHARACTER_LENGTH: i64 = 10_485_760;

fn check_modifiers(oid: u32, modifiers: &[i64]) -> SqlResult<()> {
    match oid {
        1700 => {
            let (precision, scale) = match modifiers {
                [precision] => (*precision, 0),
                [precision, scale] => (*precision, *scale),
                _ => {
                    return Err(invalid_modifier("invalid NUMERIC type modifier".to_owned()));
                }
            };
            if !(1..=1000).contains(&precision) {
                return Err(invalid_modifier(format!(
                    "NUMERIC precision {precision} must be between 1 and 1000"
                )));
            }
            if !(-1000..=1000).contains(&scale) {
                return Err(invalid_modifier(format!(
                    "NUMERIC scale {scale} must be between -1000 and 1000"
                )));
            }
            Ok(())
        }
        1042 | 1043 => {
            let length = one_modifier(modifiers)?;
            let shown = if oid == 1042 { "char" } else { "varchar" };
            if length < 1 {
                return Err(invalid_modifier(format!(
                    "length for type {shown} must be at least 1"
                )));
            }
            if length > MOST_CHARACTER_LENGTH {
                return Err(invalid_modifier(format!(
                    "length for type {shown} cannot exceed {MOST_CHARACTER_LENGTH}"
                )));
            }
            Ok(())
        }
        _ => one_modifier(modifiers).map(|_| ()),
    }
}

pub(crate) fn regtype_oid(text: &str) -> SqlResult<u32> {
    let written = text.trim();
    let lowered;
    let name = if written.contains('"') {
        written
    } else {
        lowered = written
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        lowered.as_str()
    };
    if let Some(found) = super::oids::builtin_type_named(name) {
        return Ok(found.oid);
    }
    starts_with_number(name)?;
    let (name, array) = without_array_bounds(name)?;
    let (base, modified) = match name.split_once('(') {
        Some((base, after)) => {
            let Some((inside, rest)) = after.split_once(')') else {
                return Err(syntax_error_near(""));
            };
            let modifiers = type_modifiers(inside)?;
            let base = base.trim_end();
            let rest = rest.trim();
            if base == "float" {
                return element_or_array(float_oid(&modifiers)?, array, base);
            }
            let full = if rest.is_empty() {
                base.to_owned()
            } else {
                format!("{base} {rest}")
            };
            (full, Some((base, modifiers)))
        }
        None => (name.to_owned(), None),
    };
    let shown = modified.as_ref().map_or(base.as_str(), |(base, _)| base);
    let oid = plain_type_oid(&base)?.ok_or_else(|| missing_type(shown))?;
    if let Some((_, modifiers)) = &modified {
        if !MODIFIABLE_TYPES.contains(&oid) {
            return Err(SqlError::new(
                SqlState::SYNTAX_ERROR,
                format!("type modifier is not allowed for type \"{shown}\""),
            ));
        }
        check_modifiers(oid, modifiers)?;
    }
    element_or_array(oid, array, shown)
}

fn element_or_array(oid: u32, array: bool, shown: &str) -> SqlResult<u32> {
    if !array {
        return Ok(oid);
    }
    Some(super::oids::array_of(oid))
        .filter(|array| *array != 0)
        .ok_or_else(|| missing_type(&format!("{shown}[]")))
}
