//! PostgreSQL's cube and earthdistance extensions (#360), written from their manuals: `cube`
//! points and boxes of up to 100 dimensions with their constructors, accessors, set
//! operations, containment and overlap (missing dimensions count as zero), the coordinate
//! operators `->` and `~>`, the Euclidean, taxicab and Chebyshev distances `<->`, `<#>` and
//! `<=>`, and earthdistance's cube-based functions on an Earth of radius 6378168 metres and its
//! `point <@> point` distance in statute miles.

use crate::ast::BinaryOperator;
use crate::contrib_types::{ContribKind, of_kind};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::{SqlType, Value};
use std::cmp::Ordering;

const MOST_DIMENSIONS: usize = 100;
const EARTH_RADIUS_METRES: f64 = 6_378_168.0;
const EARTH_RADIUS_MILES: f64 = 3_958.747_716;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Cube {
    lower: Vec<f64>,
    upper: Vec<f64>,
}

impl Cube {
    fn point(coordinates: Vec<f64>) -> Self {
        Self {
            upper: coordinates.clone(),
            lower: coordinates,
        }
    }

    fn dimensions(&self) -> usize {
        self.lower.len()
    }

    fn is_point(&self) -> bool {
        self.lower == self.upper
    }

    fn low(&self, at: usize) -> f64 {
        match (self.lower.get(at), self.upper.get(at)) {
            (Some(a), Some(b)) => a.min(*b),
            _ => 0.0,
        }
    }

    fn high(&self, at: usize) -> f64 {
        match (self.lower.get(at), self.upper.get(at)) {
            (Some(a), Some(b)) => a.max(*b),
            _ => 0.0,
        }
    }
}

fn invalid(text: &str, detail: &str) -> SqlError {
    SqlError::new(SqlState::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for cube: \"{text}\""))
        .with_detail(detail.to_owned())
}

fn too_many() -> SqlError {
    SqlError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "A cube cannot have more than 100 dimensions.")
}

fn numbers(text: &str, whole: &str) -> SqlResult<Vec<f64>> {
    let found = text
        .split(',')
        .map(|part| part.trim().parse::<f64>().map_err(|_| invalid(whole, "syntax error")))
        .collect::<SqlResult<Vec<f64>>>()?;
    if found.len() > MOST_DIMENSIONS {
        return Err(too_many());
    }
    Ok(found)
}

fn parenthesized<'t>(text: &'t str, whole: &str) -> SqlResult<(&'t str, &'t str)> {
    let rest = text.trim_start().strip_prefix('(').ok_or_else(|| invalid(whole, "syntax error"))?;
    let close = rest.find(')').ok_or_else(|| invalid(whole, "syntax error"))?;
    Ok((&rest[..close], &rest[close + 1..]))
}

/// The cube written as `text`: `(x, ...),(y, ...)`, `(x, ...)` or `x, ...`, optionally in
/// square brackets.
pub(crate) fn parse(text: &str) -> SqlResult<Cube> {
    let mut body = text.trim();
    if let Some(inner) = body.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
        body = inner.trim();
    }
    if !body.starts_with('(') {
        return Ok(Cube::point(numbers(body, text)?));
    }
    let (first, rest) = parenthesized(body, text)?;
    let lower = numbers(first, text)?;
    let rest = rest.trim();
    if rest.is_empty() {
        return Ok(Cube::point(lower));
    }
    let rest = rest.strip_prefix(',').ok_or_else(|| invalid(text, "syntax error"))?;
    let (second, tail) = parenthesized(rest, text)?;
    if !tail.trim().is_empty() {
        return Err(invalid(text, "garbage at or near the end"));
    }
    let upper = numbers(second, text)?;
    if lower.len() != upper.len() {
        return Err(invalid(
            text,
            &format!("Different point dimensions in ({first}) and ({second})."),
        ));
    }
    Ok(Cube { lower, upper })
}

fn number_text(number: f64) -> String {
    Value::Double(number).to_text().unwrap_or_else(|| number.to_string())
}

fn corner(coordinates: &[f64]) -> String {
    format!("({})", coordinates.iter().map(|number| number_text(*number)).collect::<Vec<_>>().join(", "))
}

