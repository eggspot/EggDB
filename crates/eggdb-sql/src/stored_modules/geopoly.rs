//! Geopoly (<https://sqlite.org/geopoly.html>): polygons in an R*Tree of their bounding boxes,
//! and the functions on them. A polygon is a GeoJSON list of points whose last is its first,
//! or the same in 4-byte floating-point numbers after a header.

use super::fts5::Rowids;
use super::rtree::{Cell, Shape, Tree, TreeReader, make_root, number_in, tree_shadows};
use super::{StoredTable, malformed, settle_conflict, shown_column, wrong};
use crate::error::SqlResult;
use crate::json::{Json, Node, parse_document};
use crate::native_tables::{
    NativeChange, NativeColumn, NativeConstraint, NativeOperator, NativeRowSink,
};
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::types::Value;

const LEAST_POINTS: usize = 3;
const MOST_POINTS: usize = 0x00ff_ffff;
const BOX: Shape = Shape {
    numbers: 4,
    whole: false,
};

type Point = (f64, f64);

/// A simple polygon: its corners, the first once.
#[derive(Debug, Clone, PartialEq)]
struct Polygon(Vec<Point>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Outside,
    Border,
    Inside,
}

fn number_of(node: &Node) -> Option<f64> {
    match &node.value {
        Json::Number(text) => text.parse().ok(),
        _ => None,
    }
}

fn cross(a: Point, b: Point, c: Point) -> f64 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

fn lies_between(a: Point, b: Point, point: Point) -> bool {
    cross(a, b, point) == 0.0
        && point.0 >= a.0.min(b.0)
        && point.0 <= a.0.max(b.0)
        && point.1 >= a.1.min(b.1)
        && point.1 <= a.1.max(b.1)
}

impl Polygon {
    fn from_json(text: &str) -> Option<Self> {
        let document = parse_document(text).ok()?;
        let Json::Array(points) = &document.value else {
            return None;
        };
        let mut corners = Vec::with_capacity(points.len());
        for point in points {
            let Json::Array(numbers) = &point.value else {
                return None;
            };
            let [x, y, ..] = numbers.as_slice() else {
                return None;
            };
            let kept = |node: &Node| number_of(node).map(|number| f64::from(number as f32));
            corners.push((kept(x)?, kept(y)?));
        }
        let closed = corners.len() > LEAST_POINTS && corners.first() == corners.last();
        corners.pop();
        (closed && corners.len() <= MOST_POINTS).then_some(Self(corners))
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let header = bytes.get(..4)?;
        let count =
            usize::from(header[1]) << 16 | usize::from(header[2]) << 8 | usize::from(header[3]);
        let little = match header[0] {
            0 => false,
            1 => true,
            _ => return None,
        };
        if count < LEAST_POINTS || bytes.len() != 4 + 8 * count {
            return None;
        }
        let read = |part: &[u8]| {
            let part = [part[0], part[1], part[2], part[3]];
            f64::from(if little {
                f32::from_le_bytes(part)
            } else {
                f32::from_be_bytes(part)
            })
        };
        Some(Self(
            bytes[4..]
                .chunks_exact(8)
                .map(|point| (read(&point[..4]), read(&point[4..])))
                .collect(),
        ))
    }

    fn of(value: &Value) -> Option<Self> {
        match value {
            Value::Bytea(bytes) => Self::from_bytes(bytes),
            Value::Text(text) => Self::from_json(text),
            _ => None,
        }
    }

    fn to_bytes(&self) -> Vec<u8> {
        let count = self.0.len() as u32;
        let mut bytes = vec![1, (count >> 16) as u8, (count >> 8) as u8, count as u8];
        for (x, y) in &self.0 {
            bytes.extend_from_slice(&(*x as f32).to_le_bytes());
            bytes.extend_from_slice(&(*y as f32).to_le_bytes());
        }
        bytes
    }

