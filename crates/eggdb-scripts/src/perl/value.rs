//! Perl's values: scalars, arrays, hashes and references to them, freed by reference counts.

use super::tree::Sub;
use crate::counted::{self, Text};
use crate::pattern::Pattern;
use crate::text::number_text;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

#[derive(Debug, Clone, Default)]
pub(super) enum Scalar {
    #[default]
    Undef,
    Integer(i64),
    Number(f64),
    Text(Text),
    Ref(Target),
}

/// What a reference leads to.
#[derive(Debug, Clone)]
pub(super) enum Target {
    Scalar(Slot),
    Array(Rc<Array>),
    Hash(Rc<Hash>),
    Code(Rc<Code>),
    Pattern(Rc<PatternValue>),
}

#[derive(Debug)]
pub(super) struct PatternValue {
    pub(super) pattern: Rc<Pattern>,
    pub(super) shown: String,
}

/// A subroutine with the variables it closes over.
#[derive(Debug)]
pub(super) struct Code {
    pub(super) sub: Rc<Sub>,
    pub(super) captured: Vec<Variable>,
    pub(super) class: RefCell<Option<Rc<str>>>,
}

impl Code {
    pub(super) fn new(sub: Rc<Sub>, captured: Vec<Variable>) -> Rc<Self> {
        Rc::new(Self { sub, captured, class: RefCell::new(None) })
    }
}

/// A variable's container.
#[derive(Debug, Clone)]
pub(super) enum Variable {
    Scalar(Slot),
    Array(Rc<Array>),
    Hash(Rc<Hash>),
}

/// Where one scalar is kept.
#[derive(Debug, Clone)]
pub(super) struct Slot(Rc<Held>);

#[derive(Debug)]
pub(super) struct Held {
    value: RefCell<Scalar>,
    /// Where the next `//g` match starts, and whether the last one was empty.
    place: Cell<Option<(usize, bool)>>,
    class: RefCell<Option<Rc<str>>>,
}

const HELD_BYTES: usize = size_of::<Held>() + 24;

thread_local! {
    static RELEASED: RefCell<Vec<Scalar>> = const { RefCell::new(Vec::new()) };
    static IS_RELEASING: Cell<bool> = const { Cell::new(false) };
}

impl Drop for Held {
    /// Drops what a chain of references leads to in a loop: a list of a million linked nodes
    /// must not take a million nested calls.
    fn drop(&mut self) {
        counted::subtract(HELD_BYTES);
        let value = self.value.take();
        if !matches!(value, Scalar::Ref(_)) {
            return;
        }
        RELEASED.with_borrow_mut(|waiting| waiting.push(value));
        if IS_RELEASING.replace(true) {
            return;
        }
        while let Some(value) = RELEASED.with_borrow_mut(Vec::pop) {
            drop(value);
        }
        IS_RELEASING.set(false);
    }
}

impl Slot {
    pub(super) fn new(value: Scalar) -> Self {
        counted::add(HELD_BYTES);
        Self(Rc::new(Held { value: RefCell::new(value), place: Cell::new(None), class: RefCell::new(None) }))
    }

    pub(super) fn get(&self) -> Scalar {
        self.0.value.borrow().clone()
    }

    pub(super) fn set(&self, value: Scalar) {
        self.0.place.set(None);
        let before = self.0.value.replace(value);
        drop(before);
    }

    pub(super) fn place(&self) -> Option<(usize, bool)> {
        self.0.place.get()
    }

    pub(super) fn set_place(&self, place: Option<(usize, bool)>) {
        self.0.place.set(place);
    }

    /// Adds `more` to the text the slot holds; answers whether it holds one.
    pub(super) fn append(&self, more: &str) -> bool {
        self.0.place.set(None);
        match &mut *self.0.value.borrow_mut() {
            Scalar::Text(text) => {
                text.push_str(more);
                true
            }
            _ => false,
        }
    }

    pub(super) fn is_shared(&self) -> bool {
        Rc::strong_count(&self.0) > 1
    }

    pub(super) fn is_same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    fn address(&self) -> usize {
        Rc::as_ptr(&self.0).cast::<()>().addr()
    }

    /// Reads the value without copying it.
    pub(super) fn with<T>(&self, read: impl FnOnce(&Scalar) -> T) -> T {
        read(&self.0.value.borrow())
    }
}

/// A scalar that a closure or a reference keeps, so that what it leads to can be let go at the
/// end of a run even when it leads to itself.
#[derive(Debug)]
pub(super) enum Kept {
    Scalar(std::rc::Weak<Held>),
    Array(std::rc::Weak<Array>),
    Hash(std::rc::Weak<Hash>),
}

impl Kept {
    pub(super) fn scalar(slot: &Slot) -> Self {
        Self::Scalar(Rc::downgrade(&slot.0))
    }

