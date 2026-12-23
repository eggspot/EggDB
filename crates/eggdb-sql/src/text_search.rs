use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::Value;
use eggdb_search::{Analyzer, Config, HeadlineOptions, Lexer, TsQuery, TsVector, Weight};
use std::sync::Arc;

const DEFAULT_CONFIG: Config = Config::English;

fn text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Text(text) => Some(text.clone()),
        other => crate::Dialect::PostgreSql.value_text(other),
    }
}

enum Chosen {
    BuiltIn(Config),
    Defined(Arc<Analyzer>),
}

fn config_named(name: &str) -> SqlResult<Chosen> {
    if let Some(config) = Config::named(name) {
        return Ok(Chosen::BuiltIn(config));
    }
    match crate::text_search_catalog::analyzer(name) {
        Some(analyzer) => analyzer.map(Chosen::Defined),
        None => Err(SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("text search configuration \"{name}\" does not exist"),
        )),
    }
}

fn syntax_error(text: &str) -> SqlError {
    SqlError::new(
        SqlState::SYNTAX_ERROR,
        format!("syntax error in tsquery: \"{text}\""),
    )
}

fn vector_of(value: &str) -> TsVector {
    if value.trim_start().starts_with('\'')
        && let Some(vector) = TsVector::parse(value)
    {
        return vector;
    }
    TsVector::from_text(DEFAULT_CONFIG, value)
}

fn query_of(value: &str) -> TsQuery {
    if value.contains('\'')
        && let Some(query) = TsQuery::parse_literal(value)
    {
        return query;
    }
    TsQuery::plain(DEFAULT_CONFIG, value)
}

/// The lexemes of the text-search vector `value`.
pub(crate) fn lexemes_of(value: &Value) -> Vec<String> {
    text(value).map_or_else(Vec::new, |text| vector_of(&text).lexemes().keys().cloned().collect())
}

/// The query `value` is on the right of `@@`.
pub(crate) fn query_in(value: &Value) -> Option<TsQuery> {
    text(value).map(|text| query_of(&text))
}

/// `vector @@ query`: a text-search vector (or text, read with the default configuration)
/// against a query (or text, read as `plainto_tsquery` reads it).
pub(crate) fn matches(left: &Value, right: &Value) -> SqlResult<Value> {
    let textual = |value: &Value| match value {
        Value::Null | Value::Text(_) | Value::Bpchar(_) => true,
        Value::Defined(defined) => matches!(
            defined.as_ref(),
            crate::types::DefinedValue::TsVector(_) | crate::types::DefinedValue::TsQuery(_)
        ),
        _ => false,
    };
    if !textual(left) || !textual(right) {
        return Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            "operator does not exist: @@ matches a tsvector or text with a tsquery or text",
        ));
    }
    let (Some(left), Some(right)) = (text(left), text(right)) else {
        return Ok(Value::Null);
    };
    Ok(Value::Boolean(query_of(&right).matches(&vector_of(&left))))
}

fn with_config(values: &[Value]) -> SqlResult<Option<(Chosen, String)>> {
    match values {
        [value] => Ok(text(value).map(|text| (Chosen::BuiltIn(DEFAULT_CONFIG), text))),
        [config, value] => match (text(config), text(value)) {
            (Some(config), Some(value)) => Ok(Some((config_named(&config)?, value))),
            _ => Ok(None),
        },
        _ => Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            "text search functions take an optional configuration and one text",
        )),
    }
}