    fn edges(&self) -> impl Iterator<Item = (Point, Point)> + '_ {
        let next = self.0.iter().cycle().skip(1);
        self.0.iter().copied().zip(next.copied())
    }

    fn area(&self) -> f64 {
        self.edges()
            .map(|(a, b)| (a.0 - b.0) * (a.1 + b.1) * 0.5)
            .sum()
    }

    fn sides(&self) -> Vec<f64> {
        let start = [
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        self.0
            .iter()
            .fold(start, |[x0, x1, y0, y1], (x, y)| {
                [x0.min(*x), x1.max(*x), y0.min(*y), y1.max(*y)]
            })
            .to_vec()
    }

    fn side_of(&self, point: Point) -> Side {
        let mut inside = false;
        for (a, b) in self.edges() {
            if lies_between(a, b, point) {
                return Side::Border;
            }
            if (a.1 > point.1) != (b.1 > point.1)
                && point.0 < (b.0 - a.0) * (point.1 - a.1) / (b.1 - a.1) + a.0
            {
                inside = !inside;
            }
        }
        if inside { Side::Inside } else { Side::Outside }
    }

    fn crosses(&self, other: &Self) -> bool {
        self.edges().any(|(a, b)| {
            other.edges().any(|(c, d)| {
                let (first, second) = (cross(a, b, c), cross(a, b, d));
                let (third, fourth) = (cross(c, d, a), cross(c, d, b));
                first * second < 0.0 && third * fourth < 0.0
            })
        })
    }

    /// Points of the edges: the corners and the middles.
    fn probes(&self) -> impl Iterator<Item = Point> + '_ {
        self.edges()
            .flat_map(|(a, b)| [a, ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0)])
    }

    fn lies_in(&self, other: &Self) -> bool {
        self.probes()
            .all(|point| other.side_of(point) != Side::Outside)
    }

    fn is_same(&self, other: &Self) -> bool {
        let count = self.0.len();
        count == other.0.len()
            && (0..count).any(|shift| {
                (0..count).all(|at| self.0[at] == other.0[(at + shift) % count])
                    || (0..count).all(|at| self.0[at] == other.0[(shift + count - at) % count])
            })
    }

    /// 0 apart, 1 partly over each other, 2 this inside the other, 3 the other inside this, 4
    /// the same.
    fn overlap(&self, other: &Self) -> i64 {
        if self.is_same(other) {
            return 4;
        }
        if self.crosses(other) {
            return 1;
        }
        match (self.lies_in(other), other.lies_in(self)) {
            (true, true) => 4,
            (true, false) => 2,
            (false, true) => 3,
            (false, false) => {
                let enters = |one: &Self, two: &Self| {
                    one.probes().any(|point| two.side_of(point) == Side::Inside)
                };
                i64::from(enters(self, other) || enters(other, self))
            }
        }
    }

    fn json(&self) -> String {
        let points: Vec<String> = self
            .0
            .iter()
            .chain(self.0.first())
            .map(|(x, y)| format!("[{},{}]", short(*x), short(*y)))
            .collect();
        format!("[{}]", points.join(","))
    }

    fn mapped(&self, map: impl Fn(Point) -> Point) -> Self {
        Self(
            self.0
                .iter()
                .map(|point| {
                    let (x, y) = map(*point);
                    (f64::from(x as f32), f64::from(y as f32))
                })
                .collect(),
        )
    }
}

/// A number with six digits, as SQLite's `%!g` prints it.
fn short(number: f64) -> String {
    let rounded: f64 = format!("{number:.5e}").parse().unwrap_or(number);
    crate::sqlite_functions::real_text(rounded).unwrap_or_default()
}

fn box_polygon(sides: &[f64]) -> Polygon {
    Polygon(vec![
        (sides[0], sides[2]),
        (sides[1], sides[2]),
        (sides[1], sides[3]),
        (sides[0], sides[3]),
    ])
}

fn regular(center: Point, radius: f64, corners: usize) -> Polygon {
    let step = std::f64::consts::TAU / corners as f64;
    Polygon(
        (0..corners)
            .map(|at| {
                let turn = step * at as f64;
                let point = (
                    center.0 - radius * (turn - std::f64::consts::FRAC_PI_2).sin(),
                    center.1 + radius * turn.sin(),
                );
                (f64::from(point.0 as f32), f64::from(point.1 as f32))
            })
            .collect(),
    )
}

