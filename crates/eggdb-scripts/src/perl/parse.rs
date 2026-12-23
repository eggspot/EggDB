//! Reads Perl. What a character means depends on whether a value or an operator may come next, so
//! the reader works on the text itself instead of on tokens made beforehand.

use super::tree::{
    Block, Expr, Leave, Logic, Matcher, Operator, Piece, Place, Program, Replacement, Sigil, Stmt, StmtKind, Sub, Translation,
};
use crate::ScriptError;
use crate::counted::Text;
use crate::pattern::{Options, Pattern};
use std::collections::BTreeMap;
use std::mem;
use std::rc::Rc;

const MOST_NESTING: usize = 100;
const MOST_CHAIN: usize = 500;

/// The package variables whose places never change.
pub(super) const ARGUMENTS: u32 = 0;
pub(super) const TOPIC: u32 = 1;
pub(super) const LEFT: u32 = 2;
pub(super) const RIGHT: u32 = 3;
pub(super) const FAULT: u32 = 4;
pub(super) const LIST_SEPARATOR: u32 = 5;
pub(super) const SHARED: u32 = 6;
pub(super) const TRIGGER: u32 = 7;

const FIXED_GLOBALS: [(Sigil, &str); 8] = [
    (Sigil::Array, "_"),
    (Sigil::Scalar, "_"),
    (Sigil::Scalar, "a"),
    (Sigil::Scalar, "b"),
    (Sigil::Scalar, "@"),
    (Sigil::Scalar, "\""),
    (Sigil::Hash, "_SHARED"),
    (Sigil::Scalar, "_TD"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Takes {
    /// Nothing.
    Nothing,
    /// One value, or `$_`.
    OneOrTopic,
    /// One value or none.
    OneOrNone,
    /// A list.
    List,
}

const FUNCTIONS: [(&str, Takes); 106] = [
    ("abs", Takes::OneOrTopic),
    ("atan2", Takes::List),
    ("bless", Takes::List),
    ("caller", Takes::OneOrNone),
    ("chomp", Takes::OneOrTopic),
    ("chop", Takes::OneOrTopic),
    ("chr", Takes::OneOrTopic),
    ("cos", Takes::OneOrTopic),
    ("decode_bytea", Takes::List),
    ("defined", Takes::OneOrTopic),
    ("delete", Takes::OneOrNone),
    ("die", Takes::List),
    ("each", Takes::OneOrNone),
    ("elog", Takes::List),
    ("encode_array_constructor", Takes::List),
    ("encode_array_literal", Takes::List),
    ("encode_bytea", Takes::List),
    ("encode_typed_literal", Takes::List),
    ("exists", Takes::OneOrNone),
    ("exp", Takes::OneOrTopic),
    ("fc", Takes::OneOrTopic),
    ("gmtime", Takes::OneOrNone),
    ("hex", Takes::OneOrTopic),
    ("index", Takes::List),
    ("int", Takes::OneOrTopic),
    ("join", Takes::List),
    ("keys", Takes::OneOrNone),
    ("lc", Takes::OneOrTopic),
    ("lcfirst", Takes::OneOrTopic),
    ("length", Takes::OneOrTopic),
    ("localtime", Takes::OneOrNone),
    ("log", Takes::OneOrTopic),
    ("looks_like_number", Takes::List),
    ("oct", Takes::OneOrTopic),
    ("ord", Takes::OneOrTopic),
    ("pack", Takes::List),
    ("pop", Takes::OneOrNone),
    ("pos", Takes::OneOrTopic),
    ("print", Takes::List),
    ("printf", Takes::List),
    ("push", Takes::List),
    ("quote_ident", Takes::List),
    ("quote_literal", Takes::List),
    ("quote_nullable", Takes::List),
    ("quotemeta", Takes::OneOrTopic),
    ("rand", Takes::OneOrNone),
    ("ref", Takes::OneOrTopic),
    ("return_next", Takes::List),
    ("reverse", Takes::List),
    ("rindex", Takes::List),
    ("say", Takes::List),
    ("scalar", Takes::OneOrNone),
    ("shift", Takes::OneOrNone),
    ("sin", Takes::OneOrTopic),
    ("spi_commit", Takes::List),
    ("spi_cursor_close", Takes::List),
    ("spi_exec_prepared", Takes::List),
    ("spi_exec_query", Takes::List),
    ("spi_fetchrow", Takes::List),
    ("spi_freeplan", Takes::List),
    ("spi_prepare", Takes::List),
    ("spi_query", Takes::List),
    ("spi_query_prepared", Takes::List),
    ("spi_rollback", Takes::List),
    ("splice", Takes::List),
    ("split", Takes::List),
    ("sprintf", Takes::List),
    ("sqrt", Takes::OneOrTopic),
    ("srand", Takes::OneOrNone),
    ("substr", Takes::List),
    ("time", Takes::Nothing),
    ("uc", Takes::OneOrTopic),
    ("ucfirst", Takes::OneOrTopic),
    ("undef", Takes::OneOrNone),
    ("unpack", Takes::List),
    ("unshift", Takes::List),
    ("values", Takes::OneOrNone),
    ("wantarray", Takes::Nothing),
    ("warn", Takes::List),
    ("List::Util::max", Takes::List),
    ("List::Util::maxstr", Takes::List),
    ("List::Util::min", Takes::List),
    ("List::Util::minstr", Takes::List),
    ("List::Util::pairkeys", Takes::List),
    ("List::Util::pairs", Takes::List),
    ("List::Util::pairvalues", Takes::List),
    ("List::Util::product", Takes::List),
    ("List::Util::shuffle", Takes::List),
    ("List::Util::sum", Takes::List),
    ("List::Util::sum0", Takes::List),
    ("List::Util::uniq", Takes::List),
    ("List::Util::uniqnum", Takes::List),
    ("POSIX::ceil", Takes::List),
    ("POSIX::floor", Takes::List),
    ("POSIX::fmod", Takes::List),
    ("POSIX::pow", Takes::List),
    ("POSIX::round", Takes::List),
    ("POSIX::strftime", Takes::List),
    ("POSIX::strtol", Takes::List),
    ("POSIX::tolower", Takes::List),
    ("POSIX::toupper", Takes::List),
    ("POSIX::trunc", Takes::List),
    ("Scalar::Util::blessed", Takes::List),
    ("Scalar::Util::looks_like_number", Takes::List),
    ("Scalar::Util::refaddr", Takes::List),
    ("Scalar::Util::reftype", Takes::List),
];

/// The functions that call a block for each value of a list.
const EACH_FUNCTIONS: [&str; 10] = [
    "map",
    "grep",
    "sort",
    "List::Util::first",
    "List::Util::any",
    "List::Util::all",
    "List::Util::none",
    "List::Util::notall",
    "List::Util::reduce",
    "List::Util::reductions",
];

/// What a script may not do: reach files, processes, the network or other code.
const REFUSED: [&str; 53] = [
    "accept", "bind", "binmode", "chdir", "chmod", "chown", "chroot", "close", "closedir", "connect", "dbmclose", "dbmopen",
    "dump", "eof", "exec", "exit", "fcntl", "fileno", "flock", "fork", "getc", "glob", "ioctl", "kill", "link", "listen", "lstat",
    "mkdir", "open", "opendir", "pipe", "qx", "read", "readdir", "readline", "readlink", "rename", "require", "rmdir", "seek",
    "select", "sleep", "socket", "stat", "symlink", "syscall", "sysopen", "sysread", "system", "syswrite", "umask", "unlink",
    "wait",
];

const LEVELS: [&str; 6] = ["DEBUG", "LOG", "INFO", "NOTICE", "WARNING", "ERROR"];

const WORD_OPERATORS: [&str; 19] = [
    "x", "lt", "gt", "le", "ge", "eq", "ne", "cmp", "and", "or", "xor", "not", "if", "unless", "while", "until", "for",
    "foreach", "isa",
];

#[derive(Debug, Clone, Copy)]
enum Binding {
    Own(u32),
    Global(u32),
}

type Scope = BTreeMap<(Sigil, String), Binding>;

/// A subroutine being read. Its first scope holds only what it captures.
struct Frame {
    variables: Vec<Sigil>,
    captures: Vec<(u32, u32)>,
    scopes: Vec<Scope>,
}

impl Frame {
    fn new() -> Self {
        Self { variables: Vec::new(), captures: Vec::new(), scopes: vec![Scope::new(), Scope::new()] }
    }

    fn add(&mut self, sigil: Sigil) -> u32 {
        self.variables.push(sigil);
        self.variables.len() as u32 - 1
    }

    fn find(&self, key: &(Sigil, String)) -> Option<Binding> {
        self.scopes.iter().rev().find_map(|scope| scope.get(key).copied())
    }
}

struct Parser {
    text: Rc<str>,
    at: usize,
    /// The line of `counted_to`, for counting lines once.
    line: u32,
    counted_to: usize,
    /// The heredoc bodies: the newline before each, and where the text goes on.
    bodies: Vec<(usize, usize)>,
    frames: Vec<Frame>,
    /// The variables of the statement being read, which are seen from the next one on.
    pending: Vec<(Sigil, String, u32)>,
    globals: Vec<(Sigil, Rc<str>)>,
    package: Rc<str>,
    subs: Vec<Rc<Sub>>,
    /// The known subroutines, and whether the first argument is a block.
    known: BTreeMap<String, bool>,
    imports: BTreeMap<String, &'static str>,
    constants: BTreeMap<String, (Sigil, u32)>,
    is_strict: bool,
    has_local: bool,
    depth: usize,
}

type Parsed<T> = Result<T, ScriptError>;

/// Reads a function's body.
pub(super) fn program(source: &str) -> Parsed<Program> {
    let globals = FIXED_GLOBALS.iter().map(|(sigil, name)| (*sigil, Rc::from(*name))).collect();
    program_with(source, globals)
}

/// Reads code that runs beside other code, whose package variables are `globals`.
pub(super) fn program_with(source: &str, globals: Vec<(Sigil, Rc<str>)>) -> Parsed<Program> {
    let mut parser = Parser {
        text: Rc::from(source),
        at: 0,
        line: 1,
        counted_to: 0,
        bodies: Vec::new(),
        frames: vec![Frame::new()],
        pending: Vec::new(),
        globals,
        package: Rc::from("main"),
        subs: Vec::new(),
        known: BTreeMap::new(),
        imports: BTreeMap::new(),
        constants: BTreeMap::new(),
        is_strict: false,
        has_local: false,
        depth: 0,
    };
    let body = parser.statements(true)?;
    let frame = parser.frames.pop().unwrap_or_else(Frame::new);
    let main = Rc::new(Sub {
        name: Rc::from("ANON"),
        package: Rc::from("main"),
        body,
        source: Rc::from(""),
        variables: frame.variables,
        captures: frame.captures,
    });
    Ok(Program { main, subs: parser.subs, globals: parser.globals })
}

fn is_word_start(letter: char) -> bool {
    letter == '_' || letter.is_alphabetic()
}

fn is_word_part(letter: char) -> bool {
    letter == '_' || letter.is_alphanumeric()
}

fn closing(open: char) -> Option<char> {
    match open {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        '<' => Some('>'),
        _ => None,
    }
}

fn boxed(expr: Expr) -> Box<Expr> {
    Box::new(expr)
}

fn assignable(expr: &Expr) -> bool {
    match expr {
        Expr::Variable(..)
        | Expr::LastIndex(_)
        | Expr::My(..)
        | Expr::Element(..)
        | Expr::Entry(..)
        | Expr::Elements(..)
        | Expr::Entries(..)
        | Expr::Follow(..)
        | Expr::Assign(..)
        | Expr::Update(..)
        | Expr::UpdateLogic(..)
        | Expr::Step(_, true, _) => true,
        Expr::Local(inner) => assignable(inner),
        Expr::List(items) => items.iter().all(|item| matches!(item, Expr::Undef) || assignable(item)),
        Expr::Choice(parts) => assignable(&parts.1) && assignable(&parts.2),
        Expr::Function(name, arguments, _) => {
            matches!(*name, "substr" | "pos") && arguments.first().is_some_and(assignable) || *name == "undef" && arguments.is_empty()
        }
        _ => false,
    }
}

impl Parser {
    fn rest(&self) -> &str {
        self.text.get(self.at..).unwrap_or_default()
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn peek_at(&self, bytes: usize) -> Option<char> {
        self.text.get(self.at + bytes..)?.chars().next()
    }

    fn line(&mut self) -> u32 {
        let between = self.text.get(self.counted_to.min(self.at)..self.at).unwrap_or_default();
        let lines = between.bytes().filter(|byte| *byte == b'\n').count() as u32;
        if self.at >= self.counted_to {
            self.line += lines;
            self.counted_to = self.at;
        } else {
            let back = self.text.get(self.at..self.counted_to).unwrap_or_default();
            self.line -= back.bytes().filter(|byte| *byte == b'\n').count() as u32;
            self.counted_to = self.at;
        }
        self.line
    }

    fn fail<T>(&mut self, message: impl Into<String>) -> Parsed<T> {
        let line = self.line();
        Err(ScriptError::syntax(line, message))
    }

    fn unexpected<T>(&mut self) -> Parsed<T> {
        let near: String = self.rest().chars().take(30).take_while(|letter| *letter != '\n').collect();
        if near.is_empty() {
            return self.fail("syntax error at end of the function");
        }
        self.fail(format!("syntax error near \"{near}\""))
    }

    fn enter(&mut self) -> Parsed<()> {
        self.depth += 1;
        if self.depth > MOST_NESTING {
            return self.fail("the function's code is nested too deeply");
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    /// Moves past spaces, comments, documentation and the heredoc bodies already read.
    fn skip(&mut self) {
        loop {
            match self.peek() {
                Some('\n') => {
                    let body = self.bodies.iter().find(|(from, _)| *from == self.at).map(|(_, to)| *to);
                    self.at = body.unwrap_or(self.at + 1);
                    self.skip_documentation();
                }
                Some(space) if space.is_whitespace() => self.at += space.len_utf8(),
                Some('#') => {
                    let length = self.rest().find('\n').unwrap_or(self.rest().len());
                    self.at += length;
                }
                Some('=') if self.at == 0 => {
                    self.skip_documentation();
                    if self.at == 0 {
                        return;
                    }
                }
                _ => return,
            }
        }
    }

    fn skip_documentation(&mut self) {
        if !(self.peek() == Some('=') && self.peek_at(1).is_some_and(char::is_alphabetic)) {
            return;
        }
        let rest = self.rest();
        let end = match rest.find("\n=cut") {
            Some(cut) => rest.get(cut + 1..).and_then(|cut_line| cut_line.find('\n')).map_or(rest.len(), |line| cut + 1 + line),
            None => rest.len(),
        };
        self.at += end;
    }

    fn at_mark(&mut self, mark: &str) -> bool {
        self.skip();
        self.rest().starts_with(mark)
    }

    fn take_mark(&mut self, mark: &str) -> bool {
        let is_here = self.at_mark(mark);
        if is_here {
            self.at += mark.len();
        }
        is_here
    }

    fn need_mark(&mut self, mark: &str) -> Parsed<()> {
        if self.take_mark(mark) { Ok(()) } else { self.unexpected() }
    }

    /// The word here, without moving; `::` joins its parts.
    fn word_here(&self) -> &str {
        let rest = self.rest();
        let mut end = 0;
        loop {
            let part = rest.get(end..).unwrap_or_default();
            if !part.starts_with(is_word_start) {
                break;
            }
            end += part.find(|letter| !is_word_part(letter)).unwrap_or(part.len());
            let after = rest.get(end..).unwrap_or_default();
            if after.starts_with("::") && after.get(2..).is_some_and(|next| next.starts_with(is_word_start)) {
                end += 2;
            } else {
                break;
            }
        }
        rest.get(..end).unwrap_or_default()
    }

    fn word(&mut self) -> Option<String> {
        self.skip();
        let word = self.word_here().to_owned();
        self.at += word.len();
        (!word.is_empty()).then_some(word)
    }

    fn at_word(&mut self, word: &str) -> bool {
        self.skip();
        self.word_here() == word && !self.is_before_arrow(word.len())
    }

    fn take_word(&mut self, word: &str) -> bool {
        let is_here = self.at_word(word);
        if is_here {
            self.at += word.len();
        }
        is_here
    }

    /// Whether `=>` follows the `length` bytes here, so that they are a name and no operator.
    fn is_before_arrow(&self, length: usize) -> bool {
        self.text.get(self.at + length..).is_some_and(|rest| rest.trim_start().starts_with("=>"))
    }

    fn frame(&mut self) -> &mut Frame {
        if self.frames.is_empty() {
            self.frames.push(Frame::new());
        }
        let last = self.frames.len() - 1;
        &mut self.frames[last]
    }

    fn open_scope(&mut self) {
        self.frame().scopes.push(Scope::new());
    }

    fn close_scope(&mut self) {
        self.pending.clear();
        self.frame().scopes.pop();
    }

    fn bind(&mut self, sigil: Sigil, name: String, binding: Binding) {
        if let Some(scope) = self.frame().scopes.last_mut() {
            scope.insert((sigil, name), binding);
        }
    }

    fn see_pending(&mut self) {
        for (sigil, name, place) in mem::take(&mut self.pending) {
            self.bind(sigil, name, Binding::Own(place));
        }
    }

    fn global(&mut self, sigil: Sigil, name: &str) -> u32 {
        let known = self.globals.iter().position(|(kind, known)| *kind == sigil && &**known == name);
        known.unwrap_or_else(|| {
            self.globals.push((sigil, Rc::from(name)));
            self.globals.len() - 1
        }) as u32
    }

    fn place(&mut self, sigil: Sigil, name: &str) -> Parsed<Place> {
        let key = (sigil, name.to_owned());
        let found = self.frames.iter().enumerate().rev().find_map(|(at, frame)| Some((at, frame.find(&key)?)));
        match found {
            Some((_, Binding::Global(at))) => return Ok(Place::Global(at)),
            Some((depth, Binding::Own(at))) => {
                let mut at = at;
                for frame in self.frames.iter_mut().skip(depth + 1) {
                    let inner = frame.add(sigil);
                    frame.captures.push((at, inner));
                    if let Some(scope) = frame.scopes.first_mut() {
                        scope.insert(key.clone(), Binding::Own(inner));
                    }
                    at = inner;
                }
                return Ok(Place::Own(at));
            }
            None => {}
        }
        let is_special = !name.starts_with(is_word_start) || matches!(name, "_" | "a" | "b" | "_TD" | "_SHARED" | "ENV" | "ARGV" | "ISA");
        if self.is_strict && !is_special && !name.contains("::") {
            let mark = match sigil {
                Sigil::Scalar => '$',
                Sigil::Array => '@',
                Sigil::Hash => '%',
            };
            return self.fail(format!("Global symbol \"{mark}{name}\" requires explicit package name (did you forget to declare \"my {mark}{name}\"?)"));
        }
        let full = self.full_name(name, is_special && name != "ISA");
        Ok(Place::Global(self.global(sigil, &full)))
    }

    /// A package name's whole form; names of `main` go without it.
    fn full_name(&self, name: &str, is_shared: bool) -> String {
        if let Some(name) = name.strip_prefix("main::") {
            return name.to_owned();
        }
        if is_shared || name.contains("::") || &*self.package == "main" { name.to_owned() } else { format!("{}::{name}", self.package) }
    }

    fn variable(&mut self, sigil: Sigil, name: &str) -> Parsed<Expr> {
        Ok(Expr::Variable(sigil, self.place(sigil, name)?))
    }

    fn topic() -> Expr {
        Expr::Variable(Sigil::Scalar, Place::Global(TOPIC))
    }
}

impl Parser {
    fn statements(&mut self, is_whole: bool) -> Parsed<Block> {
        let outer_local = mem::replace(&mut self.has_local, false);
        let mut statements = Vec::new();
        loop {
            self.skip();
            if self.take_mark(";") {
                continue;
            }
            if self.rest().is_empty() || matches!(self.word_here(), "__END__" | "__DATA__") {
                if is_whole {
                    break;
                }
                return self.fail("Missing right curly or square bracket at end of the function");
            }
            if self.at_mark("}") {
                if is_whole {
                    return self.fail("Unmatched right curly bracket");
                }
                break;
            }
            self.statement(&mut statements)?;
            self.see_pending();
        }
        let has_local = mem::replace(&mut self.has_local, outer_local);
        Ok(Block { statements, has_local })
    }

    /// `{ … }` in a scope of its own.
    fn block(&mut self) -> Parsed<Block> {
        self.enter()?;
        self.need_mark("{")?;
        self.open_scope();
        let block = self.statements(false)?;
        self.need_mark("}")?;
        self.close_scope();
        self.leave();
        Ok(block)
    }

    /// A block inside an expression: the variables its statement declares stay unseen in it.
    fn inner_block(&mut self) -> Parsed<Block> {
        let held = mem::take(&mut self.pending);
        let block = self.block()?;
        self.pending = held;
        Ok(block)
    }

    fn sub(&mut self, name: &str) -> Parsed<Rc<Sub>> {
        let held = mem::take(&mut self.pending);
        self.frames.push(Frame::new());
        let mut signature = Vec::new();
        if self.at_mark("(") {
            self.signature(&mut signature)?;
        }
        while self.take_mark(":") {
            self.word();
        }
        self.see_pending();
        self.skip();
        let start = self.at;
        let mut body = self.block()?;
        let source = if signature.is_empty() { Rc::from(self.text.get(start..self.at).unwrap_or_default()) } else { Rc::from("") };
        if !signature.is_empty() {
            signature.append(&mut body.statements);
            body.statements = signature;
        }
        self.pending = held;
        let frame = self.frames.pop().unwrap_or_else(Frame::new);
        Ok(Rc::new(Sub {
            name: Rc::from(name),
            package: Rc::clone(&self.package),
            body,
            source,
            variables: frame.variables,
            captures: frame.captures,
        }))
    }

    /// A prototype such as `($$)`, which says nothing more here, or a signature: `($x, $y = 1)`.
    fn signature(&mut self, out: &mut Vec<Stmt>) -> Parsed<()> {
        let rest = self.rest();
        let inside = rest.get(1..rest.find(')').unwrap_or(rest.len())).unwrap_or_default();
        if !inside.contains(is_word_start) {
            self.at += inside.len() + 2;
            return Ok(());
        }
        let line = self.line();
        self.need_mark("(")?;
        let arguments = Expr::Variable(Sigil::Array, Place::Global(ARGUMENTS));
        let mut count = 0;
        while !self.take_mark(")") {
            let sigil = match self.peek() {
                Some('$') => Sigil::Scalar,
                Some('@') => Sigil::Array,
                Some('%') => Sigil::Hash,
                _ => return self.unexpected(),
            };
            self.at += 1;
            let name = self.word_here().to_owned();
            self.at += name.len();
            if !name.is_empty() {
                let place = self.frame().add(sigil);
                let target = Expr::My(vec![Some((sigil, place))], false);
                let given = Expr::Element(boxed(arguments.clone()), boxed(Expr::Integer(count)));
                let value = if sigil == Sigil::Scalar {
                    if self.take_mark("//=") {
                        Expr::Logic(Logic::Defined, boxed(given), boxed(self.assign()?))
                    } else if self.take_mark("=") {
                        let default = self.assign()?;
                        let is_given = Expr::Binary(
                            Operator::Greater,
                            boxed(Expr::Function("scalar", vec![arguments.clone()], line)),
                            boxed(Expr::Integer(count)),
                            line,
                        );
                        Expr::Choice(Box::new((is_given, given, default)))
                    } else {
                        given
                    }
                } else {
                    let last = Expr::LastIndex(boxed(arguments.clone()));
                    Expr::Elements(boxed(arguments.clone()), boxed(Expr::Range(boxed(Expr::Integer(count)), boxed(last))))
                };
                out.push(Stmt { line, kind: StmtKind::Expr(Expr::Assign(boxed(target), boxed(value), line)) });
                self.bind(sigil, name, Binding::Own(place));
            }
            count += 1;
            if !self.take_mark(",") && !self.at_mark(")") {
                return self.unexpected();
            }
        }
        Ok(())
    }

    fn label(&mut self) -> Option<Rc<str>> {
        let word = self.word_here();
        let is_label = !word.is_empty()
            && !word.contains("::")
            && word != "default"
            && self.text.get(self.at + word.len()..).is_some_and(|rest| {
                let rest = rest.trim_start();
                rest.starts_with(':') && !rest.starts_with("::")
            });
        if !is_label {
            return None;
        }
        let label: Rc<str> = Rc::from(word);
        self.at += label.len();
        self.take_mark(":");
        self.skip();
        Some(label)
    }

    /// Whether the `{` here starts a hash and no block.
    fn starts_hash(&self) -> bool {
        let inside = self.rest().get(1..).unwrap_or_default().trim_start();
        if let Some(after) = inside.strip_prefix('}') {
            let after = after.trim_start();
            return after.is_empty() || after.starts_with(['}', ';', ',', ')']);
        }
        if inside.starts_with('%') {
            return inside.get(1..).is_some_and(|rest| rest.starts_with(['$', '{']) || rest.starts_with(is_word_start));
        }
        let first = match inside.chars().next() {
            Some(quote @ ('"' | '\'')) => inside.get(1..).and_then(|rest| rest.find(quote)).map(|end| end + 2),
            Some('$') => inside.get(1..).map(|rest| 1 + rest.find(|letter| !is_word_part(letter)).unwrap_or(rest.len())),
            Some(letter) if is_word_part(letter) => Some(inside.find(|letter| !is_word_part(letter)).unwrap_or(inside.len())),
            _ => None,
        };
        let after = first.and_then(|end| inside.get(end..)).unwrap_or_default().trim_start();
        after.starts_with("=>") || after.starts_with(',')
    }

    fn statement(&mut self, out: &mut Vec<Stmt>) -> Parsed<()> {
        let line = self.line();
        let label = self.label();
        if self.at_mark("{") && !self.starts_hash() {
            let body = self.block()?;
            out.push(Stmt { line, kind: StmtKind::Block(body, label) });
            return Ok(());
        }
        let word = self.word_here().to_owned();
        if self.is_before_arrow(word.len()) {
            return self.simple_statement(line, out);
        }
        match word.as_str() {
            "sub" => {
                let start = self.at;
                self.at += word.len();
                let Some(name) = self.word() else {
                    self.at = start;
                    return self.simple_statement(line, out);
                };
                let full = self.full_name(&name, false);
                self.skip();
                self.known.insert(full.clone(), self.rest().starts_with("(&"));
                if self.take_mark(";") {
                    return Ok(());
                }
                let sub = self.sub(&full)?;
                if self.frames.len() > 1 && !sub.captures.is_empty() {
                    return self.fail(format!("subroutine {name} is inside another one and can't use its variables: assign \"sub {{ ... }}\" to a variable instead"));
                }
                self.subs.push(sub);
                Ok(())
            }
            "BEGIN" | "INIT" | "END" | "CHECK" | "UNITCHECK" => {
                self.at += word.len();
                let body = self.block()?;
                out.push(Stmt { line, kind: StmtKind::Block(body, None) });
                Ok(())
            }
            "package" => {
                self.at += word.len();
                let Some(name) = self.word() else { return self.unexpected() };
                let outer = mem::replace(&mut self.package, Rc::from(name));
                if self.at_mark("{") {
                    let body = self.block()?;
                    out.push(Stmt { line, kind: StmtKind::Block(body, None) });
                    self.package = outer;
                    return Ok(());
                }
                self.need_mark(";")
            }
            "use" | "no" => {
                self.at += word.len();
                self.using(word == "use", line, out)
            }
            "if" | "unless" => {
                self.at += word.len();
                let kind = self.choice(word == "unless")?;
                out.push(Stmt { line, kind });
                Ok(())
            }
            "while" | "until" => {
                self.at += word.len();
                self.open_scope();
                self.need_mark("(")?;
                let test = if self.at_mark(")") { None } else { Some(self.expression()?) };
                self.need_mark(")")?;
                self.see_pending();
                let body = self.block()?;
                let next = if self.take_word("continue") { Some(self.block()?) } else { None };
                self.close_scope();
                out.push(Stmt { line, kind: StmtKind::While { test, is_until: word == "until", body, next, label, tests_last: false } });
                Ok(())
            }
            "for" | "foreach" => {
                self.at += word.len();
                let kind = self.repeat(label)?;
                out.push(Stmt { line, kind });
                Ok(())
            }
            _ if label.is_some() => self.unexpected(),
            _ => self.simple_statement(line, out),
        }
    }

    fn choice(&mut self, is_unless: bool) -> Parsed<StmtKind> {
        let mut branches = Vec::new();
        let mut otherwise = None;
        self.open_scope();
        let mut is_negated = is_unless;
        loop {
            self.need_mark("(")?;
            let test = self.expression()?;
            self.need_mark(")")?;
            self.see_pending();
            let test = if is_negated { Expr::Not(boxed(test)) } else { test };
            is_negated = false;
            branches.push((test, self.block()?));
            if self.take_word("elsif") {
                continue;
            }
            if self.take_word("else") {
                otherwise = Some(self.block()?);
            }
            break;
        }
        self.close_scope();
        Ok(StmtKind::If(branches, otherwise))
    }

    fn repeat(&mut self, label: Option<Rc<str>>) -> Parsed<StmtKind> {
        self.open_scope();
        self.skip();
        let mut variable = Place::Global(TOPIC);
        if self.take_word("my") || self.take_word("our") || self.take_word("state") {
            self.need_mark("$")?;
            let Some(name) = self.word() else { return self.unexpected() };
            let place = self.frame().add(Sigil::Scalar);
            self.pending.push((Sigil::Scalar, name, place));
            variable = Place::Own(place);
        } else if self.take_mark("$") {
            let Some(name) = self.word() else { return self.unexpected() };
            variable = self.place(Sigil::Scalar, &name)?;
        }
        let held = mem::take(&mut self.pending);
        self.need_mark("(")?;
        let has_own_variable = !held.is_empty() || variable != Place::Global(TOPIC);
        let start = if self.at_mark(";") || self.at_mark(")") { None } else { Some(self.expression()?) };
        let kind = if !has_own_variable && self.take_mark(";") {
            self.see_pending();
            let test = if self.at_mark(";") { None } else { Some(self.expression()?) };
            self.need_mark(";")?;
            let step = if self.at_mark(")") { None } else { Some(self.expression()?) };
            self.need_mark(")")?;
            StmtKind::For { start, test, step, body: self.block()?, label }
        } else {
            self.need_mark(")")?;
            self.pending = held;
            self.see_pending();
            let mut body = self.block()?;
            if self.take_word("continue") {
                let next = self.block()?;
                let line = self.line();
                body.statements.push(Stmt { line, kind: StmtKind::Block(next, None) });
            }
            StmtKind::Each { variable, list: start.unwrap_or(Expr::List(Vec::new())), body, label }
        };
        self.close_scope();
        Ok(kind)
    }

    /// An expression with `if`, `unless`, `while`, `until` or `for` after it.
    fn simple_statement(&mut self, line: u32, out: &mut Vec<Stmt>) -> Parsed<()> {
        let expr = self.expression()?;
        let once = |expr: Expr| Block { statements: vec![Stmt { line, kind: StmtKind::Expr(expr) }], has_local: false };
        let kind = if self.take_word("if") {
            StmtKind::Expr(Expr::Logic(Logic::And, boxed(self.expression()?), boxed(expr)))
        } else if self.take_word("unless") {
            StmtKind::Expr(Expr::Logic(Logic::Or, boxed(self.expression()?), boxed(expr)))
        } else if self.at_word("while") || self.at_word("until") {
            let is_until = self.take_word("until");
            if !is_until {
                self.take_word("while");
            }
            let test = Some(self.expression()?);
            let tests_last = matches!(expr, Expr::Do(_));
            StmtKind::While { test, is_until, body: once(expr), next: None, label: None, tests_last }
        } else if self.take_word("for") || self.take_word("foreach") {
            let list = self.expression()?;
            StmtKind::Each { variable: Place::Global(TOPIC), list, body: once(expr), label: None }
        } else {
            StmtKind::Expr(expr)
        };
        out.push(Stmt { line, kind });
        if self.take_mark(";") || self.at_mark("}") || self.rest().is_empty() { Ok(()) } else { self.unexpected() }
    }

    fn using(&mut self, is_use: bool, line: u32, out: &mut Vec<Stmt>) -> Parsed<()> {
        self.skip();
        if self.peek().is_some_and(|first| first.is_ascii_digit()) || self.rest().starts_with('v') && self.peek_at(1).is_some_and(|digit| digit.is_ascii_digit()) {
            let length = self.rest().find(';').unwrap_or(self.rest().len());
            self.at += length;
            self.is_strict |= is_use;
            return self.need_mark(";");
        }
        let Some(module) = self.word() else { return self.unexpected() };
        match module.as_str() {
            "constant" => return self.constants(line, out),
            "parent" | "base" => {
                let parents = self.expression()?;
                let list = Expr::List(match parents {
                    Expr::List(items) => items,
                    one => vec![one],
                });
                let place = self.place(Sigil::Array, "ISA")?;
                let target = Expr::Variable(Sigil::Array, place);
                out.push(Stmt { line, kind: StmtKind::Expr(Expr::Function("add parents", vec![target, list], line)) });
                return self.need_mark(";");
            }
            _ => {}
        }
        let names = if self.at_mark(";") { Vec::new() } else { self.given_words()? };
        self.need_mark(";")?;
        match module.as_str() {
            "strict" => {
                if names.is_empty() || names.iter().any(|name| name == "vars") {
                    self.is_strict = is_use;
                }
                Ok(())
            }
            "warnings" | "utf8" | "feature" | "integer" | "vars" | "experimental" | "diagnostics" | "bytes" | "locale" => {
                if module == "vars" {
                    for name in &names {
                        let sigil = match name.chars().next() {
                            Some('$') => Sigil::Scalar,
                            Some('@') => Sigil::Array,
                            Some('%') => Sigil::Hash,
                            _ => continue,
                        };
                        let name = name.get(1..).unwrap_or_default().to_owned();
                        let full = self.full_name(&name, false);
                        let place = self.global(sigil, &full);
                        self.bind(sigil, name, Binding::Global(place));
                    }
                }
                if module == "integer" {
                    return self.fail("\"use integer\" is not supported");
                }
                Ok(())
            }
            "List::Util" | "Scalar::Util" | "POSIX" => {
                for name in names {
                    let full = format!("{module}::{name}");
                    let known = FUNCTIONS.iter().map(|(name, _)| *name).chain(EACH_FUNCTIONS).find(|known| *known == full);
                    let Some(known) = known else {
                        return self.fail(format!("\"{name}\" is not exported by the {module} module"));
                    };
                    self.imports.insert(name, known);
                }
                if module == "POSIX" && self.imports.is_empty() {
                    for (known, _) in FUNCTIONS {
                        if let Some(name) = known.strip_prefix("POSIX::") {
                            self.imports.insert(name.to_owned(), known);
                        }
                    }
                }
                Ok(())
            }
            _ => self.fail(format!("Unable to load {} into plperl", module.replace("::", "/") + ".pm")),
        }
    }

    /// The words of a module's import list.
    fn given_words(&mut self) -> Parsed<Vec<String>> {
        fn collect(expr: Expr, out: &mut Vec<String>) {
            match expr {
                Expr::List(items) => items.into_iter().for_each(|item| collect(item, out)),
                Expr::Text(text) => out.push(text.to_string()),
                _ => {}
            }
        }
        let mut names = Vec::new();
        collect(self.expression()?, &mut names);
        Ok(names)
    }

    fn constants(&mut self, line: u32, out: &mut Vec<Stmt>) -> Parsed<()> {
        let pairs = if self.take_mark("{") {
            let items = self.items("}")?;
            let mut pairs = Vec::new();
            let mut items = items.into_iter();
            while let Some(Expr::Text(name)) = items.next() {
                pairs.push((name, items.next().into_iter().collect::<Vec<_>>()));
            }
            pairs
        } else {
            let mut items = match self.expression()? {
                Expr::List(items) => items.into_iter(),
                one => vec![one].into_iter(),
            };
            let Some(Expr::Text(name)) = items.next() else { return self.unexpected() };
            vec![(name, items.collect())]
        };
        for (name, values) in pairs {
            let full = self.full_name(&name, false);
            let sigil = if values.len() == 1 { Sigil::Scalar } else { Sigil::Array };
            let place = self.global(sigil, &format!("constant {full}"));
            self.constants.insert(full, (sigil, place));
            let target = Expr::Variable(sigil, Place::Global(place));
            let value = if sigil == Sigil::Scalar { values.into_iter().next().unwrap_or(Expr::Undef) } else { Expr::List(values) };
            out.push(Stmt { line, kind: StmtKind::Expr(Expr::Assign(boxed(target), boxed(value), line)) });
        }
        self.need_mark(";")
    }
}

impl Parser {
    /// The lowest level: `or`, `xor`, `and`, `not`.
    fn expression(&mut self) -> Parsed<Expr> {
        self.enter()?;
        let mut left = self.low_and()?;
        let mut length = 0;
        loop {
            if self.take_word("or") {
                left = Expr::Logic(Logic::Or, boxed(left), boxed(self.low_and()?));
            } else if self.take_word("xor") {
                left = Expr::Exclusive(boxed(left), boxed(self.low_and()?));
            } else {
                self.leave();
                return Ok(left);
            }
            self.check_chain(&mut length)?;
        }
    }

    fn check_chain(&mut self, length: &mut usize) -> Parsed<()> {
        *length += 1;
        if *length > MOST_CHAIN {
            return self.fail("an expression has too many operators in a row");
        }
        Ok(())
    }

    fn low_and(&mut self) -> Parsed<Expr> {
        let mut left = self.low_not()?;
        let mut length = 0;
        while self.take_word("and") {
            left = Expr::Logic(Logic::And, boxed(left), boxed(self.low_not()?));
            self.check_chain(&mut length)?;
        }
        Ok(left)
    }

    fn low_not(&mut self) -> Parsed<Expr> {
        if self.take_word("not") {
            self.enter()?;
            let value = self.low_not()?;
            self.leave();
            return Ok(Expr::Not(boxed(value)));
        }
        self.comma_list()
    }

    fn comma_list(&mut self) -> Parsed<Expr> {
        let first = self.assign()?;
        if !self.at_comma() {
            return Ok(first);
        }
        let mut items = vec![first];
        while self.take_comma() {
            if self.ends_list() {
                break;
            }
            items.push(self.assign()?);
        }
        Ok(Expr::List(items))
    }

    fn at_comma(&mut self) -> bool {
        self.at_mark(",") || self.at_mark("=>")
    }

    fn take_comma(&mut self) -> bool {
        let is_here = self.take_mark(",") || self.take_mark("=>");
        while is_here && self.take_mark(",") {}
        is_here
    }

    /// Whether no value starts here.
    fn ends_list(&mut self) -> bool {
        self.skip();
        match self.peek() {
            None | Some(';' | ')' | ']' | '}' | ':' | '?' | ',' | '=' | '|' | '^' | '*' | '.') => {
                !(self.peek() == Some('.') && self.peek_at(1).is_some_and(|digit| digit.is_ascii_digit()))
            }
            Some(letter) if is_word_start(letter) => {
                let word = self.word_here();
                WORD_OPERATORS.contains(&word) && word != "not" && !self.is_before_arrow(word.len())
            }
            _ => false,
        }
    }

    fn assign(&mut self) -> Parsed<Expr> {
        self.enter()?;
        let expr = self.assignment()?;
        self.leave();
        Ok(expr)
    }

    fn assignment(&mut self) -> Parsed<Expr> {
        const UPDATES: [(&str, Operator); 12] = [
            ("**=", Operator::Power),
            ("<<=", Operator::ShiftLeft),
            (">>=", Operator::ShiftRight),
            ("+=", Operator::Add),
            ("-=", Operator::Subtract),
            ("*=", Operator::Multiply),
            ("/=", Operator::Divide),
            ("%=", Operator::Remainder),
            (".=", Operator::Concatenate),
            ("&=", Operator::BitAnd),
            ("|=", Operator::BitOr),
            ("^=", Operator::BitXor),
        ];
        const LOGIC_UPDATES: [(&str, Logic); 3] = [("&&=", Logic::And), ("||=", Logic::Or), ("//=", Logic::Defined)];
        let target = self.ternary()?;
        self.skip();
        let line = self.line();
        let is_plain = self.rest().starts_with('=') && !self.rest().starts_with("==") && !self.rest().starts_with("=~") && !self.rest().starts_with("=>");
        if is_plain {
            self.need_target(&target)?;
            self.at += 1;
            return Ok(Expr::Assign(boxed(target), boxed(self.assign()?), line));
        }
        for (mark, logic) in LOGIC_UPDATES {
            if self.rest().starts_with(mark) {
                self.need_target(&target)?;
                self.at += mark.len();
                return Ok(Expr::UpdateLogic(logic, boxed(target), boxed(self.assign()?)));
            }
        }
        if self.word_here() == "x" && self.peek_at(1) == Some('=') && !matches!(self.peek_at(2), Some('=' | '~' | '>')) {
            self.need_target(&target)?;
            self.at += 2;
            return Ok(Expr::Update(Operator::Repeat, boxed(target), boxed(self.assign()?), line));
        }
        for (mark, operator) in UPDATES {
            if self.rest().starts_with(mark) {
                self.need_target(&target)?;
                self.at += mark.len();
                return Ok(Expr::Update(operator, boxed(target), boxed(self.assign()?), line));
            }
        }
        Ok(target)
    }

    fn need_target(&mut self, target: &Expr) -> Parsed<()> {
        if assignable(target) { Ok(()) } else { self.fail("Can't modify this expression in an assignment") }
    }

    fn ternary(&mut self) -> Parsed<Expr> {
        let test = self.range()?;
        if !self.take_mark("?") {
            return Ok(test);
        }
        let yes = self.assign()?;
        self.need_mark(":")?;
        let no = self.assign()?;
        Ok(Expr::Choice(Box::new((test, yes, no))))
    }

    fn range(&mut self) -> Parsed<Expr> {
        let from = self.high_or()?;
        if self.at_mark("..") {
            self.at += if self.rest().starts_with("...") { 3 } else { 2 };
            let to = self.high_or()?;
            return Ok(Expr::Range(boxed(from), boxed(to)));
        }
        Ok(from)
    }

    fn high_or(&mut self) -> Parsed<Expr> {
        let mut left = self.high_and()?;
        let mut length = 0;
        loop {
            self.skip();
            let rest = self.rest();
            let logic = if rest.starts_with("||") && !rest.starts_with("||=") {
                Logic::Or
            } else if rest.starts_with("//") && !rest.starts_with("//=") {
                Logic::Defined
            } else {
                return Ok(left);
            };
            self.at += 2;
            left = Expr::Logic(logic, boxed(left), boxed(self.high_and()?));
            self.check_chain(&mut length)?;
        }
    }

    fn high_and(&mut self) -> Parsed<Expr> {
        let mut left = self.binary(0)?;
        let mut length = 0;
        while self.at_mark("&&") && !self.rest().starts_with("&&=") {
            self.at += 2;
            left = Expr::Logic(Logic::And, boxed(left), boxed(self.binary(0)?));
            self.check_chain(&mut length)?;
        }
        Ok(left)
    }

    /// The operator of `level` here and its length: `| ^`, `&`, equality, comparison, shifts,
    /// sums, products.
    fn operator(&mut self, level: usize) -> Option<(Operator, usize)> {
        const MARKS: [&[(&str, Operator)]; 7] = [
            &[("|", Operator::BitOr), ("^", Operator::BitXor)],
            &[("&", Operator::BitAnd)],
            &[("<=>", Operator::Compare), ("==", Operator::Equal), ("!=", Operator::NotEqual)],
            &[("<=", Operator::LessOrEqual), (">=", Operator::GreaterOrEqual), ("<", Operator::Less), (">", Operator::Greater)],
            &[("<<", Operator::ShiftLeft), (">>", Operator::ShiftRight)],
            &[("+", Operator::Add), ("-", Operator::Subtract), (".", Operator::Concatenate)],
            &[("*", Operator::Multiply), ("/", Operator::Divide), ("%", Operator::Remainder)],
        ];
        const WORDS: [(usize, &str, Operator); 8] = [
            (2, "eq", Operator::TextEqual),
            (2, "ne", Operator::TextNotEqual),
            (2, "cmp", Operator::TextCompare),
            (3, "lt", Operator::TextLess),
            (3, "gt", Operator::TextGreater),
            (3, "le", Operator::TextLessOrEqual),
            (3, "ge", Operator::TextGreaterOrEqual),
            (6, "x", Operator::Repeat),
        ];
        self.skip();
        let rest = self.rest();
        if rest.starts_with(is_word_start) {
            let word = self.word_here();
            if let Some((_, _, operator)) = WORDS.iter().find(|(at, known, _)| *at == level && *known == word) {
                let is_update = *operator == Operator::Repeat && rest.starts_with("x=") && !rest.starts_with("x==");
                return (!is_update && !self.is_before_arrow(word.len())).then_some((*operator, word.len()));
            }
            let is_joined_repeat = level == 6 && word.starts_with('x') && word.len() > 1 && word.bytes().skip(1).all(|digit| digit.is_ascii_digit());
            return is_joined_repeat.then_some((Operator::Repeat, 1));
        }
        const LONGER: [&str; 20] = [
            "||", "|=", "^=", "&&", "&=", "<<", ">>", "<=>", "**", "*=", "/=", "%=", "//", "..", ".=", "+=", "-=", "++", "--", "->",
        ];
        let (mark, operator) = MARKS.get(level)?.iter().find(|(mark, _)| rest.starts_with(mark))?;
        let longer = LONGER.iter().any(|longer| longer.len() > mark.len() && longer.starts_with(mark) && rest.starts_with(longer));
        let is_update = matches!(operator, Operator::ShiftLeft | Operator::ShiftRight) && rest.get(2..).is_some_and(|rest| rest.starts_with('='));
        (!longer && !is_update).then_some((*operator, mark.len()))
    }

    fn binary(&mut self, level: usize) -> Parsed<Expr> {
        if level > 6 {
            return self.bind_match();
        }
        let mut left = self.binary(level + 1)?;
        let mut length = 0;
        while let Some((operator, bytes)) = self.operator(level) {
            let line = self.line();
            self.at += bytes;
            let right = self.binary(level + 1)?;
            if operator == Operator::Concatenate {
                left = joined(left, right);
                continue;
            }
            left = Expr::Binary(operator, boxed(left), boxed(right), line);
            self.check_chain(&mut length)?;
        }
        Ok(left)
    }

    fn bind_match(&mut self) -> Parsed<Expr> {
        let mut left = self.unary()?;
        loop {
            let is_negated = if self.take_mark("=~") {
                false
            } else if self.at_mark("!~") {
                self.at += 2;
                true
            } else {
                return Ok(left);
            };
            let right = self.unary()?;
            left = match right {
                Expr::Match { target: None, pattern, is_global, keeps_place, from_place, .. } => {
                    Expr::Match { target: Some(boxed(left)), pattern, is_global, keeps_place, is_negated, from_place }
                }
                Expr::Substitute { target: None, pattern, replacement, is_global, returns } => {
                    let changed = Expr::Substitute { target: Some(boxed(left)), pattern, replacement, is_global, returns };
                    if is_negated { Expr::Not(boxed(changed)) } else { changed }
                }
                Expr::Translate { target: None, with } => Expr::Translate { target: Some(boxed(left)), with },
                value => {
                    let pattern = Matcher::Made(vec![Piece::Scalar(value)], Rc::from(""));
                    Expr::Match { target: Some(boxed(left)), pattern, is_global: false, keeps_place: false, is_negated, from_place: false }
                }
            };
        }
    }

    fn unary(&mut self) -> Parsed<Expr> {
        self.skip();
        let rest = self.rest();
        let step = if rest.starts_with("++") {
            Some(1)
        } else if rest.starts_with("--") {
            Some(-1)
        } else {
            None
        };
        if let Some(by) = step {
            self.at += 2;
            self.enter()?;
            let target = self.unary()?;
            self.leave();
            self.need_target(&target)?;
            return Ok(Expr::Step(by, true, boxed(target)));
        }
        let mark = match self.peek() {
            Some(mark @ ('!' | '~' | '\\' | '-' | '+')) => mark,
            _ => return self.power(),
        };
        if mark == '-' && self.peek_at(1).is_some_and(is_word_start) {
            self.at += 1;
            let word = self.word_here().to_owned();
            let is_name = !FUNCTIONS.iter().any(|(name, _)| *name == word) && !self.known.contains_key(&word) && !self.constants.contains_key(&word);
            if is_name && self.peek_at(word.len()) != Some('(') {
                self.at += word.len();
                return Ok(Expr::Text(Text::from(format!("-{word}"))));
            }
            self.at -= 1;
        }
        self.at += 1;
        self.enter()?;
        let value = self.unary()?;
        self.leave();
        Ok(match mark {
            '!' => Expr::Not(boxed(value)),
            '~' => Expr::Invert(boxed(value)),
            '\\' => Expr::Reference(boxed(value)),
            '-' => match value {
                Expr::Integer(number) if number != 0 => Expr::Integer(number.wrapping_neg()),
                Expr::Number(number) => Expr::Number(-number),
                value => Expr::Negate(boxed(value)),
            },
            _ => value,
        })
    }

    /// `**`, which binds its right side first and more tightly than the minus before it.
    fn power(&mut self) -> Parsed<Expr> {
        let base = self.stepped()?;
        if self.at_mark("**") && !self.rest().starts_with("**=") {
            let line = self.line();
            self.at += 2;
            self.enter()?;
            let exponent = self.unary()?;
            self.leave();
            return Ok(Expr::Binary(Operator::Power, boxed(base), boxed(exponent), line));
        }
        Ok(base)
    }

    fn stepped(&mut self) -> Parsed<Expr> {
        let target = self.postfix()?;
        for (mark, by) in [("++", 1), ("--", -1)] {
            if self.at_mark(mark) {
                self.need_target(&target)?;
                self.at += 2;
                return Ok(Expr::Step(by, false, boxed(target)));
            }
        }
        Ok(target)
    }
}

/// Two joined texts, kept as one flat list however long the chain is.
fn joined(left: Expr, right: Expr) -> Expr {
    fn pieces(expr: Expr) -> Vec<Piece> {
        match expr {
            Expr::Joined(pieces) => pieces,
            Expr::Text(text) => vec![Piece::Text(text)],
            other => vec![Piece::Scalar(other)],
        }
    }
    let mut all = pieces(left);
    all.extend(pieces(right));
    Expr::Joined(all)
}

impl Parser {
    fn postfix(&mut self) -> Parsed<Expr> {
        let mut value = self.term()?;
        let mut length = 0;
        loop {
            self.skip();
            let is_subscript = matches!(value, Expr::Element(..) | Expr::Entry(..) | Expr::CallCode(..) | Expr::CallMethod { .. });
            let may_index = matches!(value, Expr::Element(..) | Expr::Entry(..));
            if self.rest().starts_with("->") {
                self.at += 2;
                value = self.after_arrow(value)?;
            } else if may_index && self.peek() == Some('[') {
                self.at += 1;
                let index = self.expression()?;
                self.need_mark("]")?;
                value = Expr::Element(boxed(Expr::Follow(Sigil::Array, boxed(value))), boxed(index));
            } else if may_index && self.peek() == Some('{') {
                let key = self.subscript()?;
                value = Expr::Entry(boxed(Expr::Follow(Sigil::Hash, boxed(value))), boxed(key));
            } else if is_subscript && self.peek() == Some('(') {
                let line = self.line();
                let arguments = self.arguments()?;
                value = Expr::CallCode(boxed(value), Some(arguments), line);
            } else {
                return Ok(value);
            }
            self.check_chain(&mut length)?;
        }
    }

    fn after_arrow(&mut self, value: Expr) -> Parsed<Expr> {
        self.skip();
        let line = self.line();
        match self.peek() {
            Some('[') => {
                self.at += 1;
                let index = self.expression()?;
                self.need_mark("]")?;
                Ok(Expr::Element(boxed(Expr::Follow(Sigil::Array, boxed(value))), boxed(index)))
            }
            Some('{') => {
                let key = self.subscript()?;
                Ok(Expr::Entry(boxed(Expr::Follow(Sigil::Hash, boxed(value))), boxed(key)))
            }
            Some('(') => {
                let arguments = self.arguments()?;
                Ok(Expr::CallCode(boxed(value), Some(arguments), line))
            }
            Some('@') if self.take_mark("@*") => Ok(Expr::Follow(Sigil::Array, boxed(value))),
            Some('@') if self.take_mark("@[") => {
                let index = self.expression()?;
                self.need_mark("]")?;
                Ok(Expr::Elements(boxed(Expr::Follow(Sigil::Array, boxed(value))), boxed(index)))
            }
            Some('@') if self.rest().starts_with("@{") => {
                self.at += 1;
                let key = self.subscript()?;
                Ok(Expr::Entries(boxed(Expr::Follow(Sigil::Hash, boxed(value))), boxed(key)))
            }
            Some('%') if self.take_mark("%*") => Ok(Expr::Follow(Sigil::Hash, boxed(value))),
            Some('$') if self.take_mark("$*") => Ok(Expr::Follow(Sigil::Scalar, boxed(value))),
            Some('$') if self.take_mark("$#*") => Ok(Expr::LastIndex(boxed(Expr::Follow(Sigil::Array, boxed(value))))),
            Some('$') => {
                self.at += 1;
                let name = self.word().unwrap_or_default();
                let method = self.variable(Sigil::Scalar, &name)?;
                let arguments = if self.peek() == Some('(') { self.arguments()? } else { Vec::new() };
                Ok(Expr::CallMethod { object: boxed(value), name: Rc::from(""), dynamic: Some(boxed(method)), above: None, arguments, line })
            }
            _ => {
                let Some(name) = self.word() else { return self.unexpected() };
                let arguments = if self.peek() == Some('(') { self.arguments()? } else { Vec::new() };
                let (above, name) = match name.strip_prefix("SUPER::") {
                    Some(name) => (Some(Rc::clone(&self.package)), name.to_owned()),
                    None => (None, name),
                };
                Ok(Expr::CallMethod { object: boxed(value), name: Rc::from(name), dynamic: None, above, arguments, line })
            }
        }
    }

    /// `{key}`: a word there is a text.
    fn subscript(&mut self) -> Parsed<Expr> {
        self.need_mark("{")?;
        self.skip();
        let sign = usize::from(self.peek() == Some('-'));
        let word_length = self.text.get(self.at + sign..).map_or(0, |rest| rest.find(|letter| !is_word_part(letter)).unwrap_or(rest.len()));
        let after = self.text.get(self.at + sign + word_length..).unwrap_or_default().trim_start();
        let starts_word = self.peek_at(sign).is_some_and(is_word_start);
        if starts_word && after.starts_with('}') {
            let word = self.text.get(self.at..self.at + sign + word_length).unwrap_or_default().to_owned();
            self.at += word.len();
            self.need_mark("}")?;
            return Ok(Expr::Text(Text::from(word)));
        }
        let key = self.expression()?;
        self.need_mark("}")?;
        Ok(key)
    }

    /// The values up to `end`, which is taken.
    fn items(&mut self, end: &str) -> Parsed<Vec<Expr>> {
        let mut items = Vec::new();
        while !self.take_mark(end) {
            items.push(self.low_item()?);
            if !self.take_comma() {
                self.need_mark(end)?;
                break;
            }
        }
        Ok(items)
    }

    /// One value of a list in brackets, where `or` and `and` may appear too.
    fn low_item(&mut self) -> Parsed<Expr> {
        let mut left = if self.take_word("not") { Expr::Not(boxed(self.assign()?)) } else { self.assign()? };
        let mut length = 0;
        loop {
            let logic = if self.take_word("or") {
                Logic::Or
            } else if self.take_word("and") {
                Logic::And
            } else {
                return Ok(left);
            };
            left = Expr::Logic(logic, boxed(left), boxed(self.assign()?));
            self.check_chain(&mut length)?;
        }
    }

    fn arguments(&mut self) -> Parsed<Vec<Expr>> {
        self.need_mark("(")?;
        self.items(")")
    }

    /// The arguments of a list function, with or without parentheses.
    fn list_arguments(&mut self) -> Parsed<Vec<Expr>> {
        self.skip();
        if self.peek() == Some('(') {
            return self.arguments();
        }
        let mut items = Vec::new();
        while !self.ends_list() {
            items.push(self.assign()?);
            if !self.take_comma() {
                break;
            }
        }
        Ok(items)
    }

    fn term(&mut self) -> Parsed<Expr> {
        self.skip();
        let Some(first) = self.peek() else { return self.unexpected() };
        match first {
            '$' => self.scalar_term(),
            '@' => self.array_term(),
            '%' => self.hash_term(),
            '&' => self.code_term(),
            '(' => {
                self.at += 1;
                let items = self.items(")")?;
                self.skip();
                if self.peek() == Some('[') {
                    self.at += 1;
                    let index = self.expression()?;
                    self.need_mark("]")?;
                    return Ok(Expr::ListSlice(boxed(Expr::List(items)), boxed(index)));
                }
                Ok(Expr::List(items))
            }
            '[' => {
                self.at += 1;
                Ok(Expr::MakeArray(self.items("]")?))
            }
            '{' => {
                self.at += 1;
                Ok(Expr::MakeHash(self.items("}")?))
            }
            '"' => {
                let raw = self.delimited()?;
                self.interpolated(raw)
            }
            '\'' => Ok(Expr::Text(Text::from(unquoted(&self.delimited()?, '\'')))),
            '`' => self.fail("'quoted execution (``, qx)' trapped by operation mask"),
            '/' => self.matching(false),
            '<' if self.rest().starts_with("<<") => self.heredoc(),
            '<' => self.fail("'<HANDLE>' trapped by operation mask"),
            '.' if self.peek_at(1).is_some_and(|digit| digit.is_ascii_digit()) => self.number(),
            digit if digit.is_ascii_digit() => self.number(),
            letter if is_word_start(letter) => self.word_term(),
            _ => self.unexpected(),
        }
    }

    fn number(&mut self) -> Parsed<Expr> {
        let rest = self.rest().to_owned();
        let lower = rest.to_ascii_lowercase();
        let radix = if lower.starts_with("0x") {
            Some((16, 2))
        } else if lower.starts_with("0b") {
            Some((2, 2))
        } else if lower.starts_with("0o") {
            Some((8, 2))
        } else if lower.starts_with('0') && lower.get(1..).is_some_and(|rest| rest.starts_with(|digit: char| digit.is_ascii_digit())) {
            Some((8, 1))
        } else {
            None
        };
        if let Some((radix, prefix)) = radix {
            let digits = rest.get(prefix..).unwrap_or_default();
            let length = digits.find(|digit: char| !(digit.is_digit(radix) || digit == '_')).unwrap_or(digits.len());
            let text = digits.get(..length).unwrap_or_default().replace('_', "");
            self.at += prefix + length;
            let Ok(number) = u64::from_str_radix(&text, radix) else { return self.fail("Illegal number") };
            return Ok(i64::try_from(number).map_or(Expr::Number(number as f64), Expr::Integer));
        }
        let bytes = rest.as_bytes();
        let digits_from = |from: usize| bytes.iter().skip(from).take_while(|byte| byte.is_ascii_digit() || **byte == b'_').count();
        let mut end = digits_from(0);
        let mut is_integer = true;
        if bytes.get(end) == Some(&b'.') && bytes.get(end + 1) != Some(&b'.') {
            end += 1 + digits_from(end + 1);
            is_integer = false;
        }
        if matches!(bytes.get(end), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
            let exponent = digits_from(end + 1 + sign);
            if exponent > 0 {
                end += 1 + sign + exponent;
                is_integer = false;
            }
        }
        let text = rest.get(..end).unwrap_or_default().replace('_', "");
        self.at += end;
        match text.parse::<i64>() {
            Ok(number) if is_integer => Ok(Expr::Integer(number)),
            _ => match text.parse::<f64>() {
                Ok(number) => Ok(Expr::Number(number)),
                Err(_) => self.fail("Illegal number"),
            },
        }
    }

    /// The name after a sigil: a word, digits or a mark such as `@` in `$@`.
    fn sigil_name(&mut self) -> Option<String> {
        if self.rest().starts_with("::") {
            self.at += 2;
        }
        let word = self.word_here();
        let length = if !word.is_empty() {
            word.len()
        } else {
            let digits = self.rest().bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 {
                digits
            } else {
                usize::from(self.peek().is_some_and(|mark| matches!(mark, '&' | '`' | '\'' | '+' | '@' | '!' | '/' | ',' | '.' | ';' | '0' | '"' | '\\')))
            }
        };
        let name = self.rest().get(..length)?.to_owned();
        self.at += length;
        (!name.is_empty()).then_some(name)
    }

    /// What follows a sigil when it is no name: `{…}` or another variable that holds a reference.
    fn followed(&mut self) -> Parsed<Result<String, Expr>> {
        match self.peek() {
            Some('{') => {
                let rest = self.rest().get(1..).unwrap_or_default();
                let inside = rest.trim_start();
                let inside = inside.strip_prefix('^').unwrap_or(inside);
                let length = inside.find(|letter: char| !(is_word_part(letter) || letter == ':')).unwrap_or(inside.len());
                let is_name = length > 0 && inside.get(length..).unwrap_or_default().trim_start().starts_with('}');
                if is_name {
                    let name = inside.get(..length).unwrap_or_default().to_owned();
                    self.at += self.rest().find('}').unwrap_or(0) + 1;
                    return Ok(Ok(name));
                }
                let mut block = self.inner_block()?;
                let is_single = block.statements.len() == 1 && !block.has_local;
                if is_single && matches!(block.statements.first(), Some(Stmt { kind: StmtKind::Expr(_), .. })) {
                    if let Some(Stmt { kind: StmtKind::Expr(expr), .. }) = block.statements.pop() {
                        return Ok(Err(expr));
                    }
                }
                Ok(Err(Expr::Do(Rc::new(block))))
            }
            Some('$') => {
                self.enter()?;
                self.at += 1;
                let value = match self.followed()? {
                    Ok(name) => self.special_or(&name)?,
                    Err(inner) => Expr::Follow(Sigil::Scalar, boxed(inner)),
                };
                self.leave();
                Ok(Err(value))
            }
            _ => match self.sigil_name() {
                Some(name) => Ok(Ok(name)),
                None => self.unexpected(),
            },
        }
    }

    fn special_or(&mut self, name: &str) -> Parsed<Expr> {
        if let Ok(group) = name.parse::<usize>() {
            return Ok(if group == 0 { Expr::Text(Text::from("plperl")) } else { Expr::Captured(group) });
        }
        match name {
            "&" => Ok(Expr::Captured(0)),
            "`" => Ok(Expr::Around(false)),
            "'" => Ok(Expr::Around(true)),
            _ => self.variable(Sigil::Scalar, name),
        }
    }

    fn scalar_term(&mut self) -> Parsed<Expr> {
        self.at += 1;
        if self.peek() == Some('#') && self.peek_at(1).is_some_and(|next| next == '{' || next == '$' || is_word_start(next)) {
            self.at += 1;
            let array = match self.followed()? {
                Ok(name) => self.variable(Sigil::Array, &name)?,
                Err(value) => Expr::Follow(Sigil::Array, boxed(value)),
            };
            return Ok(Expr::LastIndex(boxed(array)));
        }
        let named = self.followed()?;
        let next = self.peek();
        match named {
            Ok(name) => match next {
                Some('[') => {
                    let array = self.variable(Sigil::Array, &name)?;
                    self.at += 1;
                    let index = self.expression()?;
                    self.need_mark("]")?;
                    Ok(Expr::Element(boxed(array), boxed(index)))
                }
                Some('{') if name == "+" => Ok(Expr::CapturedName(boxed(self.subscript()?))),
                Some('{') => {
                    let hash = self.variable(Sigil::Hash, &name)?;
                    Ok(Expr::Entry(boxed(hash), boxed(self.subscript()?)))
                }
                _ => self.special_or(&name),
            },
            Err(value) => match next {
                Some('[') => {
                    self.at += 1;
                    let index = self.expression()?;
                    self.need_mark("]")?;
                    Ok(Expr::Element(boxed(Expr::Follow(Sigil::Array, boxed(value))), boxed(index)))
                }
                Some('{') => Ok(Expr::Entry(boxed(Expr::Follow(Sigil::Hash, boxed(value))), boxed(self.subscript()?))),
                _ => Ok(Expr::Follow(Sigil::Scalar, boxed(value))),
            },
        }
    }

    fn array_term(&mut self) -> Parsed<Expr> {
        self.at += 1;
        let named = self.followed()?;
        let next = self.peek();
        let mut container = |parser: &mut Self, sigil: Sigil| match &named {
            Ok(name) => parser.variable(sigil, name),
            Err(value) => Ok(Expr::Follow(sigil, boxed(value.clone()))),
        };
        match next {
            Some('[') => {
                let array = container(self, Sigil::Array)?;
                self.at += 1;
                let index = Expr::List(self.items("]")?);
                Ok(Expr::Elements(boxed(array), boxed(index)))
            }
            Some('{') => {
                let hash = container(self, Sigil::Hash)?;
                Ok(Expr::Entries(boxed(hash), boxed(self.subscript()?)))
            }
            _ => container(self, Sigil::Array),
        }
    }

    fn hash_term(&mut self) -> Parsed<Expr> {
        self.at += 1;
        let named = self.followed()?;
        let next = self.peek();
        let mut container = |parser: &mut Self, sigil: Sigil| match &named {
            Ok(name) => parser.variable(sigil, name),
            Err(value) => Ok(Expr::Follow(sigil, boxed(value.clone()))),
        };
        match next {
            Some('[') => {
                let array = container(self, Sigil::Array)?;
                self.at += 1;
                let index = Expr::List(self.items("]")?);
                Ok(Expr::Pairs(boxed(array), boxed(index), true))
            }
            Some('{') => {
                let hash = container(self, Sigil::Hash)?;
                Ok(Expr::Pairs(boxed(hash), boxed(self.subscript()?), false))
            }
            _ => container(self, Sigil::Hash),
        }
    }

    fn code_term(&mut self) -> Parsed<Expr> {
        self.at += 1;
        let line = self.line();
        let word = self.word_here().to_owned();
        if !word.is_empty() {
            self.at += word.len();
            let name: Rc<str> = Rc::from(self.full_name(&word, false));
            let arguments = if self.at_mark("(") { Some(self.arguments()?) } else { None };
            return Ok(Expr::CallNamed(name, arguments, line));
        }
        let code = match self.followed()? {
            Ok(name) => self.variable(Sigil::Scalar, &name)?,
            Err(value) => value,
        };
        let arguments = if self.at_mark("(") { Some(self.arguments()?) } else { None };
        Ok(Expr::CallCode(boxed(code), arguments, line))
    }

    fn declared(&mut self, is_state: bool) -> Parsed<Expr> {
        let has_parentheses = self.take_mark("(");
        let mut variables = Vec::new();
        loop {
            self.skip();
            let sigil = match self.peek() {
                Some('$') => Sigil::Scalar,
                Some('@') => Sigil::Array,
                Some('%') => Sigil::Hash,
                Some(')') if has_parentheses => break,
                _ if has_parentheses && self.take_word("undef") => {
                    variables.push(None);
                    if !self.take_comma() {
                        break;
                    }
                    continue;
                }
                _ => return self.unexpected(),
            };
            self.at += 1;
            let Some(name) = self.word() else { return self.unexpected() };
            if name.contains("::") {
                return self.fail(format!("\"my\" variable {name} can't be in a package"));
            }
            let place = self.frame().add(sigil);
            self.pending.push((sigil, name, place));
            variables.push(Some((sigil, place)));
            if !has_parentheses || !self.take_comma() {
                break;
            }
        }
        if has_parentheses {
            self.need_mark(")")?;
        }
        if is_state {
            return self.fail("\"state\" variables are not supported: keep the value in %_SHARED or in a variable of a block around the subroutine");
        }
        Ok(Expr::My(variables, has_parentheses))
    }

    fn package_variables(&mut self) -> Parsed<Expr> {
        let has_parentheses = self.take_mark("(");
        let mut variables = Vec::new();
        loop {
            self.skip();
            let sigil = match self.peek() {
                Some('$') => Sigil::Scalar,
                Some('@') => Sigil::Array,
                Some('%') => Sigil::Hash,
                Some(')') if has_parentheses => break,
                _ => return self.unexpected(),
            };
            self.at += 1;
            let Some(name) = self.word() else { return self.unexpected() };
            let is_shared = matches!(name.as_str(), "_TD" | "_SHARED");
            let full = self.full_name(&name, is_shared);
            let place = self.global(sigil, &full);
            self.bind(sigil, name, Binding::Global(place));
            variables.push(Expr::Variable(sigil, Place::Global(place)));
            if !has_parentheses || !self.take_comma() {
                break;
            }
        }
        if has_parentheses {
            self.need_mark(")")?;
            return Ok(Expr::List(variables));
        }
        match variables.pop() {
            Some(variable) => Ok(variable),
            None => self.unexpected(),
        }
    }

    fn word_term(&mut self) -> Parsed<Expr> {
        let line = self.line();
        let word = self.word_here().to_owned();
        if self.is_before_arrow(word.len()) && !word.contains("::") {
            self.at += word.len();
            return Ok(Expr::Text(Text::from(word)));
        }
        let after = self.peek_at(word.len());
        let is_quote = matches!(word.as_str(), "q" | "qq" | "qw" | "m" | "s" | "y" | "tr" | "qr") && !matches!(after, None | Some(',' | ';' | ')'));
        if is_quote {
            self.at += word.len();
            return self.quote_term(&word);
        }
        self.at += word.len();
        match word.as_str() {
            "my" => return self.declared(false),
            "state" => return self.declared(true),
            "our" => return self.package_variables(),
            "local" => {
                self.has_local = true;
                let target = self.term_with_subscripts()?;
                self.need_target(&target)?;
                return Ok(Expr::Local(boxed(target)));
            }
            "sub" => {
                let sub = self.sub("ANON")?;
                return Ok(Expr::MakeSub(sub));
            }
            "do" => {
                self.skip();
                if self.peek() != Some('{') {
                    return self.fail("'do \"file\"' trapped by operation mask");
                }
                return Ok(Expr::Do(Rc::new(self.inner_block()?)));
            }
            "eval" => {
                self.skip();
                if self.peek() != Some('{') {
                    return self.fail("'eval \"string\"' trapped by operation mask");
                }
                return Ok(Expr::Eval(Rc::new(self.inner_block()?)));
            }
            "return" => {
                let value = if self.ends_list() { None } else { Some(boxed(self.comma_list()?)) };
                return Ok(Expr::Return(value));
            }
            "next" | "last" | "redo" => {
                self.skip();
                let label = self.word_here();
                let label = (!label.is_empty() && !WORD_OPERATORS.contains(&label)).then(|| Rc::from(label));
                if let Some(label) = &label {
                    let label: &Rc<str> = label;
                    self.at += label.len();
                }
                let leave = match word.as_str() {
                    "next" => Leave::Next,
                    "last" => Leave::Last,
                    _ => Leave::Redo,
                };
                return Ok(Expr::Leave(leave, label));
            }
            "goto" => return self.fail("\"goto\" is not supported"),
            "wantarray" => {
                if self.take_mark("(") {
                    self.need_mark(")")?;
                }
                return Ok(Expr::WantArray);
            }
            "__PACKAGE__" => return Ok(Expr::Text(Text::from(&*self.package))),
            "__LINE__" => return Ok(Expr::Integer(i64::from(line))),
            "__FILE__" => return Ok(Expr::Text(Text::from("plperl"))),
            "new" => {
                self.skip();
                let class = self.word_here().to_owned();
                if class.starts_with(char::is_uppercase) {
                    self.at += class.len();
                    let arguments = if self.at_mark("(") { self.arguments()? } else { Vec::new() };
                    let object = boxed(Expr::Text(Text::from(class)));
                    return Ok(Expr::CallMethod { object, name: Rc::from("new"), dynamic: None, above: None, arguments, line });
                }
            }
            _ => {}
        }
        let full = self.full_name(&word, false);
        if let Some((sigil, place)) = self.constants.get(&full).copied() {
            if self.take_mark("(") {
                self.need_mark(")")?;
            }
            return Ok(Expr::Variable(sigil, Place::Global(place)));
        }
        if let Some(takes_block) = self.known.get(&full).copied() {
            self.skip();
            if self.rest().starts_with("->") && word.contains("::") {
                return Ok(Expr::Text(Text::from(word)));
            }
            let mut arguments = Vec::new();
            if takes_block && self.peek() == Some('{') {
                arguments.push(Expr::MakeSub(self.sub("ANON")?));
                self.take_comma();
            }
            arguments.extend(self.list_arguments()?);
            return Ok(Expr::CallNamed(Rc::from(full), Some(arguments), line));
        }
        let imported = self.imports.get(&word).copied();
        let name = imported.unwrap_or(&word);
        if let Some(name) = EACH_FUNCTIONS.iter().find(|known| **known == name) {
            return self.each(name, line);
        }
        if let Some((name, takes)) = FUNCTIONS.iter().find(|(known, _)| *known == name) {
            return self.function(name, *takes, line);
        }
        if REFUSED.contains(&word.as_str()) {
            return self.fail(format!("'{word}' trapped by operation mask"));
        }
        if LEVELS.contains(&word.as_str()) {
            return Ok(Expr::Text(Text::from(word)));
        }
        self.skip();
        if self.peek() == Some('(') {
            let arguments = self.arguments()?;
            return Ok(Expr::CallNamed(Rc::from(full), Some(arguments), line));
        }
        if self.rest().starts_with("->") || word.contains("::") || !self.is_strict {
            return Ok(Expr::Text(Text::from(word)));
        }
        self.fail(format!("Bareword \"{word}\" not allowed while \"strict subs\" in use"))
    }

    /// A variable with its subscripts, for `local`.
    fn term_with_subscripts(&mut self) -> Parsed<Expr> {
        self.postfix()
    }

    fn function(&mut self, name: &'static str, takes: Takes, line: u32) -> Parsed<Expr> {
        self.skip();
        let mut arguments = match takes {
            Takes::Nothing => {
                if self.take_mark("(") {
                    self.need_mark(")")?;
                }
                Vec::new()
            }
            Takes::List => {
                if matches!(name, "print" | "printf" | "say") {
                    for handle in ["STDERR", "STDOUT"] {
                        self.take_word(handle);
                    }
                }
                self.list_arguments()?
            }
            Takes::OneOrTopic | Takes::OneOrNone => {
                if self.peek() == Some('(') {
                    self.arguments()?
                } else if self.starts_operand() {
                    vec![self.binary(4)?]
                } else {
                    Vec::new()
                }
            }
        };
        if takes == Takes::OneOrTopic && arguments.is_empty() {
            arguments.push(Self::topic());
        }
        match name {
            "shift" | "pop" if arguments.is_empty() => {
                arguments.push(Expr::Variable(Sigil::Array, Place::Global(ARGUMENTS)));
            }
            "undef" if arguments.is_empty() => return Ok(Expr::Undef),
            "bless" if arguments.len() == 1 => arguments.push(Expr::Text(Text::from(&*self.package))),
            "split" => {
                let pattern = match arguments.first_mut() {
                    Some(first) => mem::replace(first, Expr::Undef),
                    None => Expr::Text(Text::from(" ")),
                };
                let pattern = match pattern {
                    Expr::Match { target: None, pattern, .. } => Expr::MakePattern(pattern),
                    other => other,
                };
                match arguments.first_mut() {
                    Some(first) => *first = pattern,
                    None => arguments.push(pattern),
                }
                if arguments.len() == 1 {
                    arguments.push(Self::topic());
                }
            }
            "print" | "say" if arguments.is_empty() => arguments.push(Self::topic()),
            "defined" | "exists" => {
                if let Some(Expr::CallNamed(name, None, _)) = arguments.first() {
                    let is_known = Expr::NamedCode(Rc::clone(name));
                    return Ok(Expr::Function("defined code", vec![is_known], line));
                }
            }
            _ => {}
        }
        let needs = match name {
            "push" | "unshift" | "splice" | "keys" | "values" | "each" | "delete" | "exists" | "scalar" | "join" | "sprintf" | "pack"
            | "bless" => 1,
            "index" | "rindex" | "substr" | "atan2" | "unpack" => 2,
            _ => 0,
        };
        if arguments.len() < needs {
            return self.fail(format!("Not enough arguments for {name}"));
        }
        if matches!(name, "push" | "unshift" | "splice" | "shift" | "pop")
            && !matches!(arguments.first(), Some(Expr::Variable(Sigil::Array, _) | Expr::Follow(Sigil::Array, _) | Expr::My(..)))
        {
            return self.fail(format!("Type of arg 1 to {name} must be array (not a scalar)"));
        }
        Ok(Expr::Function(name, arguments, line))
    }

    /// Whether the value of a function that may go without one starts here.
    fn starts_operand(&mut self) -> bool {
        self.skip();
        let next = self.peek_at(1);
        match self.peek() {
            Some('$' | '@' | '"' | '\'' | '\\' | '[' | '!' | '~') => !self.rest().starts_with("!=") && !self.rest().starts_with("!~"),
            Some('%' | '&') => next.is_some_and(|next| next == '$' || next == '{' || is_word_start(next)),
            Some('-' | '+') => next.is_some_and(|next| !next.is_whitespace() && !matches!(next, '=' | '>' | '-' | '+')),
            Some(digit) if digit.is_ascii_digit() => true,
            Some(letter) if is_word_start(letter) => !self.ends_list(),
            _ => false,
        }
    }

    fn each(&mut self, name: &'static str, line: u32) -> Parsed<Expr> {
        self.skip();
        let has_parentheses = self.take_mark("(");
        self.skip();
        let mut block = None;
        let mut code = None;
        if self.peek() == Some('{') {
            let start = self.at;
            let held = mem::take(&mut self.pending);
            let parsed = self.inner_block();
            let is_hash = match &parsed {
                Ok(_) => self.at_mark(","),
                Err(_) => true,
            };
            self.pending = held;
            if is_hash {
                self.at = start;
                code = Some(boxed(self.assign()?));
                self.need_mark(",")?;
            } else {
                block = Some(Rc::new(parsed?));
                self.take_mark(",");
            }
        } else if name == "sort" {
            let word = self.word_here().to_owned();
            let after = self.text.get(self.at + word.len()..).unwrap_or_default();
            let is_name = !word.is_empty()
                && after.starts_with(char::is_whitespace)
                && after.trim_start().starts_with(['@', '(', 'k', 'v', 'm', 'g'])
                && !FUNCTIONS.iter().any(|(known, _)| *known == word)
                && !EACH_FUNCTIONS.contains(&word.as_str());
            if is_name {
                self.at += word.len();
                code = Some(boxed(Expr::NamedCode(Rc::from(self.full_name(&word, false)))));
            } else if self.peek() == Some('$') {
                let length = self.rest().get(1..).map_or(0, |rest| rest.find(|letter| !is_word_part(letter)).unwrap_or(rest.len()));
                let after = self.text.get(self.at + 1 + length..).unwrap_or_default();
                if length > 0 && after.starts_with(' ') && after.trim_start().starts_with(['@', '(']) {
                    code = Some(boxed(self.scalar_term()?));
                }
            }
        } else {
            code = Some(boxed(self.assign()?));
            if !self.take_comma() {
                return self.unexpected();
            }
        }
        let list = if has_parentheses {
            self.items(")")?
        } else {
            let mut items = Vec::new();
            while !self.ends_list() {
                items.push(self.assign()?);
                if !self.take_comma() {
                    break;
                }
            }
            items
        };
        Ok(Expr::Each { name, block, code, list, line })
    }
}

/// A `'…'` text's value: only the quote and the backslash are escaped in it.
fn unquoted(raw: &str, end: char) -> String {
    let mut text = String::with_capacity(raw.len());
    let mut letters = raw.chars().peekable();
    while let Some(letter) = letters.next() {
        if letter == '\\' {
            if let Some(escaped) = letters.next_if(|next| *next == '\\' || *next == end || closing(*next) == Some(end)) {
                text.push(escaped);
                continue;
            }
        }
        text.push(letter);
    }
    text
}

impl Parser {
    /// The raw text between the delimiter here and the one that ends it.
    fn delimited(&mut self) -> Parsed<String> {
        let Some(open) = self.peek() else { return self.unexpected() };
        self.at += open.len_utf8();
        let close = closing(open);
        let start = self.at;
        let mut depth = 0;
        let mut is_escaped = false;
        let mut end = None;
        for (at, letter) in self.rest().char_indices() {
            if is_escaped {
                is_escaped = false;
            } else if letter == '\\' {
                is_escaped = true;
            } else if letter == close.unwrap_or(open) {
                if depth == 0 {
                    end = Some(at);
                    break;
                }
                depth -= 1;
            } else if close.is_some() && letter == open {
                depth += 1;
            }
        }
        let Some(end) = end else { return self.fail(format!("Can't find string terminator \"{}\" anywhere before the end", close.unwrap_or(open))) };
        let raw = self.text.get(start..start + end).unwrap_or_default().to_owned();
        self.at = start + end + close.unwrap_or(open).len_utf8();
        Ok(raw)
    }

    fn quote_term(&mut self, word: &str) -> Parsed<Expr> {
        if self.peek().is_some_and(char::is_whitespace) {
            self.skip();
        }
        let open = self.peek().unwrap_or('/');
        let end = closing(open).unwrap_or(open);
        match word {
            "q" => Ok(Expr::Text(Text::from(unquoted(&self.delimited()?, end)))),
            "qq" => {
                let raw = self.delimited()?;
                self.interpolated(raw)
            }
            "qw" => {
                let raw = self.delimited()?;
                let words = raw.split_whitespace().map(|word| Expr::Text(Text::from(unquoted(word, end)))).collect();
                if self.at_mark("[") {
                    self.at += 1;
                    let index = self.expression()?;
                    self.need_mark("]")?;
                    return Ok(Expr::ListSlice(boxed(Expr::List(words)), boxed(index)));
                }
                Ok(Expr::List(words))
            }
            "m" => self.matching(false),
            "qr" => self.matching(true),
            "s" => {
                let raw = self.delimited()?;
                let replacement = self.second_part(open)?;
                let flags = self.flags();
                let pattern = self.matcher(raw, open, &flags)?;
                let replacement = if flags.contains('e') {
                    Replacement::Code(boxed(self.inner_expression(replacement)?))
                } else if open == '\'' {
                    Replacement::Text(vec![Piece::Text(Text::from(replacement))])
                } else {
                    Replacement::Text(self.pieces(replacement, false)?)
                };
                Ok(Expr::Substitute { target: None, pattern, replacement, is_global: flags.contains('g'), returns: flags.contains('r') })
            }
            _ => {
                let from = self.delimited()?;
                let to = self.second_part(open)?;
                let flags = self.flags();
                let from = self.letters(&from)?;
                let to = self.letters(&to)?;
                let with = Translation {
                    from,
                    to,
                    complements: flags.contains('c'),
                    deletes: flags.contains('d'),
                    squeezes: flags.contains('s'),
                    returns: flags.contains('r'),
                };
                Ok(Expr::Translate { target: None, with: Rc::new(with) })
            }
        }
    }

    /// The second half of `s///` or `tr///`, which has delimiters of its own after brackets.
    fn second_part(&mut self, open: char) -> Parsed<String> {
        if closing(open).is_some() {
            self.skip();
        } else {
            self.at -= open.len_utf8();
        }
        self.delimited()
    }

    fn flags(&mut self) -> String {
        let length = self.rest().bytes().take_while(u8::is_ascii_lowercase).count();
        let flags = self.rest().get(..length).unwrap_or_default().to_owned();
        self.at += length;
        flags
    }

    /// The letters of one side of `tr///`, with its ranges written out.
    fn letters(&mut self, raw: &str) -> Parsed<Vec<char>> {
        let mut plain = Vec::new();
        let mut rest = raw;
        while let Some(letter) = rest.chars().next() {
            rest = rest.get(letter.len_utf8()..).unwrap_or_default();
            if letter == '\\' {
                let mut text = String::new();
                rest = escape(rest, &mut text);
                plain.extend(text.chars().map(|letter| (letter, true)));
            } else {
                plain.push((letter, false));
            }
        }
        let mut letters = Vec::new();
        let mut at = 0;
        while let Some((letter, _)) = plain.get(at).copied() {
            let range_end = match plain.get(at + 1) {
                Some(('-', false)) => plain.get(at + 2).map(|(end, _)| *end),
                _ => None,
            };
            if let Some(end) = range_end {
                if end < letter {
                    return self.fail(format!("Invalid range \"{letter}-{end}\" in transliteration operator"));
                }
                letters.extend(letter..=end);
                at += 3;
            } else {
                letters.push(letter);
                at += 1;
            }
        }
        Ok(letters)
    }

    fn matching(&mut self, makes_pattern: bool) -> Parsed<Expr> {
        let open = self.peek().unwrap_or('/');
        let mut raw = self.delimited()?;
        let from_place = raw.starts_with("\\G");
        if from_place {
            raw.drain(..2);
        }
        let flags = self.flags();
        let pattern = self.matcher(raw, open, &flags)?;
        if makes_pattern {
            return Ok(Expr::MakePattern(pattern));
        }
        Ok(Expr::Match { target: None, pattern, is_global: flags.contains('g'), keeps_place: flags.contains('c'), is_negated: false, from_place })
    }

    fn matcher(&mut self, raw: String, open: char, flags: &str) -> Parsed<Matcher> {
        let options: String = flags.chars().filter(|flag| matches!(flag, 'i' | 'm' | 's' | 'x' | 'n')).collect();
        let pieces = if open == '\'' { vec![Piece::Text(Text::from(raw))] } else { self.pieces(raw, true)? };
        match pieces.as_slice() {
            [] => Ok(Matcher::Fixed(self.pattern("", &options)?, Rc::from(shown_pattern("", &options)))),
            [Piece::Text(text)] => {
                let shown = shown_pattern(text, &options);
                Ok(Matcher::Fixed(self.pattern(text, &options)?, Rc::from(shown)))
            }
            _ => Ok(Matcher::Made(pieces, Rc::from(options))),
        }
    }

    fn pattern(&mut self, text: &str, options: &str) -> Parsed<Rc<Pattern>> {
        match Pattern::new(text, pattern_options(options)) {
            Ok(pattern) => Ok(Rc::new(pattern)),
            Err(message) => self.fail(format!("{message} in regex; marked by /{text}/")),
        }
    }

    fn heredoc(&mut self) -> Parsed<Expr> {
        self.at += 2;
        let is_indented = self.peek() == Some('~');
        self.at += usize::from(is_indented);
        let quote = self.peek().filter(|quote| matches!(quote, '"' | '\''));
        let tag = if quote.is_some() {
            self.delimited()?
        } else {
            let word = self.word_here().to_owned();
            self.at += word.len();
            word
        };
        if tag.is_empty() && quote.is_none() {
            return self.unexpected();
        }
        let newline = self.rest().find('\n').map(|length| self.at + length);
        let Some(newline) = newline else { return self.fail(format!("Can't find string terminator \"{tag}\" anywhere before the end")) };
        let known = self.bodies.iter().position(|(from, _)| *from == newline);
        let start = known.and_then(|at| self.bodies.get(at)).map_or(newline + 1, |(_, to)| *to);
        let mut lines = Vec::new();
        let mut end = None;
        let mut at = start;
        for line in self.text.get(start..).unwrap_or_default().split_inclusive('\n') {
            at += line.len();
            let bare = line.trim_end_matches(['\n', '\r']);
            if bare == tag || is_indented && bare.trim_start() == tag {
                end = Some(at);
                break;
            }
            lines.push(line.to_owned());
        }
        let Some(end) = end else { return self.fail(format!("Can't find string terminator \"{tag}\" anywhere before the end")) };
        match known.and_then(|at| self.bodies.get_mut(at)) {
            Some(body) => body.1 = end,
            None => self.bodies.push((newline, end)),
        }
        if is_indented {
            let indent = |line: &String| line.len() - line.trim_start_matches([' ', '\t']).len();
            let least = lines.iter().filter(|line| !line.trim().is_empty()).map(indent).min().unwrap_or(0);
            for line in &mut lines {
                *line = line.get(least..).unwrap_or("\n").to_owned();
            }
        }
        let body = lines.concat();
        if quote == Some('\'') { Ok(Expr::Text(Text::from(body))) } else { self.interpolated(body) }
    }

    /// Reads `text` as code of its own, inside this function's variables.
    fn inside<T>(&mut self, text: String, read: impl FnOnce(&mut Self) -> Parsed<T>) -> Parsed<T> {
        self.enter()?;
        let line = self.line();
        let outer_text = mem::replace(&mut self.text, Rc::from(text));
        let outer_at = mem::replace(&mut self.at, 0);
        let outer_bodies = mem::take(&mut self.bodies);
        self.counted_to = 0;
        let result = read(self);
        self.text = outer_text;
        self.at = outer_at;
        self.bodies = outer_bodies;
        self.line = line;
        self.counted_to = outer_at;
        self.leave();
        result
    }

    fn inner_expression(&mut self, text: String) -> Parsed<Expr> {
        self.inside(text, |parser| {
            parser.skip();
            if parser.rest().is_empty() {
                return Ok(Expr::Text(Text::from("")));
            }
            let block = parser.statements(true)?;
            Ok(Expr::Do(Rc::new(block)))
        })
    }

    fn interpolated(&mut self, raw: String) -> Parsed<Expr> {
        if !raw.contains(['$', '@', '\\']) {
            return Ok(Expr::Text(Text::from(raw)));
        }
        let mut pieces = self.pieces(raw, false)?;
        match pieces.as_slice() {
            [] => Ok(Expr::Text(Text::from(""))),
            [Piece::Text(_)] => match pieces.pop() {
                Some(Piece::Text(text)) => Ok(Expr::Text(text)),
                _ => self.unexpected(),
            },
            _ => Ok(Expr::Joined(pieces)),
        }
    }

    /// Splits a text into what is written in it and the variables it names. In a pattern the
    /// escapes stay for the pattern to read.
    fn pieces(&mut self, raw: String, is_pattern: bool) -> Parsed<Vec<Piece>> {
        self.inside(raw, |parser| {
            let mut pieces = Vec::new();
            let mut text = String::new();
            let mut cases: Vec<(char, usize, usize)> = Vec::new();
            while let Some(letter) = parser.peek() {
                let next = parser.peek_at(letter.len_utf8());
                match letter {
                    '\\' => {
                        let after = next.map_or(0, char::len_utf8);
                        match next {
                            Some(case @ ('U' | 'L' | 'Q' | 'E' | 'u' | 'l')) => {
                                parser.at += 2;
                                flush(&mut text, &mut pieces);
                                if case == 'E' {
                                    close_case(&mut cases, &mut pieces, parser.at);
                                } else {
                                    cases.push((case, pieces.len(), parser.at));
                                }
                                continue;
                            }
                            _ if is_pattern => {
                                let escaped = parser.rest().get(..1 + after).unwrap_or_default().to_owned();
                                parser.at += 1 + after;
                                text.push_str(&escaped);
                            }
                            _ => {
                                parser.at += 1;
                                let before = parser.rest().len();
                                let mut value = String::new();
                                let left = escape(parser.rest(), &mut value).len();
                                parser.at += before - left;
                                text.push_str(&value);
                            }
                        }
                    }
                    '$' if starts_variable(next, is_pattern) => {
                        flush(&mut text, &mut pieces);
                        let value = parser.interpolated_scalar(is_pattern)?;
                        pieces.push(Piece::Scalar(value));
                    }
                    '@' if next.is_some_and(|next| next == '{' || next == '$' || is_word_start(next)) => {
                        flush(&mut text, &mut pieces);
                        let value = parser.array_term()?;
                        pieces.push(Piece::List(value));
                    }
                    _ => {
                        parser.at += letter.len_utf8();
                        text.push(letter);
                    }
                }
                let is_single = matches!(cases.last(), Some(('u' | 'l', from, _)) if pieces.len() > *from || !text.is_empty());
                if is_single {
                    flush(&mut text, &mut pieces);
                    close_case(&mut cases, &mut pieces, parser.at);
                }
            }
            flush(&mut text, &mut pieces);
            while !cases.is_empty() {
                close_case(&mut cases, &mut pieces, parser.at);
            }
            Ok(pieces)
        })
    }

    /// `$name` in a text, with the subscripts written right after it.
    fn interpolated_scalar(&mut self, is_pattern: bool) -> Parsed<Expr> {
        let start = self.at;
        let ends_before_bracket = |parser: &Self| {
            let inside = parser.rest().get(1..).unwrap_or_default();
            let end = inside.find(']').unwrap_or(0);
            let index = inside.get(..end).unwrap_or_default();
            let is_index = index.starts_with('$') || !index.is_empty() && index.trim_start_matches('-').bytes().all(|digit| digit.is_ascii_digit());
            !is_index
        };
        self.at += 1;
        let named = if self.peek() == Some('#') && !is_pattern {
            self.at = start;
            return self.scalar_term();
        } else {
            self.followed()?
        };
        let has_bracket = self.peek() == Some('[') && !ends_before_bracket(self);
        let has_brace = self.peek() == Some('{') && !(is_pattern && self.peek_at(1).is_some_and(|digit| digit.is_ascii_digit() || digit == ','));
        let mut value = match named {
            Ok(name) if has_bracket => {
                let array = self.variable(Sigil::Array, &name)?;
                self.at += 1;
                let index = self.expression()?;
                self.need_mark("]")?;
                Expr::Element(boxed(array), boxed(index))
            }
            Ok(name) if has_brace && name == "+" => Expr::CapturedName(boxed(self.subscript()?)),
            Ok(name) if has_brace => {
                let hash = self.variable(Sigil::Hash, &name)?;
                Expr::Entry(boxed(hash), boxed(self.subscript()?))
            }
            Ok(name) => self.special_or(&name)?,
            Err(inner) if has_bracket => {
                self.at += 1;
                let index = self.expression()?;
                self.need_mark("]")?;
                Expr::Element(boxed(Expr::Follow(Sigil::Array, boxed(inner))), boxed(index))
            }
            Err(inner) if has_brace => Expr::Entry(boxed(Expr::Follow(Sigil::Hash, boxed(inner))), boxed(self.subscript()?)),
            Err(inner) => Expr::Follow(Sigil::Scalar, boxed(inner)),
        };
        let mut length = 0;
        loop {
            let may_index = matches!(value, Expr::Element(..) | Expr::Entry(..));
            let after_arrow = usize::from(self.rest().starts_with("->")) * 2;
            if after_arrow == 0 && !may_index {
                return Ok(value);
            }
            match self.peek_at(after_arrow) {
                Some('[') => {
                    self.at += after_arrow;
                    if ends_before_bracket(self) {
                        self.at -= after_arrow;
                        return Ok(value);
                    }
                    self.at += 1;
                    let index = self.expression()?;
                    self.need_mark("]")?;
                    value = Expr::Element(boxed(Expr::Follow(Sigil::Array, boxed(value))), boxed(index));
                }
                Some('{') => {
                    self.at += after_arrow;
                    let key = self.subscript()?;
                    value = Expr::Entry(boxed(Expr::Follow(Sigil::Hash, boxed(value))), boxed(key));
                }
                _ => return Ok(value),
            }
            self.check_chain(&mut length)?;
        }
    }
}

fn starts_variable(next: Option<char>, is_pattern: bool) -> bool {
    match next {
        Some('{' | '$' | '&' | '@') => true,
        Some('#') => !is_pattern,
        Some(':' | '+') => false,
        Some(next) => is_word_start(next) || next.is_ascii_digit(),
        None => false,
    }
}

fn flush(text: &mut String, pieces: &mut Vec<Piece>) {
    if !text.is_empty() {
        pieces.push(Piece::Text(Text::from(mem::take(text))));
    }
}

/// Ends the newest `\U`, `\L`, `\Q`, `\u` or `\l`: what came since then goes through its function.
fn close_case(cases: &mut Vec<(char, usize, usize)>, pieces: &mut Vec<Piece>, _end: usize) {
    let Some((case, from, _)) = cases.pop() else { return };
    let name = match case {
        'U' => "uc",
        'L' => "lc",
        'Q' => "quotemeta",
        'u' => "ucfirst",
        _ => "lcfirst",
    };
    let inside = pieces.split_off(from.min(pieces.len()));
    if !inside.is_empty() {
        pieces.push(Piece::Scalar(Expr::Function(name, vec![Expr::Joined(inside)], 0)));
    }
}

/// Reads the escape after a backslash into `out`; answers the rest.
fn escape<'t>(rest: &'t str, out: &mut String) -> &'t str {
    let Some(letter) = rest.chars().next() else {
        out.push('\\');
        return rest;
    };
    let after = rest.get(letter.len_utf8()..).unwrap_or_default();
    let digits = |text: &str, radix: u32, most: usize| text.chars().take(most).take_while(|digit| digit.is_digit(radix)).count();
    let push_code = |text: &str, radix: u32, out: &mut String| {
        if let Some(letter) = u32::from_str_radix(text, radix).ok().and_then(char::from_u32) {
            out.push(letter);
        }
    };
    match letter {
        'n' => out.push('\n'),
        't' => out.push('\t'),
        'r' => out.push('\r'),
        'a' => out.push('\u{7}'),
        'e' => out.push('\u{1b}'),
        'f' => out.push('\u{c}'),
        'b' => out.push('\u{8}'),
        'x' | 'o' | 'N' if after.starts_with('{') => {
            let end = after.find('}').unwrap_or(after.len());
            let inside = after.get(1..end).unwrap_or_default();
            let inside = inside.strip_prefix("U+").unwrap_or(inside).trim();
            push_code(inside, if letter == 'o' { 8 } else { 16 }, out);
            return after.get(end + 1..).unwrap_or_default();
        }
        'x' => {
            let length = digits(after, 16, 2);
            push_code(if length == 0 { "0" } else { after.get(..length).unwrap_or_default() }, 16, out);
            return after.get(length..).unwrap_or_default();
        }
        '0'..='7' => {
            let length = digits(rest, 8, 3);
            push_code(rest.get(..length).unwrap_or_default(), 8, out);
            return rest.get(length..).unwrap_or_default();
        }
        'c' => {
            if let Some(control) = after.chars().next().filter(char::is_ascii) {
                out.push(char::from((control.to_ascii_uppercase() as u8) ^ 64));
                return after.get(1..).unwrap_or_default();
            }
        }
        other => out.push(other),
    }
    after
}

pub(super) fn pattern_options(flags: &str) -> Options {
    Options {
        ignore_case: flags.contains('i'),
        multiline: flags.contains('m'),
        dot_all: flags.contains('s'),
        extended: flags.contains('x'),
    }
}

/// A pattern as Perl writes one that is used as a text.
pub(super) fn shown_pattern(text: &str, flags: &str) -> String {
    format!("(?^{flags}:{text})")
}
