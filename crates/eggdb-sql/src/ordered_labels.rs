//! Labels that keep values in an order only a function can tell: every distinct value gets a
//! permanent label between the labels of its neighbours, and the labels' bytes sort as the
//! values do.
//!
//! A label is a path of whole numbers, compared from the left, where a path comes before the
//! ones that continue it. There is always a path between two others, so a label never changes
//! once given. Finding a value's place bisects the numbers, so it costs about as many
//! comparisons as a binary search of the values.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;

pub(crate) type Label = Vec<i64>;

const ZERO: u8 = 0x80;
const FARTHEST_IN_ONE_BYTE: u8 = 62;
const HIGHEST_IN_ONE_BYTE: u8 = ZERO + FARTHEST_IN_ONE_BYTE;
const LOWEST_IN_ONE_BYTE: u8 = ZERO - FARTHEST_IN_ONE_BYTE;
const BEFORE_EVERY_NUMBER: u8 = 0;

fn push_number(out: &mut Vec<u8>, number: i64) {
    let distance = number.unsigned_abs();
    if let Ok(short) = u8::try_from(distance)
        && short <= FARTHEST_IN_ONE_BYTE
    {
        out.push(if number < 0 { ZERO - short } else { ZERO + short });
        return;
    }
    let bytes = distance.to_be_bytes();
    let digits: Vec<u8> = bytes.into_iter().skip_while(|&byte| byte == 0).collect();
    let length = u8::try_from(digits.len()).unwrap_or(u8::MAX);
    if number < 0 {
        out.push(LOWEST_IN_ONE_BYTE - length);
        out.extend(digits.iter().map(|digit| !digit));
    } else {
        out.push(HIGHEST_IN_ONE_BYTE + length);
        out.extend(digits);
    }
}

/// The bytes of `label`, which sort as the labels do.
pub(crate) fn encoded(label: &[i64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(label.len());
    for &number in label {
        push_number(&mut out, number);
    }
    out
}

fn decoded(bytes: &[u8]) -> Option<Label> {
    let mut label = Vec::new();
    let mut rest = bytes;
    while let Some((&first, after)) = rest.split_first() {
        if (LOWEST_IN_ONE_BYTE..=HIGHEST_IN_ONE_BYTE).contains(&first) {
            label.push(i64::from(first) - i64::from(ZERO));
            rest = after;
            continue;
        }
        let negative = first < LOWEST_IN_ONE_BYTE;
        let length = usize::from(if negative { LOWEST_IN_ONE_BYTE - first } else { first - HIGHEST_IN_ONE_BYTE });
        if length > size_of::<u64>() || after.len() < length {
            return None;
        }
        let (digits, next) = after.split_at(length);
        let distance = digits
            .iter()
            .fold(0u64, |sum, &digit| (sum << 8) | u64::from(if negative { !digit } else { digit }));
        label.push(if negative {
            0i64.checked_sub_unsigned(distance)?
        } else {
            i64::try_from(distance).ok()?
        });
        rest = next;
    }
    (!label.is_empty()).then_some(label)
}

fn label_of(bytes: &[u8]) -> SqlResult<Label> {
    decoded(bytes).ok_or_else(|| crate::encoding::corrupt("index label"))
}

fn shared_length(left: &[i64], right: &[i64]) -> usize {
    left.iter().zip(right).take_while(|(left, right)| left == right).count()
}

fn free_label(below: Option<&[i64]>, above: Option<&[i64]>) -> Option<Label> {
    let (low, high) = match (below, above) {
        (None, None) => return Some(vec![0]),
        (Some(low), None) => return Some(vec![low.first()?.checked_add(1)?]),
        (None, Some(high)) => return Some(vec![high.first()?.checked_sub(1)?]),
        (Some(low), Some(high)) => (low, high),
    };
    let shared = shared_length(low, high);
    let mut label = low.to_vec();
    match (low.get(shared), high.get(shared)) {
        (None, Some(next)) => label.push(next.checked_sub(1)?),
        (Some(&left), Some(&right)) if left < right => {
            if right.abs_diff(left) >= 2 {
                label.truncate(shared);
                label.push(left + 1);
            } else if let Some(&next) = low.get(shared + 1) {
                label.truncate(shared + 1);
                label.push(next.checked_add(1)?);
            } else {
                label.push(0);
            }
        }
        _ => return None,
    }
    Some(label)
}

/// A label between two neighbours, `None` standing for no neighbour on that side.
pub(crate) fn between(below: Option<&[i64]>, above: Option<&[i64]>) -> SqlResult<Vec<u8>> {
    free_label(below, above).map(|label| encoded(&label)).ok_or_else(|| {
        SqlError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            "the ordering has no room left between two values",
        )
        .with_hint("REINDEX the index: it gives every value a new place.")
    })
}

