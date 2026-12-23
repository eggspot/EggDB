//! Perl's syntax tree. Every variable is resolved to its place while the source is read.

use crate::counted::Text;
use crate::pattern::Pattern;
use std::rc::Rc;

/// Where a variable is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    /// A `my` variable of the running subroutine.
    Own(u32),
    /// A variable of the package, by its place in the program's list of names.
    Global(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Sigil {
    Scalar,
    Array,
    Hash,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Operator {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    Power,
    Concatenate,
    Repeat,
    BitAnd,
    BitOr,
    BitXor,
    ShiftLeft,
    ShiftRight,
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    Compare,
    TextEqual,
    TextNotEqual,
    TextLess,
    TextLessOrEqual,
    TextGreater,
    TextGreaterOrEqual,
    TextCompare,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Logic {
    And,
    Or,
    Defined,
}

/// Text with variables in it.
#[derive(Debug, Clone)]
pub(super) enum Piece {
    Text(Text),
    Scalar(Expr),
    /// Joined with spaces.
    List(Expr),
}

/// A pattern that is known when the source is read, or made when it runs.
#[derive(Debug, Clone)]
pub(super) enum Matcher {
    Fixed(Rc<Pattern>, Rc<str>),
    Made(Vec<Piece>, Rc<str>),
}

#[derive(Debug, Clone)]
pub(super) struct Translation {
    pub(super) from: Vec<char>,
    pub(super) to: Vec<char>,
    pub(super) complements: bool,
    pub(super) deletes: bool,
    pub(super) squeezes: bool,
    pub(super) returns: bool,
}

#[derive(Debug, Clone)]
pub(super) enum Replacement {
    Text(Vec<Piece>),
    Code(Box<Expr>),
}

#[derive(Debug, Clone)]
pub(super) enum Expr {
    Undef,
    Integer(i64),
    Number(f64),
    Text(Text),
    Joined(Vec<Piece>),
    Variable(Sigil, Place),
    /// `$#array`.
    LastIndex(Box<Expr>),
    /// `my` with the variables it makes; whether they were in parentheses.
    My(Vec<Option<(Sigil, u32)>>, bool),
    Local(Box<Expr>),
    /// `$array[…]` and `$ref->[…]`: the array, as an expression that gives a container.
    Element(Box<Expr>, Box<Expr>),
    /// `$hash{…}` and `$ref->{…}`.
    Entry(Box<Expr>, Box<Expr>),
    /// `@array[…]`.
    Elements(Box<Expr>, Box<Expr>),
    /// `@hash{…}`.
    Entries(Box<Expr>, Box<Expr>),
    /// `%hash{…}` and `%array[…]`: names with values.
    Pairs(Box<Expr>, Box<Expr>, bool),
    /// `(…)[…]`.
    ListSlice(Box<Expr>, Box<Expr>),
    /// What a reference leads to: `$$ref`, `@$ref`, `%{…}`.
    Follow(Sigil, Box<Expr>),
    /// `&$code(…)` and `$code->(…)`.
    CallCode(Box<Expr>, Option<Vec<Expr>>, u32),
    /// A named subroutine; without its own arguments it gets the caller's `@_`.
    CallNamed(Rc<str>, Option<Vec<Expr>>, u32),
    /// `$object->method(…)`, whose name may be an expression.
    /// `above` is the package whose parents are searched, for `SUPER::`.
    CallMethod { object: Box<Expr>, name: Rc<str>, dynamic: Option<Box<Expr>>, above: Option<Rc<str>>, arguments: Vec<Expr>, line: u32 },
    /// A function of the language.
    Function(&'static str, Vec<Expr>, u32),
    /// `map`, `grep`, `sort` and other functions with a block or an expression.
    Each { name: &'static str, block: Option<Rc<Block>>, code: Option<Box<Expr>>, list: Vec<Expr>, line: u32 },
    List(Vec<Expr>),
    MakeArray(Vec<Expr>),
    MakeHash(Vec<Expr>),
    MakeSub(Rc<Sub>),
    Reference(Box<Expr>),
    /// `\&name`.
    NamedCode(Rc<str>),
    Not(Box<Expr>),
    Negate(Box<Expr>),
    Invert(Box<Expr>),
    Binary(Operator, Box<Expr>, Box<Expr>, u32),
    Logic(Logic, Box<Expr>, Box<Expr>),
    Exclusive(Box<Expr>, Box<Expr>),
    Range(Box<Expr>, Box<Expr>),
    Choice(Box<(Expr, Expr, Expr)>),
    Assign(Box<Expr>, Box<Expr>, u32),
    Update(Operator, Box<Expr>, Box<Expr>, u32),
    UpdateLogic(Logic, Box<Expr>, Box<Expr>),
    /// `++` and `--`: by how much, and whether the new value is the result.
    Step(i8, bool, Box<Expr>),
    Match { target: Option<Box<Expr>>, pattern: Matcher, is_global: bool, keeps_place: bool, is_negated: bool, from_place: bool },
    Substitute { target: Option<Box<Expr>>, pattern: Matcher, replacement: Replacement, is_global: bool, returns: bool },
    Translate { target: Option<Box<Expr>>, with: Rc<Translation> },
    MakePattern(Matcher),
    Do(Rc<Block>),
    Eval(Rc<Block>),
    WantArray,
    /// `$1`, or `$&` for 0.
    Captured(usize),
    /// `$+{name}`.
    CapturedName(Box<Expr>),
    /// `` $` `` and `$'`.
    Around(bool),
    Return(Option<Box<Expr>>),
    Leave(Leave, Option<Rc<str>>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Leave {
    Next,
    Last,
    Redo,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Block {
    pub(super) statements: Vec<Stmt>,
    /// Whether something in the block is `local`.
    pub(super) has_local: bool,
}

#[derive(Debug, Clone)]
pub(super) struct Stmt {
    pub(super) line: u32,
    pub(super) kind: StmtKind,
}

#[derive(Debug, Clone)]
pub(super) enum StmtKind {
    Expr(Expr),
    If(Vec<(Expr, Block)>, Option<Block>),
    While { test: Option<Expr>, is_until: bool, body: Block, next: Option<Block>, label: Option<Rc<str>>, tests_last: bool },
    For { start: Option<Expr>, test: Option<Expr>, step: Option<Expr>, body: Block, label: Option<Rc<str>> },
    Each { variable: Place, list: Expr, body: Block, label: Option<Rc<str>> },
    Block(Block, Option<Rc<str>>),
}

/// A subroutine as it was written.
#[derive(Debug, Clone, Default)]
pub(super) struct Sub {
    pub(super) name: Rc<str>,
    pub(super) package: Rc<str>,
    pub(super) body: Block,
    /// The body as it was written, for keeping the subroutine in `%_SHARED`.
    pub(super) source: Rc<str>,
    /// The kinds of its own variables, by their places.
    pub(super) variables: Vec<Sigil>,
    /// Where each captured variable is in the subroutine around it, and in this one.
    pub(super) captures: Vec<(u32, u32)>,
}

/// A whole source.
#[derive(Debug, Clone, Default)]
pub(super) struct Program {
    pub(super) main: Rc<Sub>,
    pub(super) subs: Vec<Rc<Sub>>,
    /// The package's variables, with their sigils.
    pub(super) globals: Vec<(Sigil, Rc<str>)>,
}
