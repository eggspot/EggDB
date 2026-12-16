//! Arrays of more than one dimension (#158), as PostgreSQL has them: an array of `n`
//! dimensions is kept as an [`ArrayValue`] whose items are arrays of `n - 1` dimensions, all of
//! one shape (the same lower bounds and lengths), down to the elements. The element type is
//! the same at every level.

use crate::arrays::{ArrayElement, ArrayValue};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::Value;

/// The most dimensions an array may have, as in PostgreSQL.
pub(crate) const MOST_DIMENSIONS: usize = 6;

/// Whether `array` has more than one dimension.
pub(crate) fn is_nested(array: &ArrayValue) -> bool {
    matches!(array.items.first(), Some(Value::Array(_)))
}

/// The lower bound and length of each dimension of `array`, outermost first; none for an empty
/// array.
pub(crate) fn dimensions(array: &ArrayValue) -> Vec<(i32, usize)> {
    let mut found = Vec::new();
    let mut level = array;
    while !level.items.is_empty() {
        found.push((level.lower_bound, level.items.len()));
        match level.items.first() {
            Some(Value::Array(inner)) => level = inner,
            _ => break,
        }
    }
    found
}

/// The elements of `array` in storage order: the last subscript varies fastest.
pub(crate) fn leaves(array: &ArrayValue) -> Vec<&Value> {
    fn collect<'a>(array: &'a ArrayValue, out: &mut Vec<&'a Value>) {
        for item in &array.items {
            match item {
                Value::Array(inner) => collect(inner, out),
                other => out.push(other),
            }
        }
    }
    let mut out = Vec::new();
    collect(array, &mut out);
    out
}

/// How many elements `array` holds, over all its dimensions.
pub(crate) fn leaf_count(array: &ArrayValue) -> usize {
    dimensions(array).iter().map(|(_, length)| *length).product::<usize>() * usize::from(!array.items.is_empty())
}

fn too_many_dimensions(count: usize) -> SqlError {
    SqlError::new(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        format!("number of array dimensions ({count}) exceeds the maximum allowed ({MOST_DIMENSIONS})"),
    )
}

fn mismatched() -> SqlError {
    SqlError::new(
        SqlState::ARRAY_SUBSCRIPT_ERROR,
        "multidimensional arrays must have array expressions with matching dimensions",
    )
}

/// The array of `shape` (lower bound and length per dimension) holding `items` in storage
/// order.
pub(crate) fn from_leaves(element: ArrayElement, shape: &[(i32, usize)], items: Vec<Value>) -> SqlResult<ArrayValue> {
    if shape.is_empty() {
        return Ok(ArrayValue::new(element, Vec::new()));
    }
    if shape.len() > MOST_DIMENSIONS {
        return Err(too_many_dimensions(shape.len()));
    }
    let total = shape.iter().try_fold(1usize, |total, (_, length)| total.checked_mul(*length));
    if total != Some(items.len()) {
        return Err(mismatched());
    }
    fn build(element: ArrayElement, shape: &[(i32, usize)], items: &mut std::vec::IntoIter<Value>) -> ArrayValue {
        let Some(((lower_bound, length), rest)) = shape.split_first() else {
            return ArrayValue::new(element, Vec::new());
        };
        let built = if rest.is_empty() {
            items.by_ref().take(*length).collect()
        } else {
            (0..*length)
                .map(|_| Value::Array(Box::new(build(element, rest, items))))
                .collect()
        };
        ArrayValue {
            element,
            lower_bound: *lower_bound,
            items: built,
        }
    }
    Ok(build(element, shape, &mut items.into_iter()))
}

/// The array one dimension deeper whose rows are `rows`, arrays of one shape, as
/// `ARRAY[ARRAY[...], ...]` and `array_agg` of arrays build it; empty when every row is empty.
pub(crate) fn stacked(element: ArrayElement, rows: Vec<ArrayValue>) -> SqlResult<ArrayValue> {
    let Some(first) = rows.first() else {
        return Ok(ArrayValue::new(element, Vec::new()));
    };
    let shape = dimensions(first);
    if rows.iter().any(|row| dimensions(row) != shape) {
        return Err(mismatched());
    }
    if shape.is_empty() {
        return Ok(ArrayValue::new(element, Vec::new()));
    }
    if shape.len() + 1 > MOST_DIMENSIONS {
        return Err(too_many_dimensions(shape.len() + 1));
    }
    let items = rows
        .into_iter()
        .map(|row| Value::Array(Box::new(ArrayValue { element, ..row })))
        .collect();
    Ok(ArrayValue::new(element, items))
}

/// `array_dims`: `[1:2][1:3]`; `None` for an empty array.
pub(crate) fn dimensions_text(array: &ArrayValue) -> Option<String> {
    let shape = dimensions(array);
    if shape.is_empty() {
        return None;
    }
    Some(
        shape
            .iter()
            .map(|(lower, length)| format!("[{lower}:{}]", i64::from(*lower) + *length as i64 - 1))
            .collect(),
    )
}

/// Sets the lower bound of every array at each depth of `array` to the bound given for that
/// depth.
pub(crate) fn set_lower_bounds(array: &mut ArrayValue, bounds: &[i32]) {
    let Some((first, rest)) = bounds.split_first() else {
        return;
    };
    array.lower_bound = *first;
    for item in &mut array.items {
        if let Value::Array(inner) = item {
            set_lower_bounds(inner, rest);
        }
    }
}

