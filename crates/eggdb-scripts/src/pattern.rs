//! Regular expressions as Python, JavaScript, Perl and Tcl write them, matched by backtracking
//! over a compiled program with its own stack, so a hostile pattern runs out of steps instead
//! of out of stack.

use std::rc::Rc;

const MOST_INSTRUCTIONS: usize = 200_000;
const MOST_REPEATS: u32 = 1_000;
const MOST_NESTING: usize = 200;
const MOST_BRANCHES: usize = 4 << 20;

/// How a pattern matches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Options {
    pub(crate) ignore_case: bool,
    pub(crate) multiline: bool,
    pub(crate) dot_all: bool,
    pub(crate) extended: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum ClassItem {
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
    Property(Property, bool),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Property {
    Letter,
    Upper,
    Lower,
    Number,
    LetterOrNumber,
    Punctuation,
    Blank,
    Control,
    Printable,
    Visible,
    Ascii,
}

impl Property {
    fn named(name: &str) -> Option<Self> {
        Some(match name {
            "L" | "Letter" | "Alphabetic" | "alpha" => Self::Letter,
            "Lu" | "Uppercase" | "upper" => Self::Upper,
            "Ll" | "Lowercase" | "lower" => Self::Lower,
            "N" | "Nd" | "Number" | "digit" => Self::Number,
            "alnum" => Self::LetterOrNumber,
            "P" | "S" | "Punctuation" | "punct" => Self::Punctuation,
            "Zs" | "blank" => Self::Blank,
            "Cc" | "cntrl" => Self::Control,
            "print" => Self::Printable,
            "graph" => Self::Visible,
            "ASCII" | "ascii" => Self::Ascii,
            _ => return None,
        })
    }

    fn has(self, letter: char) -> bool {
        match self {
            Self::Letter => letter.is_alphabetic(),
            Self::Upper => letter.is_uppercase(),
            Self::Lower => letter.is_lowercase(),
            Self::Number => letter.is_numeric(),
            Self::LetterOrNumber => letter.is_alphanumeric(),
            Self::Punctuation => {
                letter.is_ascii_punctuation() || !letter.is_ascii() && !letter.is_alphanumeric() && !letter.is_whitespace() && !letter.is_control()
            }
            Self::Blank => letter == ' ' || letter == '\t',
            Self::Control => letter.is_control(),
            Self::Printable => !letter.is_control(),
            Self::Visible => !letter.is_control() && !letter.is_whitespace(),
            Self::Ascii => letter.is_ascii(),
        }
    }
}

fn is_word(letter: char) -> bool {
    letter.is_alphanumeric() || letter == '_'
}

fn folded(letter: char) -> char {
    let mut lower = letter.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(only), None) => only,
        _ => letter,
    }
}

