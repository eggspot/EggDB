//! PostgreSQL's operators on geometric values, by the symbol each is written with: which side
//! of each other two values lie on, where they meet, which point is nearest, and turning and
//! scaling by a point. Written from PostgreSQL's documentation of its geometric operators.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::geometric_types::{
    EPSILON, GeometricKind, GeometricValue, bounding, boxed, center, distance, edges, geometric_of,
    length, no_operator, overlaps, point, point_distance, points, same, segments_cross, to_segment, value,
};
use crate::types::Value;

type Point = (f64, f64);
type Segment = (Point, Point);

fn about_equal(a: f64, b: f64) -> bool {
    (a - b).abs() <= EPSILON
}

/// The way a line or a segment runs.
fn direction(of: &GeometricValue) -> Option<Point> {
    match (of.kind, of.numbers.as_slice()) {
        (GeometricKind::Line, [a, b, _]) => Some((-b, *a)),
        (GeometricKind::Lseg, [x1, y1, x2, y2]) => Some((x2 - x1, y2 - y1)),
        _ => None,
    }
}

fn cross((ax, ay): Point, (bx, by): Point) -> f64 {
    ax * by - ay * bx
}

fn are_parallel(a: Point, b: Point) -> bool {
    cross(a, b).abs() <= EPSILON * a.0.hypot(a.1) * b.0.hypot(b.1)
}

fn are_perpendicular(a: Point, b: Point) -> bool {
    are_parallel(a, (-b.1, b.0))
}

/// `A`, `B` and `C` of the line a value lies on.
fn line_of(of: &GeometricValue) -> Option<(f64, f64, f64)> {
    match (of.kind, of.numbers.as_slice()) {
        (GeometricKind::Line, [a, b, c]) => Some((*a, *b, *c)),
        (GeometricKind::Lseg, [x1, y1, x2, y2]) => Some((y1 - y2, x2 - x1, x1 * y2 - x2 * y1)),
        _ => None,
    }
}

/// The point where the lines through two values meet; `None` when they run in parallel.
fn meeting_point(a: &GeometricValue, b: &GeometricValue) -> Option<Point> {
    if are_parallel(direction(a)?, direction(b)?) {
        return None;
    }
    let ((a1, b1, c1), (a2, b2, c2)) = (line_of(a)?, line_of(b)?);
    let determinant = a1 * b2 - a2 * b1;
    Some(((b1 * c2 - b2 * c1) / determinant, (c1 * a2 - c2 * a1) / determinant))
}

fn segment(of: &GeometricValue) -> Option<Segment> {
    match (of.kind, of.numbers.as_slice()) {
        (GeometricKind::Lseg, [x1, y1, x2, y2]) => Some(((*x1, *y1), (*x2, *y2))),
        _ => None,
    }
}

fn from_segment(((x1, y1), (x2, y2)): Segment) -> GeometricValue {
    GeometricValue {
        kind: GeometricKind::Lseg,
        closed: false,
        numbers: vec![x1, y1, x2, y2],
    }
}

fn box_edges(of: &GeometricValue) -> Vec<Segment> {
    let (high_x, high_y, low_x, low_y) = bounding(of);
    edges(&[(low_x, low_y), (low_x, high_y), (high_x, high_y), (high_x, low_y)], true)
}

/// The point two values share when both are lines or segments and are not parallel.
fn crossing(a: &GeometricValue, b: &GeometricValue) -> Option<Point> {
    let at = meeting_point(a, b)?;
    let on = |of: &GeometricValue| segment(of).is_none_or(|(from, to)| to_segment(at, from, to) <= EPSILON);
    (on(a) && on(b)).then_some(at)
}

fn within_box(at: Point, of: &GeometricValue) -> bool {
    let (high_x, high_y, low_x, low_y) = bounding(of);
    at.0 <= high_x + EPSILON && at.0 >= low_x - EPSILON && at.1 <= high_y + EPSILON && at.1 >= low_y - EPSILON
}