fn rank_weights(value: &Value) -> SqlResult<[f64; 4]> {
    let numbers: Vec<Option<f64>> = match value {
        Value::Array(array) => array
            .items
            .iter()
            .map(|item| text(item).and_then(|text| text.trim().parse().ok()))
            .collect(),
        other => text(other)
            .unwrap_or_default()
            .trim()
            .trim_start_matches('{')
            .trim_end_matches('}')
            .split(',')
            .map(|item| item.trim().parse().ok())
            .collect(),
    };
    let refused = || {
        SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "array of weight must be one-dimensional with four non-null values between 0 and 1",
        )
    };
    let numbers: Vec<f64> = numbers.into_iter().collect::<Option<Vec<f64>>>().ok_or_else(refused)?;
    let [d, c, b, a] = numbers.as_slice() else {
        return Err(refused());
    };
    let weights = [*d, *c, *b, *a];
    if weights.iter().any(|weight| !(0.0..=1.0).contains(weight)) {
        return Err(refused());
    }
    Ok(weights)
}

fn setweight(values: &[Value]) -> SqlResult<Value> {
    let (vector, weight, only) = match values {
        [vector, weight] => (vector, weight, None),
        [vector, weight, lexemes] => (vector, weight, Some(lexemes)),
        _ => {
            return Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                "function setweight takes a tsvector, a weight and optionally an array of lexemes",
            ));
        }
    };
    let (Some(vector), Some(weight)) = (text(vector), text(weight)) else {
        return Ok(Value::Null);
    };
    let mut letters = weight.chars();
    let (Some(letter), None) = (letters.next(), letters.next()) else {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("unrecognized weight: \"{weight}\""),
        ));
    };
    let weight = Weight::named(letter).ok_or_else(|| {
        SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("unrecognized weight: {}", u32::from(letter)),
        )
    })?;
    let listed: Option<Vec<String>> = match only {
        None => None,
        Some(Value::Null) => return Ok(Value::Null),
        Some(Value::Array(array)) => Some(array.items.iter().filter_map(text).collect()),
        Some(other) => Some(
            text(other)
                .unwrap_or_default()
                .trim()
                .trim_start_matches('{')
                .trim_end_matches('}')
                .split(',')
                .map(|item| item.trim().trim_matches('"').to_owned())
                .filter(|item| !item.is_empty())
                .collect(),
        ),
    };
    Ok(crate::text_types::tsvector_value(
        vector_of(&vector)
            .with_weight(weight, listed.as_deref())
            .to_string(),
    ))
}

fn ts_headline(values: &[Value]) -> SqlResult<Value> {
    let options_like = |value: &Value| text(value).is_some_and(|text| text.contains('='));
    let (config, document, query, options) = match values {
        [document, query] => (None, document, query, None),
        [document, query, options] if options_like(options) => {
            (None, document, query, Some(options))
        }
        [config, document, query] => (Some(config), document, query, None),
        [config, document, query, options] => (Some(config), document, query, Some(options)),
        _ => {
            return Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                "function ts_headline takes an optional configuration, a document, a tsquery and optional options",
            ));
        }
    };
    let config = match config.map(text) {
        None => Chosen::BuiltIn(DEFAULT_CONFIG),
        Some(None) => return Ok(Value::Null),
        Some(Some(name)) => config_named(&name)?,
    };
    let (Some(document), Some(query)) = (text(document), text(query)) else {
        return Ok(Value::Null);
    };
    let options = match options.map(text) {
        None => HeadlineOptions::default(),
        Some(None) => return Ok(Value::Null),
        Some(Some(written)) => HeadlineOptions::parse(&written)
            .map_err(|message| SqlError::new(SqlState::INVALID_PARAMETER_VALUE, message))?,
    };
    let query = query_of(&query);
    Ok(Value::Text(match &config {
        Chosen::BuiltIn(config) => eggdb_search::headline(*config, &document, &query, &options),
        Chosen::Defined(analyzer) => eggdb_search::headline(&**analyzer, &document, &query, &options),
    }))
}

fn listed_texts(value: &Value) -> Vec<String> {
    match value {
        Value::Array(array) => array.items.iter().filter_map(text).collect(),
        other => text(other)
            .unwrap_or_default()
            .trim()
            .trim_start_matches('{')
            .trim_end_matches('}')
            .split(',')
            .map(|item| item.trim().trim_matches('"').to_owned())
            .filter(|item| !item.is_empty())
            .collect(),
    }
}