/// The element at `subscripts`, one per dimension; NULL when a subscript is out of range or
/// their number is not the array's number of dimensions.
pub(crate) fn element_at(array: &ArrayValue, subscripts: &[i64]) -> Value {
    let mut level = array;
    for (at, subscript) in subscripts.iter().enumerate() {
        let index = subscript - i64::from(level.lower_bound);
        let Some(item) = usize::try_from(index).ok().and_then(|index| level.items.get(index)) else {
            return Value::Null;
        };
        match item {
            Value::Array(inner) if at + 1 < subscripts.len() => level = inner,
            Value::Array(_) => return Value::Null,
            _ if at + 1 < subscripts.len() => return Value::Null,
            element => return element.clone(),
        }
    }
    Value::Null
}

/// The slice of `array` over `ranges`, one inclusive range per leading dimension, the later
/// dimensions taken whole; every lower bound of the result is 1, and it is empty when a range
/// holds nothing.
pub(crate) fn sliced(array: &ArrayValue, ranges: &[(i64, i64)]) -> ArrayValue {
    fn level(array: &ArrayValue, ranges: &[(i64, i64)]) -> Option<ArrayValue> {
        let first = i64::from(array.lower_bound);
        let last = first + array.items.len() as i64 - 1;
        let (low, high) = ranges.first().copied().unwrap_or((first, last));
        let (from, to) = (low.max(first), high.min(last));
        if from > to {
            return None;
        }
        let start = usize::try_from(from - first).ok()?;
        let end = usize::try_from(to - first).ok()?;
        let rest = ranges.get(1..).unwrap_or_default();
        let items = array
            .items
            .get(start..=end)?
            .iter()
            .map(|item| match item {
                Value::Array(inner) => level(inner, rest).map(|inner| Value::Array(Box::new(inner))),
                element => Some(element.clone()),
            })
            .collect::<Option<Vec<Value>>>()?;
        Some(ArrayValue::new(array.element, items))
    }
    level(array, ranges).unwrap_or_else(|| ArrayValue::new(array.element, Vec::new()))
}

/// `array_cat` of two arrays where one has a dimension more than the other or both have more
/// than one: the rows of both, or the lower one added as a row before or after.
pub(crate) fn concatenated(element: ArrayElement, left: &ArrayValue, right: &ArrayValue) -> SqlResult<ArrayValue> {
    let (left_shape, right_shape) = (dimensions(left), dimensions(right));
    let rows = |array: &ArrayValue| -> Vec<ArrayValue> {
        array
            .items
            .iter()
            .filter_map(|item| match item {
                Value::Array(inner) => Some((**inner).clone()),
                _ => None,
            })
            .collect()
    };
    let joined: Vec<ArrayValue> = if left_shape.len() == right_shape.len() {
        if left_shape.get(1..) != right_shape.get(1..) {
            return Err(cannot_concatenate());
        }
        rows(left).into_iter().chain(rows(right)).collect()
    } else if left_shape.len() == right_shape.len() + 1 {
        if left_shape.get(1..) != Some(right_shape.as_slice()) {
            return Err(cannot_concatenate());
        }
        let mut joined = rows(left);
        joined.push(right.clone());
        joined
    } else if right_shape.len() == left_shape.len() + 1 {
        if right_shape.get(1..) != Some(left_shape.as_slice()) {
            return Err(cannot_concatenate());
        }
        std::iter::once(left.clone()).chain(rows(right)).collect()
    } else {
        return Err(cannot_concatenate());
    };
    let lower_bound = if left_shape.len() >= right_shape.len() { left.lower_bound } else { right.lower_bound };
    let mut result = stacked(element, joined)?;
    result.lower_bound = lower_bound;
    Ok(result)
}

fn cannot_concatenate() -> SqlError {
    SqlError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, "cannot concatenate incompatible arrays")
        .with_detail("Arrays with differing element dimensions are not compatible for concatenation.")
}

#[cfg(test)]
mod tests {
    use super::{dimensions, dimensions_text, element_at, from_leaves, leaves, sliced, stacked};
    use crate::arrays::{ArrayElement, ArrayValue};
    use crate::types::Value;

    fn row(values: &[i32]) -> ArrayValue {
        ArrayValue::new(ArrayElement::Integer, values.iter().map(|value| Value::Integer(*value)).collect())
    }

    #[test]
    fn rows_stack_into_a_matrix_that_reads_by_two_subscripts_and_slices() {
        let matrix = stacked(ArrayElement::Integer, vec![row(&[1, 2, 3]), row(&[4, 5, 6])]).unwrap();
        assert_eq!(dimensions(&matrix), vec![(1, 2), (1, 3)]);
        assert_eq!(dimensions_text(&matrix).as_deref(), Some("[1:2][1:3]"));
        assert_eq!(element_at(&matrix, &[2, 3]), Value::Integer(6));
        assert_eq!(element_at(&matrix, &[2]), Value::Null);
        assert_eq!(element_at(&matrix, &[3, 1]), Value::Null);
        let corner = sliced(&matrix, &[(2, 2), (2, 3)]);
        assert_eq!(leaves(&corner), vec![&Value::Integer(5), &Value::Integer(6)]);
        assert_eq!(dimensions(&corner), vec![(1, 1), (1, 2)]);
        assert!(stacked(ArrayElement::Integer, vec![row(&[1]), row(&[1, 2])]).is_err());
        let rebuilt = from_leaves(ArrayElement::Integer, &[(1, 2), (1, 3)], (1..=6).map(Value::Integer).collect()).unwrap();
        assert_eq!(rebuilt, matrix);
    }
}