/// Values stored under their labels.
pub(crate) trait LabelledValues {
    /// The first or the last label from `from` on and below `to`, with its value.
    fn at_end(&self, from: &[u8], to: Option<&[u8]>, last: bool) -> SqlResult<Option<(Vec<u8>, Value)>>;
}

/// Where a value belongs among the labelled ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Place {
    At(Vec<u8>),
    Between {
        below: Option<Label>,
        above: Option<Label>,
    },
}

enum Probe {
    First,
    Last,
    Split(Label),
}

fn probe_between(below: Option<&[i64]>, top: &[i64]) -> Probe {
    let Some(low) = below else {
        return Probe::First;
    };
    let shared = shared_length(low, top);
    match (low.get(shared), top.get(shared)) {
        (None, _) => Probe::First,
        (Some(&left), Some(&right)) if left < right && right.abs_diff(left) >= 2 => {
            let half = i64::try_from(right.abs_diff(left) / 2).unwrap_or(1);
            let mut middle = top[..shared].to_vec();
            middle.push(left + half);
            Probe::Split(middle)
        }
        (Some(_), Some(_)) if top.len() > shared + 1 => Probe::Split(top[..=shared].to_vec()),
        _ => Probe::Last,
    }
}

/// Finds the place of a value that `compare` orders against another one.
pub(crate) fn place(
    values: &dyn LabelledValues,
    compare: &mut dyn FnMut(&Value) -> SqlResult<Ordering>,
) -> SqlResult<Place> {
    let Some((last, value)) = values.at_end(&[], None, true)? else {
        return Ok(Place::Between { below: None, above: None });
    };
    match compare(&value)? {
        Ordering::Equal => return Ok(Place::At(last)),
        Ordering::Greater => {
            return Ok(Place::Between {
                below: Some(label_of(&last)?),
                above: None,
            });
        }
        Ordering::Less => {}
    }
    let mut below: Option<Label> = None;
    let mut above = label_of(&last)?;
    let mut top = above.clone();
    loop {
        let start = below.as_deref().map_or_else(Vec::new, |low| {
            let mut start = encoded(low);
            start.push(BEFORE_EVERY_NUMBER);
            start
        });
        let mut end = encoded(&top);
        let probe = probe_between(below.as_deref(), &top);
        if let Probe::Split(middle) = &probe {
            let split = encoded(middle);
            if let Some((label, value)) = values.at_end(&split, Some(&end), false)? {
                match compare(&value)? {
                    Ordering::Equal => return Ok(Place::At(label)),
                    Ordering::Greater => below = Some(label_of(&label)?),
                    Ordering::Less => {
                        above = label_of(&label)?;
                        top.clone_from(middle);
                    }
                }
                continue;
            }
            end = split;
        }
        let first = matches!(probe, Probe::First);
        let Some((label, value)) = values.at_end(&start, Some(&end), !first)? else {
            return Ok(Place::Between { below, above: Some(above) });
        };
        let found = label_of(&label)?;
        match (compare(&value)?, first) {
            (Ordering::Equal, _) => return Ok(Place::At(label)),
            (Ordering::Greater, true) => below = Some(found),
            (Ordering::Less, true) => return Ok(Place::Between { below, above: Some(found) }),
            (Ordering::Greater, false) => {
                return Ok(Place::Between {
                    below: Some(found),
                    above: Some(above),
                });
            }
            (Ordering::Less, false) => {
                above.clone_from(&found);
                top = found;
            }
        }
    }
}

/// Labels kept in memory for one sort.
#[derive(Default)]
pub(crate) struct LabelledInMemory {
    by_label: BTreeMap<Vec<u8>, Value>,
    by_value: HashMap<Vec<u8>, Vec<u8>>,
}