/// The query a value holds, read as `tsquery` reads its input when it is plain text.
fn query_value(value: &Value) -> SqlResult<TsQuery> {
    let written = match value {
        Value::Defined(_) => value.clone(),
        other => crate::types::parse_input(
            &other.to_text().unwrap_or_default(),
            crate::types::SqlType::Defined(crate::types::DefinedType::TSQUERY),
        )?,
    };
    let written = text(&written).unwrap_or_default();
    Ok(TsQuery::parse_literal(&written).unwrap_or(TsQuery::Empty))
}

/// The operands of a run of the same operator, left to right; `None` for another query.
fn operands(query: &TsQuery, all: bool) -> Option<Vec<TsQuery>> {
    let (left, right) = match (query, all) {
        (TsQuery::And(left, right), true) | (TsQuery::Or(left, right), false) => (left, right),
        _ => return None,
    };
    let part = |query: &TsQuery| operands(query, all).unwrap_or_else(|| vec![query.clone()]);
    let mut found = part(left);
    found.extend(part(right));
    Some(found)
}

fn joined(parts: Vec<TsQuery>, all: bool) -> TsQuery {
    let pair = if all { TsQuery::And } else { TsQuery::Or };
    parts
        .into_iter()
        .filter(|part| *part != TsQuery::Empty)
        .reduce(|left, right| pair(Box::new(left), Box::new(right)))
        .unwrap_or(TsQuery::Empty)
}

/// `parts` without one of each of `removed`; `None` when one is missing.
fn without_each(mut parts: Vec<TsQuery>, removed: &[TsQuery]) -> Option<Vec<TsQuery>> {
    for part in removed {
        let at = parts.iter().position(|found| found == part)?;
        parts.remove(at);
    }
    Some(parts)
}

fn substituted(query: TsQuery, target: &TsQuery, substitute: &TsQuery) -> TsQuery {
    if query == *target {
        return substitute.clone();
    }
    for all in [true, false] {
        let Some(parts) = operands(&query, all) else {
            continue;
        };
        let removed = operands(target, all).unwrap_or_else(|| vec![target.clone()]);
        let mut replaced = false;
        let mut kept = parts;
        while let Some(rest) = without_each(kept.clone(), &removed) {
            kept = rest;
            replaced = true;
        }
        let mut kept: Vec<TsQuery> =
            kept.into_iter().map(|part| substituted(part, target, substitute)).collect();
        if replaced {
            kept.push(substitute.clone());
        }
        return joined(kept, all);
    }
    match query {
        TsQuery::Not(inner) => match substituted(*inner, target, substitute) {
            TsQuery::Empty => TsQuery::Empty,
            inner => TsQuery::Not(Box::new(inner)),
        },
        TsQuery::Phrase(left, right, distance) => {
            let sides = (substituted(*left, target, substitute), substituted(*right, target, substitute));
            match sides {
                (TsQuery::Empty, side) | (side, TsQuery::Empty) => side,
                (left, right) => TsQuery::Phrase(Box::new(left), Box::new(right), distance),
            }
        }
        other => other,
    }
}

/// `query` with each target of `pairs` replaced by its substitute, one pair after another.
pub(crate) fn rewritten(query: &Value, pairs: &[(Value, Value)]) -> SqlResult<Value> {
    let mut found = query_value(query)?;
    for (target, substitute) in pairs {
        let target = query_value(target)?;
        if target != TsQuery::Empty {
            found = substituted(found, &target, &query_value(substitute)?);
        }
    }
    Ok(crate::text_types::tsquery_value(found.to_string()))
}