/// `a ?# b`: whether two values meet.
fn meet(a: &GeometricValue, b: &GeometricValue) -> Option<bool> {
    use GeometricKind::{Box, Line, Lseg, Path};
    Some(match (a.kind, b.kind) {
        (Lseg | Line, Lseg | Line) => crossing(a, b).is_some(),
        (Box, Box) => overlaps(a, b),
        (Lseg | Line, Box) => {
            segment(a).is_some_and(|(from, to)| within_box(from, b) || within_box(to, b))
                || box_edges(b).into_iter().any(|edge| crossing(a, &from_segment(edge)).is_some())
        }
        (Path, Path) => {
            let others = edges(&points(b), b.closed);
            edges(&points(a), a.closed)
                .into_iter()
                .any(|edge| others.iter().any(|other| segments_cross(edge, *other)))
        }
        _ => return None,
    })
}

fn nearest_on_segment(at: Point, (from, to): Segment) -> Point {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let squared = dx * dx + dy * dy;
    if squared == 0.0 {
        return from;
    }
    let along = (((at.0 - from.0) * dx + (at.1 - from.1) * dy) / squared).clamp(0.0, 1.0);
    (from.0 + along * dx, from.1 + along * dy)
}

fn nearer(candidates: impl IntoIterator<Item = (Point, Point)>) -> Option<Point> {
    candidates
        .into_iter()
        .min_by(|(p, q), (r, s)| distance(*p, *q).total_cmp(&distance(*r, *s)))
        .map(|(_, on)| on)
}

fn nearest_between(from: Segment, on: Segment) -> Option<Point> {
    crossing(&from_segment(from), &from_segment(on)).or_else(|| {
        nearer([
            (from.0, nearest_on_segment(from.0, on)),
            (from.1, nearest_on_segment(from.1, on)),
            (nearest_on_segment(on.0, from), on.0),
            (nearest_on_segment(on.1, from), on.1),
        ])
    })
}

/// `a ## b`: the point of `b` nearest to `a`.
fn nearest(a: &GeometricValue, b: &GeometricValue) -> Option<Option<Point>> {
    use GeometricKind::{Box, Line, Lseg, Point as At};
    let at = (a.numbers[0], a.numbers[1]);
    Some(match (a.kind, b.kind) {
        (At, Line) => {
            let (la, lb, lc) = line_of(b)?;
            let away = (la * at.0 + lb * at.1 + lc) / (la * la + lb * lb);
            Some((at.0 - la * away, at.1 - lb * away))
        }
        (At, Lseg) => Some(nearest_on_segment(at, segment(b)?)),
        (At, Box) => {
            let (high_x, high_y, low_x, low_y) = bounding(b);
            Some((at.0.clamp(low_x, high_x), at.1.clamp(low_y, high_y)))
        }
        (Line, Lseg) => {
            if are_parallel(direction(a)?, direction(b)?) {
                return Some(None);
            }
            crossing(a, b).or_else(|| {
                let (from, to) = segment(b)?;
                let away = |end: Point| point_distance(end, a).unwrap_or(f64::MAX);
                Some(if away(from) <= away(to) { from } else { to })
            })
        }
        (Lseg, Lseg) => nearest_between(segment(a)?, segment(b)?),
        (Lseg, Box) => {
            let own = segment(a)?;
            let inside = [own.0, own.1].into_iter().find(|end| within_box(*end, b));
            inside.or_else(|| {
                nearer(box_edges(b).into_iter().filter_map(|edge| {
                    let on = nearest_between(own, edge)?;
                    Some((nearest_on_segment(on, own), on))
                }))
            })
        }
        _ => return None,
    })
}

fn segments_apart(a: Segment, b: Segment) -> f64 {
    if segments_cross(a, b) {
        return 0.0;
    }
    [to_segment(a.0, b.0, b.1), to_segment(a.1, b.0, b.1), to_segment(b.0, a.0, a.1), to_segment(b.1, a.0, a.1)]
        .into_iter()
        .fold(f64::MAX, f64::min)
}