/// The cube as PostgreSQL prints it: `(1, 2)` for a point, `(1, 2),(3, 4)` for a box.
pub(crate) fn format(cube: &Cube) -> String {
    if cube.is_point() {
        corner(&cube.lower)
    } else {
        format!("{},{}", corner(&cube.lower), corner(&cube.upper))
    }
}

fn compare_cubes(left: &Cube, right: &Cube) -> Ordering {
    let shared = left.dimensions().min(right.dimensions());
    let by = |a: f64, b: f64| a.partial_cmp(&b).unwrap_or(Ordering::Equal);
    for at in 0..shared {
        let order = by(left.low(at), right.low(at));
        if order != Ordering::Equal {
            return order;
        }
    }
    for at in 0..shared {
        let order = by(left.high(at), right.high(at));
        if order != Ordering::Equal {
            return order;
        }
    }
    let widest = left.dimensions().max(right.dimensions());
    for at in shared..widest {
        let order = by(left.low(at), right.low(at)).then(by(left.high(at), right.high(at)));
        if order != Ordering::Equal {
            return order;
        }
    }
    left.dimensions().cmp(&right.dimensions())
}

pub(crate) fn compare_text(left: &str, right: &str) -> Ordering {
    match (parse(left), parse(right)) {
        (Ok(a), Ok(b)) => compare_cubes(&a, &b),
        _ => left.cmp(right),
    }
}

fn cube_value(cube: &Cube) -> Value {
    crate::contrib_types::value(ContribKind::Cube, format(cube))
}

fn is_cube(value: &Value) -> bool {
    of_kind(value, ContribKind::Cube).is_some()
}

fn cube_of(value: &Value) -> SqlResult<Cube> {
    match of_kind(value, ContribKind::Cube) {
        Some(text) => parse(text),
        None => match value {
            Value::Text(text) | Value::Bpchar(text) => parse(text),
            _ => Err(SqlError::new(SqlState::UNDEFINED_FUNCTION, "a cube argument was expected")),
        },
    }
}

fn float(value: &Value) -> SqlResult<f64> {
    value
        .as_float()
        .ok_or_else(|| SqlError::new(SqlState::UNDEFINED_FUNCTION, "a double precision argument was expected"))
}

fn floats(value: &Value) -> SqlResult<Vec<f64>> {
    let Value::Array(array) = value else {
        return Err(SqlError::new(SqlState::UNDEFINED_FUNCTION, "a double precision array was expected"));
    };
    let found = crate::array_dimensions::leaves(array)
        .into_iter()
        .map(|item| match item {
            Value::Null => Err(SqlError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "cannot work with arrays containing NULLs")),
            other => float(other),
        })
        .collect::<SqlResult<Vec<f64>>>()?;
    if found.len() > MOST_DIMENSIONS {
        return Err(too_many());
    }
    Ok(found)
}

fn overlaps(left: &Cube, right: &Cube) -> bool {
    (0..left.dimensions().max(right.dimensions()))
        .all(|at| left.low(at) <= right.high(at) && right.low(at) <= left.high(at))
}

fn contains(outer: &Cube, inner: &Cube) -> bool {
    (0..outer.dimensions().max(inner.dimensions()))
        .all(|at| outer.low(at) <= inner.low(at) && inner.high(at) <= outer.high(at))
}

fn gaps(left: &Cube, right: &Cube) -> Vec<f64> {
    (0..left.dimensions().max(right.dimensions()))
        .map(|at| (right.low(at) - left.high(at)).max(left.low(at) - right.high(at)).max(0.0))
        .collect()
}

fn euclidean(left: &Cube, right: &Cube) -> f64 {
    gaps(left, right).iter().map(|gap| gap * gap).sum::<f64>().sqrt()
}

fn union(left: &Cube, right: &Cube) -> Cube {
    let widest = left.dimensions().max(right.dimensions());
    Cube {
        lower: (0..widest).map(|at| left.low(at).min(right.low(at))).collect(),
        upper: (0..widest).map(|at| left.high(at).max(right.high(at))).collect(),
    }
}