fn vector_function(name: &str, values: &[Value]) -> SqlResult<Value> {
    let wrong = || {
        SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("function {name} does not take these arguments"),
        )
    };
    if values.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    Ok(match (name, values) {
        ("tsvector_to_array", [vector]) => {
            let lexemes = vector_of(&text(vector).unwrap_or_default())
                .lexemes()
                .keys()
                .map(|lexeme| Value::Text(lexeme.clone()))
                .collect();
            Value::Array(Box::new(crate::arrays::ArrayValue::new(crate::arrays::ArrayElement::Text, lexemes)))
        }
        ("array_to_tsvector", [lexemes]) => {
            crate::text_types::tsvector_value(TsVector::of_lexemes(listed_texts(lexemes)).to_string())
        }
        ("ts_delete", [vector, removed]) => {
            let removed = match removed {
                Value::Array(_) => listed_texts(removed),
                other => vec![text(other).unwrap_or_default()],
            };
            crate::text_types::tsvector_value(vector_of(&text(vector).unwrap_or_default()).without(&removed).to_string())
        }
        ("ts_filter", [vector, weights]) => {
            let mut kept = Vec::new();
            for letter in listed_texts(weights) {
                let mut characters = letter.chars();
                let weight = match (characters.next(), characters.next()) {
                    (Some(single), None) => Weight::named(single),
                    _ => None,
                }
                .ok_or_else(|| SqlError::new(SqlState::INVALID_PARAMETER_VALUE, format!("unrecognized weight: \"{letter}\"")))?;
                kept.push(weight);
            }
            crate::text_types::tsvector_value(vector_of(&text(vector).unwrap_or_default()).filtered(&kept).to_string())
        }
        ("numnode", [query]) => Value::Integer(i32::try_from(query_of(&text(query).unwrap_or_default()).node_count()).unwrap_or(i32::MAX)),
        ("querytree", [query]) => Value::Text(
            query_of(&text(query).unwrap_or_default())
                .indexable()
                .map_or_else(|| "T".to_owned(), |query| query.to_string()),
        ),
        ("tsquery_phrase", [left, right] | [left, right, _]) => {
            let distance = match values.get(2) {
                None => 1,
                Some(value) => text(value)
                    .and_then(|written| written.trim().parse::<u32>().ok())
                    .ok_or_else(|| SqlError::new(SqlState::INVALID_PARAMETER_VALUE, "distance in phrase operator must be an integer value between zero and 16384 inclusive"))?,
            };
            if distance > 16_384 {
                return Err(SqlError::new(SqlState::INVALID_PARAMETER_VALUE, "distance in phrase operator must be an integer value between zero and 16384 inclusive"));
            }
            let phrase = TsQuery::Phrase(
                Box::new(query_of(&text(left).unwrap_or_default())),
                Box::new(query_of(&text(right).unwrap_or_default())),
                distance,
            );
            crate::text_types::tsquery_value(phrase.to_string())
        }
        _ => return Err(wrong()),
    })
}

/// The operators that combine and compare text search queries (`&&`, `||`, `!!`, `@>` and
/// `<@`) and `||` between two vectors; `None` for other operands.
pub(crate) fn query_operator(symbol: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let vector = |value: &Value| match value {
        Value::Defined(defined) => match defined.as_ref() {
            crate::types::DefinedValue::TsVector(written) => Some(vector_of(written)),
            _ => None,
        },
        _ => None,
    };
    if let ("||", [left, right]) = (symbol, values)
        && let (Some(left), Some(right)) = (vector(left), vector(right))
    {
        return Some(Ok(crate::text_types::tsvector_value(left.followed_by(&right).to_string())));
    }
    let queries: Vec<TsQuery> = values
        .iter()
        .map(|value| match value {
            Value::Defined(defined) => match defined.as_ref() {
                crate::types::DefinedValue::TsQuery(written) => Some(query_of(written)),
                _ => None,
            },
            _ => None,
        })
        .collect::<Option<_>>()?;
    let holds = |outer: &TsQuery, inner: &TsQuery| {
        let own = outer.terms();
        inner.terms().iter().all(|(lexeme, _)| own.iter().any(|(held, _)| held == lexeme))
    };
    let made = |query: TsQuery| crate::text_types::tsquery_value(query.to_string());
    let answer = match (symbol, queries.as_slice()) {
        ("!!", [TsQuery::Empty]) => made(TsQuery::Empty),
        ("!!", [only]) => made(TsQuery::Not(Box::new(only.clone()))),
        ("&&" | "||", [TsQuery::Empty, only] | [only, TsQuery::Empty]) => made(only.clone()),
        ("&&", [left, right]) => made(TsQuery::And(Box::new(left.clone()), Box::new(right.clone()))),
        ("||", [left, right]) => made(TsQuery::Or(Box::new(left.clone()), Box::new(right.clone()))),
        ("@>", [outer, inner]) | ("<@", [inner, outer]) => Value::Boolean(holds(outer, inner)),
        _ => return None,
    };
    Some(Ok(answer))
}