/// The value of a `geopoly_…` function; NULL for what is no polygon.
pub(crate) fn function(name: &str, values: &[Value]) -> SqlResult<Value> {
    let polygon = |at: usize| values.get(at).and_then(Polygon::of);
    let number = |at: usize| values.get(at).map_or(0.0, number_in);
    let bytes = |polygon: Option<Polygon>| {
        polygon.map_or(Value::Null, |polygon| Value::Bytea(polygon.to_bytes()))
    };
    let counts: (usize, usize) = match name {
        "geopoly_overlap" | "geopoly_within" => (2, 2),
        "geopoly_contains_point" => (3, 3),
        "geopoly_regular" => (4, 4),
        "geopoly_xform" => (7, 7),
        "geopoly_svg" => (1, usize::MAX),
        _ => (1, 1),
    };
    if values.len() < counts.0 || values.len() > counts.1 {
        return Err(wrong(format!(
            "wrong number of arguments to function {name}()"
        )));
    }
    if name == "geopoly_regular" {
        let corners = values[3].as_integer().unwrap_or(0).clamp(0, 1000) as usize;
        let radius = number(2);
        if corners < LEAST_POINTS || radius <= 0.0 {
            return Ok(Value::Null);
        }
        return Ok(bytes(Some(regular(
            (number(0), number(1)),
            radius,
            corners,
        ))));
    }
    let Some(first) = polygon(0) else {
        return Ok(Value::Null);
    };
    Ok(match name {
        "geopoly_area" => Value::Double(first.area()),
        "geopoly_bbox" => bytes(Some(box_polygon(&first.sides()))),
        "geopoly_blob" => bytes(Some(first)),
        "geopoly_ccw" => {
            let mut turned = first;
            if turned.area() < 0.0 {
                turned.0[1..].reverse();
            }
            bytes(Some(turned))
        }
        "geopoly_json" => Value::Text(first.json()),
        "geopoly_svg" => {
            let points: String = first
                .0
                .iter()
                .chain(first.0.first())
                .map(|(x, y)| format!("{},{} ", short(*x), short(*y)))
                .collect();
            let attributes: String = values[1..]
                .iter()
                .filter_map(Value::to_text)
                .filter(|text| !text.is_empty())
                .map(|text| format!(" {text}"))
                .collect();
            Value::Text(format!(
                "<polyline points='{}'{attributes}></polyline>",
                points.trim_end()
            ))
        }
        "geopoly_contains_point" => Value::BigInt(match first.side_of((number(1), number(2))) {
            Side::Outside => 0,
            Side::Border => 1,
            Side::Inside => 2,
        }),
        "geopoly_xform" => {
            let [a, b, c, d, e, f] = [1, 2, 3, 4, 5, 6].map(number);
            bytes(Some(
                first.mapped(|(x, y)| (a * x + b * y + e, c * x + d * y + f)),
            ))
        }
        _ => {
            let Some(second) = polygon(1) else {
                return Ok(Value::Null);
            };
            let overlap = first.overlap(&second);
            Value::BigInt(match (name, overlap) {
                ("geopoly_overlap", overlap) => overlap,
                (_, 2) => 1,
                (_, 4) => 2,
                _ => 0,
            })
        }
    })
}

/// A `geopoly` table: the polygon in `_shape` and the columns declared beside it.
pub(crate) struct PolygonTable {
    name: String,
    others: Vec<String>,
}

impl PolygonTable {
    pub(crate) fn new(name: &str, arguments: &[String]) -> SqlResult<Self> {
        Ok(Self {
            name: name.to_owned(),
            others: arguments.iter().map(|name| super::dequoted(name)).collect(),
        })
    }

    fn insert(&self, tree: &mut Tree<'_>, rowid: i64, values: &[Value]) -> SqlResult<()> {
        let shape = values.first().unwrap_or(&Value::Null);
        let polygon =
            Polygon::of(shape).ok_or_else(|| wrong("_shape does not contain a valid polygon"))?;
        tree.insert(Cell {
            id: rowid,
            sides: polygon.sides(),
        })?;
        let mut kept = vec![Value::Bytea(polygon.to_bytes())];
        kept.extend(values.iter().skip(1).take(self.others.len()).cloned());
        tree.keep_values(rowid, &kept)
    }
}

impl StoredTable for PolygonTable {
    fn columns(&self) -> Vec<NativeColumn> {
        std::iter::once(shown_column("_shape", ""))
            .chain(self.others.iter().map(|name| shown_column(name, "")))
            .collect()
    }

    fn shadows(&self) -> Vec<(&'static str, String)> {
        tree_shadows(&self.name, 1 + self.others.len())
    }

    fn created(&self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        make_root(writer, &self.name, BOX)
    }