fn intersection(left: &Cube, right: &Cube) -> Cube {
    let widest = left.dimensions().max(right.dimensions());
    Cube {
        lower: (0..widest).map(|at| left.low(at).max(right.low(at))).collect(),
        upper: (0..widest).map(|at| left.high(at).min(right.high(at))).collect(),
    }
}

fn enlarged(cube: &Cube, radius: f64, dimensions: usize) -> Cube {
    let widest = cube.dimensions().max(dimensions.min(MOST_DIMENSIONS));
    let mut lower = Vec::with_capacity(widest);
    let mut upper = Vec::with_capacity(widest);
    for at in 0..widest {
        let (mut low, mut high) = (cube.low(at) - radius, cube.high(at) + radius);
        if low > high {
            let middle = (cube.low(at) + cube.high(at)) / 2.0;
            low = middle;
            high = middle;
        }
        lower.push(low);
        upper.push(high);
    }
    Cube { lower, upper }
}

fn out_of_bounds(index: i64) -> SqlError {
    SqlError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, format!("cube index {index} is out of bounds"))
}

fn coordinate(cube: &Cube, index: i64) -> SqlResult<f64> {
    let dimensions = cube.dimensions() as i64;
    if index >= 1 && index <= dimensions {
        return Ok(cube.lower[(index - 1) as usize]);
    }
    if index > dimensions && index <= 2 * dimensions {
        return Ok(cube.upper[(index - dimensions - 1) as usize]);
    }
    Err(out_of_bounds(index))
}

fn ordering_coordinate(cube: &Cube, index: i64) -> SqlResult<f64> {
    if index == 0 || index.unsigned_abs() > 2 * MOST_DIMENSIONS as u64 {
        return Err(out_of_bounds(index));
    }
    let wanted = index.unsigned_abs() as usize;
    let dimension = (wanted - 1) / 2;
    let value = if dimension >= cube.dimensions() {
        0.0
    } else if wanted % 2 == 1 {
        cube.low(dimension)
    } else {
        cube.high(dimension)
    };
    Ok(if index < 0 { -value } else { value })
}

fn great_circle_from_chord(chord: f64) -> f64 {
    if chord <= 0.0 {
        return 0.0;
    }
    if chord >= 2.0 * EARTH_RADIUS_METRES {
        return std::f64::consts::PI * EARTH_RADIUS_METRES;
    }
    2.0 * EARTH_RADIUS_METRES * (chord / (2.0 * EARTH_RADIUS_METRES)).asin()
}

fn chord_from_great_circle(distance: f64) -> f64 {
    if distance <= 0.0 {
        return 0.0;
    }
    if distance / EARTH_RADIUS_METRES > std::f64::consts::PI {
        return 2.0 * EARTH_RADIUS_METRES;
    }
    2.0 * EARTH_RADIUS_METRES * (distance / (2.0 * EARTH_RADIUS_METRES)).sin()
}

fn point_miles(left: &Value, right: &Value) -> SqlResult<f64> {
    let point = |value: &Value| -> SqlResult<(f64, f64)> {
        match crate::geometric_types::geometric_of(value) {
            Some(found) if found.kind == crate::geometric_types::GeometricKind::Point && found.numbers.len() == 2 => {
                Ok((found.numbers[0], found.numbers[1]))
            }
            _ => match value {
                Value::Text(text) => {
                    let parsed = crate::geometric_types::parse(text, crate::geometric_types::GeometricKind::Point)?;
                    Ok((parsed.numbers[0], parsed.numbers[1]))
                }
                _ => Err(SqlError::new(SqlState::UNDEFINED_FUNCTION, "operator does not exist: <@> on these types")),
            },
        }
    };
    let ((longitude_1, latitude_1), (longitude_2, latitude_2)) = (point(left)?, point(right)?);
    let (lat_1, lat_2) = (latitude_1.to_radians(), latitude_2.to_radians());
    let mut longitude_gap = (longitude_1.to_radians() - longitude_2.to_radians()).abs();
    if longitude_gap > std::f64::consts::PI {
        longitude_gap = 2.0 * std::f64::consts::PI - longitude_gap;
    }
    let half_latitude = ((lat_1 - lat_2) / 2.0).sin();
    let half_longitude = (longitude_gap / 2.0).sin();
    let sine = (half_latitude * half_latitude + lat_1.cos() * lat_2.cos() * half_longitude * half_longitude)
        .sqrt()
        .min(1.0);
    Ok(2.0 * EARTH_RADIUS_MILES * sine.asin())
}

