use super::compile::Code;
use super::run::Frame;
use crate::decimal::Decimal;
use crate::pattern::Pattern;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// Where an object is on the heap.
pub(crate) type Ref = u32;

/// A value of Python or JavaScript.
#[derive(Debug, Clone, Default)]
pub(crate) enum Value {
    /// A variable nothing was assigned to yet.
    #[default]
    Unset,
    /// JavaScript's `undefined`.
    Undefined,
    /// `None` or `null`.
    Null,
    Boolean(bool),
    Integer(i128),
    Float(f64),
    Decimal(Decimal),
    Text(Rc<str>),
    /// A built-in function, by name.
    Builtin(&'static str),
    /// A built-in method with the value it was taken from.
    Method(Rc<(Value, Rc<str>)>),
    Object(Ref),
}

impl Value {
    pub(crate) fn text(text: impl AsRef<str>) -> Self {
        Self::Text(Rc::from(text.as_ref()))
    }

    pub(crate) fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    pub(crate) fn is_nullish(&self) -> bool {
        matches!(self, Self::Null | Self::Undefined | Self::Unset)
    }

    /// Whether both are the same value or the same object.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Object(left), Self::Object(right)) => left == right,
            (Self::Text(left), Self::Text(right)) => left == right,
            (Self::Null, Self::Null) | (Self::Undefined, Self::Undefined) => true,
            (Self::Boolean(left), Self::Boolean(right)) => left == right,
            (Self::Integer(left), Self::Integer(right)) => left == right,
            (Self::Float(left), Self::Float(right)) => left == right,
            (Self::Builtin(left), Self::Builtin(right)) => left == right,
            (Self::Method(left), Self::Method(right)) => left.0.is_same(&right.0) && left.1 == right.1,
            _ => false,
        }
    }
}

/// A value as a key of a [`Table`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    Undefined,
    Null,
    Boolean(bool),
    Integer(i128),
    Float(u64),
    Text(Rc<str>),
    Name(&'static str),
    Bytes(Vec<u8>),
    Many(Vec<Key>),
    Object(Ref),
}

/// An ordered hash table: dictionaries, sets, and the attributes of objects.
#[derive(Debug, Clone, Default)]
pub(crate) struct Table {
    entries: Vec<Option<(Key, Value, Value)>>,
    index: HashMap<Key, usize>,
    /// What makes a missing value, for `defaultdict` and `Counter`.
    pub(crate) factory: Option<Value>,
}

impl Table {
    pub(crate) fn len(&self) -> usize {
        self.index.len()
    }

    pub(crate) fn get(&self, key: &Key) -> Option<&Value> {
        let at = *self.index.get(key)?;
        self.entries.get(at)?.as_ref().map(|(_, _, value)| value)
    }

    pub(crate) fn has(&self, key: &Key) -> bool {
        self.index.contains_key(key)
    }

    pub(crate) fn named(&self, name: &str) -> Option<&Value> {
        self.get(&Key::Text(Rc::from(name)))
    }

    pub(crate) fn insert(&mut self, key: Key, shown: Value, value: Value) {
        if let Some(at) = self.index.get(&key) {
            if let Some(Some(entry)) = self.entries.get_mut(*at) {
                entry.2 = value;
            }
            return;
        }
        self.index.insert(key.clone(), self.entries.len());
        self.entries.push(Some((key, shown, value)));
    }

    pub(crate) fn set_named(&mut self, name: &str, value: Value) {
        let name: Rc<str> = Rc::from(name);
        self.insert(Key::Text(Rc::clone(&name)), Value::Text(name), value);
    }

    pub(crate) fn remove(&mut self, key: &Key) -> Option<Value> {
        let at = self.index.remove(key)?;
        let removed = self.entries.get_mut(at)?.take();
        if self.entries.len() > 32 && self.entries.len() > self.index.len() * 2 {
            self.entries.retain(Option::is_some);
            for (at, entry) in self.entries.iter().enumerate() {
                if let Some((key, _, _)) = entry
                    && let Some(slot) = self.index.get_mut(key)
                {
                    *slot = at;
                }
            }
        }
        removed.map(|(_, _, value)| value)
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.index.clear();
    }

    pub(crate) fn iter(&self) -> impl DoubleEndedIterator<Item = (&Key, &Value, &Value)> {
        self.entries.iter().flatten().map(|(key, shown, value)| (key, shown, value))
    }