fn sides(of: &GeometricValue) -> Option<Vec<Segment>> {
    match of.kind {
        GeometricKind::Lseg => segment(of).map(|own| vec![own]),
        GeometricKind::Box => Some(box_edges(of)),
        GeometricKind::Path => {
            let corners = points(of);
            Some(if let [only] = corners.as_slice() { vec![(*only, *only)] } else { edges(&corners, of.closed) })
        }
        _ => None,
    }
}

/// How far two values lie apart, when neither is a point and they are not of one kind that
/// [`crate::geometric_types::distance_between`] measures itself.
pub(crate) fn distance_apart(a: &GeometricValue, b: &GeometricValue) -> Option<f64> {
    use GeometricKind::{Box, Circle, Line, Lseg, Path, Polygon};
    match (a.kind, b.kind) {
        (Line, Line) => Some(match meeting_point(a, b) {
            Some(_) => 0.0,
            None => {
                let (la, lb, lc) = line_of(a)?;
                let on = if lb.abs() > EPSILON { (0.0, -lc / lb) } else { (-lc / la, 0.0) };
                point_distance(on, b)?
            }
        }),
        (Lseg, Line) | (Line, Lseg) => {
            let (own, line) = if a.kind == Lseg { (a, b) } else { (b, a) };
            if crossing(own, line).is_some() {
                return Some(0.0);
            }
            let (from, to) = segment(own)?;
            Some(point_distance(from, line)?.min(point_distance(to, line)?))
        }
        (Circle, Polygon) | (Polygon, Circle) => {
            let (circle, polygon) = if a.kind == Circle { (a, b) } else { (b, a) };
            let away = point_distance((circle.numbers[0], circle.numbers[1]), polygon)?;
            Some((away - circle.numbers[2]).max(0.0))
        }
        (Lseg, Box) | (Box, Lseg) if meet(if a.kind == Lseg { a } else { b }, if a.kind == Lseg { b } else { a }) == Some(true) => {
            Some(0.0)
        }
        (Lseg, Lseg | Box) | (Box, Lseg) | (Path, Path) => {
            let others = sides(b)?;
            Some(
                sides(a)?
                    .into_iter()
                    .flat_map(|own| others.iter().map(move |other| segments_apart(own, *other)))
                    .fold(f64::MAX, f64::min),
            )
        }
        _ => None,
    }
}

fn mapped(of: &GeometricValue, turn: impl Fn(Point) -> Point, scale: f64) -> GeometricValue {
    if of.kind == GeometricKind::Circle {
        let (x, y) = turn((of.numbers[0], of.numbers[1]));
        return GeometricValue { numbers: vec![x, y, of.numbers[2] * scale], ..of.clone() };
    }
    let numbers: Vec<f64> = points(of).into_iter().map(turn).flat_map(|(x, y)| [x, y]).collect();
    let cornered = match numbers.as_slice() {
        [x1, y1, x2, y2] if of.kind == GeometricKind::Box => Some(boxed(*x1, *y1, *x2, *y2)),
        _ => None,
    };
    GeometricValue { numbers: cornered.unwrap_or(numbers), ..of.clone() }
}

/// `value * point`: turned by the point's angle and scaled by its distance from the origin.
pub(crate) fn turned(of: &GeometricValue, (px, py): Point) -> GeometricValue {
    mapped(of, |(x, y)| (x * px - y * py, x * py + y * px), px.hypot(py))
}

/// `value / point`: what `*` by the same point undoes.
pub(crate) fn turned_back(of: &GeometricValue, (px, py): Point) -> SqlResult<GeometricValue> {
    let squared = px * px + py * py;
    if squared == 0.0 {
        return Err(SqlError::new(SqlState::DIVISION_BY_ZERO, "division by zero"));
    }
    Ok(mapped(
        of,
        |(x, y)| ((x * px + y * py) / squared, (y * px - x * py) / squared),
        1.0 / px.hypot(py),
    ))
}