const FUNCTIONS: [&str; 22] = [
    "cube",
    "cube_dim",
    "cube_ll_coord",
    "cube_ur_coord",
    "cube_is_point",
    "cube_distance",
    "cube_subset",
    "cube_union",
    "cube_inter",
    "cube_size",
    "cube_enlarge",
    "cube_contains",
    "cube_contained",
    "cube_overlap",
    "earth",
    "ll_to_earth",
    "latitude",
    "longitude",
    "earth_distance",
    "earth_box",
    "sec_to_gc",
    "gc_to_sec",
];

pub(crate) fn result_type(name: &str) -> Option<SqlType> {
    let cube = SqlType::Defined(ContribKind::Cube.defined_type());
    match crate::contrib_types::operator_symbol(name) {
        Some("~>" | "<@>") => return Some(SqlType::Double),
        _ => {}
    }
    match name {
        "cube" | "cube_subset" | "cube_union" | "cube_inter" | "cube_enlarge" | "ll_to_earth" | "earth_box" => Some(cube),
        "cube_dim" => Some(SqlType::Integer),
        "cube_is_point" | "cube_contains" | "cube_contained" | "cube_overlap" => Some(SqlType::Boolean),
        "cube_ll_coord" | "cube_ur_coord" | "cube_distance" | "cube_size" | "earth" | "latitude" | "longitude"
        | "earth_distance" | "sec_to_gc" | "gc_to_sec" => Some(SqlType::Double),
        _ => None,
    }
}

/// The value of a cube or earthdistance function, of `~>` and `<@>`, or of `&&` on cubes.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let symbol = crate::contrib_types::operator_symbol(name);
    let cube_overlap = name == crate::ranges::OVERLAPS && values.iter().any(is_cube);
    let takes_cube_first = matches!(name, "latitude" | "longitude") && values.first().is_some_and(is_cube);
    let known = matches!(symbol, Some("~>" | "<@>"))
        || cube_overlap
        || takes_cube_first
        || (FUNCTIONS.contains(&name) && !matches!(name, "latitude" | "longitude"));
    if !known {
        return None;
    }
    if values.iter().any(Value::is_null) {
        return Some(Ok(Value::Null));
    }
    Some(call(name, symbol, cube_overlap, values))
}