    /// The entry at or after `at`, with the place to go on from.
    pub(crate) fn entry_from(&self, at: usize) -> Option<(usize, &Value, &Value)> {
        self.entries
            .iter()
            .enumerate()
            .skip(at)
            .find_map(|(at, entry)| entry.as_ref().map(|(_, shown, value)| (at + 1, shown, value)))
    }
}

/// A function a script defined, with what it closes over.
#[derive(Debug, Clone)]
pub(crate) struct Function {
    pub(crate) code: Rc<Code>,
    pub(crate) captured: Vec<Ref>,
    pub(crate) defaults: Vec<Value>,
    /// The `this` an arrow function keeps, or the object a method was taken from.
    pub(crate) this: Option<Value>,
    /// The class or prototype whose parent `super` means.
    pub(crate) home: Option<Ref>,
    /// The class a constructor derives from.
    pub(crate) parent: Option<Value>,
    pub(crate) prototype: Option<Ref>,
    pub(crate) fields: Table,
}

#[derive(Debug, Clone)]
pub(crate) struct Class {
    pub(crate) name: Rc<str>,
    pub(crate) parent: Option<Ref>,
    pub(crate) fields: Table,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Instance {
    pub(crate) parent: Option<Ref>,
    pub(crate) fields: Table,
    pub(crate) is_frozen: bool,
}

/// Where an iterator is.
#[derive(Debug, Clone)]
pub(crate) enum Iteration {
    Values { values: Vec<Value>, at: usize },
    List { list: Ref, at: usize, step: Order },
    Keys { table: Ref, at: usize },
    Range { next: i128, end: i128, step: i128 },
    Letters { text: Rc<str>, at: usize },
    Enumerate { inner: Value, next: i128 },
    Zip { inner: Vec<Value> },
    Map { function: Value, inner: Vec<Value> },
    Filter { function: Value, inner: Value },
    Chain { inner: Vec<Value> },
    Slice { inner: Value, skip: u64, left: Option<u64>, step: u64 },
    Count { next: Value, step: Value },
    Repeat { value: Value, left: Option<u64> },
    /// The rows of a query's cursor not yet read.
    Cursor { rows: Vec<Value>, at: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Order {
    Forward,
    Backward,
}

/// What the heap holds.
#[derive(Debug)]
pub(crate) enum Object {
    List(Vec<Value>),
    Tuple(Vec<Value>),
    Map(Table),
    Set(Table),
    Range { start: i128, end: i128, step: i128 },
    Instance(Instance),
    Class(Class),
    Function(Box<Function>),
    Cell(Value),
    Generator(Option<Box<Frame>>),
    Iterator(Iteration),
    Bytes(Vec<u8>),
    Pattern { pattern: Rc<Pattern>, source: Rc<str>, flags: Rc<str>, last: usize },
    Match { text: Rc<str>, spans: crate::pattern::Spans, names: Rc<Vec<(String, usize)>> },
    Date(f64),
    Module { name: &'static str, fields: Table },
    Slice(Value, Value, Value),
}

impl Object {
    /// Shows every value the object holds to `mark`.
    pub(crate) fn each_value(&self, mark: &mut dyn FnMut(&Value)) {
        let table = |table: &Table, mark: &mut dyn FnMut(&Value)| {
            for (_, shown, value) in table.iter() {
                mark(shown);
                mark(value);
            }
            if let Some(factory) = &table.factory {
                mark(factory);
            }
        };
        match self {
            Self::List(values) | Self::Tuple(values) => values.iter().for_each(mark),
            Self::Map(entries) | Self::Set(entries) | Self::Module { fields: entries, .. } => table(entries, mark),
            Self::Instance(instance) => {
                table(&instance.fields, mark);
                if let Some(parent) = instance.parent {
                    mark(&Value::Object(parent));
                }
            }
            Self::Class(class) => {
                table(&class.fields, mark);
                if let Some(parent) = class.parent {
                    mark(&Value::Object(parent));
                }
            }
            Self::Function(function) => {
                function.captured.iter().chain(&function.home).chain(&function.prototype).for_each(|at| mark(&Value::Object(*at)));
                function.defaults.iter().chain(&function.this).chain(&function.parent).for_each(&mut *mark);
                table(&function.fields, mark);
            }
            Self::Cell(value) => mark(value),
            Self::Generator(Some(frame)) => frame.each_value(mark),
            Self::Iterator(iteration) => match iteration {
                Iteration::Values { values, .. } | Iteration::Cursor { rows: values, .. } => values.iter().for_each(mark),
                Iteration::List { list, .. } | Iteration::Keys { table: list, .. } => mark(&Value::Object(*list)),
                Iteration::Zip { inner } | Iteration::Chain { inner } => inner.iter().for_each(mark),
                Iteration::Map { function, inner } => {
                    mark(function);
                    inner.iter().for_each(mark);
                }
                Iteration::Filter { function, inner } => {
                    mark(function);
                    mark(inner);
                }
                Iteration::Enumerate { inner, .. } | Iteration::Slice { inner, .. } | Iteration::Repeat { value: inner, .. } => mark(inner),
                Iteration::Count { next, step } => {
                    mark(next);
                    mark(step);
                }
                Iteration::Range { .. } | Iteration::Letters { .. } => {}
            },
            Self::Slice(start, end, step) => [start, end, step].into_iter().for_each(mark),
            Self::Generator(None)
            | Self::Range { .. }
            | Self::Bytes(_)
            | Self::Pattern { .. }
            | Self::Match { .. }
            | Self::Date(_) => {}
        }
    }

    /// About how many bytes the object takes, the texts it holds left out.
    pub(crate) fn bytes(&self) -> usize {
        const VALUE: usize = size_of::<Value>();
        let own = match self {
            Self::List(values) | Self::Tuple(values) => values.capacity() * VALUE,
            Self::Map(table) | Self::Set(table) | Self::Module { fields: table, .. } => table.len() * VALUE * 5,
            Self::Instance(instance) => instance.fields.len() * VALUE * 5,
            Self::Class(class) => class.fields.len() * VALUE * 5,
            Self::Bytes(bytes) => bytes.capacity(),
            Self::Iterator(Iteration::Values { values, .. } | Iteration::Cursor { rows: values, .. }) => values.capacity() * VALUE,
            _ => 0,
        };
        size_of::<Self>() + own
    }
}

/// What a collection has found and not looked into yet.
#[derive(Default)]
struct Found {
    waiting: Vec<Ref>,
    texts: HashSet<*const u8>,
    text_bytes: usize,
}

impl Found {
    fn add(&mut self, value: &Value) {
        const SMALL_TEXT: usize = 16;
        match value {
            Value::Object(at) => self.waiting.push(*at),
            Value::Method(bound) => self.add(&bound.0),
            Value::Text(text) if text.len() > SMALL_TEXT && self.texts.insert(text.as_ptr()) => self.text_bytes += text.len(),
            _ => {}
        }
    }
}

/// The objects of one run, freed by marking what is still reached.
#[derive(Debug, Default)]
pub(crate) struct Heap {
    objects: Vec<Option<Object>>,
    free: Vec<Ref>,
}

impl Heap {
    pub(crate) fn add(&mut self, object: Object) -> Ref {
        if let Some(at) = self.free.pop() {
            if let Some(slot) = self.objects.get_mut(at as usize) {
                *slot = Some(object);
            }
            return at;
        }
        self.objects.push(Some(object));
        (self.objects.len() - 1) as Ref
    }

    pub(crate) fn get(&self, at: Ref) -> Option<&Object> {
        self.objects.get(at as usize)?.as_ref()
    }

    pub(crate) fn get_mut(&mut self, at: Ref) -> Option<&mut Object> {
        self.objects.get_mut(at as usize)?.as_mut()
    }

    /// Frees every object `roots` don't lead to; answers the bytes that are left.
    pub(crate) fn collect(&mut self, roots: &mut dyn FnMut(&mut dyn FnMut(&Value))) -> usize {
        let mut reached = vec![false; self.objects.len()];
        let mut found = Found::default();
        roots(&mut |value| found.add(value));
        let mut bytes = 0;
        while let Some(at) = found.waiting.pop() {
            let Some(seen) = reached.get_mut(at as usize).filter(|seen| !**seen) else {
                continue;
            };
            *seen = true;
            if let Some(object) = self.get(at) {
                bytes += object.bytes();
                object.each_value(&mut |value| found.add(value));
            }
        }
        bytes += found.text_bytes;
        for (at, (object, reached)) in self.objects.iter_mut().zip(reached).enumerate() {
            if !reached && object.take().is_some() {
                self.free.push(at as Ref);
            }
        }
        bytes
    }
}
