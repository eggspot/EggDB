use crate::arrays::{ArrayElement, ArrayValue, MAX_ARRAY_GROWTH, check_upper_bound};
use crate::ast::{Expr, ExprKind, InsertValue, Literal, Name};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::Evaluator;
use crate::json::Json;
use crate::types::{Conversion, DefinedKind, SqlType, Value, convert};

/// The value of a column one part of which is assigned, as in `SET a[1] = 5`: the column's
/// type, its value before, the assigned value and the steps that lead to the part.
pub(crate) const ASSIGNED_PART: &str = "*assigned part*";
/// One step of [`ASSIGNED_PART`]: its kind, then its field name or subscripts.
pub(crate) const ASSIGNED_STEP: &str = "*assigned step*";

const FIELD: i64 = 0;
const ELEMENT: i64 = 1;
const SLICE: i64 = 2;
const SLICE_FROM: i64 = 3;
const SLICE_TO: i64 = 4;
const WHOLE_SLICE: i64 = 5;

fn call(name: &str, arguments: Vec<Expr>, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Function {
            name: name.to_owned(),
            arguments,
        },
        position,
    }
}

fn step(kind: i64, operands: impl IntoIterator<Item = Expr>, position: usize) -> Expr {
    let kind = Expr {
        kind: ExprKind::Literal(Literal::Integer(kind)),
        position,
    };
    call(
        ASSIGNED_STEP,
        std::iter::once(kind).chain(operands).collect(),
        position,
    )
}

pub(crate) fn field_step(field: Name) -> Expr {
    let position = field.position;
    let name = Expr {
        kind: ExprKind::Literal(Literal::String(field.text)),
        position,
    };
    step(FIELD, [name], position)
}

pub(crate) fn element_step(subscript: Expr) -> Expr {
    let position = subscript.position;
    step(ELEMENT, [subscript], position)
}

pub(crate) fn slice_step(low: Option<Expr>, high: Option<Expr>, position: usize) -> Expr {
    let kind = match (&low, &high) {
        (Some(_), Some(_)) => SLICE,
        (Some(_), None) => SLICE_FROM,
        (None, Some(_)) => SLICE_TO,
        (None, None) => WHOLE_SLICE,
    };
    step(kind, low.into_iter().chain(high), position)
}

pub(crate) fn null(position: usize) -> Expr {
    Expr {
        kind: ExprKind::Literal(Literal::Null),
        position,
    }
}

fn is_part(value: &InsertValue) -> bool {
    matches!(
        value,
        InsertValue::Expr(Expr {
            kind: ExprKind::Function { name, .. },
            ..
        }) if name == ASSIGNED_PART
    )
}

fn default_of_part(steps: &[Expr], position: usize) -> SqlError {
    let is_field = steps.last().is_some_and(|step| kind_of(step) == Some(FIELD));
    SqlError::not_supported(if is_field {
        "cannot set a subfield to DEFAULT"
    } else {
        "cannot set an array element to DEFAULT"
    })
    .at(position)
}

/// Adds `column = value`, or an assignment to the part of `column` that `steps` lead to, whose
/// other parts keep what `before` holds. Parts of one column assigned one after another become
/// one assignment.
pub(crate) fn add_assignment(
    assignments: &mut Vec<(Name, InsertValue)>,
    column: Name,
    steps: Vec<Expr>,
    value: InsertValue,
    before: Expr,
) -> SqlResult<()> {
    if steps.is_empty() {
        assignments.push((column, value));
        return Ok(());
    }
    let position = column.position;
    let InsertValue::Expr(value) = value else {
        return Err(default_of_part(&steps, position));
    };
    let earlier = assignments
        .iter()
        .position(|(name, value)| name.text == column.text && is_part(value));
    let before = match earlier.and_then(|at| assignments.get_mut(at)) {
        Some((_, InsertValue::Expr(earlier))) => std::mem::replace(earlier, null(position)),
        _ => before,
    };
    let part = call(
        ASSIGNED_PART,
        [null(position), before, value].into_iter().chain(steps).collect(),
        position,
    );
    match earlier.and_then(|at| assignments.get_mut(at)) {
        Some((_, value)) => *value = InsertValue::Expr(part),
        None => assignments.push((column, InsertValue::Expr(part))),
    }
    Ok(())
}