/// The names of the tsvector and tsquery functions `vector_function` answers.
pub(crate) const VECTOR_FUNCTIONS: [&str; 7] = [
    "tsvector_to_array",
    "array_to_tsvector",
    "ts_delete",
    "ts_filter",
    "numnode",
    "querytree",
    "tsquery_phrase",
];

/// `ts_token_type([parser])`: the default parser's token types.
pub(crate) const TOKEN_TYPES_FUNCTION: &str = "ts_token_type";
/// `ts_parse(parser, text)`: the tokens of a text.
pub(crate) const PARSE_FUNCTION: &str = "ts_parse";
/// `ts_debug([config,] text)`: each token with its dictionaries and lexemes.
pub(crate) const DEBUG_FUNCTION: &str = "ts_debug";
/// The columns of `ts_token_type`.
pub(crate) const TOKEN_TYPE_COLUMNS: [(&str, crate::types::SqlType); 3] = [
    ("tokid", crate::types::SqlType::Integer),
    ("alias", crate::types::SqlType::Text),
    ("description", crate::types::SqlType::Text),
];
/// The columns of `ts_parse`.
pub(crate) const PARSE_COLUMNS: [(&str, crate::types::SqlType); 2] = [
    ("tokid", crate::types::SqlType::Integer),
    ("token", crate::types::SqlType::Text),
];
/// The columns of `unnest(tsvector)`.
pub(crate) const UNNEST_COLUMNS: [(&str, crate::types::SqlType); 3] = [
    ("lexeme", crate::types::SqlType::Text),
    ("positions", crate::types::SqlType::Array(crate::arrays::ArrayElement::SmallInt)),
    ("weights", crate::types::SqlType::Array(crate::arrays::ArrayElement::Text)),
];
/// The columns of `ts_debug`; the dictionary lists and lexemes are in array text form.
pub(crate) const DEBUG_COLUMNS: [(&str, crate::types::SqlType); 6] = [
    ("alias", crate::types::SqlType::Text),
    ("description", crate::types::SqlType::Text),
    ("token", crate::types::SqlType::Text),
    ("dictionaries", crate::types::SqlType::Text),
    ("dictionary", crate::types::SqlType::Text),
    ("lexemes", crate::types::SqlType::Text),
];

const BLANK: &str = "blank";

fn token_id(token_type: &str) -> i32 {
    eggdb_search::TOKEN_TYPES
        .iter()
        .position(|(name, _)| *name == token_type)
        .map_or(0, |at| i32::try_from(at + 1).unwrap_or(0))
}

fn description_of(token_type: &str) -> &'static str {
    eggdb_search::TOKEN_TYPES
        .iter()
        .find(|(name, _)| *name == token_type)
        .map_or("", |(_, description)| description)
}