fn call(name: &str, symbol: Option<&str>, cube_overlap: bool, values: &[Value]) -> SqlResult<Value> {
    if cube_overlap {
        let [left, right] = values else {
            return Err(SqlError::new(SqlState::UNDEFINED_FUNCTION, "operator && takes two cubes"));
        };
        return Ok(Value::Boolean(overlaps(&cube_of(left)?, &cube_of(right)?)));
    }
    match (symbol, values) {
        (Some("~>"), [cube, index]) => {
            let index = index.as_integer().ok_or_else(|| out_of_bounds(0))?;
            return ordering_coordinate(&cube_of(cube)?, index).map(Value::Double);
        }
        (Some("<@>"), [left, right]) => return point_miles(left, right).map(Value::Double),
        _ => {}
    }
    let wrong = || SqlError::new(SqlState::UNDEFINED_FUNCTION, format!("function {name} does not take these arguments"));
    match (name, values) {
        ("cube", [Value::Array(_), Value::Array(_)]) => {
            let (lower, upper) = (floats(&values[0])?, floats(&values[1])?);
            if lower.len() != upper.len() {
                return Err(SqlError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, "UR and LL arrays must be of same length"));
            }
            Ok(cube_value(&Cube { lower, upper }))
        }
        ("cube", [Value::Array(_)]) => Ok(cube_value(&Cube::point(floats(&values[0])?))),
        ("cube", [first, rest @ ..]) if is_cube(first) || matches!(first, Value::Text(_)) && !rest.is_empty() => {
            let mut cube = cube_of(first)?;
            if cube.dimensions() >= MOST_DIMENSIONS {
                return Err(too_many());
            }
            match rest {
                [both] => {
                    let number = float(both)?;
                    cube.lower.push(number);
                    cube.upper.push(number);
                }
                [low, high] => {
                    cube.lower.push(float(low)?);
                    cube.upper.push(float(high)?);
                }
                _ => return Err(wrong()),
            }
            Ok(cube_value(&cube))
        }
        ("cube", [Value::Text(text)]) => Ok(cube_value(&parse(text)?)),
        ("cube", [low]) => Ok(cube_value(&Cube::point(vec![float(low)?]))),
        ("cube", [low, high]) => Ok(cube_value(&Cube {
            lower: vec![float(low)?],
            upper: vec![float(high)?],
        })),
        ("cube_dim", [cube]) => Ok(Value::Integer(cube_of(cube)?.dimensions() as i32)),
        ("cube_ll_coord" | "cube_ur_coord", [cube, index]) => {
            let cube = cube_of(cube)?;
            let index = index.as_integer().ok_or_else(wrong)?;
            if index < 1 || index as usize > cube.dimensions() {
                return Ok(Value::Double(0.0));
            }
            let at = index as usize - 1;
            Ok(Value::Double(if name == "cube_ll_coord" { cube.low(at) } else { cube.high(at) }))
        }
        ("cube_is_point", [cube]) => Ok(Value::Boolean(cube_of(cube)?.is_point())),
        ("cube_distance", [left, right]) => Ok(Value::Double(euclidean(&cube_of(left)?, &cube_of(right)?))),
        ("cube_subset", [cube, indexes]) => {
            let cube = cube_of(cube)?;
            let Value::Array(array) = indexes else {
                return Err(wrong());
            };
            let mut picked = Cube { lower: Vec::new(), upper: Vec::new() };
            for item in crate::array_dimensions::leaves(array) {
                let index = item.as_integer().ok_or_else(wrong)?;
                if index < 1 || index as usize > cube.dimensions() {
                    return Err(SqlError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, "Index out of bounds"));
                }
                picked.lower.push(cube.lower[index as usize - 1]);
                picked.upper.push(cube.upper[index as usize - 1]);
            }
            if picked.dimensions() > MOST_DIMENSIONS {
                return Err(too_many());
            }
            Ok(cube_value(&picked))
        }
        ("cube_union", [left, right]) => Ok(cube_value(&union(&cube_of(left)?, &cube_of(right)?))),
        ("cube_inter", [left, right]) => Ok(cube_value(&intersection(&cube_of(left)?, &cube_of(right)?))),
        ("cube_size", [cube]) => {
            let cube = cube_of(cube)?;
            Ok(Value::Double((0..cube.dimensions()).map(|at| cube.high(at) - cube.low(at)).product()))
        }
        ("cube_enlarge", [cube, radius, dimensions]) => {
            let dimensions = dimensions.as_integer().ok_or_else(wrong)?.max(0) as usize;
            Ok(cube_value(&enlarged(&cube_of(cube)?, float(radius)?, dimensions)))
        }
        ("cube_contains", [left, right]) => Ok(Value::Boolean(contains(&cube_of(left)?, &cube_of(right)?))),
        ("cube_contained", [left, right]) => Ok(Value::Boolean(contains(&cube_of(right)?, &cube_of(left)?))),
        ("cube_overlap", [left, right]) => Ok(Value::Boolean(overlaps(&cube_of(left)?, &cube_of(right)?))),
        ("earth", []) => Ok(Value::Double(EARTH_RADIUS_METRES)),
        ("ll_to_earth", [latitude, longitude]) => {
            let (latitude, longitude) = (float(latitude)?.to_radians(), float(longitude)?.to_radians());
            Ok(cube_value(&Cube::point(vec![
                EARTH_RADIUS_METRES * latitude.cos() * longitude.cos(),
                EARTH_RADIUS_METRES * latitude.cos() * longitude.sin(),
                EARTH_RADIUS_METRES * latitude.sin(),
            ])))
        }
        ("latitude", [cube]) => {
            let cube = cube_of(cube)?;
            let ratio = (cube.low(2) / EARTH_RADIUS_METRES).clamp(-1.0, 1.0);
            Ok(Value::Double(ratio.asin().to_degrees()))
        }
        ("longitude", [cube]) => {
            let cube = cube_of(cube)?;
            Ok(Value::Double(cube.low(1).atan2(cube.low(0)).to_degrees()))
        }
        ("earth_distance", [left, right]) => {
            Ok(Value::Double(great_circle_from_chord(euclidean(&cube_of(left)?, &cube_of(right)?))))
        }
        ("earth_box", [cube, radius]) => {
            Ok(cube_value(&enlarged(&cube_of(cube)?, chord_from_great_circle(float(radius)?), 3)))
        }
        ("sec_to_gc", [chord]) => Ok(Value::Double(great_circle_from_chord(float(chord)?))),
        ("gc_to_sec", [distance]) => Ok(Value::Double(chord_from_great_circle(float(distance)?))),
        _ => Err(wrong()),
    }
}