/// Tells an assignment to a part of a column the column's type.
pub(crate) fn give_type(expr: &mut Expr, sql_type: SqlType) {
    let ExprKind::Function { name, arguments } = &mut expr.kind else {
        return;
    };
    if name != ASSIGNED_PART {
        return;
    }
    if let [declared, before, ..] = arguments.as_mut_slice() {
        declared.kind = ExprKind::Constant {
            value: Value::Null,
            sql_type: Some(sql_type),
        };
        give_type(before, sql_type);
    }
}

/// The assignments to a part of a column among `assignments`, each with its column.
pub(crate) fn parts_among<'a>(
    assignments: impl IntoIterator<Item = (&'a Name, &'a mut InsertValue)>,
) -> Vec<(&'a str, &'a mut Expr)> {
    assignments
        .into_iter()
        .filter_map(|(name, value)| match value {
            InsertValue::Expr(expr) if assigns_part(expr) => Some((name.text.as_str(), expr)),
            _ => None,
        })
        .collect()
}

/// Whether `expr` assigns to a part of a column.
pub(crate) fn assigns_part(expr: &Expr) -> bool {
    matches!(&expr.kind, ExprKind::Function { name, .. } if name == ASSIGNED_PART)
}

/// [`give_type`] for each of `parts`, whose column's type `type_of` tells.
pub(crate) fn give_types(parts: Vec<(&str, &mut Expr)>, type_of: &dyn Fn(&str) -> Option<SqlType>) {
    for (column, part) in parts {
        if let Some(sql_type) = type_of(column) {
            give_type(part, sql_type);
        }
    }
}

enum Step<'e> {
    Field(&'e str),
    Element(&'e Expr),
    Slice(Option<&'e Expr>, Option<&'e Expr>),
}

fn malformed() -> SqlError {
    SqlError::new(
        SqlState::INTERNAL_ERROR,
        "an assignment to a part of a column has lost its type or path",
    )
}

fn kind_of(step: &Expr) -> Option<i64> {
    match &step.kind {
        ExprKind::Function { arguments, .. } => match arguments.first().map(|kind| &kind.kind) {
            Some(ExprKind::Literal(Literal::Integer(kind))) => Some(*kind),
            _ => None,
        },
        _ => None,
    }
}

fn read_step(step: &Expr) -> SqlResult<Step<'_>> {
    let ExprKind::Function { arguments, .. } = &step.kind else {
        return Err(malformed());
    };
    match (kind_of(step), arguments.get(1), arguments.get(2)) {
        (Some(FIELD), Some(name), _) => match &name.kind {
            ExprKind::Literal(Literal::String(name)) => Ok(Step::Field(name)),
            _ => Err(malformed()),
        },
        (Some(ELEMENT), Some(subscript), _) => Ok(Step::Element(subscript)),
        (Some(SLICE), Some(low), Some(high)) => Ok(Step::Slice(Some(low), Some(high))),
        (Some(SLICE_FROM), Some(low), _) => Ok(Step::Slice(Some(low), None)),
        (Some(SLICE_TO), Some(high), _) => Ok(Step::Slice(None, Some(high))),
        (Some(WHOLE_SLICE), _, _) => Ok(Step::Slice(None, None)),
        _ => Err(malformed()),
    }
}