impl LabelledInMemory {
    pub(crate) fn known(&self, encoded_value: &[u8]) -> Option<&Vec<u8>> {
        self.by_value.get(encoded_value)
    }

    pub(crate) fn remember(&mut self, encoded_value: Vec<u8>, label: Vec<u8>, value: Value) {
        self.by_label.entry(label.clone()).or_insert(value);
        self.by_value.insert(encoded_value, label);
    }
}

impl LabelledValues for LabelledInMemory {
    fn at_end(&self, from: &[u8], to: Option<&[u8]>, last: bool) -> SqlResult<Option<(Vec<u8>, Value)>> {
        if to.is_some_and(|to| from >= to) {
            return Ok(None);
        }
        let mut range = self
            .by_label
            .range::<[u8], _>((Bound::Included(from), to.map_or(Bound::Unbounded, Bound::Excluded)));
        let found = if last { range.next_back() } else { range.next() };
        Ok(found.map(|(label, value)| (label.clone(), value.clone())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert(values: &mut LabelledInMemory, number: i64, comparisons: &mut usize) -> Vec<u8> {
        let placed = place(values, &mut |other| {
            *comparisons += 1;
            Ok(number.cmp(&other.as_integer().unwrap_or_default()))
        })
        .unwrap();
        let label = match placed {
            Place::At(label) => label,
            Place::Between { below, above } => between(below.as_deref(), above.as_deref()).unwrap(),
        };
        values.remember(number.to_be_bytes().to_vec(), label.clone(), Value::BigInt(number));
        label
    }

    fn check_order(numbers: impl IntoIterator<Item = i64>) -> usize {
        let mut values = LabelledInMemory::default();
        let mut comparisons = 0;
        let mut given = BTreeMap::new();
        for number in numbers {
            let label = insert(&mut values, number, &mut comparisons);
            assert_eq!(*given.entry(number).or_insert_with(|| label.clone()), label);
        }
        let labels: Vec<&Vec<u8>> = given.values().collect();
        assert!(labels.is_sorted_by(|left, right| left < right));
        comparisons
    }

    #[test]
    fn numbers_keep_their_order_as_bytes_and_read_back() {
        let numbers = [
            i64::MIN,
            -70_000,
            -256,
            -255,
            -63,
            -62,
            -1,
            0,
            1,
            62,
            63,
            255,
            256,
            70_000,
            i64::MAX,
        ];
        let labels: Vec<Vec<u8>> = numbers.iter().map(|&number| encoded(&[number])).collect();
        assert!(labels.is_sorted_by(|left, right| left < right));
        for (&number, bytes) in numbers.iter().zip(&labels) {
            assert_eq!(decoded(bytes), Some(vec![number]));
            assert!(encoded(&[number, i64::MIN]) > *bytes);
        }
        assert_eq!(decoded(&[]), None);
        assert_eq!(decoded(&[0xFF, 1]), None);
        assert_eq!(decoded(&[HIGHEST_IN_ONE_BYTE + 2, 1]), None);
    }

    #[test]
    fn a_free_label_lies_strictly_between_its_neighbours() {
        let labels: [&[i64]; 10] = [
            &[-5],
            &[0],
            &[0, -3],
            &[0, -3, 7],
            &[0, 0],
            &[0, 1],
            &[1],
            &[1, 0, 0],
            &[1, 5],
            &[9],
        ];
        for (at, low) in labels.iter().enumerate() {
            for high in &labels[at + 1..] {
                let middle = free_label(Some(low), Some(high)).unwrap();
                assert!(middle.as_slice() > *low && middle.as_slice() < *high, "{low:?} {middle:?} {high:?}");
            }
        }
        assert_eq!(free_label(Some(&[i64::MAX]), None), None);
        assert_eq!(free_label(Some(&[1]), Some(&[1])), None);
    }

    #[test]
    fn values_keep_their_order_whatever_order_they_arrive_in() {
        check_order(0..500);
        check_order((0..500).rev());
        check_order((0..997).map(|step| step * 389 % 997));
        check_order((0..200).flat_map(|step| [step, -step, step]));
        check_order((0..60).map(|step| if step % 2 == 0 { step } else { 1000 - step }));
    }

    #[test]
    fn appending_values_costs_one_comparison_each() {
        assert_eq!(check_order(0..1000), 999);
    }
}