impl ClassItem {
    fn has(&self, letter: char) -> bool {
        match self {
            Self::Range(low, high) => (*low..=*high).contains(&letter),
            Self::Digit(wanted) => letter.is_ascii_digit() == *wanted,
            Self::Word(wanted) => is_word(letter) == *wanted,
            Self::Space(wanted) => letter.is_whitespace() == *wanted,
            Self::Property(property, wanted) => property.has(letter) == *wanted,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Class {
    items: Vec<ClassItem>,
    negated: bool,
    ignore_case: bool,
}

impl Class {
    fn has(&self, letter: char) -> bool {
        let within = |letter: char| self.items.iter().any(|item| item.has(letter));
        let found = within(letter)
            || self.ignore_case && (within(folded(letter)) || letter.to_uppercase().next().is_some_and(within));
        found != self.negated
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Place {
    LineStart,
    LineEnd,
    TextStart,
    TextEnd,
    LastLineEnd,
    WordEdge,
    InsideWord,
    WordStart,
    WordEnd,
}

#[derive(Debug, Clone, PartialEq)]
enum Node {
    Empty,
    Letter(char, bool),
    Any(bool),
    Class(Rc<Class>),
    Place(Place),
    Group(Box<Node>, Option<usize>),
    Backreference(usize, bool),
    Named(String, bool),
    Sequence(Vec<Node>),
    Choice(Vec<Node>),
    Repeat { node: Box<Node>, least: u32, most: Option<u32>, greedy: bool, atomic: bool },
    Look { node: Box<Node>, ahead: bool, wanted: bool },
    Atomic(Box<Node>),
}

#[derive(Debug, Clone)]
enum Instruction {
    Letter(char, bool),
    Any(bool),
    Class(Rc<Class>),
    Place(Place),
    Save(usize),
    Split(usize, usize),
    Jump(usize),
    Mark(usize),
    Progress(usize, usize),
    Backreference(usize, bool),
    Look { ahead: bool, wanted: bool, end: usize },
    Atomic(usize),
    Match,
}

/// A compiled pattern.
#[derive(Debug, Clone)]
pub(crate) struct Pattern {
    program: Vec<Instruction>,
    marks: usize,
    pub(crate) groups: usize,
    pub(crate) names: Vec<(String, usize)>,
}

/// Where a match and each of its groups starts and ends, in bytes; the whole match first.
pub(crate) type Spans = Vec<Option<(usize, usize)>>;

struct Reader<'p> {
    letters: Vec<char>,
    at: usize,
    groups: usize,
    names: Vec<(String, usize)>,
    options: Options,
    nesting: usize,
    text: &'p str,
}

impl Reader<'_> {
    fn peek(&self) -> Option<char> {
        self.letters.get(self.at).copied()
    }

    fn next(&mut self) -> Option<char> {
        let letter = self.peek()?;
        self.at += 1;
        Some(letter)
    }

    fn take(&mut self, letter: char) -> bool {
        let found = self.peek() == Some(letter);
        self.at += usize::from(found);
        found
    }

    fn looking_at(&self, text: &str) -> bool {
        text.chars().enumerate().all(|(offset, letter)| self.letters.get(self.at + offset) == Some(&letter))
    }

    fn take_text(&mut self, text: &str) -> bool {
        let found = self.looking_at(text);
        if found {
            self.at += text.chars().count();
        }
        found
    }

    fn error<T>(&self, what: &str) -> Result<T, String> {
        Err(format!("{what} at position {} of the pattern \"{}\"", self.at, self.text))
    }

    fn until(&mut self, end: char) -> Result<String, String> {
        let mut name = String::new();
        loop {
            match self.next() {
                Some(letter) if letter == end => return Ok(name),
                Some(letter) => name.push(letter),
                None => return self.error("unterminated name"),
            }
        }
    }

    fn choice(&mut self) -> Result<Node, String> {
        self.nesting += 1;
        if self.nesting > MOST_NESTING {
            return self.error("the pattern nests too deeply");
        }
        let outer = self.options;
        let mut branches = vec![self.sequence()?];
        while self.take('|') {
            branches.push(self.sequence()?);
        }
        self.options = outer;
        self.nesting -= 1;
        Ok(if branches.len() == 1 { branches.remove(0) } else { Node::Choice(branches) })
    }

    fn skip_blank(&mut self) {
        while self.options.extended {
            match self.peek() {
                Some(letter) if letter.is_whitespace() => self.at += 1,
                Some('#') => {
                    while self.next().is_some_and(|letter| letter != '\n') {}
                }
                _ => return,
            }
        }
    }

    fn sequence(&mut self) -> Result<Node, String> {
        let mut nodes = Vec::new();
        loop {
            self.skip_blank();
            match self.peek() {
                None | Some('|' | ')') => break,
                Some(_) => {}
            }
            let node = self.atom()?;
            nodes.push(self.repeated(node)?);
        }
        Ok(match nodes.len() {
            0 => Node::Empty,
            1 => nodes.remove(0),
            _ => Node::Sequence(nodes),
        })
    }

    fn bounds(&mut self) -> Result<Option<(u32, Option<u32>)>, String> {
        let start = self.at;
        self.at += 1;
        let number = |reader: &mut Self| {
            let from = reader.at;
            let mut number = 0u32;
            while let Some(digit) = reader.peek().and_then(|letter| letter.to_digit(10)) {
                number = number.saturating_mul(10).saturating_add(digit);
                reader.at += 1;
            }
            (reader.at > from).then_some(number)
        };
        let least = number(self);
        let most = if self.take(',') { number(self) } else { least };
        let has_comma = self.letters.get(start..self.at).is_some_and(|written| written.contains(&','));
        if !self.take('}') || least.is_none() && most.is_none() {
            self.at = start;
            return Ok(None);
        }
        let least = least.unwrap_or(0);
        if least > MOST_REPEATS || most.is_some_and(|most| most > MOST_REPEATS || most < least) {
            return self.error("a repeat count is out of range");
        }
        Ok(Some((least, if has_comma { most } else { Some(least) })))
    }

    fn repeated(&mut self, mut node: Node) -> Result<Node, String> {
        loop {
            self.skip_blank();
            let (least, most) = match self.peek() {
                Some('*') => (0, None),
                Some('+') => (1, None),
                Some('?') => (0, Some(1)),
                Some('{') => match self.bounds()? {
                    Some(bounds) => {
                        self.at -= 1;
                        bounds
                    }
                    None => return Ok(node),
                },
                _ => return Ok(node),
            };
            self.at += 1;
            if matches!(node, Node::Repeat { .. }) {
                return self.error("multiple repeat");
            }
            let greedy = !self.take('?');
            let atomic = greedy && self.take('+');
            node = Node::Repeat { node: Box::new(node), least, most, greedy, atomic };
        }
    }

    fn atom(&mut self) -> Result<Node, String> {
        let fold = self.options.ignore_case;
        match self.next() {
            Some('.') => Ok(Node::Any(self.options.dot_all)),
            Some('^') => Ok(Node::Place(if self.options.multiline { Place::LineStart } else { Place::TextStart })),
            Some('$') => Ok(Node::Place(if self.options.multiline { Place::LineEnd } else { Place::LastLineEnd })),
            Some('(') => self.group(),
            Some('[') => self.class(),
            Some('\\') => self.escape(),
            Some('*' | '+' | '?') => self.error("nothing to repeat"),
            Some(letter) => Ok(Node::Letter(if fold { folded(letter) } else { letter }, fold)),
            None => Ok(Node::Empty),
        }
    }

    fn capture(&mut self, name: Option<String>) -> Result<Node, String> {
        self.groups += 1;
        let number = self.groups;
        if let Some(name) = name {
            self.names.push((name, number));
        }
        let node = self.choice()?;
        self.close()?;
        Ok(Node::Group(Box::new(node), Some(number)))
    }

    fn close(&mut self) -> Result<(), String> {
        if self.take(')') { Ok(()) } else { self.error("missing )") }
    }

    fn look(&mut self, ahead: bool, wanted: bool) -> Result<Node, String> {
        let node = self.choice()?;
        self.close()?;
        Ok(Node::Look { node: Box::new(node), ahead, wanted })
    }

    fn group(&mut self) -> Result<Node, String> {
        if !self.take('?') {
            return self.capture(None);
        }
        if self.take('#') {
            self.until(')')?;
            return Ok(Node::Empty);
        }
        if self.take_text("P=") {
            let name = self.until(')')?;
            return Ok(Node::Named(name, self.options.ignore_case));
        }
        for (written, ahead, wanted) in [("=", true, true), ("!", true, false), ("<=", false, true), ("<!", false, false)] {
            if self.take_text(written) {
                return self.look(ahead, wanted);
            }
        }
        if self.take_text("P<") || self.take('<') {
            let name = self.until('>')?;
            return self.capture(Some(name));
        }
        if self.take('\'') {
            let name = self.until('\'')?;
            return self.capture(Some(name));
        }
        if self.take('>') {
            let node = self.choice()?;
            self.close()?;
            return Ok(Node::Atomic(Box::new(node)));
        }
        let before = self.options;
        let mut turns_on = true;
        loop {
            match self.next() {
                Some('-') => turns_on = false,
                Some('^') => self.options = Options::default(),
                Some('i') => self.options.ignore_case = turns_on,
                Some('m') => self.options.multiline = turns_on,
                Some('s') => self.options.dot_all = turns_on,
                Some('x') => self.options.extended = turns_on,
                Some('u' | 'a' | 'L' | 'n' | 'p') => {}
                Some(')') => return Ok(Node::Empty),
                Some(':') => {
                    let node = self.choice()?;
                    self.options = before;
                    self.close()?;
                    return Ok(Node::Group(Box::new(node), None));
                }
                _ => return self.error("unknown extension after (?"),
            }
        }
    }

    fn hexadecimal(&mut self, digits: usize) -> Result<char, String> {
        let written = if self.take('{') {
            self.until('}')?
        } else {
            let end = (self.at + digits).min(self.letters.len());
            let written: String = self.letters[self.at..end].iter().take_while(|letter| letter.is_ascii_hexdigit()).collect();
            self.at += written.len();
            written
        };
        match u32::from_str_radix(&written, 16).ok().and_then(char::from_u32) {
            Some(letter) => Ok(letter),
            None => self.error("incomplete escape"),
        }
    }

    /// The character an escape's letter stands for, where it stands for one.
    fn escaped_letter(&mut self, letter: char) -> Result<char, String> {
        Ok(match letter {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            'f' => '\u{c}',
            'v' => '\u{b}',
            'a' => '\u{7}',
            'e' => '\u{1b}',
            '0' => {
                let mut code = 0;
                while let Some(digit) = self.peek().and_then(|digit| digit.to_digit(8)).filter(|_| code < 32) {
                    code = code * 8 + digit;
                    self.at += 1;
                }
                char::from_u32(code).unwrap_or('\0')
            }
            'x' => self.hexadecimal(2)?,
            'u' => self.hexadecimal(4)?,
            'U' => self.hexadecimal(8)?,
            'c' => match self.next() {
                Some(control) => char::from_u32(control.to_ascii_uppercase() as u32 ^ 64).unwrap_or(control),
                None => return self.error("incomplete escape"),
            },
            other => other,
        })
    }

    fn property(&mut self, wanted: bool) -> Result<ClassItem, String> {
        let name = if self.take('{') { self.until('}')? } else { self.next().map(String::from).unwrap_or_default() };
        let (name, wanted) = match name.strip_prefix('^') {
            Some(rest) => (rest.to_owned(), !wanted),
            None => (name, wanted),
        };
        match Property::named(&name) {
            Some(property) => Ok(ClassItem::Property(property, wanted)),
            None => self.error("unknown character property"),
        }
    }

    fn class_escape(&mut self, letter: char) -> Result<Option<ClassItem>, String> {
        Ok(Some(match letter {
            'd' => ClassItem::Digit(true),
            'D' => ClassItem::Digit(false),
            'w' => ClassItem::Word(true),
            'W' => ClassItem::Word(false),
            's' => ClassItem::Space(true),
            'S' => ClassItem::Space(false),
            'h' => ClassItem::Property(Property::Blank, true),
            'p' => self.property(true)?,
            'P' => self.property(false)?,
            _ => return Ok(None),
        }))
    }

    fn escape(&mut self) -> Result<Node, String> {
        let fold = self.options.ignore_case;
        let Some(letter) = self.next() else {
            return self.error("bad escape (end of pattern)");
        };
        if let Some(item) = self.class_escape(letter)? {
            return Ok(Node::Class(Rc::new(Class { items: vec![item], negated: false, ignore_case: false })));
        }
        Ok(match letter {
            'b' | 'y' => Node::Place(Place::WordEdge),
            'B' | 'Y' => Node::Place(Place::InsideWord),
            'm' => Node::Place(Place::WordStart),
            'M' => Node::Place(Place::WordEnd),
            'A' => Node::Place(Place::TextStart),
            'z' => Node::Place(Place::TextEnd),
            'Z' => Node::Place(Place::LastLineEnd),
            'R' => Node::Choice(vec![
                Node::Sequence(vec![Node::Letter('\r', false), Node::Letter('\n', false)]),
                Node::Class(Rc::new(Class { items: vec![ClassItem::Range('\n', '\r')], negated: false, ignore_case: false })),
            ]),
            'Q' => {
                let mut letters = Vec::new();
                while self.at < self.letters.len() && !self.take_text("\\E") {
                    letters.extend(self.next().map(|letter| Node::Letter(if fold { folded(letter) } else { letter }, fold)));
                }
                Node::Sequence(letters)
            }
            'E' => Node::Empty,
            'k' | 'g' if matches!(self.peek(), Some('<' | '{' | '\'')) => {
                let end = match self.next() {
                    Some('<') => '>',
                    Some('{') => '}',
                    _ => '\'',
                };
                let name = self.until(end)?;
                match name.parse::<usize>() {
                    Ok(number) => Node::Backreference(number, fold),
                    Err(_) => Node::Named(name, fold),
                }
            }
            '1'..='9' => {
                let mut number = letter.to_digit(10).unwrap_or(0) as usize;
                while let Some(digit) = self.peek().and_then(|digit| digit.to_digit(10)).filter(|_| number < 100) {
                    number = number * 10 + digit as usize;
                    self.at += 1;
                }
                Node::Backreference(number, fold)
            }
            other => {
                let letter = self.escaped_letter(other)?;
                Node::Letter(if fold { folded(letter) } else { letter }, fold)
            }
        })
    }

    fn class(&mut self) -> Result<Node, String> {
        let negated = self.take('^');
        let mut items = Vec::new();
        let mut is_first = true;
        loop {
            if self.looking_at("[:")
                && let Some(end) = (self.at..self.letters.len().saturating_sub(1)).find(|at| self.letters[*at] == ':' && self.letters[*at + 1] == ']' && *at > self.at + 1)
            {
                let name: String = self.letters[self.at + 2..end].iter().collect();
                self.at = end + 2;
                let (name, wanted) = name.strip_prefix('^').map_or((name.as_str(), true), |rest| (rest, false));
                items.push(match (name, Property::named(name)) {
                    ("space", _) => ClassItem::Space(wanted),
                    ("word", _) => ClassItem::Word(wanted),
                    ("xdigit", _) => {
                        items.extend([ClassItem::Range('a', 'f'), ClassItem::Range('A', 'F')]);
                        ClassItem::Digit(true)
                    }
                    (_, Some(property)) => ClassItem::Property(property, wanted),
                    _ => return self.error("unknown character class name"),
                });
                is_first = false;
                continue;
            }
            let letter = match self.next() {
                Some(']') if !is_first => break,
                Some('\\') => {
                    let Some(escape) = self.next() else {
                        return self.error("unterminated character set");
                    };
                    is_first = false;
                    if let Some(item) = self.class_escape(escape)? {
                        items.push(item);
                        continue;
                    }
                    if escape == 'b' { '\u{8}' } else { self.escaped_letter(escape)? }
                }
                Some(letter) => letter,
                None => return self.error("unterminated character set"),
            };
            is_first = false;
            let is_range = self.peek() == Some('-') && self.letters.get(self.at + 1).is_some_and(|next| *next != ']');
            if !is_range {
                items.push(ClassItem::Range(letter, letter));
                continue;
            }
            self.at += 1;
            let high = match self.next() {
                Some('\\') => {
                    let escape = self.next().unwrap_or('\\');
                    if let Some(item) = self.class_escape(escape)? {
                        items.extend([ClassItem::Range(letter, letter), ClassItem::Range('-', '-'), item]);
                        continue;
                    }
                    self.escaped_letter(escape)?
                }
                Some(high) => high,
                None => return self.error("unterminated character set"),
            };
            if high < letter {
                return self.error("bad character range");
            }
            items.push(ClassItem::Range(letter, high));
        }
        Ok(Node::Class(Rc::new(Class { items, negated, ignore_case: self.options.ignore_case })))
    }
}

struct Compiler<'n> {
    program: Vec<Instruction>,
    marks: usize,
    groups: usize,
    names: &'n [(String, usize)],
}

impl Compiler<'_> {
    fn push(&mut self, instruction: Instruction) -> Result<usize, String> {
        if self.program.len() >= MOST_INSTRUCTIONS {
            return Err("the pattern is too large".to_owned());
        }
        self.program.push(instruction);
        Ok(self.program.len() - 1)
    }

    fn set(&mut self, at: usize, instruction: Instruction) {
        if let Some(slot) = self.program.get_mut(at) {
            *slot = instruction;
        }
    }

    fn node(&mut self, node: &Node) -> Result<(), String> {
        match node {
            Node::Empty => {}
            Node::Letter(letter, fold) => {
                self.push(Instruction::Letter(*letter, *fold))?;
            }
            Node::Any(all) => {
                self.push(Instruction::Any(*all))?;
            }
            Node::Class(class) => {
                self.push(Instruction::Class(Rc::clone(class)))?;
            }
            Node::Place(place) => {
                self.push(Instruction::Place(*place))?;
            }
            Node::Group(node, None) => self.node(node)?,
            Node::Group(node, Some(number)) => {
                self.push(Instruction::Save(number * 2))?;
                self.node(node)?;
                self.push(Instruction::Save(number * 2 + 1))?;
            }
            Node::Backreference(number, fold) => {
                if *number > self.groups {
                    return Err(format!("invalid group reference {number}"));
                }
                self.push(Instruction::Backreference(*number, *fold))?;
            }
            Node::Named(name, fold) => {
                let number = self
                    .names
                    .iter()
                    .find(|(known, _)| known == name)
                    .map(|(_, number)| *number)
                    .ok_or_else(|| format!("unknown group name \"{name}\""))?;
                self.push(Instruction::Backreference(number, *fold))?;
            }
            Node::Sequence(nodes) => {
                for node in nodes {
                    self.node(node)?;
                }
            }
            Node::Choice(branches) => {
                let mut exits = Vec::new();
                for (at, branch) in branches.iter().enumerate() {
                    if at + 1 == branches.len() {
                        self.node(branch)?;
                        break;
                    }
                    let split = self.push(Instruction::Match)?;
                    self.node(branch)?;
                    exits.push(self.push(Instruction::Match)?);
                    let next = self.program.len();
                    self.set(split, Instruction::Split(split + 1, next));
                }
                let end = self.program.len();
                for exit in exits {
                    self.set(exit, Instruction::Jump(end));
                }
            }
            Node::Repeat { node, least, most, greedy, atomic } => {
                if *atomic {
                    let start = self.push(Instruction::Match)?;
                    self.repeat(node, *least, *most, true)?;
                    self.push(Instruction::Match)?;
                    let end = self.program.len();
                    self.set(start, Instruction::Atomic(end));
                } else {
                    self.repeat(node, *least, *most, *greedy)?;
                }
            }
            Node::Look { node, ahead, wanted } => {
                let start = self.push(Instruction::Match)?;
                self.node(node)?;
                self.push(Instruction::Match)?;
                let end = self.program.len();
                self.set(start, Instruction::Look { ahead: *ahead, wanted: *wanted, end });
            }
            Node::Atomic(node) => {
                let start = self.push(Instruction::Match)?;
                self.node(node)?;
                self.push(Instruction::Match)?;
                let end = self.program.len();
                self.set(start, Instruction::Atomic(end));
            }
        }
        Ok(())
    }

    fn repeat(&mut self, node: &Node, least: u32, most: Option<u32>, greedy: bool) -> Result<(), String> {
        let split = |goes_in: usize, goes_on: usize| {
            if greedy { Instruction::Split(goes_in, goes_on) } else { Instruction::Split(goes_on, goes_in) }
        };
        for _ in 0..least {
            self.node(node)?;
        }
        match most {
            None => {
                let mark = self.marks;
                self.marks += 1;
                let start = self.push(Instruction::Match)?;
                self.push(Instruction::Mark(mark))?;
                self.node(node)?;
                self.push(Instruction::Progress(mark, start))?;
                let end = self.program.len();
                self.set(start, split(start + 1, end));
            }
            Some(most) => {
                let mut splits = Vec::new();
                for _ in least..most {
                    splits.push(self.push(Instruction::Match)?);
                    self.node(node)?;
                }
                let end = self.program.len();
                for at in splits {
                    self.set(at, split(at + 1, end));
                }
            }
        }
        Ok(())
    }
}

enum Undo {
    Branch(usize, usize),
    Save(usize, Option<usize>),
    Mark(usize, usize),
}

struct Run<'r> {
    pattern: &'r Pattern,
    text: &'r str,
    saves: Vec<Option<usize>>,
    marks: Vec<usize>,
    steps: &'r mut u64,
}

