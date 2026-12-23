//! The machine Python and JavaScript functions run on: one syntax tree, one compiler to a small
//! instruction set, and a stack machine with garbage collection. What the two languages do
//! differently (their operators, built-in functions and methods) is in their own modules.

pub(crate) mod compile;
mod run;
pub(crate) mod tree;
mod value;

pub(crate) use run::{Arguments, Done, Machine, Throw, property};
pub(crate) use value::{Class, Function, Instance, Iteration, Key, Object, Order, Ref, Table, Value};

/// Which language a machine runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Flavor {
    #[default]
    Python,
    JavaScript,
}