/// Where the bounding box of one value lies to that of another, along one axis.
fn beside(symbol: &str, a: &GeometricValue, b: &GeometricValue) -> Option<bool> {
    let ((ahx, ahy, alx, aly), (bhx, bhy, blx, bly)) = (bounding(a), bounding(b));
    let slack = if a.kind == GeometricKind::Polygon { 0.0 } else { EPSILON };
    let less = |x: f64, y: f64| y - x > slack;
    let at_most = |x: f64, y: f64| x - y <= slack;
    let points = a.kind == GeometricKind::Point;
    Some(match symbol {
        "<<" => less(ahx, blx),
        "&<" => at_most(ahx, bhx),
        "&>" => at_most(blx, alx),
        ">>" => less(bhx, alx),
        "<<|" => less(ahy, bly),
        "&<|" => at_most(ahy, bhy),
        "|&>" => at_most(bly, aly),
        "|>>" => less(bhy, aly),
        "<^" if points => less(ahy, bly),
        "<^" => at_most(ahy, bly),
        ">^" if points => less(bhy, aly),
        ">^" => at_most(bhy, aly),
        _ => return None,
    })
}

fn of_one(symbol: &str, only: &GeometricValue) -> Option<Value> {
    use GeometricKind::{Line, Lseg, Path, Polygon};
    let answer = match (symbol, only.kind) {
        ("@@", kind) if !matches!(kind, Line | Path) => center(only).map(|(x, y)| value(point(x, y))),
        ("@-@", Lseg | Path) => length(only).map(Value::Double),
        ("#", Path | Polygon) => i32::try_from(points(only).len()).ok().map(Value::Integer),
        ("?-", Lseg | Line) => direction(only).map(|(_, dy)| Value::Boolean(dy.abs() <= EPSILON)),
        ("?|", Lseg | Line) => direction(only).map(|(dx, _)| Value::Boolean(dx.abs() <= EPSILON)),
        _ => None,
    };
    answer
}

fn of_two(symbol: &str, a: &GeometricValue, b: &GeometricValue) -> Option<Value> {
    use GeometricKind::{Box, Line, Lseg, Point as At};
    let answer = match (symbol, a.kind, b.kind) {
        ("&&", _, _) if a.kind == b.kind => overlaps(a, b),
        ("~=", _, _) if a.kind == b.kind => same(a, b),
        ("?#", _, _) => meet(a, b)?,
        ("?-", At, At) => about_equal(a.numbers[1], b.numbers[1]),
        ("?|", At, At) => about_equal(a.numbers[0], b.numbers[0]),
        ("?||", Line, Line) | ("?||", Lseg, Lseg) => are_parallel(direction(a)?, direction(b)?),
        ("?-|", Line, Line) | ("?-|", Lseg, Lseg) => are_perpendicular(direction(a)?, direction(b)?),
        ("##", _, _) => {
            return nearest(a, b).map(|found| found.map_or(Value::Null, |(x, y)| value(point(x, y))));
        }
        ("#", Line, Line) | ("#", Lseg, Lseg) => {
            return Some(crossing(a, b).map_or(Value::Null, |(x, y)| value(point(x, y))));
        }
        ("#", Box, Box) => {
            if !overlaps(a, b) {
                return Some(Value::Null);
            }
            let ((ahx, ahy, alx, aly), (bhx, bhy, blx, bly)) = (bounding(a), bounding(b));
            return Some(value(GeometricValue {
                kind: Box,
                closed: true,
                numbers: vec![ahx.min(bhx), ahy.min(bhy), alx.max(blx), aly.max(bly)],
            }));
        }
        _ if a.kind == b.kind => beside(symbol, a, b)?,
        _ => return None,
    };
    Some(Value::Boolean(answer))
}

const SYMBOLS: [&str; 23] = [
    "@@", "@-@", "#", "?-", "?|", "?#", "?||", "?-|", "##", "&&", "~=", "<<", "&<", "&>", ">>", "<<|", "&<|", "|&>",
    "|>>", "<^", ">^", "@>", "<@",
];