    fn rows(
        &self,
        reader: &dyn KeyValueRead,
        constraints: &[NativeConstraint],
        sink: &mut NativeRowSink<'_>,
    ) -> SqlResult<()> {
        let tree = TreeReader::open(reader, &self.name, BOX)?;
        let mut wanted = Rowids::default();
        let mut boxes = Vec::new();
        for constraint in constraints {
            match (constraint.column, constraint.operator) {
                (None, _) => wanted.narrow(constraint),
                (Some(0), NativeOperator::Match) => match Polygon::of(&constraint.value) {
                    Some(polygon) => boxes.push(polygon.sides()),
                    None => return Ok(()),
                },
                _ => {}
            }
        }
        let may_hold = |sides: &[f64]| {
            boxes.iter().all(|asked| {
                sides
                    .chunks_exact(2)
                    .zip(asked.chunks_exact(2))
                    .all(|(own, asked)| own[0] <= asked[1] && own[1] >= asked[0])
            })
        };
        tree.visit(&may_hold, &mut |cell| {
            if !wanted.takes(cell.id) {
                return Ok(true);
            }
            let kept = tree.row(cell.id)?.ok_or_else(malformed)?;
            let row = kept
                .into_iter()
                .skip(2)
                .take(1 + self.others.len())
                .collect();
            Ok(sink(cell.id, row))
        })
    }

    fn change(
        &self,
        writer: &mut dyn KeyValueWrite,
        changes: Vec<NativeChange>,
    ) -> SqlResult<(usize, Option<i64>)> {
        let mut tree = Tree::open(writer, &self.name, BOX)?;
        let (mut count, mut last) = (0, None);
        for change in changes {
            let (old, new, values, on_conflict) = match change {
                NativeChange::Delete(rowid) => {
                    count += usize::from(tree.remove(rowid)?);
                    continue;
                }
                NativeChange::Insert {
                    rowid,
                    values,
                    on_conflict,
                } => {
                    let new = match rowid {
                        Some(rowid) => rowid,
                        None => tree.next_rowid()?,
                    };
                    last = Some(new);
                    (None, new, values, on_conflict)
                }
                NativeChange::Update {
                    rowid,
                    new_rowid,
                    values,
                    on_conflict,
                } => (Some(rowid), new_rowid, values, on_conflict),
            };
            if old != Some(new) && tree.holds(new)? {
                if !settle_conflict(&self.name, "rowid", on_conflict)? {
                    continue;
                }
                tree.remove(new)?;
            }
            if let Some(old) = old {
                tree.remove(old)?;
            }
            self.insert(&mut tree, new, &values)?;
            count += 1;
        }
        tree.finish()?;
        Ok((count, last))
    }
}

#[cfg(test)]
mod tests {
    use super::function;
    use crate::types::Value;

    fn text(text: &str) -> Value {
        Value::Text(text.to_owned())
    }

    const SQUARE: &str = "[[0,0],[4,0],[4,4],[0,4],[0,0]]";
    const SMALL: &str = "[[1,1],[2,1],[2,2],[1,2],[1,1]]";
    const BESIDE: &str = "[[3,3],[6,3],[6,6],[3,6],[3,3]]";
    const FAR: &str = "[[9,9],[10,9],[10,10],[9,9]]";

    #[test]
    fn a_polygon_keeps_its_points_in_its_blob() {
        let blob = function("geopoly_blob", &[text(SQUARE)]).unwrap();
        assert!(
            matches!(&blob, Value::Bytea(bytes) if bytes.len() == 36 && bytes[..4] == [1, 0, 0, 4])
        );
        assert_eq!(
            function("geopoly_json", &[blob]).unwrap(),
            text("[[0.0,0.0],[4.0,0.0],[4.0,4.0],[0.0,4.0],[0.0,0.0]]")
        );
        assert_eq!(
            function("geopoly_area", &[text(SQUARE)]).unwrap(),
            Value::Double(16.0)
        );
        assert_eq!(
            function("geopoly_json", &[text("[[0,0],[1,1]]")]).unwrap(),
            Value::Null
        );
    }

    #[test]
    fn overlap_tells_how_two_polygons_lie() {
        for (first, second, answer) in [
            (SQUARE, FAR, 0),
            (SQUARE, BESIDE, 1),
            (SMALL, SQUARE, 2),
            (SQUARE, SMALL, 3),
            (SQUARE, SQUARE, 4),
        ] {
            assert_eq!(
                function("geopoly_overlap", &[text(first), text(second)]).unwrap(),
                Value::BigInt(answer),
                "{first} {second}"
            );
        }
        assert_eq!(
            function("geopoly_within", &[text(SMALL), text(SQUARE)]).unwrap(),
            Value::BigInt(1)
        );
    }

    #[test]
    fn a_point_is_outside_on_the_border_or_inside() {
        for (x, y, answer) in [(5.0, 1.0, 0), (4.0, 1.0, 1), (1.0, 1.0, 2)] {
            let point = [text(SQUARE), Value::Double(x), Value::Double(y)];
            assert_eq!(
                function("geopoly_contains_point", &point).unwrap(),
                Value::BigInt(answer)
            );
        }
    }
}