fn default_parser(value: Option<&Value>) -> SqlResult<()> {
    match value.and_then(text) {
        None => Ok(()),
        Some(name) if matches!(name.trim_start_matches("pg_catalog.").to_ascii_lowercase().as_str(), "default" | "3722") => Ok(()),
        Some(name) => Err(SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("text search parser \"{name}\" does not exist"),
        )),
    }
}

fn tokens(input: &str) -> Vec<(&'static str, &str)> {
    let mut found = Vec::new();
    let mut at = 0;
    for word in eggdb_search::words(input) {
        let start = (word.as_ptr() as usize).saturating_sub(input.as_ptr() as usize);
        if start > at
            && let Some(gap) = input.get(at..start)
        {
            found.push((BLANK, gap));
        }
        found.push((eggdb_search::token_type_of(word), word));
        at = at.max(start + word.len());
    }
    if let Some(rest) = input.get(at..).filter(|rest| !rest.is_empty()) {
        found.push((BLANK, rest));
    }
    found
}

/// The rows of `ts_token_type([parser])`.
pub(crate) fn token_type_rows(values: &[Value], sink: &mut dyn FnMut(Vec<Value>) -> SqlResult<()>) -> SqlResult<()> {
    default_parser(values.first())?;
    for (at, (alias, description)) in eggdb_search::TOKEN_TYPES.iter().enumerate() {
        sink(vec![
            Value::Integer(i32::try_from(at + 1).unwrap_or(0)),
            Value::Text((*alias).to_owned()),
            Value::Text((*description).to_owned()),
        ])?;
    }
    Ok(())
}

fn weight_letter(weight: Weight) -> &'static str {
    match weight {
        Weight::A => "A",
        Weight::B => "B",
        Weight::C => "C",
        Weight::D => "D",
    }
}

/// The rows of `unnest(tsvector)`: each lexeme in order with its positions and their weights,
/// both NULL for a lexeme stored without positions.
pub(crate) fn unnest_rows(values: &[Value], sink: &mut dyn FnMut(Vec<Value>) -> SqlResult<()>) -> SqlResult<()> {
    let Some(written) = values.first().and_then(text) else {
        return Ok(());
    };
    let vector = vector_of(&written);
    for lexeme in vector.lexemes().keys() {
        let weighted = vector.weighted_positions(lexeme, false);
        let (positions, weights) = match weighted.is_empty() {
            true => (Value::Null, Value::Null),
            false => (
                Value::Array(Box::new(crate::arrays::ArrayValue::new(
                    crate::arrays::ArrayElement::SmallInt,
                    weighted
                        .iter()
                        .map(|(position, _)| Value::SmallInt(i16::try_from(*position).unwrap_or(i16::MAX)))
                        .collect(),
                ))),
                Value::Array(Box::new(crate::arrays::ArrayValue::new(
                    crate::arrays::ArrayElement::Text,
                    weighted
                        .iter()
                        .map(|(_, weight)| Value::Text(weight_letter(*weight).to_owned()))
                        .collect(),
                ))),
            ),
        };
        sink(vec![Value::Text(lexeme.clone()), positions, weights])?;
    }
    Ok(())
}

/// The rows of `ts_parse(parser, text)`: every token, blanks included, in order.
pub(crate) fn parse_rows(values: &[Value], sink: &mut dyn FnMut(Vec<Value>) -> SqlResult<()>) -> SqlResult<()> {
    let [parser, input] = values else {
        return Err(SqlError::new(SqlState::UNDEFINED_FUNCTION, "function ts_parse takes a parser and a text"));
    };
    default_parser(Some(parser))?;
    let Some(input) = text(input) else {
        return Ok(());
    };
    for (token_type, token) in tokens(&input) {
        sink(vec![Value::Integer(token_id(token_type)), Value::Text(token.to_owned())])?;
    }
    Ok(())
}

fn array_text(items: &[String]) -> String {
    format!("{{{}}}", items.join(","))
}