/// The answer of the operator `symbol` for geometric values; `None` when an operand is not
/// one, or when the symbol compares or measures as other types do.
pub(crate) fn by_symbol(symbol: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    if !SYMBOLS.contains(&symbol) {
        return None;
    }
    match values {
        [only] => {
            let only = geometric_of(only)?;
            Some(of_one(symbol, only).ok_or_else(|| {
                SqlError::new(
                    SqlState::UNDEFINED_FUNCTION,
                    format!("operator does not exist: {symbol} {}", only.kind.name()),
                )
            }))
        }
        [left, right] => {
            if matches!(symbol, "@>" | "<@") {
                return crate::geometric_types::containment(symbol == "@>", left, right);
            }
            let (a, b) = (geometric_of(left)?, geometric_of(right)?);
            Some(of_two(symbol, a, b).ok_or_else(|| no_operator(symbol, a, b)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::by_symbol;
    use crate::error::SqlResult;
    use crate::geometric_types::{GeometricKind, arithmetic, distance_between, parse, value};
    use crate::types::Value;

    fn made(kind: GeometricKind, text: &str) -> Value {
        value(parse(text, kind).unwrap())
    }

    fn shown(answer: Option<SqlResult<Value>>) -> String {
        answer.unwrap().unwrap().to_text().unwrap_or_else(|| "NULL".to_owned())
    }

    fn lseg(text: &str) -> Value {
        made(GeometricKind::Lseg, text)
    }

    #[test]
    fn segments_meet_run_in_parallel_and_stand_upright() {
        let (rising, falling) = (lseg("[(0,0),(2,2)]"), lseg("[(0,2),(2,0)]"));
        assert_eq!(shown(by_symbol("?#", &[rising.clone(), falling.clone()])), "true");
        assert_eq!(shown(by_symbol("#", &[rising.clone(), falling.clone()])), "(1,1)");
        assert_eq!(shown(by_symbol("?-|", &[rising.clone(), falling])), "true");
        let apart = lseg("[(1,0),(3,2)]");
        assert_eq!(shown(by_symbol("?||", &[rising.clone(), apart.clone()])), "true");
        assert_eq!(shown(by_symbol("?#", &[rising.clone(), apart.clone()])), "false");
        assert_eq!(shown(by_symbol("#", &[rising, apart])), "NULL");
        assert_eq!(shown(by_symbol("?-", &[lseg("[(0,1),(5,1)]")])), "true");
        assert_eq!(shown(by_symbol("?|", &[lseg("[(0,1),(5,1)]")])), "false");
        assert_eq!(shown(by_symbol("@-@", &[lseg("[(0,0),(3,4)]")])), "5");
    }

    #[test]
    fn boxes_lie_beside_each_other_and_share_a_part() {
        let of = |text: &str| made(GeometricKind::Box, text);
        let (low, high) = (of("(1,1),(0,0)"), of("(5,5),(3,3)"));
        for (symbol, expected) in [("<<", "true"), (">>", "false"), ("<<|", "true"), ("&<", "true"), ("|>>", "false"), ("<^", "true")] {
            assert_eq!(shown(by_symbol(symbol, &[low.clone(), high.clone()])), expected, "{symbol}");
        }
        assert_eq!(shown(by_symbol("#", &[low.clone(), high])), "NULL");
        assert_eq!(shown(by_symbol("#", &[low.clone(), of("(3,3),(0.5,0.5)")])), "(1,1),(0.5,0.5)");
        assert_eq!(shown(by_symbol("@@", &[low])), "(0.5,0.5)");
    }

    #[test]
    fn the_nearest_point_lies_on_the_second_value() {
        let at = made(GeometricKind::Point, "(1,5)");
        assert_eq!(shown(by_symbol("##", &[at.clone(), lseg("[(0,0),(4,0)]")])), "(1,0)");
        assert_eq!(shown(by_symbol("##", &[at.clone(), made(GeometricKind::Box, "(2,2),(0,0)")])), "(1,2)");
        assert_eq!(shown(by_symbol("##", &[at, made(GeometricKind::Line, "{0,-1,3}")])), "(1,3)");
        assert_eq!(shown(by_symbol("##", &[lseg("[(0,3),(4,3)]"), lseg("[(2,0),(2,1)]")])), "(2,1)");
    }

    #[test]
    fn distances_between_lines_segments_boxes_and_polygons() {
        let far = |a: &Value, b: &Value| shown(distance_between(a, b));
        assert_eq!(far(&lseg("[(0,0),(4,0)]"), &lseg("[(2,3),(2,9)]")), "3");
        assert_eq!(far(&made(GeometricKind::Line, "{0,-1,0}"), &made(GeometricKind::Line, "{0,-1,2}")), "2");
        assert_eq!(far(&lseg("[(5,0),(5,1)]"), &made(GeometricKind::Box, "(2,2),(0,0)")), "3");
        assert_eq!(far(&lseg("[(1,1),(9,9)]"), &made(GeometricKind::Box, "(2,2),(0,0)")), "0");
        let circle = made(GeometricKind::Circle, "<(5,0),1>");
        assert_eq!(far(&circle, &made(GeometricKind::Polygon, "((0,-1),(0,1),(1,1),(1,-1))")), "3");
    }

    #[test]
    fn a_point_turns_scales_and_turns_back() {
        use crate::ast::BinaryOperator::{Add, Divide, Multiply};
        let quarter = made(GeometricKind::Point, "(0,2)");
        let start = made(GeometricKind::Point, "(1,0)");
        let turned = arithmetic(Multiply, &start, &quarter).unwrap().unwrap();
        assert_eq!(turned.to_text().unwrap(), "(0,2)");
        assert_eq!(shown(arithmetic(Divide, &turned, &quarter)), "(1,0)");
        let nowhere = made(GeometricKind::Point, "(0,0)");
        assert_eq!(arithmetic(Divide, &start, &nowhere).unwrap().unwrap_err().state().code(), "22012");
        let circle = made(GeometricKind::Circle, "<(1,0),3>");
        assert_eq!(shown(arithmetic(Multiply, &circle, &quarter)), "<(0,2),6>");
        let (open, closed) = (made(GeometricKind::Path, "[(0,0),(1,1)]"), made(GeometricKind::Path, "((0,0),(1,1))"));
        assert_eq!(shown(arithmetic(Add, &open, &open)), "[(0,0),(1,1),(0,0),(1,1)]");
        assert_eq!(shown(arithmetic(Add, &open, &closed)), "NULL");
    }

    #[test]
    fn a_polygon_is_the_same_from_any_corner_and_a_path_holds_its_segments() {
        let square = made(GeometricKind::Polygon, "((0,0),(0,1),(1,1),(1,0))");
        for other in ["((1,1),(1,0),(0,0),(0,1))", "((1,0),(1,1),(0,1),(0,0))"] {
            assert_eq!(shown(by_symbol("~=", &[square.clone(), made(GeometricKind::Polygon, other)])), "true");
        }
        let bent = made(GeometricKind::Polygon, "((0,0),(1,1),(0,1),(1,0))");
        assert_eq!(shown(by_symbol("~=", &[square, bent])), "false");
        let open = made(GeometricKind::Path, "[(0,0),(4,0),(4,4)]");
        let at = |text: &str| made(GeometricKind::Point, text);
        assert_eq!(shown(by_symbol("@>", &[open.clone(), at("(2,0)")])), "true");
        assert_eq!(shown(by_symbol("@>", &[open, at("(3,1)")])), "false");
        let closed = made(GeometricKind::Path, "((0,0),(4,0),(4,4))");
        assert_eq!(shown(by_symbol("<@", &[at("(3,1)"), closed])), "true");
    }
}