fn letter_before(text: &str, at: usize) -> Option<char> {
    text.get(..at)?.chars().next_back()
}

fn letter_at(text: &str, at: usize) -> Option<char> {
    text.get(at..)?.chars().next()
}

impl Run<'_> {
    fn is_at(&self, place: Place, at: usize) -> bool {
        let before = letter_before(self.text, at);
        let after = letter_at(self.text, at);
        let word_before = before.is_some_and(is_word);
        let word_after = after.is_some_and(is_word);
        match place {
            Place::TextStart => at == 0,
            Place::TextEnd => after.is_none(),
            Place::LastLineEnd => after.is_none() || after == Some('\n') && at + 1 == self.text.len(),
            Place::LineStart => before.is_none_or(|letter| letter == '\n'),
            Place::LineEnd => after.is_none_or(|letter| letter == '\n'),
            Place::WordEdge => word_before != word_after,
            Place::InsideWord => word_before == word_after,
            Place::WordStart => !word_before && word_after,
            Place::WordEnd => word_before && !word_after,
        }
    }

    fn undo_to(&mut self, stack: &mut Vec<Undo>) -> Option<(usize, usize)> {
        while let Some(undo) = stack.pop() {
            match undo {
                Undo::Branch(pc, at) => return Some((pc, at)),
                Undo::Save(slot, old) => {
                    if let Some(save) = self.saves.get_mut(slot) {
                        *save = old;
                    }
                }
                Undo::Mark(slot, old) => {
                    if let Some(mark) = self.marks.get_mut(slot) {
                        *mark = old;
                    }
                }
            }
        }
        None
    }

    /// Runs the program from `pc` at `at` until it matches; answers where it ended. With
    /// `ends_at`, only a match that ends there counts.
    fn matches(&mut self, mut pc: usize, mut at: usize, ends_at: Option<usize>) -> Result<Option<usize>, String> {
        let mut stack: Vec<Undo> = Vec::new();
        let pattern = self.pattern;
        loop {
            if *self.steps == 0 || stack.len() > MOST_BRANCHES {
                return Err("the regular expression ran past its step budget".to_owned());
            }
            *self.steps -= 1;
            let mut goes_on = true;
            match &pattern.program[pc] {
                Instruction::Match => {
                    if ends_at.is_none_or(|end| end == at) {
                        return Ok(Some(at));
                    }
                    goes_on = false;
                }
                Instruction::Letter(wanted, fold) => match letter_at(self.text, at) {
                    Some(letter) if letter == *wanted || *fold && folded(letter) == *wanted => {
                        at += letter.len_utf8();
                        pc += 1;
                    }
                    _ => goes_on = false,
                },
                Instruction::Any(all) => match letter_at(self.text, at) {
                    Some(letter) if *all || letter != '\n' => {
                        at += letter.len_utf8();
                        pc += 1;
                    }
                    _ => goes_on = false,
                },
                Instruction::Class(class) => match letter_at(self.text, at) {
                    Some(letter) if class.has(letter) => {
                        at += letter.len_utf8();
                        pc += 1;
                    }
                    _ => goes_on = false,
                },
                Instruction::Place(place) => {
                    goes_on = self.is_at(*place, at);
                    pc += 1;
                }
                Instruction::Save(slot) => {
                    if let Some(save) = self.saves.get_mut(*slot) {
                        stack.push(Undo::Save(*slot, *save));
                        *save = Some(at);
                    }
                    pc += 1;
                }
                Instruction::Split(first, second) => {
                    stack.push(Undo::Branch(*second, at));
                    pc = *first;
                }
                Instruction::Jump(to) => pc = *to,
                Instruction::Mark(slot) => {
                    if let Some(mark) = self.marks.get_mut(*slot) {
                        stack.push(Undo::Mark(*slot, *mark));
                        *mark = at;
                    }
                    pc += 1;
                }
                Instruction::Progress(slot, start) => {
                    let moved = self.marks.get(*slot).is_some_and(|mark| *mark != at);
                    pc = if moved { *start } else { pc + 1 };
                }
                Instruction::Backreference(group, fold) => {
                    let span = self.saves.get(group * 2).copied().flatten().zip(self.saves.get(group * 2 + 1).copied().flatten());
                    match span.and_then(|(start, end)| self.text.get(start..end)) {
                        Some(wanted) => {
                            let rest = self.text.get(at..).unwrap_or_default();
                            let length = if *fold {
                                let mut letters = rest.chars();
                                let same = wanted.chars().all(|letter| letters.next().is_some_and(|next| folded(next) == folded(letter)));
                                same.then(|| rest.len() - letters.as_str().len())
                            } else {
                                rest.starts_with(wanted).then_some(wanted.len())
                            };
                            match length {
                                Some(length) => {
                                    at += length;
                                    pc += 1;
                                }
                                None => goes_on = false,
                            }
                        }
                        None => goes_on = false,
                    }
                }
                Instruction::Look { ahead, wanted, end } => {
                    let (ahead, wanted, end) = (*ahead, *wanted, *end);
                    let kept = self.saves.clone();
                    let found = if ahead {
                        self.matches(pc + 1, at, None)?.is_some()
                    } else {
                        let mut from = at;
                        loop {
                            if self.matches(pc + 1, from, Some(at))?.is_some() {
                                break true;
                            }
                            match letter_before(self.text, from) {
                                Some(letter) => from -= letter.len_utf8(),
                                None => break false,
                            }
                        }
                    };
                    self.keep_saves(kept, found && wanted, &mut stack);
                    goes_on = found == wanted;
                    pc = end;
                }
                Instruction::Atomic(end) => {
                    let end = *end;
                    let kept = self.saves.clone();
                    let found = self.matches(pc + 1, at, None)?;
                    self.keep_saves(kept, found.is_some(), &mut stack);
                    match found {
                        Some(ended) => {
                            at = ended;
                            pc = end;
                        }
                        None => goes_on = false,
                    }
                }
            }
            if !goes_on {
                match self.undo_to(&mut stack) {
                    Some((branch, position)) => {
                        pc = branch;
                        at = position;
                    }
                    None => return Ok(None),
                }
            }
        }
    }

    fn keep_saves(&mut self, before: Vec<Option<usize>>, keeps: bool, stack: &mut Vec<Undo>) {
        if !keeps {
            self.saves = before;
            return;
        }
        for (slot, (old, new)) in before.iter().zip(&self.saves).enumerate() {
            if old != new {
                stack.push(Undo::Save(slot, *old));
            }
        }
    }
}