/// `@>` and `<@` when a side is a cube.
pub(crate) fn containment(contains_operator: bool, left: &Value, right: &Value) -> Option<SqlResult<Value>> {
    if !is_cube(left) && !is_cube(right) {
        return None;
    }
    if left.is_null() || right.is_null() {
        return Some(Ok(Value::Null));
    }
    Some((|| {
        let (left, right) = (cube_of(left)?, cube_of(right)?);
        Ok(Value::Boolean(if contains_operator { contains(&left, &right) } else { contains(&right, &left) }))
    })())
}

/// `cube -> n`: the n-th coordinate, the lower corner's first.
pub(crate) fn coordinate_operator(cube: &Value, index: &Value) -> Option<SqlResult<Value>> {
    if !is_cube(cube) {
        return None;
    }
    if index.is_null() {
        return Some(Ok(Value::Null));
    }
    Some(cube_of(cube).and_then(|cube| {
        let index = index.as_integer().ok_or_else(|| out_of_bounds(0))?;
        coordinate(&cube, index).map(Value::Double)
    }))
}

/// `<->`, `<#>` and `<=>` between cubes.
pub(crate) fn distance(operator: BinaryOperator, left: &Value, right: &Value) -> Option<SqlResult<Value>> {
    if !is_cube(left) && !is_cube(right) {
        return None;
    }
    if left.is_null() || right.is_null() {
        return Some(Ok(Value::Null));
    }
    Some((|| {
        let gaps = gaps(&cube_of(left)?, &cube_of(right)?);
        Ok(Value::Double(match operator {
            BinaryOperator::VectorL2Distance => gaps.iter().map(|gap| gap * gap).sum::<f64>().sqrt(),
            BinaryOperator::VectorNegativeInnerProduct => gaps.iter().sum(),
            _ => gaps.iter().copied().fold(0.0, f64::max),
        }))
    })())
}

#[cfg(test)]
mod tests {
    use super::{Cube, contains, euclidean, format, great_circle_from_chord, overlaps, parse};

    #[test]
    fn cubes_parse_print_and_measure() {
        assert_eq!(format(&parse("(1,2),(3,4)").unwrap()), "(1, 2),(3, 4)");
        assert_eq!(format(&parse("1, 2.5").unwrap()), "(1, 2.5)");
        assert_eq!(format(&parse("[(0),(1)]").unwrap()), "(0),(1)");
        assert!(parse("(1,2),(3)").is_err());
        let unit = parse("(0,0),(1,1)").unwrap();
        assert!(contains(&unit, &parse("(0.5,0.5)").unwrap()));
        assert!(overlaps(&unit, &parse("(1,1),(2,2)").unwrap()));
        assert_eq!(euclidean(&Cube::point(vec![0.0, 0.0]), &Cube::point(vec![3.0, 4.0])), 5.0);
        assert!((great_circle_from_chord(0.0)).abs() < 1e-9);
    }
}