/// The value of an [`ASSIGNED_PART`] call: the column's value with the assigned part changed.
pub(crate) fn assigned(evaluator: &Evaluator<'_>, arguments: &[Expr]) -> SqlResult<Value> {
    let [declared, before, value, steps @ ..] = arguments else {
        return Err(malformed());
    };
    let ExprKind::Constant {
        sql_type: Some(sql_type),
        ..
    } = &declared.kind
    else {
        return Err(malformed());
    };
    let steps = steps.iter().map(read_step).collect::<SqlResult<Vec<_>>>()?;
    let before = evaluator.eval(before, Some(*sql_type))?;
    Assigning { evaluator, value }.stored(before, *sql_type, &steps)
}

struct Assigning<'a, 'e> {
    evaluator: &'a Evaluator<'e>,
    value: &'a Expr,
}

enum Subscript {
    Element(i64),
    Slice(Option<i64>, Option<i64>),
}

fn subscript_error(message: impl Into<String>) -> SqlError {
    SqlError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, message)
}

fn out_of_range() -> SqlError {
    subscript_error("array subscript out of range")
}

fn wrong_subscript_count() -> SqlError {
    subscript_error("wrong number of array subscripts")
}

fn too_large() -> SqlError {
    SqlError::new(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        "array size exceeds the maximum allowed",
    )
}

impl Assigning<'_, '_> {
    fn value_as(&self, sql_type: SqlType) -> SqlResult<Value> {
        let value = self.evaluator.eval(self.value, Some(sql_type))?;
        convert(value, sql_type, Conversion::Assignment)
            .map_err(|error| error.at_if_unplaced(self.value.position))
    }