/// The rows of `ts_debug([config,] text)` for a built-in configuration: each token's type,
/// the dictionaries its type maps to, the one that recognized it and its lexemes (`{}` for a
/// stop word, NULL for a blank).
pub(crate) fn debug_rows(values: &[Value], sink: &mut dyn FnMut(Vec<Value>) -> SqlResult<()>) -> SqlResult<()> {
    let (config, input) = match values {
        [input] => (DEFAULT_CONFIG, input),
        [config, input] => {
            let Some(name) = text(config) else {
                return Ok(());
            };
            match config_named(&name)? {
                Chosen::BuiltIn(config) => (config, input),
                Chosen::Defined(_) => {
                    return Err(SqlError::not_supported(
                        "ts_debug of a configuration made with CREATE TEXT SEARCH CONFIGURATION",
                    ));
                }
            }
        }
        _ => {
            return Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                "function ts_debug takes an optional configuration and a text",
            ));
        }
    };
    let Some(input) = text(input) else {
        return Ok(());
    };
    let stemmer = match config {
        Config::Simple | Config::Cjk | Config::Thai => "simple".to_owned(),
        language => format!("{}_stem", language.name()),
    };
    for (token_type, token) in tokens(&input) {
        let mut row = vec![
            Value::Text(token_type.to_owned()),
            Value::Text(description_of(token_type).to_owned()),
            Value::Text(token.to_owned()),
        ];
        if token_type == BLANK {
            row.extend([Value::Text("{}".to_owned()), Value::Null, Value::Null]);
        } else {
            let dictionary = if eggdb_search::Analyzer::word_types().contains(&token_type) {
                stemmer.clone()
            } else {
                "simple".to_owned()
            };
            let lexemes = config.lexeme(token).map_or_else(Vec::new, |lexeme| vec![lexeme]);
            row.extend([
                Value::Text(array_text(std::slice::from_ref(&dictionary))),
                Value::Text(dictionary),
                Value::Text(array_text(&lexemes)),
            ]);
        }
        sink(row)?;
    }
    Ok(())
}

fn written(name: &str, config: impl Lexer, input: &str) -> SqlResult<String> {
    Ok(match name {
        "to_tsvector" => TsVector::from_text(config, input).to_string(),
        "to_tsquery" => TsQuery::parse(config, input)
            .ok_or_else(|| syntax_error(input))?
            .to_string(),
        "plainto_tsquery" => TsQuery::plain(config, input).to_string(),
        "phraseto_tsquery" => TsQuery::phrase(config, input).to_string(),
        _ => TsQuery::web(config, input).to_string(),
    })
}