    pub(super) fn is_alive(&self) -> bool {
        match self {
            Self::Scalar(slot) => slot.strong_count() > 0,
            Self::Array(array) => array.strong_count() > 0,
            Self::Hash(hash) => hash.strong_count() > 0,
        }
    }

    pub(super) fn clear(&self) {
        match self {
            Self::Scalar(slot) => {
                if let Some(slot) = slot.upgrade() {
                    drop(slot.value.take());
                }
            }
            Self::Array(array) => {
                if let Some(array) = array.upgrade() {
                    drop(array.items.take());
                }
            }
            Self::Hash(hash) => {
                if let Some(hash) = hash.upgrade() {
                    drop(hash.entries.take());
                }
            }
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Array {
    pub(super) items: RefCell<Vec<Slot>>,
    pub(super) class: RefCell<Option<Rc<str>>>,
}

impl Array {
    pub(super) fn of(items: Vec<Slot>) -> Rc<Self> {
        Rc::new(Self { items: RefCell::new(items), class: RefCell::new(None) })
    }

    pub(super) fn len(&self) -> usize {
        self.items.borrow().len()
    }

    /// The place `at`, counted from the end when it is negative.
    pub(super) fn place(&self, at: i64) -> Option<usize> {
        let at = if at < 0 { at + self.len() as i64 } else { at };
        usize::try_from(at).ok()
    }

    pub(super) fn get(&self, at: i64) -> Option<Slot> {
        self.items.borrow().get(self.place(at)?).cloned()
    }
}

#[derive(Debug, Default)]
pub(super) struct Hash {
    pub(super) entries: RefCell<BTreeMap<Text, Slot>>,
    pub(super) class: RefCell<Option<Rc<str>>>,
    /// The key `each` gave last.
    pub(super) at: RefCell<Option<Text>>,
}

impl Hash {
    pub(super) fn of(entries: BTreeMap<Text, Slot>) -> Rc<Self> {
        Rc::new(Self { entries: RefCell::new(entries), ..Self::default() })
    }

    pub(super) fn get(&self, key: &str) -> Option<Slot> {
        self.entries.borrow().get(key).cloned()
    }

    pub(super) fn slot(&self, key: &str) -> Slot {
        if let Some(slot) = self.get(key) {
            return slot;
        }
        let slot = Slot::new(Scalar::Undef);
        self.entries.borrow_mut().insert(Text::from(key), slot.clone());
        slot
    }
}

impl Target {
    pub(super) fn class(&self) -> Option<Rc<str>> {
        match self {
            Self::Scalar(slot) => slot.0.class.borrow().clone(),
            Self::Array(array) => array.class.borrow().clone(),
            Self::Hash(hash) => hash.class.borrow().clone(),
            Self::Code(code) => code.class.borrow().clone(),
            Self::Pattern(_) => Some(Rc::from("Regexp")),
        }
    }

    pub(super) fn bless(&self, class: Rc<str>) {
        match self {
            Self::Scalar(slot) => drop(slot.0.class.replace(Some(class))),
            Self::Array(array) => drop(array.class.replace(Some(class))),
            Self::Hash(hash) => drop(hash.class.replace(Some(class))),
            Self::Code(code) => drop(code.class.replace(Some(class))),
            Self::Pattern(_) => {}
        }
    }

    pub(super) fn kind(&self) -> &'static str {
        match self {
            Self::Scalar(slot) if slot.with(|value| matches!(value, Scalar::Ref(_))) => "REF",
            Self::Scalar(_) => "SCALAR",
            Self::Array(_) => "ARRAY",
            Self::Hash(_) => "HASH",
            Self::Code(_) => "CODE",
            Self::Pattern(_) => "Regexp",
        }
    }

    pub(super) fn address(&self) -> usize {
        match self {
            Self::Scalar(slot) => slot.address(),
            Self::Array(array) => Rc::as_ptr(array).addr(),
            Self::Hash(hash) => Rc::as_ptr(hash).addr(),
            Self::Code(code) => Rc::as_ptr(code).addr(),
            Self::Pattern(pattern) => Rc::as_ptr(pattern).addr(),
        }
    }

    fn shown(&self) -> String {
        if let Self::Pattern(pattern) = self {
            return pattern.shown.clone();
        }
        let plain = format!("{}({:#x})", self.kind(), self.address());
        match self.class() {
            Some(class) => format!("{class}={plain}"),
            None => plain,
        }
    }
}

/// The number a text starts with, and whether all of it is one.
pub(super) fn leading_number(text: &str) -> (Scalar, bool) {
    let trimmed = text.trim_start();
    let bytes = trimmed.as_bytes();
    let sign = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let rest = trimmed.get(sign..).unwrap_or_default();
    for word in ["Infinity", "Inf", "NaN"] {
        if rest.get(..word.len()).is_some_and(|start| start.eq_ignore_ascii_case(word)) {
            let number = if word == "NaN" { f64::NAN } else { f64::INFINITY };
            let is_whole = rest.len() == word.len();
            return (Scalar::Number(if trimmed.starts_with('-') { -number } else { number }), is_whole);
        }
    }
    let digits_from = |from: usize| bytes.iter().skip(from).take_while(|byte| byte.is_ascii_digit()).count();
    let whole = digits_from(sign);
    let mut end = sign + whole;
    let mut is_integer = true;
    if bytes.get(end) == Some(&b'.') {
        let fraction = digits_from(end + 1);
        if whole + fraction > 0 {
            end += 1 + fraction;
            is_integer = false;
        }
    }
    if end == sign {
        return (Scalar::Integer(0), false);
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let signed = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits_from(end + 1 + signed);
        if exponent > 0 {
            end += 1 + signed + exponent;
            is_integer = false;
        }
    }
    let written = trimmed.get(..end).unwrap_or_default();
    let is_whole = trimmed.get(end..).is_some_and(|rest| rest.trim_end().is_empty());
    let number = match written.parse::<i64>() {
        Ok(number) if is_integer => Scalar::Integer(number),
        _ => Scalar::Number(written.parse().unwrap_or(0.0)),
    };
    (number, is_whole)
}

impl Scalar {
    pub(super) fn text(text: impl Into<Text>) -> Self {
        Self::Text(text.into())
    }

    pub(super) fn truth(value: bool) -> Self {
        if value { Self::Integer(1) } else { Self::text("") }
    }

    pub(super) fn count(count: usize) -> Self {
        Self::Integer(i64::try_from(count).unwrap_or(i64::MAX))
    }

    pub(super) fn is_undef(&self) -> bool {
        matches!(self, Self::Undef)
    }

    pub(super) fn is_true(&self) -> bool {
        match self {
            Self::Undef => false,
            Self::Integer(number) => *number != 0,
            Self::Number(number) => *number != 0.0,
            Self::Text(text) => !text.is_empty() && &**text != "0",
            Self::Ref(_) => true,
        }
    }

    pub(super) fn to_text(&self) -> String {
        match self {
            Self::Undef => String::new(),
            Self::Integer(number) => number.to_string(),
            Self::Number(number) => shown_number(*number),
            Self::Text(text) => text.to_string(),
            Self::Ref(target) => target.shown(),
        }
    }

    pub(super) fn shared_text(&self) -> Text {
        match self {
            Self::Text(text) => text.clone(),
            other => Text::from(other.to_text()),
        }
    }

    /// The value as a number: an integer while it is one.
    pub(super) fn numeric(&self) -> Self {
        match self {
            Self::Undef => Self::Integer(0),
            Self::Text(text) => leading_number(text).0,
            Self::Ref(target) => Self::Integer(target.address() as i64),
            other => other.clone(),
        }
    }

    pub(super) fn to_number(&self) -> f64 {
        match self.numeric() {
            Self::Integer(number) => number as f64,
            Self::Number(number) => number,
            _ => 0.0,
        }
    }

    pub(super) fn to_integer(&self) -> i64 {
        match self.numeric() {
            Self::Integer(number) => number,
            Self::Number(number) => number as i64,
            _ => 0,
        }
    }

    pub(super) fn looks_like_number(&self) -> bool {
        match self {
            Self::Integer(_) | Self::Number(_) => true,
            Self::Text(text) => leading_number(text).1,
            Self::Undef | Self::Ref(_) => false,
        }
    }
}

/// A number with Perl's 15 digits.
fn shown_number(number: f64) -> String {
    if number.is_nan() {
        return "NaN".to_owned();
    }
    if number.is_infinite() {
        return if number > 0.0 { "Inf" } else { "-Inf" }.to_owned();
    }
    if number == number.trunc() && number.abs() < 1e15 {
        return format!("{}", number as i64);
    }
    let layout = crate::text::Layout { precision: Some(15), kind: Some('g'), ..crate::text::Layout::default() };
    let text = layout.float(number);
    if text.is_empty() { number_text(number, false) } else { text }
}

#[cfg(test)]
mod tests {
    use super::{Scalar, Slot, Target, leading_number};

    #[test]
    fn numbers_are_read_from_the_start_of_a_text() {
        assert_eq!(leading_number("42 eggs").0.to_text(), "42");
        assert_eq!(leading_number("  -1.5e2").0.to_text(), "-150");
        assert!(leading_number("12").1);
        assert!(!leading_number("12x").1);
        assert_eq!(Scalar::Number(0.1 + 0.2).to_text(), "0.3");
        assert_eq!(Scalar::Number(1e20).to_text(), "1e+20");
    }

    #[test]
    fn a_long_chain_of_references_is_freed_without_nesting() {
        let mut chain = Slot::new(Scalar::Undef);
        for _ in 0..200_000 {
            chain = Slot::new(Scalar::Ref(Target::Scalar(chain)));
        }
        drop(chain);
    }
}