impl Pattern {
    pub(crate) fn new(text: &str, options: Options) -> Result<Self, String> {
        let mut reader = Reader {
            letters: text.chars().collect(),
            at: 0,
            groups: 0,
            names: Vec::new(),
            options,
            nesting: 0,
            text,
        };
        let node = reader.choice()?;
        if reader.at < reader.letters.len() {
            return reader.error("unbalanced parenthesis");
        }
        let mut compiler = Compiler { program: Vec::new(), marks: 0, groups: reader.groups, names: &reader.names };
        compiler.node(&node)?;
        compiler.push(Instruction::Match)?;
        let (program, marks) = (compiler.program, compiler.marks);
        Ok(Self { program, marks, groups: reader.groups, names: reader.names })
    }

    /// The first match in `text` from the byte `from`, or, `anchored`, one that starts there.
    pub(crate) fn find(&self, text: &str, from: usize, anchored: bool, steps: &mut u64) -> Result<Option<Spans>, String> {
        let mut at = from;
        while text.is_char_boundary(at) && at <= text.len() {
            let mut run = Run {
                pattern: self,
                text,
                saves: vec![None; (self.groups + 1) * 2],
                marks: vec![usize::MAX; self.marks],
                steps,
            };
            if let Some(end) = run.matches(0, at, None)? {
                let mut spans = vec![Some((at, end))];
                spans.extend(run.saves.as_chunks::<2>().0.iter().skip(1).map(|[start, end]| (*start).zip(*end)));
                return Ok(Some(spans));
            }
            match letter_at(text, at) {
                Some(letter) if !anchored => at += letter.len_utf8(),
                _ => break,
            }
        }
        Ok(None)
    }