    fn stored(&self, before: Value, sql_type: SqlType, steps: &[Step<'_>]) -> SqlResult<Value> {
        let Some(first) = steps.first() else {
            return self.value_as(sql_type);
        };
        if let Some(defined) = sql_type.defined()
            && defined.kind == DefinedKind::Domain
        {
            let base = crate::user_types::domain_base(defined.oid).ok_or_else(malformed)?;
            return self.stored(before, base, steps);
        }
        if let Step::Field(field) = first {
            return self.with_field(before, sql_type, field, &steps[1..]);
        }
        match sql_type {
            SqlType::Array(element) => self.with_elements(before, element, steps),
            SqlType::Jsonb => self.with_member(&before, steps),
            _ => Err(SqlError::new(
                SqlState::DATATYPE_MISMATCH,
                format!(
                    "cannot subscript type {} because it does not support subscripting",
                    sql_type.name()
                ),
            )
            .at(self.value.position)),
        }
    }

    fn with_field(&self, before: Value, sql_type: SqlType, field: &str, rest: &[Step<'_>]) -> SqlResult<Value> {
        let composite = sql_type
            .defined()
            .filter(|defined| defined.kind == DefinedKind::Composite)
            .and_then(|defined| Some((defined.oid, crate::user_types::composite_attributes(defined.oid)?)));
        let Some((oid, attributes)) = composite else {
            return Err(SqlError::new(
                SqlState::DATATYPE_MISMATCH,
                format!(
                    "cannot assign to field \"{field}\" because its type {} is not a composite type",
                    sql_type.name()
                ),
            )
            .at(self.value.position));
        };
        let Some(at) = attributes.iter().position(|attribute| attribute.name == field) else {
            return Err(SqlError::new(
                SqlState::UNDEFINED_COLUMN,
                format!(
                    "cannot assign to field \"{field}\" because there is no such column in data type {}",
                    sql_type.name()
                ),
            )
            .at(self.value.position));
        };
        let mut fields = crate::records::fields_of(&before).map(<[Value]>::to_vec).unwrap_or_default();
        fields.resize(attributes.len(), Value::Null);
        let held = std::mem::replace(&mut fields[at], Value::Null);
        fields[at] = self.stored(held, attributes[at].sql_type, rest)?;
        let names = attributes.into_iter().map(|attribute| attribute.name).collect();
        Ok(crate::records::record_value(oid, fields, names))
    }

    fn integer(&self, subscript: &Expr) -> SqlResult<i64> {
        let value = self.evaluator.eval(subscript, Some(SqlType::Integer))?;
        match convert(value, SqlType::Integer, Conversion::Assignment)?.as_integer() {
            Some(value) => Ok(value),
            None => Err(SqlError::new(
                SqlState::NULL_VALUE_NOT_ALLOWED,
                "array subscript in assignment must not be null",
            )
            .at(subscript.position)),
        }
    }

    fn with_elements(&self, before: Value, element: ArrayElement, steps: &[Step<'_>]) -> SqlResult<Value> {
        let mut subscripts = Vec::new();
        for step in steps {
            subscripts.push(match step {
                Step::Element(subscript) => Subscript::Element(self.integer(subscript)?),
                Step::Slice(low, high) => {
                    let bound = |bound: &Option<&Expr>| bound.map(|bound| self.integer(bound)).transpose();
                    Subscript::Slice(bound(low)?, bound(high)?)
                }
                Step::Field(_) => break,
            });
        }
        let rest = &steps[subscripts.len()..];
        let array = match before {
            Value::Array(array) => *array,
            _ => ArrayValue::new(element, Vec::new()),
        };
        if subscripts.iter().any(|subscript| matches!(subscript, Subscript::Slice(..))) {
            if !rest.is_empty() {
                return Err(SqlError::not_supported("assigning to a field of an array slice").at(self.value.position));
            }
            return self.with_slice(array, element, &subscripts);
        }
        let places: Vec<i64> = subscripts
            .iter()
            .filter_map(|subscript| match subscript {
                Subscript::Element(at) => Some(*at),
                Subscript::Slice(..) => None,
            })
            .collect();
        let held = crate::array_dimensions::element_at(&array, &places);
        let value = self.stored(held, element.sql_type(), rest)?;
        Ok(Value::Array(Box::new(with_element(array, &places, value)?)))
    }

    fn with_slice(&self, array: ArrayValue, element: ArrayElement, subscripts: &[Subscript]) -> SqlResult<Value> {
        let shape = crate::array_dimensions::dimensions(&array);
        if !shape.is_empty() && shape.len() != subscripts.len() {
            return Err(wrong_subscript_count());
        }
        let mut ranges = Vec::with_capacity(subscripts.len());
        for (at, subscript) in subscripts.iter().enumerate() {
            let known = shape
                .get(at)
                .map(|(lower, length)| (i64::from(*lower), i64::from(*lower) + *length as i64 - 1));
            let (low, high) = match subscript {
                Subscript::Element(high) => (Some(1), Some(*high)),
                Subscript::Slice(low, high) => (*low, *high),
            };
            let (Some(low), Some(high)) = (
                low.or(known.map(|(lower, _)| lower)),
                high.or(known.map(|(_, upper)| upper)),
            ) else {
                return Err(subscript_error("array slice subscript must provide both boundaries").with_detail(
                    "When assigning to a slice of an empty array value, slice boundaries must be fully specified.",
                ));
            };
            if low > high {
                return Err(subscript_error("upper bound cannot be less than lower bound"));
            }
            ranges.push((low, high));
        }
        let Value::Array(source) = self.value_as(SqlType::Array(element))? else {
            return Ok(if shape.is_empty() && array.items.is_empty() {
                Value::Null
            } else {
                Value::Array(Box::new(array))
            });
        };
        let wanted = ranges
            .iter()
            .try_fold(1i64, |total, (low, high)| total.checked_mul(high.checked_sub(*low)?.checked_add(1)?))
            .filter(|wanted| *wanted <= MAX_ARRAY_GROWTH)
            .ok_or_else(too_large)?;
        let leaves = crate::array_dimensions::leaves(&source);
        if (leaves.len() as i64) < wanted {
            return Err(subscript_error("source array too small"));
        }
        let mut items = leaves
            .into_iter()
            .take(usize::try_from(wanted).unwrap_or(0))
            .cloned()
            .collect::<Vec<Value>>()
            .into_iter();
        if shape.is_empty() {
            let shape = ranges
                .iter()
                .map(|(low, high)| {
                    let lower = i32::try_from(*low).map_err(|_| out_of_range())?;
                    let length = usize::try_from(high - low + 1).unwrap_or(0);
                    check_upper_bound(lower, length)?;
                    Ok((lower, length))
                })
                .collect::<SqlResult<Vec<_>>>()?;
            let built = crate::array_dimensions::from_leaves(element, &shape, items.collect())?;
            return Ok(Value::Array(Box::new(built)));
        }
        let mut array = array;
        fill_slice(&mut array, &ranges, &mut items)?;
        Ok(Value::Array(Box::new(array)))
    }

    fn with_member(&self, before: &Value, steps: &[Step<'_>]) -> SqlResult<Value> {
        let mut path = Vec::with_capacity(steps.len());
        for step in steps {
            let Step::Element(subscript) = step else {
                return Err(SqlError::new(
                    SqlState::DATATYPE_MISMATCH,
                    "jsonb subscript does not support slices",
                )
                .at(self.value.position));
            };
            let key = self.evaluator.eval(subscript, None)?;
            path.push(match (key.as_integer(), key.character_text()) {
                (Some(index), _) => MemberKey::Index(index),
                (None, Some(name)) => MemberKey::Name(name.to_owned()),
                (None, None) if key.is_null() => {
                    return Err(SqlError::new(
                        SqlState::NULL_VALUE_NOT_ALLOWED,
                        "jsonb subscript in assignment must not be null",
                    )
                    .at(subscript.position));
                }
                (None, None) => {
                    return Err(SqlError::new(
                        SqlState::DATATYPE_MISMATCH,
                        format!("subscript type {} is not supported", key.type_name()),
                    )
                    .with_hint("jsonb subscript must be coercible to either integer or text.")
                    .at(subscript.position));
                }
            });
        }
        let new = match self.value_as(SqlType::Jsonb)? {
            Value::Null => Json::Null,
            value => crate::json_functions::jsonb_tree(&value).ok_or_else(malformed)??,
        };
        let mut document = match before {
            Value::Null => empty_container(&path),
            held => crate::json_functions::jsonb_tree(held).ok_or_else(malformed)??,
        };
        set_member(&mut document, &path, 1, new)?;
        crate::json_functions::jsonb_value(&document)
    }
}

fn with_element(mut array: ArrayValue, places: &[i64], value: Value) -> SqlResult<ArrayValue> {
    let element = array.element;
    if array.items.is_empty() {
        let shape = places
            .iter()
            .map(|place| i32::try_from(*place).map(|lower| (lower, 1)).map_err(|_| out_of_range()))
            .collect::<SqlResult<Vec<_>>>()?;
        return crate::array_dimensions::from_leaves(element, &shape, vec![value]);
    }
    if crate::array_dimensions::dimensions(&array).len() != places.len() {
        return Err(wrong_subscript_count());
    }
    let [place] = places else {
        replace_element(&mut array, places, value)?;
        return Ok(array);
    };
    extend_to(&mut array, *place, *place)?;
    replace_element(&mut array, places, value)?;
    Ok(array)
}

fn offset_of(array: &ArrayValue, place: i64) -> Option<usize> {
    let offset = place.checked_sub(i64::from(array.lower_bound))?;
    usize::try_from(offset).ok().filter(|offset| *offset < array.items.len())
}

fn replace_element(array: &mut ArrayValue, places: &[i64], value: Value) -> SqlResult<()> {
    let Some((place, rest)) = places.split_first() else {
        return Err(wrong_subscript_count());
    };
    let offset = offset_of(array, *place).ok_or_else(out_of_range)?;
    match (&mut array.items[offset], rest) {
        (held, []) => {
            *held = value;
            Ok(())
        }
        (Value::Array(inner), rest) => replace_element(inner, rest, value),
        _ => Err(wrong_subscript_count()),
    }
}

fn extend_to(array: &mut ArrayValue, low: i64, high: i64) -> SqlResult<()> {
    let lower = i64::from(array.lower_bound);
    let upper = lower + array.items.len() as i64 - 1;
    let growth = (lower - low).max(0).saturating_add((high - upper).max(0));
    if growth > MAX_ARRAY_GROWTH {
        return Err(too_large());
    }
    if low < lower {
        let mut items = vec![Value::Null; usize::try_from(lower - low).unwrap_or(0)];
        items.append(&mut array.items);
        array.items = items;
        array.lower_bound = i32::try_from(low).map_err(|_| out_of_range())?;
    }
    if high > upper {
        let length = usize::try_from(high - i64::from(array.lower_bound) + 1).map_err(|_| out_of_range())?;
        check_upper_bound(array.lower_bound, length)?;
        array.items.resize(length, Value::Null);
    }
    Ok(())
}

fn fill_slice(array: &mut ArrayValue, ranges: &[(i64, i64)], items: &mut dyn Iterator<Item = Value>) -> SqlResult<()> {
    let Some(((low, high), rest)) = ranges.split_first() else {
        return Err(wrong_subscript_count());
    };
    if rest.is_empty() && !crate::array_dimensions::is_nested(array) {
        extend_to(array, *low, *high)?;
    }
    for place in *low..=*high {
        let offset = offset_of(array, place).ok_or_else(out_of_range)?;
        match &mut array.items[offset] {
            Value::Array(inner) if !rest.is_empty() => fill_slice(inner, rest, items)?,
            held if rest.is_empty() => *held = items.next().unwrap_or(Value::Null),
            _ => return Err(wrong_subscript_count()),
        }
    }
    Ok(())
}

enum MemberKey {
    Name(String),
    Index(i64),
}

fn empty_container(path: &[MemberKey]) -> Json {
    match path.first() {
        None => Json::Null,
        Some(MemberKey::Name(_)) => Json::Object(Vec::new()),
        Some(MemberKey::Index(_)) => Json::Array(Vec::new()),
    }
}

fn set_member(node: &mut Json, path: &[MemberKey], depth: usize, new: Json) -> SqlResult<()> {
    let Some((key, rest)) = path.split_first() else {
        *node = new;
        return Ok(());
    };
    match node {
        Json::Object(members) => {
            let name = match key {
                MemberKey::Name(name) => name.clone(),
                MemberKey::Index(index) => index.to_string(),
            };
            if let Some((_, held)) = members.iter_mut().find(|(member, _)| *member == name) {
                return set_member(&mut held.value, rest, depth + 1, new);
            }
            let mut added = empty_container(rest);
            set_member(&mut added, rest, depth + 1, new)?;
            members.push((name, crate::json_functions::leaf(added)));
            Ok(())
        }
        Json::Array(items) => {
            let index = match key {
                MemberKey::Index(index) => *index,
                MemberKey::Name(name) => name.trim().parse().map_err(|_| {
                    SqlError::new(
                        SqlState::INVALID_TEXT_REPRESENTATION,
                        format!("path element at position {depth} is not an integer: \"{name}\""),
                    )
                })?,
            };
            let length = items.len() as i64;
            let place = if index < 0 { index.saturating_add(length) } else { index };
            let Ok(place) = usize::try_from(place) else {
                return Err(SqlError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("path element at position {depth} is out of range: {index}"),
                ));
            };
            if place as i64 - length > MAX_ARRAY_GROWTH {
                return Err(too_large());
            }
            if place >= items.len() {
                items.resize_with(place, || crate::json_functions::leaf(Json::Null));
                items.push(crate::json_functions::leaf(empty_container(rest)));
            }
            set_member(&mut items[place].value, rest, depth + 1, new)
        }
        _ => Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "cannot replace existing key",
        )
        .with_detail("The path assumes key is a composite object, but it is a scalar value.")),
    }
}
