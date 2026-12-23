//! The syntax tree Python's and JavaScript's parsers both make.

use std::rc::Rc;

pub(crate) type Name = Rc<str>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Binary {
    Add,
    Subtract,
    Multiply,
    Divide,
    FloorDivide,
    Remainder,
    Power,
    MatrixMultiply,
    BitAnd,
    BitOr,
    BitXor,
    ShiftLeft,
    ShiftRight,
    ShiftRightUnsigned,
    Equal,
    NotEqual,
    StrictEqual,
    StrictNotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    In,
    NotIn,
    Is,
    IsNot,
    InstanceOf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unary {
    Not,
    Negate,
    Plus,
    Invert,
    TypeOf,
    Void,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Logic {
    And,
    Or,
    /// JavaScript's `??`.
    Default,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gathered {
    List,
    Set,
    Map,
    Generator,
}

#[derive(Debug, Clone)]
pub(crate) enum Part {
    Text(Name),
    Value { value: Expr, conversion: Option<char>, format: Option<Vec<Part>> },
}

#[derive(Debug, Clone)]
pub(crate) enum MapItem {
    Entry(Expr, Expr),
    Spread(Expr),
    Getter(Name, Rc<FunctionDef>),
}

#[derive(Debug, Clone)]
pub(crate) enum Argument {
    Value(Expr),
    Named(Name, Expr),
    Spread(Expr),
    SpreadNamed(Expr),
}

#[derive(Debug, Clone)]
pub(crate) struct Clause {
    pub(crate) target: Expr,
    pub(crate) iterable: Expr,
    pub(crate) conditions: Vec<Expr>,
}

#[derive(Debug, Clone)]
pub(crate) enum Expr {
    Null,
    Undefined,
    Boolean(bool),
    Integer(i128),
    Float(f64),
    Text(Name),
    Bytes(Rc<[u8]>),
    Name(Name),
    This,
    Super,
    Pattern(Name, Name),
    Joined(Vec<Part>),
    List(Vec<Expr>),
    Tuple(Vec<Expr>),
    Set(Vec<Expr>),
    Map(Vec<MapItem>),
    Spread(Box<Expr>),
    /// A target with the value it takes when there is none.
    Defaulted(Box<Expr>, Box<Expr>),
    Unary(Unary, Box<Expr>),
    Binary(Binary, Box<Expr>, Box<Expr>, u32),
    /// Python's chained comparison.
    Compare(Box<Expr>, Vec<(Binary, Expr)>, u32),
    Logic(Logic, Box<Expr>, Box<Expr>),
    Choice(Box<(Expr, Expr, Expr)>),
    Assign(Box<Expr>, Box<Expr>),
    Update(Binary, Box<Expr>, Box<Expr>, u32),
    UpdateLogic(Logic, Box<Expr>, Box<Expr>),
    /// `++` and `--`: by how much, whether the new value is the result, and the target.
    Step(i8, bool, Box<Expr>, u32),
    Attribute(Box<Expr>, Name, bool, u32),
    Index(Box<Expr>, Box<Expr>, bool, u32),
    Slice(Box<[Option<Expr>; 3]>),
    Call(Box<Expr>, Vec<Argument>, bool, u32),
    New(Box<Expr>, Vec<Argument>, u32),
    /// An optional chain: a missing link makes all of it `undefined`.
    Chain(Box<Expr>),
    Function(Rc<FunctionDef>),
    Class(Rc<ClassDef>),
    Gather { kind: Gathered, element: Box<Expr>, value: Option<Box<Expr>>, clauses: Vec<Clause> },
    Yield(Option<Box<Expr>>, bool),
    Delete(Box<Expr>),
    Sequence(Vec<Expr>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParameterKind {
    Ordinary,
    PositionalOnly,
    NamedOnly,
    Rest,
    NamedRest,
}

#[derive(Debug, Clone)]
pub(crate) struct Parameter {
    pub(crate) target: Expr,
    pub(crate) default: Option<Expr>,
    pub(crate) kind: ParameterKind,
}

#[derive(Debug, Clone)]
pub(crate) struct FunctionDef {
    pub(crate) name: Name,
    pub(crate) parameters: Vec<Parameter>,
    pub(crate) body: Vec<Stmt>,
    pub(crate) is_generator: bool,
    pub(crate) is_arrow: bool,
    pub(crate) decorators: Vec<Expr>,
    pub(crate) line: u32,
}

#[derive(Debug, Clone)]
pub(crate) enum Member {
    Method { name: Name, function: Rc<FunctionDef>, is_static: bool, is_getter: bool, is_setter: bool },
    Field { name: Name, value: Option<Expr>, is_static: bool },
}

#[derive(Debug, Clone)]
pub(crate) struct ClassDef {
    pub(crate) name: Name,
    pub(crate) parent: Option<Expr>,
    pub(crate) decorators: Vec<Expr>,
    pub(crate) members: Vec<Member>,
    pub(crate) line: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Declared {
    /// Python's assignment, or JavaScript's without a keyword.
    No,
    Var,
    Let,
    Const,
}

#[derive(Debug, Clone)]
pub(crate) struct CatchClause {
    pub(crate) types: Option<Expr>,
    pub(crate) target: Option<Expr>,
    pub(crate) body: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub(crate) struct Stmt {
    pub(crate) line: u32,
    pub(crate) kind: StmtKind,
}

#[derive(Debug, Clone)]
pub(crate) enum StmtKind {
    Expr(Expr),
    Declare(Declared, Vec<(Expr, Option<Expr>)>),
    Assign(Vec<Expr>, Expr),
    If(Expr, Vec<Stmt>, Vec<Stmt>),
    While { test: Expr, body: Vec<Stmt>, otherwise: Vec<Stmt>, label: Option<Name> },
    DoWhile { body: Vec<Stmt>, test: Expr, label: Option<Name> },
    For { start: Option<Box<Stmt>>, test: Option<Expr>, update: Option<Expr>, body: Vec<Stmt>, label: Option<Name> },
    Each { declared: Declared, target: Expr, iterable: Expr, by_name: bool, body: Vec<Stmt>, otherwise: Vec<Stmt>, label: Option<Name> },
    Switch(Expr, Vec<(Option<Expr>, Vec<Stmt>)>),
    Break(Option<Name>),
    Continue(Option<Name>),
    Return(Option<Expr>),
    Throw(Option<Expr>),
    Try { body: Vec<Stmt>, catches: Vec<CatchClause>, otherwise: Vec<Stmt>, finally: Vec<Stmt> },
    With { manager: Expr, target: Option<Expr>, body: Vec<Stmt> },
    Function(Rc<FunctionDef>),
    Class(Rc<ClassDef>),
    Global(Vec<Name>),
    Nonlocal(Vec<Name>),
    Delete(Vec<Expr>),
    Import { module: Name, target: Name },
    ImportFrom { module: Name, names: Vec<(Name, Name)> },
    Assert(Expr, Option<Expr>),
    Block(Vec<Stmt>, Option<Name>),
    Pass,
}