/// The text-search functions: `to_tsvector`, `to_tsquery`, `plainto_tsquery`,
/// `phraseto_tsquery`, `websearch_to_tsquery`, `ts_rank` and `ts_rank_cd`.
pub(crate) fn function(name: &str, values: &[Value]) -> SqlResult<Value> {
    match name {
        name if VECTOR_FUNCTIONS.contains(&name) => vector_function(name, values),
        "setweight" => setweight(values),
        "ts_headline" => ts_headline(values),
        "ts_rank" | "ts_rank_cd" => {
            let weights_given =
                |value: &Value| match value {
                    Value::Array(_) => true,
                    Value::Text(text) => text.trim_start().starts_with('{'),
                    _ => false,
                };
            let (weights, vector, query) = match values {
                [vector, query] => (None, vector, query),
                [weights, vector, query] | [weights, vector, query, _] if weights_given(weights) => {
                    (Some(rank_weights(weights)?), vector, query)
                }
                [vector, query, _] => (None, vector, query),
                _ => {
                    return Err(SqlError::new(
                        SqlState::UNDEFINED_FUNCTION,
                        format!("function {name} takes a tsvector and a tsquery"),
                    ));
                }
            };
            let (Some(vector), Some(query)) = (text(vector), text(query)) else {
                return Ok(Value::Null);
            };
            let weights = weights.unwrap_or(eggdb_search::DEFAULT_RANK_WEIGHTS);
            Ok(Value::Real(eggdb_search::ts_rank_weighted(
                &vector_of(&vector),
                &query_of(&query),
                weights,
            ) as f32))
        }
        _ => {
            let Some((config, input)) = with_config(values)? else {
                return Ok(Value::Null);
            };
            let written = match &config {
                Chosen::BuiltIn(config) => written(name, *config, &input)?,
                Chosen::Defined(analyzer) => written(name, &**analyzer, &input)?,
            };
            Ok(if name == "to_tsvector" {
                crate::text_types::tsvector_value(written)
            } else {
                crate::text_types::tsquery_value(written)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, arguments: &[&str]) -> Value {
        let values: Vec<Value> = arguments
            .iter()
            .map(|text| Value::Text((*text).to_owned()))
            .collect();
        function(name, &values).unwrap()
    }

    #[test]
    fn vector_and_query_utilities_follow_postgresql() {
        let texts = |items: &[&str]| {
            Value::Array(Box::new(crate::arrays::ArrayValue::new(
                crate::arrays::ArrayElement::Text,
                items.iter().map(|item| Value::Text((*item).to_owned())).collect(),
            )))
        };
        assert_eq!(call("tsvector_to_array", &["'fat':2 'rat':3"]), texts(&["fat", "rat"]));
        assert_eq!(
            call("array_to_tsvector", &["{fat,cat,rat}"]),
            crate::text_types::tsvector_value("'cat' 'fat' 'rat'".to_owned())
        );
        assert_eq!(
            call("ts_delete", &["'fat':2,4 'cat':3 'rat':5A", "fat"]),
            crate::text_types::tsvector_value("'cat':3 'rat':5A".to_owned())
        );
        assert_eq!(
            call("ts_filter", &["'fat':2,4 'cat':3B 'rat':5A", "{a,b}"]),
            crate::text_types::tsvector_value("'cat':3B 'rat':5A".to_owned())
        );
        assert_eq!(call("numnode", &["('fat' & 'rat') | 'cat'"]), Value::Integer(5));
        assert_eq!(call("querytree", &["'foo' & !'bar'"]), Value::Text("'foo'".to_owned()));
        assert_eq!(call("querytree", &["!'defined'"]), Value::Text("T".to_owned()));
        assert_eq!(
            call("tsquery_phrase", &["'fat'", "'cat'", "10"]),
            crate::text_types::tsquery_value("'fat' <10> 'cat'".to_owned())
        );
        assert!(function("ts_filter", &[Value::Text("'a':1".to_owned()), Value::Text("{x}".to_owned())]).is_err());
    }

    #[test]
    fn functions_give_postgresql_text_forms_and_match() {
        assert_eq!(
            call("to_tsvector", &["english", "The fat cats ate fat rats"]),
            crate::text_types::tsvector_value("'ate':4 'cat':3 'fat':2,5 'rat':6".to_owned())
        );
        assert_eq!(
            call("to_tsquery", &["fat & rats"]),
            crate::text_types::tsquery_value("'fat' & 'rat'".to_owned())
        );
        let vector = call("to_tsvector", &["a fat rat"]);
        let query = call("plainto_tsquery", &["fat rats"]);
        assert_eq!(matches(&vector, &query).unwrap(), Value::Boolean(true));
        assert_eq!(
            matches(
                &Value::Text("a cat".to_owned()),
                &Value::Text("rat".to_owned())
            )
            .unwrap(),
            Value::Boolean(false)
        );
        assert!(function("to_tsquery", &[Value::Text("fat &".to_owned())]).is_err());
        assert!(
            function(
                "to_tsvector",
                &[
                    Value::Text("klingon".to_owned()),
                    Value::Text("x".to_owned())
                ]
            )
            .is_err()
        );
        assert_eq!(matches(&Value::Null, &query).unwrap(), Value::Null);
    }
}