    /// The match that starts at the byte `from` and goes to the end of `text`.
    pub(crate) fn find_whole(&self, text: &str, from: usize, steps: &mut u64) -> Result<Option<Spans>, String> {
        let mut run = Run { pattern: self, text, saves: vec![None; (self.groups + 1) * 2], marks: vec![usize::MAX; self.marks], steps };
        let found = run.matches(0, from, Some(text.len()))?;
        Ok(found.map(|end| {
            let mut spans = vec![Some((from, end))];
            spans.extend(run.saves.as_chunks::<2>().0.iter().skip(1).map(|[start, end]| (*start).zip(*end)));
            spans
        }))
    }

    /// Every match in `text` in turn, at most `most` of them; an empty match moves on by one
    /// character.
    pub(crate) fn find_all(&self, text: &str, most: usize, steps: &mut u64) -> Result<Vec<Spans>, String> {
        let mut found = Vec::new();
        let mut at = 0;
        while found.len() < most {
            let Some(spans) = self.find(text, at, false, steps)? else {
                break;
            };
            let (start, end) = spans.first().copied().flatten().unwrap_or((text.len(), text.len()));
            found.push(spans);
            at = if end > start {
                end
            } else {
                match letter_at(text, end) {
                    Some(letter) => end + letter.len_utf8(),
                    None => break,
                }
            };
        }
        Ok(found)
    }
}

/// The text of `group` in a match.
pub(crate) fn group_text<'t>(text: &'t str, spans: &Spans, group: usize) -> Option<&'t str> {
    let (start, end) = spans.get(group).copied().flatten()?;
    text.get(start..end)
}

/// `text` with every character that means something in a pattern escaped.
pub(crate) fn escaped(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len());
    for letter in text.chars() {
        if letter.is_ascii() && !letter.is_ascii_alphanumeric() && letter != '_' {
            quoted.push('\\');
        }
        quoted.push(letter);
    }
    quoted
}

#[cfg(test)]
mod tests {
    use super::{Options, Pattern, group_text};

    fn groups(pattern: &str, text: &str) -> Option<Vec<Option<String>>> {
        let pattern = Pattern::new(pattern, Options::default()).unwrap();
        let spans = pattern.find(text, 0, false, &mut 1_000_000).unwrap()?;
        Some((0..spans.len()).map(|group| group_text(text, &spans, group).map(str::to_owned)).collect())
    }

    fn whole(pattern: &str, text: &str) -> Option<String> {
        groups(pattern, text)?.remove(0)
    }

    #[test]
    fn patterns_match_as_in_perl() {
        for (pattern, text, expected) in [
            ("a+", "baaac", Some("aaa")),
            ("a+?", "baaac", Some("a")),
            ("(?i)HEN", "a hen", Some("hen")),
            (r"\d{2,3}", "1 12345", Some("123")),
            (r"(\w)\1", "hello", Some("ll")),
            (r"(?<=\$)\d+", "cost $42", Some("42")),
            (r"\bcat\b", "concat cat", Some("cat")),
            ("foo(?!bar)", "foobar foobaz", Some("foo")),
            ("(a|ab)(c|bcd)", "abcd", Some("abcd")),
            ("(a*)*", "b", Some("")),
            ("[^a-c]+", "abcxyz", Some("xyz")),
            ("[[:digit:]]+", "ab12", Some("12")),
            ("(?>a+)ab", "aaab", None),
            ("x*", "aaa", Some("")),
            ("^b", "a\nb", None),
            ("(?m)^b", "a\nb", Some("b")),
            ("é", "café", Some("é")),
        ] {
            assert_eq!(whole(pattern, text).as_deref(), expected, "{pattern} on {text}");
        }
    }

    #[test]
    fn groups_keep_their_names_and_places() {
        let found = groups(r"(?P<year>\d+)-(\d+)?", "in 2026-").unwrap();
        assert_eq!(found, [Some("2026-".to_owned()), Some("2026".to_owned()), None]);
        assert_eq!(Pattern::new(r"(?P<year>\d+)", Options::default()).unwrap().names, [("year".to_owned(), 1)]);
    }

    #[test]
    fn bad_patterns_and_endless_ones_are_errors() {
        for pattern in ["(", "a)", "[a", "*a", "a{2,1}", r"\1", "(?P<x"] {
            assert!(Pattern::new(pattern, Options::default()).is_err(), "{pattern}");
        }
        let pattern = Pattern::new("(a+)+$", Options::default()).unwrap();
        assert!(pattern.find(&format!("{}b", "a".repeat(40)), 0, false, &mut 100_000).is_err());
    }
}
