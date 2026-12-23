//! Perl's own functions.

use super::run::{Given, Interpreter, Run, Stop, Want, compared, entries_of, owned, text_order};
use super::tree::{Expr, Matcher, Sigil};
use super::value::{Scalar, Slot, Target, leading_number};
use super::{data_of, one};
use crate::calendar::Moment;
use crate::counted::Text;
use crate::pattern::escaped;
use crate::text::Layout;
use crate::{HostError, Severity};
use std::cmp::Ordering;
use std::rc::Rc;

pub(super) fn hex_bytes(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(2 + bytes.len() * 2);
    text.push_str("\\x");
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// Bytes as Perl's text of them: one character for each.
pub(super) fn binary_text(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| char::from(*byte)).collect()
}

/// The bytes of a text; its characters above `U+00FF` as UTF-8.
pub(super) fn text_bytes(text: &str) -> Vec<u8> {
    if text.chars().all(|letter| u32::from(letter) < 256) {
        text.chars().map(|letter| letter as u8).collect()
    } else {
        text.as_bytes().to_vec()
    }
}

fn unhexed(text: &str) -> Vec<u8> {
    let Some(digits) = text.strip_prefix("\\x") else { return text_bytes(text) };
    let digits: Vec<u8> = digits.chars().filter_map(|digit| digit.to_digit(16)).map(|digit| digit as u8).collect();
    digits.as_chunks::<2>().0.iter().map(|[high, low]| high << 4 | low).collect()
}

fn is_array(expr: Option<&Expr>) -> bool {
    matches!(expr, Some(Expr::Variable(Sigil::Array, _) | Expr::Follow(Sigil::Array, _) | Expr::My(..)))
}

fn changed_first(text: &str, change: impl Fn(char) -> String) -> String {
    let mut letters = text.chars();
    match letters.next() {
        Some(first) => change(first) + letters.as_str(),
        None => String::new(),
    }
}

/// The bytes from which to which the characters `from` and `length` stand for, counted from the
/// end when they are negative; `None` when they are outside.
fn substring(text: &str, from: i64, length: Option<i64>) -> Option<(usize, usize)> {
    let count = text.chars().count() as i64;
    let start = if from < 0 { from + count } else { from };
    if start > count || start < 0 && length.is_none_or(|length| length >= 0 && start + length < 0) {
        return None;
    }
    let end = match length {
        None => count,
        Some(length) if length < 0 => count + length,
        Some(length) => start.saturating_add(length).min(count),
    };
    let start = start.max(0);
    let end = end.max(start);
    let byte = |letters: i64| text.char_indices().nth(letters as usize).map_or(text.len(), |(at, _)| at);
    Some((byte(start), byte(end)))
}

impl Interpreter<'_> {
    fn argument(&mut self, arguments: &[Expr], at: usize) -> Run<Scalar> {
        match arguments.get(at) {
            Some(argument) => self.scalar(argument),
            None => Ok(Scalar::Undef),
        }
    }

    fn argument_text(&mut self, arguments: &[Expr], at: usize) -> Run<Text> {
        self.argument(arguments, at).map(|value| value.shared_text())
    }

    pub(super) fn function(&mut self, name: &'static str, arguments: &[Expr], wants: Want) -> Run<Given> {
        if let Some((module, function)) = name.rsplit_once("::") {
            return self.library(module, function, arguments, wants);
        }
        let given = match name {
            "push" | "unshift" => {
                let Some((target, values)) = arguments.split_first() else { return one(Scalar::Undef) };
                let array = self.array(target, true)?.unwrap_or_default();
                let values = owned(self.copies(values)?);
                self.room(0)?;
                let mut items = array.items.borrow_mut();
                if name == "push" {
                    items.extend(values);
                } else {
                    items.splice(0..0, values);
                }
                Scalar::count(items.len())
            }
            "shift" | "pop" => {
                let Some(target) = arguments.first() else { return one(Scalar::Undef) };
                let Some(array) = self.array(target, true)? else { return one(Scalar::Undef) };
                let mut items = array.items.borrow_mut();
                let slot = if name == "pop" {
                    items.pop()
                } else if items.is_empty() {
                    None
                } else {
                    Some(items.remove(0))
                };
                drop(items);
                slot.map(|slot| slot.get()).unwrap_or_default()
            }
            "splice" => return self.splice(arguments, wants),
            "scalar" => return self.given(arguments.first().unwrap_or(&Expr::Undef), Want::Scalar).map(|given| Given::One(given.scalar())),
            "defined" => {
                let is_defined = match arguments.first() {
                    Some(expr @ (Expr::Variable(Sigil::Array | Sigil::Hash, _) | Expr::Follow(Sigil::Array | Sigil::Hash, _))) => self.scalar(expr)?.is_true(),
                    Some(expr) => !self.scalar(expr)?.is_undef(),
                    None => false,
                };
                Scalar::truth(is_defined)
            }
            "defined code" => match arguments.first() {
                Some(Expr::NamedCode(name)) => Scalar::truth(self.sub_named(name).is_some()),
                _ => Scalar::truth(false),
            },
            "exists" => match arguments.first() {
                Some(Expr::Entry(hash, key)) => {
                    let hash = self.hash(hash, false)?;
                    let key = self.scalar(key)?.shared_text();
                    Scalar::truth(hash.is_some_and(|hash| hash.get(&key).is_some()))
                }
                Some(Expr::Element(array, index)) => {
                    let array = self.array(array, false)?;
                    let at = self.scalar(index)?.to_integer();
                    Scalar::truth(array.is_some_and(|array| array.get(at).is_some()))
                }
                _ => return self.die("exists argument is not a HASH or ARRAY element or a subroutine"),
            },
            "delete" => return self.delete(arguments.first(), wants),
            "keys" | "values" | "each" => return self.entries(name, arguments.first().unwrap_or(&Expr::Undef), wants),
            "undef" => {
                match arguments.first() {
                    Some(expr) if is_array(Some(expr)) => {
                        if let Some(array) = self.array(expr, false)? {
                            drop(array.items.take());
                        }
                    }
                    Some(expr @ (Expr::Variable(Sigil::Hash, _) | Expr::Follow(Sigil::Hash, _))) => {
                        if let Some(hash) = self.hash(expr, false)? {
                            drop(hash.entries.take());
                        }
                    }
                    Some(expr) => self.slot(expr)?.set(Scalar::Undef),
                    None => {}
                }
                Scalar::Undef
            }
            "add parents" => {
                let Some((target, values)) = arguments.split_first() else { return one(Scalar::Undef) };
                let array = self.array(target, true)?.unwrap_or_default();
                let values = self.values_of(values)?;
                let values = values.into_iter().filter(|slot| slot.with(|value| value.to_text() != "-norequire"));
                array.items.borrow_mut().extend(owned(values.collect()));
                Scalar::Undef
            }
            "reverse" => {
                let mut values = self.values_of(arguments)?;
                self.spend(values.len() as u64)?;
                if wants == Want::List {
                    values.reverse();
                    return Ok(Given::Many(values));
                }
                let text = if arguments.is_empty() { self.topic().to_text() } else { self.join("", &values)? };
                Scalar::text(text.chars().rev().collect::<String>())
            }
            "join" => {
                let values = self.values_of(arguments)?;
                let Some((separator, values)) = values.split_first() else { return one(Scalar::Undef) };
                let separator = separator.with(Scalar::shared_text);
                Scalar::text(self.join(&separator, values)?)
            }
            "split" => return self.split(arguments, wants),
            "sprintf" => {
                let values = self.values_of(arguments)?;
                Scalar::text(self.formatted(&values)?)
            }
            "substr" => return self.substr(arguments),
            "index" | "rindex" => {
                let text = self.argument_text(arguments, 0)?;
                let wanted = self.argument_text(arguments, 1)?;
                let from = if arguments.len() > 2 { Some(self.argument(arguments, 2)?.to_integer()) } else { None };
                self.spend(text.len() as u64 / 16)?;
                position(&text, &wanted, from, name == "rindex")
            }
            "bless" => {
                let value = self.argument(arguments, 0)?;
                let class = self.argument(arguments, 1)?;
                let Scalar::Ref(target) = &value else { return self.die("Can't bless non-reference value") };
                let class = match &class {
                    Scalar::Ref(class) => class.class().unwrap_or_else(|| Rc::from("main")),
                    class => Rc::from(class.to_text()),
                };
                target.bless(class);
                value
            }
            "ref" => match self.argument(arguments, 0)? {
                Scalar::Ref(target) => Scalar::text(target.class().map_or_else(|| target.kind().to_owned(), |class| class.to_string())),
                _ => Scalar::text(""),
            },
            "die" => return self.dying(arguments),
            "warn" | "print" | "say" | "printf" => {
                let values = self.values_of(arguments)?;
                let mut text = if name == "printf" { self.formatted(&values)? } else { self.join("", &values)? };
                if name == "warn" && !text.ends_with('\n') {
                    let what = if text.is_empty() { "Warning: something's wrong" } else { &text };
                    text = format!("{what} at line {}.", self.line);
                }
                self.message(if name == "warn" { Severity::Warning } else { Severity::Log }, text.trim_end_matches('\n'));
                Scalar::Integer(1)
            }
            "chomp" | "chop" => {
                let values = self.values_of(arguments)?;
                let mut last = Scalar::Integer(0);
                let mut removed = 0;
                for slot in values {
                    let mut text = slot.with(Scalar::to_text);
                    if name == "chop" {
                        last = text.pop().map_or_else(|| Scalar::text(""), |letter| Scalar::text(letter.to_string()));
                        slot.set(Scalar::text(text));
                    } else if text.ends_with('\n') {
                        text.pop();
                        removed += 1;
                        slot.set(Scalar::text(text));
                    }
                }
                if name == "chop" { last } else { Scalar::Integer(removed) }
            }
            "caller" => return self.caller(arguments, wants),
            "gmtime" | "localtime" => return self.moment(arguments, wants),
            "time" => Scalar::Integer(self.host.now() as i64),
            "rand" => {
                let most = self.argument(arguments, 0)?.to_number();
                let part = self.random();
                Scalar::Number(part * if most == 0.0 { 1.0 } else { most })
            }
            "srand" => {
                let seed = self.argument(arguments, 0)?.to_integer();
                self.seed = Some(seed as u64);
                Scalar::Integer(seed)
            }
            "pos" => {
                let slot = match arguments.first() {
                    Some(target) => self.slot(target)?,
                    None => return one(Scalar::Undef),
                };
                match slot.place() {
                    Some((at, _)) => slot.with(|value| Scalar::count(value.shared_text().get(..at).map_or(0, |before| before.chars().count()))),
                    None => Scalar::Undef,
                }
            }
            "pack" => {
                let values = self.values_of(arguments)?;
                Scalar::text(self.packed(&values)?)
            }
            "unpack" => {
                let template = self.argument_text(arguments, 0)?;
                let text = self.argument_text(arguments, 1)?;
                let values = self.unpacked(&template, &text)?;
                if wants != Want::List {
                    return one(values.first().map(Slot::get).unwrap_or_default());
                }
                return Ok(Given::Many(values));
            }
            "atan2" => {
                let left = self.argument(arguments, 0)?.to_number();
                Scalar::Number(left.atan2(self.argument(arguments, 1)?.to_number()))
            }
            "looks_like_number" => Scalar::truth(self.argument(arguments, 0)?.looks_like_number()),
            "abs" | "chr" | "cos" | "exp" | "fc" | "hex" | "int" | "lc" | "lcfirst" | "length" | "log" | "oct" | "ord" | "quotemeta" | "sin"
            | "sqrt" | "uc" | "ucfirst" => {
                let value = self.argument(arguments, 0)?;
                self.of_one(name, &value)?
            }
            _ => return self.database_function(name, arguments, wants),
        };
        one(given)
    }

    /// The values of `arguments`, each with a place of its own.
    fn copies(&mut self, arguments: &[Expr]) -> Run<Vec<Slot>> {
        let values = self.values_of(arguments)?;
        self.spend(values.len() as u64 / 4)?;
        self.room(values.len().saturating_mul(size_of::<Scalar>() * 4))?;
        Ok(values)
    }

    fn topic(&mut self) -> Scalar {
        self.scalar(&Expr::Variable(Sigil::Scalar, super::tree::Place::Global(super::parse::TOPIC))).unwrap_or_default()
    }

    fn random(&mut self) -> f64 {
        let Some(seed) = &mut self.seed else { return self.host.random() };
        *seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut bits = *seed;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((bits ^ (bits >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }

    pub(super) fn message(&mut self, severity: Severity, text: &str) {
        self.host.report(severity, &HostError { message: text.to_owned(), ..HostError::default() });
    }

    fn of_one(&mut self, name: &str, value: &Scalar) -> Run<Scalar> {
        let number = |number: f64| Ok(Scalar::Number(number));
        match name {
            "abs" => {
                return Ok(match value.numeric() {
                    Scalar::Integer(number) => number.checked_abs().map_or_else(|| Scalar::Number((number as f64).abs()), Scalar::Integer),
                    other => Scalar::Number(other.to_number().abs()),
                });
            }
            "int" => {
                return Ok(match value.numeric() {
                    Scalar::Number(number) if number.abs() < 9e18 => Scalar::Integer(number as i64),
                    Scalar::Number(number) => Scalar::Number(number.trunc()),
                    other => other,
                });
            }
            "cos" => return number(value.to_number().cos()),
            "sin" => return number(value.to_number().sin()),
            "exp" => return number(value.to_number().exp()),
            "log" => {
                let from = value.to_number();
                return if from > 0.0 { number(from.ln()) } else { self.die(format!("Can't take log of {}", value.numeric().to_text())) };
            }
            "sqrt" => {
                let from = value.to_number();
                return if from >= 0.0 { number(from.sqrt()) } else { self.die(format!("Can't take sqrt of {}", value.numeric().to_text())) };
            }
            "length" if value.is_undef() => return Ok(Scalar::Undef),
            _ => {}
        }
        let text = value.shared_text();
        self.room(text.len())?;
        Ok(match name {
            "length" => Scalar::count(if text.is_ascii() { text.len() } else { text.chars().count() }),
            "lc" | "fc" => Scalar::text(text.to_lowercase()),
            "uc" => Scalar::text(text.to_uppercase()),
            "lcfirst" => Scalar::text(changed_first(&text, |first| first.to_lowercase().to_string())),
            "ucfirst" => Scalar::text(changed_first(&text, |first| first.to_uppercase().to_string())),
            "quotemeta" => Scalar::text(escaped(&text)),
            "ord" => Scalar::Integer(text.chars().next().map_or(0, |letter| i64::from(u32::from(letter)))),
            "chr" => {
                let letter = u32::try_from(value.to_integer()).ok().and_then(char::from_u32).unwrap_or('\u{fffd}');
                Scalar::text(letter.to_string())
            }
            "hex" => radix_number(text.trim().trim_start_matches("0x").trim_start_matches("0X"), 16),
            _ => {
                let lower = text.trim().to_ascii_lowercase();
                let (digits, radix) = if let Some(digits) = lower.strip_prefix("0x").or_else(|| lower.strip_prefix('x')) {
                    (digits, 16)
                } else if let Some(digits) = lower.strip_prefix("0b").or_else(|| lower.strip_prefix('b')) {
                    (digits, 2)
                } else {
                    (lower.strip_prefix("0o").or_else(|| lower.strip_prefix('o')).unwrap_or(&lower), 8)
                };
                radix_number(digits, radix)
            }
        })
    }

    fn splice(&mut self, arguments: &[Expr], wants: Want) -> Run<Given> {
        let Some((target, rest)) = arguments.split_first() else { return one(Scalar::Undef) };
        let array = self.array(target, true)?.unwrap_or_default();
        let length = array.len() as i64;
        let from = self.argument(rest, 0)?.to_integer();
        let from = if from < 0 { from + length } else { from }.min(length);
        let Ok(from) = usize::try_from(from) else { return self.die("Modification of non-creatable array value attempted") };
        let left = length - from as i64;
        let count = match rest.get(1) {
            Some(count) => {
                let count = self.scalar(count)?;
                if count.is_undef() { left } else { count.to_integer() }
            }
            None => left,
        };
        let count = if count < 0 { left + count } else { count }.clamp(0, left) as usize;
        let new = owned(self.copies(rest.get(2..).unwrap_or_default())?);
        let length = array.len();
        let from = from.min(length);
        let removed: Vec<Slot> = array.items.borrow_mut().splice(from..(from + count).min(length), new).collect();
        if wants == Want::List { Ok(Given::Many(removed)) } else { one(removed.last().map(Slot::get).unwrap_or_default()) }
    }

    fn delete(&mut self, target: Option<&Expr>, wants: Want) -> Run<Given> {
        let mut removed = Vec::new();
        match target {
            Some(Expr::Entry(hash, key)) => {
                let hash = self.hash(hash, false)?;
                let key = self.scalar(key)?.shared_text();
                let slot = hash.and_then(|hash| hash.entries.borrow_mut().remove(&*key));
                return one(slot.map(|slot| slot.get()).unwrap_or_default());
            }
            Some(Expr::Entries(hash, keys)) => {
                let hash = self.hash(hash, false)?.unwrap_or_default();
                let mut wanted = Vec::new();
                self.list(keys, &mut wanted)?;
                for key in wanted {
                    let slot = hash.entries.borrow_mut().remove(&*key.with(Scalar::shared_text));
                    removed.push(slot.unwrap_or_else(|| Slot::new(Scalar::Undef)));
                }
            }
            Some(Expr::Element(array, index)) => {
                let array = self.array(array, false)?.unwrap_or_default();
                let at = self.scalar(index)?.to_integer();
                let place = array.place(at);
                let mut items = array.items.borrow_mut();
                let slot = match place {
                    Some(at) if at + 1 == items.len() => items.pop(),
                    Some(at) => items.get_mut(at).map(|slot| std::mem::replace(slot, Slot::new(Scalar::Undef))),
                    None => None,
                };
                drop(items);
                return one(slot.map(|slot| slot.get()).unwrap_or_default());
            }
            _ => return self.die("delete argument is not a HASH or ARRAY element or slice"),
        }
        if wants == Want::List { Ok(Given::Many(removed)) } else { one(removed.last().map(Slot::get).unwrap_or_default()) }
    }

    fn entries(&mut self, name: &str, target: &Expr, wants: Want) -> Run<Given> {
        if is_array(Some(target)) {
            let array = self.array(target, true)?.unwrap_or_default();
            if wants != Want::List && name != "each" {
                return one(Scalar::count(array.len()));
            }
            return match name {
                "keys" => Ok(Given::Many((0..array.len()).map(|at| Slot::new(Scalar::count(at))).collect())),
                "values" => Ok(Given::Many(array.items.borrow().clone())),
                _ => self.die("\"each\" on an array is not supported: use \"keys\" or a loop"),
            };
        }
        let hash = self.hash(target, true)?.unwrap_or_default();
        if name == "each" {
            let after = hash.at.borrow().clone();
            let entries = hash.entries.borrow();
            let next = match &after {
                Some(key) => entries.range::<str, _>((std::ops::Bound::Excluded(&**key), std::ops::Bound::Unbounded)).next(),
                None => entries.iter().next(),
            };
            let next = next.map(|(key, slot)| (key.clone(), slot.clone()));
            drop(entries);
            drop(hash.at.replace(next.as_ref().map(|(key, _)| key.clone())));
            return Ok(match next {
                Some((key, slot)) if wants == Want::List => Given::Many(vec![Slot::new(Scalar::Text(key)), slot]),
                Some((key, _)) => Given::One(Scalar::Text(key)),
                None if wants == Want::List => Given::Many(Vec::new()),
                None => Given::One(Scalar::Undef),
            });
        }
        drop(hash.at.take());
        let entries = hash.entries.borrow();
        if wants != Want::List {
            return one(Scalar::count(entries.len()));
        }
        self.spend(entries.len() as u64)?;
        Ok(Given::Many(match name {
            "keys" => entries.keys().map(|key| Slot::new(Scalar::Text(key.clone()))).collect(),
            _ => entries.values().cloned().collect(),
        }))
    }

    fn dying(&mut self, arguments: &[Expr]) -> Run<Given> {
        let values = self.values_of(arguments)?;
        if let [slot] = values.as_slice() {
            let value = slot.get();
            if matches!(value, Scalar::Ref(_)) {
                return Err(Stop::Die(value));
            }
        }
        let text = self.join("", &values)?;
        if text.ends_with('\n') {
            return Err(Stop::Die(Scalar::text(text)));
        }
        self.die(if text.is_empty() { "Died" } else { &text })
    }

    fn caller(&mut self, arguments: &[Expr], wants: Want) -> Run<Given> {
        let up = usize::try_from(self.argument(arguments, 0)?.to_integer()).unwrap_or(0);
        let Some((line, name, wanted)) = self.call_line(up) else {
            return Ok(if wants == Want::List { Given::Many(Vec::new()) } else { Given::One(Scalar::Undef) });
        };
        if wants != Want::List {
            return one(Scalar::text("main"));
        }
        let mut values = vec![Scalar::text("main"), Scalar::text("plperl"), Scalar::Integer(i64::from(line))];
        if !arguments.is_empty() {
            let full = if &*name == "ANON" { "main::__ANON__".to_owned() } else if name.contains("::") { name.to_string() } else { format!("main::{name}") };
            let context = match wanted {
                Want::List => Scalar::Integer(1),
                Want::Scalar => Scalar::Integer(0),
                Want::Nothing => Scalar::Undef,
            };
            values.extend([Scalar::text(full), Scalar::Integer(1), context]);
        }
        Ok(Given::Many(values.into_iter().map(Slot::new).collect()))
    }

    /// `localtime` and `gmtime`: both in UTC, the time zone functions run in.
    fn moment(&mut self, arguments: &[Expr], wants: Want) -> Run<Given> {
        let seconds = if arguments.is_empty() { self.host.now() } else { self.argument(arguments, 0)?.to_number() };
        if !seconds.is_finite() || seconds.abs() > 1e11 {
            return self.die(format!("gmtime({}) too large", Scalar::Number(seconds).to_text()));
        }
        let moment = Moment::of((seconds.floor() * 1000.0) as i64);
        if wants != Want::List {
            return one(Scalar::text(format!(
                "{} {} {:2} {:02}:{:02}:{:02} {}",
                moment.day_name().get(..3).unwrap_or_default(),
                moment.month_name().get(..3).unwrap_or_default(),
                moment.day,
                moment.hour,
                moment.minute,
                moment.second,
                moment.year
            )));
        }
        let parts = [
            moment.second,
            moment.minute,
            moment.hour,
            moment.day,
            moment.month - 1,
            moment.year - 1900,
            moment.weekday,
            moment.day_of_year,
            0,
        ];
        Ok(Given::Many(parts.into_iter().map(|part| Slot::new(Scalar::Integer(part))).collect()))
    }

    fn split(&mut self, arguments: &[Expr], wants: Want) -> Run<Given> {
        let separator = match arguments.first() {
            Some(Expr::MakePattern(matcher)) => {
                let is_start = matches!(matcher, Matcher::Fixed(_, shown) if &**shown == "(?^:^)");
                if is_start { Err(self.made_pattern(Text::from("^"), &Rc::from("m"))?.0) } else { Err(self.pattern(matcher)?.0) }
            }
            Some(other) => match self.scalar(other)? {
                Scalar::Ref(Target::Pattern(known)) => Err(Rc::clone(&known.pattern)),
                value => Ok(value.shared_text()),
            },
            None => Ok(Text::from(" ")),
        };
        let text = self.argument_text(arguments, 1)?;
        let limit = self.argument(arguments, 2)?.to_integer();
        let (pattern, text) = match separator {
            Ok(space) if &*space == " " => (self.made_pattern(Text::from("\\s+"), &Rc::from(""))?.0, Text::from(text.trim_start())),
            Ok(written) => (self.made_pattern(written, &Rc::from(""))?.0, text),
            Err(pattern) => (pattern, text),
        };
        let mut parts: Vec<Scalar> = Vec::new();
        let (mut start, mut from, mut fields) = (0, 0, 1);
        while !text.is_empty() && (limit <= 0 || fields < limit) {
            let Some(spans) = self.find(&pattern, &text, from, false)? else { break };
            let (at, end) = spans.first().copied().flatten().unwrap_or_default();
            if end == at {
                let Some(letter) = text.get(at..).and_then(|rest| rest.chars().next()) else { break };
                if at == start {
                    from = at + letter.len_utf8();
                    if from >= text.len() {
                        break;
                    }
                    let Some(next) = self.find(&pattern, &text, from, true)? else { continue };
                    let (at, end) = next.first().copied().flatten().unwrap_or_default();
                    if at == end {
                        parts.push(Scalar::text(text.get(start..at).unwrap_or_default()));
                        push_groups(&text, &next, &mut parts);
                        start = at;
                        fields += 1;
                    }
                    continue;
                }
            }
            parts.push(Scalar::text(text.get(start..at).unwrap_or_default()));
            push_groups(&text, &spans, &mut parts);
            start = end;
            from = end;
            fields += 1;
            self.room(0)?;
        }
        if !text.is_empty() {
            parts.push(Scalar::text(text.get(start..).unwrap_or_default()));
        }
        if limit == 0 {
            while parts.last().is_some_and(|part| part.is_undef() || matches!(part, Scalar::Text(text) if text.is_empty())) {
                parts.pop();
            }
        }
        if wants != Want::List {
            return one(Scalar::count(parts.len()));
        }
        Ok(Given::Many(parts.into_iter().map(Slot::new).collect()))
    }

    fn substr(&mut self, arguments: &[Expr]) -> Run<Given> {
        let text = self.argument_text(arguments, 0)?;
        let from = self.argument(arguments, 1)?.to_integer();
        let length = self.argument(arguments, 2)?;
        let length = (!length.is_undef()).then(|| length.to_integer());
        let Some((start, end)) = substring(&text, from, length) else {
            if arguments.len() > 3 {
                return self.die("substr outside of string");
            }
            return one(Scalar::Undef);
        };
        let part = Scalar::text(text.get(start..end).unwrap_or_default());
        if arguments.len() > 3 {
            let new = self.argument_text(arguments, 3)?;
            let target = arguments.first().unwrap_or(&Expr::Undef);
            self.replace_range(target, &text, (start, end), &new)?;
        }
        one(part)
    }

    pub(super) fn store_substring(&mut self, arguments: &[Expr], new: &str) -> Run<()> {
        let text = self.argument_text(arguments, 0)?;
        let from = self.argument(arguments, 1)?.to_integer();
        let length = self.argument(arguments, 2)?;
        let length = (!length.is_undef()).then(|| length.to_integer());
        let Some(range) = substring(&text, from, length) else { return self.die("substr outside of string") };
        self.replace_range(arguments.first().unwrap_or(&Expr::Undef), &text, range, new)
    }

    fn replace_range(&mut self, target: &Expr, text: &str, (start, end): (usize, usize), new: &str) -> Run<()> {
        self.room(text.len() + new.len())?;
        let changed = [text.get(..start).unwrap_or_default(), new, text.get(end..).unwrap_or_default()].concat();
        self.slot(target)?.set(Scalar::text(changed));
        Ok(())
    }

    /// `sprintf`: the first value is the format.
    pub(super) fn formatted(&mut self, values: &[Slot]) -> Run<String> {
        let Some((format, values)) = values.split_first() else { return Ok(String::new()) };
        let format = format.with(Scalar::shared_text);
        let mut out = String::new();
        let mut rest: &str = &format;
        let mut next = 0;
        while let Some(at) = rest.find('%') {
            out.push_str(rest.get(..at).unwrap_or_default());
            rest = rest.get(at + 1..).unwrap_or_default();
            if let Some(after) = rest.strip_prefix('%') {
                out.push('%');
                rest = after;
                continue;
            }
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            let mut chosen = None;
            if digits > 0 && rest.get(digits..).is_some_and(|after| after.starts_with('$')) {
                chosen = rest.get(..digits).and_then(|digits| digits.parse::<usize>().ok()).and_then(|number| number.checked_sub(1));
                rest = rest.get(digits + 1..).unwrap_or_default();
            }
            let mut star = || {
                let value = values.get(next).map_or(0, |slot| slot.get().to_integer());
                next += 1;
                value
            };
            let Some((layout, used)) = Layout::parse_printf(rest, &mut star) else {
                out.push('%');
                break;
            };
            let written = rest.get(..used).unwrap_or_default();
            rest = rest.get(used..).unwrap_or_default();
            let value = match chosen {
                Some(at) => values.get(at),
                None => {
                    next += 1;
                    values.get(next - 1)
                }
            };
            let value = value.map(Slot::get).unwrap_or_default();
            self.room(out.len() + layout.width.max(layout.precision.unwrap_or(0)))?;
            match layout.kind {
                Some('s') => out.push_str(&layout.text(&value.shared_text())),
                Some('c') => {
                    let letter = u32::try_from(value.to_integer()).ok().and_then(char::from_u32).unwrap_or('\u{fffd}');
                    out.push_str(&layout.text(&letter.to_string()));
                }
                Some('d' | 'i') => {
                    let whole = Layout { kind: Some('d'), ..layout };
                    out.push_str(&match value.numeric() {
                        Scalar::Number(number) if !number.is_finite() => whole.float(number),
                        Scalar::Number(number) => whole.integer(number as i128),
                        other => whole.integer(i128::from(other.to_integer())),
                    });
                }
                Some(kind @ ('u' | 'x' | 'X' | 'o' | 'b' | 'B')) => {
                    let bits = match value.numeric() {
                        Scalar::Number(number) if number >= 0.0 => number as u64,
                        other => other.to_integer() as u64,
                    };
                    let kind = if kind == 'B' { 'b' } else { kind };
                    out.push_str(&Layout { kind: Some(kind), ..layout }.integer(i128::from(bits)));
                }
                Some('e' | 'E' | 'f' | 'F' | 'g' | 'G') => out.push_str(&layout.float(value.to_number())),
                _ => {
                    out.push('%');
                    out.push_str(written);
                }
            }
        }
        out.push_str(rest);
        Ok(out)
    }
}

fn push_groups(text: &str, spans: &crate::pattern::Spans, parts: &mut Vec<Scalar>) {
    for group in 1..spans.len() {
        parts.push(crate::pattern::group_text(text, spans, group).map_or(Scalar::Undef, Scalar::text));
    }
}

fn radix_number(digits: &str, radix: u32) -> Scalar {
    let mut number = 0u64;
    for digit in digits.chars().filter(|digit| *digit != '_').map_while(|digit| digit.to_digit(radix)) {
        number = number.saturating_mul(u64::from(radix)).saturating_add(u64::from(digit));
    }
    i64::try_from(number).map_or(Scalar::Number(number as f64), Scalar::Integer)
}

fn position(text: &str, wanted: &str, from: Option<i64>, is_last: bool) -> Scalar {
    let byte = |letters: i64| {
        let letters = usize::try_from(letters).unwrap_or(0);
        text.char_indices().nth(letters).map_or(text.len(), |(at, _)| at)
    };
    let found = if is_last {
        let end = from.map_or(text.len(), |from| byte(from).saturating_add(wanted.len()).min(text.len()));
        let mut end = end;
        while !text.is_char_boundary(end) {
            end += 1;
        }
        text.get(..end).and_then(|before| before.rfind(wanted))
    } else {
        let start = from.map_or(0, byte);
        text.get(start..).and_then(|rest| rest.find(wanted)).map(|at| start + at)
    };
    match found {
        Some(at) => Scalar::count(text.get(..at).map_or(0, |before| before.chars().count())),
        None => Scalar::Integer(-1),
    }
}

/// One letter of a `pack` template with its count.
enum Count {
    One,
    Exactly(usize),
    All,
}

fn template(text: &str) -> Vec<(char, bool, Count)> {
    let mut parts = Vec::new();
    let mut letters = text.chars().filter(|letter| !letter.is_whitespace()).peekable();
    while let Some(letter) = letters.next() {
        let mut is_big = false;
        while let Some(mark) = letters.next_if(|mark| matches!(mark, '<' | '>' | '!')) {
            is_big |= mark == '>';
        }
        let count = if letters.next_if_eq(&'*').is_some() {
            Count::All
        } else {
            let mut number = None;
            while let Some(digit) = letters.next_if(char::is_ascii_digit) {
                number = Some(number.unwrap_or(0usize).saturating_mul(10).saturating_add(digit as usize - '0' as usize));
            }
            number.map_or(Count::One, Count::Exactly)
        };
        parts.push((letter, is_big, count));
    }
    parts
}

/// The size of an integer letter of a template, and whether it is written with its high byte
/// first and has a sign.
fn integer_letter(letter: char, is_big: bool) -> Option<(usize, bool, bool)> {
    Some(match letter {
        'c' => (1, is_big, true),
        'C' => (1, is_big, false),
        's' => (2, is_big, true),
        'S' => (2, is_big, false),
        'l' | 'i' => (4, is_big, true),
        'L' | 'I' => (4, is_big, false),
        'q' | 'j' => (8, is_big, true),
        'Q' | 'J' => (8, is_big, false),
        'n' => (2, true, false),
        'N' => (4, true, false),
        'v' => (2, false, false),
        'V' => (4, false, false),
        _ => return None,
    })
}

impl Interpreter<'_> {
    fn packed(&mut self, values: &[Slot]) -> Run<String> {
        let Some((format, values)) = values.split_first() else { return Ok(String::new()) };
        let mut values = values.iter().map(Slot::get);
        let mut out: Vec<u8> = Vec::new();
        for (letter, is_big, count) in template(&format.with(Scalar::shared_text)) {
            if let Count::Exactly(count) = count {
                self.room(count.saturating_mul(8))?;
                self.spend(count as u64)?;
            }
            match letter {
                'A' | 'a' | 'Z' => {
                    let bytes = text_bytes(&values.next().unwrap_or_default().to_text());
                    let length = match count {
                        Count::One => 1,
                        Count::Exactly(length) => length,
                        Count::All => bytes.len() + usize::from(letter == 'Z'),
                    };
                    let fill = if letter == 'A' { b' ' } else { 0 };
                    let kept = if letter == 'Z' { length.saturating_sub(1) } else { length };
                    let start = out.len();
                    out.extend(bytes.iter().take(kept));
                    out.resize(start + length, fill);
                }
                'H' | 'h' | 'B' | 'b' => {
                    let text = values.next().unwrap_or_default().to_text();
                    let radix = if matches!(letter, 'H' | 'h') { 16 } else { 2 };
                    let digits: Vec<u8> = text.chars().map(|digit| digit.to_digit(radix).unwrap_or(0) as u8).collect();
                    let length = match count {
                        Count::One => 1,
                        Count::Exactly(length) => length,
                        Count::All => digits.len(),
                    };
                    let (per_byte, bits) = if radix == 16 { (2, 4) } else { (8, 1) };
                    let digits: Vec<u8> = digits.into_iter().chain(std::iter::repeat(0)).take(length).collect();
                    for group in digits.chunks(per_byte) {
                        let mut byte = 0;
                        for (at, digit) in group.iter().enumerate() {
                            let place = if matches!(letter, 'H' | 'B') { per_byte - 1 - at } else { at };
                            byte |= digit << (place * bits);
                        }
                        out.push(byte);
                    }
                }
                'x' => out.resize(out.len() + if let Count::Exactly(count) = count { count } else { 1 }, 0),
                'U' | 'W' | 'w' | 'd' | 'f' | 'F' => {
                    let mut left = match count {
                        Count::One => 1,
                        Count::Exactly(count) => count,
                        Count::All => usize::MAX,
                    };
                    while left > 0 {
                        let value = match values.next() {
                            Some(value) => value,
                            None if matches!(count, Count::All) => break,
                            None => Scalar::Undef,
                        };
                        left -= 1;
                        match letter {
                            'U' | 'W' => {
                                let letter = u32::try_from(value.to_integer()).ok().and_then(char::from_u32).unwrap_or('\u{fffd}');
                                out.extend(letter.to_string().bytes());
                            }
                            'w' => {
                                let mut number = value.to_integer() as u64;
                                let mut bytes = vec![(number & 0x7f) as u8];
                                number >>= 7;
                                while number > 0 {
                                    bytes.push((number & 0x7f) as u8 | 0x80);
                                    number >>= 7;
                                }
                                out.extend(bytes.iter().rev());
                            }
                            'f' => {
                                let number = value.to_number() as f32;
                                out.extend(if is_big { number.to_be_bytes() } else { number.to_le_bytes() });
                            }
                            _ => {
                                let number = value.to_number();
                                out.extend(if is_big { number.to_be_bytes() } else { number.to_le_bytes() });
                            }
                        }
                    }
                }
                _ => {
                    let Some((size, is_big, _)) = integer_letter(letter, is_big) else {
                        return self.die(format!("Invalid type '{letter}' in pack"));
                    };
                    let mut left = match count {
                        Count::One => 1,
                        Count::Exactly(count) => count,
                        Count::All => usize::MAX,
                    };
                    while left > 0 {
                        let value = match values.next() {
                            Some(value) => value,
                            None if matches!(count, Count::All) => break,
                            None => Scalar::Undef,
                        };
                        left -= 1;
                        let bits = match value.numeric() {
                            Scalar::Number(number) if number >= 0.0 => number as u64,
                            other => other.to_integer() as u64,
                        };
                        if is_big {
                            out.extend(bits.to_be_bytes().iter().skip(8 - size));
                        } else {
                            out.extend(bits.to_le_bytes().iter().take(size));
                        }
                    }
                }
            }
        }
        Ok(binary_text(&out))
    }

    fn unpacked(&mut self, format: &str, text: &str) -> Run<Vec<Slot>> {
        let bytes = text_bytes(text);
        let mut rest: &[u8] = &bytes;
        let mut out = Vec::new();
        for (letter, is_big, count) in template(format) {
            let length = match count {
                Count::One => 1,
                Count::Exactly(count) => count,
                Count::All => rest.len().saturating_mul(8),
            };
            match letter {
                'A' | 'a' | 'Z' => {
                    let (part, after) = rest.split_at(length.min(rest.len()));
                    rest = after;
                    let part = match letter {
                        'A' => part.trim_ascii_end().iter().rposition(|byte| *byte != 0).map_or(&[][..], |last| part.get(..=last).unwrap_or_default()),
                        'Z' => part.split(|byte| *byte == 0).next().unwrap_or_default(),
                        _ => part,
                    };
                    out.push(Slot::new(Scalar::text(binary_text(part))));
                }
                'H' | 'h' | 'B' | 'b' => {
                    let (per_byte, bits) = if matches!(letter, 'H' | 'h') { (2, 4) } else { (8, 1) };
                    let taken = length.div_ceil(per_byte).min(rest.len());
                    let (part, after) = rest.split_at(taken);
                    rest = after;
                    let mut digits = String::new();
                    for byte in part {
                        for at in 0..per_byte {
                            let place = if matches!(letter, 'H' | 'B') { per_byte - 1 - at } else { at };
                            let digit = byte >> (place * bits) & ((1u16 << bits) - 1) as u8;
                            digits.push(char::from_digit(u32::from(digit), 16).unwrap_or('0'));
                        }
                    }
                    digits.truncate(length);
                    out.push(Slot::new(Scalar::text(digits)));
                }
                'x' => rest = rest.get(length.min(rest.len())..).unwrap_or_default(),
                'U' | 'W' => {
                    let letters: Vec<char> = String::from_utf8_lossy(rest).chars().take(length).collect();
                    let used: usize = letters.iter().map(|letter| letter.len_utf8()).sum();
                    rest = rest.get(used.min(rest.len())..).unwrap_or_default();
                    out.extend(letters.into_iter().map(|letter| Slot::new(Scalar::Integer(i64::from(u32::from(letter))))));
                }
                'w' => {
                    for _ in 0..length {
                        if rest.is_empty() {
                            break;
                        }
                        let used = rest.iter().position(|byte| byte & 0x80 == 0).map_or(rest.len(), |at| at + 1);
                        let number = rest.iter().take(used).fold(0u64, |number, byte| number.wrapping_shl(7) | u64::from(byte & 0x7f));
                        rest = rest.get(used..).unwrap_or_default();
                        out.push(Slot::new(Scalar::Integer(number as i64)));
                    }
                }
                'd' | 'F' | 'f' => {
                    let size = if letter == 'f' { 4 } else { 8 };
                    for _ in 0..length {
                        let Some((part, after)) = rest.split_at_checked(size) else { break };
                        rest = after;
                        let mut padded = [0u8; 8];
                        for (place, byte) in padded.iter_mut().zip(part) {
                            *place = *byte;
                        }
                        let number = if size == 8 {
                            if is_big { f64::from_be_bytes(padded) } else { f64::from_le_bytes(padded) }
                        } else {
                            let [a, b, c, d, ..] = padded;
                            f64::from(if is_big { f32::from_be_bytes([a, b, c, d]) } else { f32::from_le_bytes([a, b, c, d]) })
                        };
                        out.push(Slot::new(Scalar::Number(number)));
                    }
                }
                _ => {
                    let Some((size, is_big, is_signed)) = integer_letter(letter, is_big) else {
                        return self.die(format!("Invalid type '{letter}' in unpack"));
                    };
                    for _ in 0..length {
                        let Some((part, after)) = rest.split_at_checked(size) else { break };
                        rest = after;
                        let join = |number: u64, byte: &u8| number << 8 | u64::from(*byte);
                        let bits = if is_big { part.iter().fold(0, join) } else { part.iter().rev().fold(0, join) };
                        let unused = 64 - size as u32 * 8;
                        let value = if is_signed {
                            Scalar::Integer((bits << unused) as i64 >> unused)
                        } else {
                            i64::try_from(bits).map_or(Scalar::Number(bits as f64), Scalar::Integer)
                        };
                        out.push(Slot::new(value));
                    }
                }
            }
            self.spend(1 + out.len() as u64 / 16)?;
        }
        Ok(out)
    }

    /// The functions of `List::Util`, `Scalar::Util` and `POSIX`.
    fn library(&mut self, module: &str, name: &str, arguments: &[Expr], wants: Want) -> Run<Given> {
        let mut values = self.values_of(arguments)?;
        self.spend(values.len() as u64)?;
        let first = values.first().map(Slot::get).unwrap_or_default();
        let number = first.to_number();
        let second = values.get(1).map(Slot::get).unwrap_or_default();
        let one_of = |values: &[Slot], wanted: Ordering, is_text: bool| {
            let mut best: Option<Scalar> = None;
            for slot in values {
                let value = slot.get();
                let is_better = match &best {
                    None => true,
                    Some(best) if is_text => text_order(&value, best) == wanted,
                    Some(best) => compared(&value, best) == Some(wanted),
                };
                if is_better {
                    best = Some(if is_text { value } else { value.numeric() });
                }
            }
            best.unwrap_or_default()
        };
        let whole = |number: f64| if number.abs() < 9e18 { Scalar::Integer(number as i64) } else { Scalar::Number(number) };
        let value = match (module, name) {
            ("List::Util", "sum" | "sum0" | "product") => {
                if values.is_empty() {
                    return one(match name {
                        "sum" => Scalar::Undef,
                        "sum0" => Scalar::Integer(0),
                        _ => Scalar::Integer(1),
                    });
                }
                let operator = if name == "product" { super::tree::Operator::Multiply } else { super::tree::Operator::Add };
                let mut total = first.numeric();
                for slot in values.iter().skip(1) {
                    total = self.combine(operator, &total, &slot.get())?;
                }
                total
            }
            ("List::Util", "max") => one_of(&values, Ordering::Greater, false),
            ("List::Util", "min") => one_of(&values, Ordering::Less, false),
            ("List::Util", "maxstr") => one_of(&values, Ordering::Greater, true),
            ("List::Util", "minstr") => one_of(&values, Ordering::Less, true),
            ("List::Util", "shuffle") => {
                for at in (1..values.len()).rev() {
                    let other = (self.random() * (at + 1) as f64) as usize;
                    values.swap(at, other.min(at));
                }
                return Ok(Given::Many(values));
            }
            ("List::Util", "uniq" | "uniqnum") => {
                let mut seen = std::collections::BTreeSet::new();
                values.retain(|slot| seen.insert(slot.with(|value| if name == "uniqnum" { value.numeric().to_text() } else { value.to_text() })));
                if wants != Want::List {
                    return one(Scalar::count(values.len()));
                }
                return Ok(Given::Many(values));
            }
            ("List::Util", "pairs" | "pairkeys" | "pairvalues") => {
                let mut out = Vec::new();
                for pair in values.chunks(2) {
                    let key = pair.first().map(Slot::get).unwrap_or_default();
                    let value = pair.get(1).map(Slot::get).unwrap_or_default();
                    out.push(Slot::new(match name {
                        "pairkeys" => key,
                        "pairvalues" => value,
                        _ => self.array_reference(vec![Slot::new(key), Slot::new(value)]),
                    }));
                }
                return Ok(Given::Many(out));
            }
            ("Scalar::Util", "blessed") => match &first {
                Scalar::Ref(target) => target.class().map_or(Scalar::Undef, |class| Scalar::text(&*class)),
                _ => Scalar::Undef,
            },
            ("Scalar::Util", "reftype") => match &first {
                Scalar::Ref(target) => Scalar::text(target.kind()),
                _ => Scalar::Undef,
            },
            ("Scalar::Util", "refaddr") => match &first {
                Scalar::Ref(target) => Scalar::Integer(target.address() as i64),
                _ => Scalar::Undef,
            },
            ("Scalar::Util", _) => Scalar::truth(first.looks_like_number()),
            ("POSIX", "floor") => whole(number.floor()),
            ("POSIX", "ceil") => whole(number.ceil()),
            ("POSIX", "round") => whole(number.round()),
            ("POSIX", "trunc") => whole(number.trunc()),
            ("POSIX", "fmod") => Scalar::Number(number % second.to_number()),
            ("POSIX", "pow") => Scalar::Number(number.powf(second.to_number())),
            ("POSIX", "tolower") => Scalar::text(first.to_text().to_lowercase()),
            ("POSIX", "toupper") => Scalar::text(first.to_text().to_uppercase()),
            ("POSIX", "strtol") => {
                let text = first.to_text();
                let radix = u32::try_from(second.to_integer()).ok().filter(|radix| (2..=36).contains(radix)).unwrap_or(10);
                let is_negative = text.trim_start().starts_with('-');
                let digits = text.trim_start().trim_start_matches(['-', '+']);
                match radix_number(digits, radix) {
                    Scalar::Integer(number) if is_negative => Scalar::Integer(-number),
                    other => other,
                }
            }
            ("POSIX", "strftime") => {
                let part = |at: usize| values.get(at).map_or(0, |slot| slot.get().to_integer());
                let months = (part(6).clamp(-100_000, 100_000) + 1900).saturating_mul(12) + part(5).clamp(-100_000, 100_000);
                let days = crate::calendar::days_from_date(months.div_euclid(12), months.rem_euclid(12) + 1, 1) + part(4).clamp(-10_000_000, 10_000_000) - 1;
                let seconds = part(3).clamp(-1_000_000_000, 1_000_000_000) * 3600
                    + part(2).clamp(-1_000_000_000, 1_000_000_000) * 60
                    + part(1).clamp(-1_000_000_000_000, 1_000_000_000_000);
                Scalar::text(Moment::of((days * 86_400 + seconds) * 1000).formatted(&first.to_text()))
            }
            _ => return self.die(format!("Undefined subroutine &{module}::{name} called")),
        };
        one(value)
    }

    /// `\@list` or a list as an array literal, or as an `ARRAY[…]` for a statement.
    pub(super) fn array_literal(&mut self, value: &Scalar, is_constructor: bool, depth: usize) -> Run<String> {
        if depth > 6 {
            return self.die("number of array dimensions exceeds the maximum allowed (6)");
        }
        let Scalar::Ref(Target::Array(array)) = value else {
            return Ok(match value {
                Scalar::Undef => "NULL".to_owned(),
                value if is_constructor => crate::quote_literal(&value.to_text()),
                value if depth == 0 => value.to_text(),
                value => format!("\"{}\"", value.to_text().replace('\\', "\\\\").replace('"', "\\\"")),
            });
        };
        let mut parts = Vec::new();
        let slots = array.items.borrow().clone();
        for slot in slots {
            parts.push(self.array_literal(&slot.get(), is_constructor, depth + 1)?);
        }
        self.room(parts.iter().map(String::len).sum())?;
        let inside = parts.join(", ");
        Ok(match (is_constructor, depth) {
            (false, _) => format!("{{{inside}}}"),
            (true, 0) => format!("ARRAY[{inside}]"),
            (true, _) => format!("[{inside}]"),
        })
    }

    pub(super) fn decoded_bytes(&self, value: &Scalar) -> Scalar {
        Scalar::text(binary_text(&unhexed(&value.to_text())))
    }

    pub(super) fn encoded_bytes(&self, value: &Scalar) -> Scalar {
        Scalar::text(hex_bytes(&text_bytes(&value.to_text())))
    }

    pub(super) fn return_next(&mut self, value: &Scalar) -> Run<()> {
        let row = data_of(self, value, 0, false)?;
        self.add_row(row)
    }

    /// A row of the database as a hash.
    pub(super) fn row_reference(&mut self, columns: &[String], row: Vec<crate::Data>) -> Run<Scalar> {
        let mut slots = Vec::with_capacity(columns.len() * 2);
        for (name, value) in columns.iter().zip(row) {
            slots.push(Slot::new(Scalar::text(name.as_str())));
            slots.push(Slot::new(super::value_of(self, &value)?));
        }
        let entries = entries_of(&mut slots.into_iter());
        Ok(self.hash_reference(entries))
    }
}

/// Whether the text is a number and nothing else.
pub(super) fn is_number(text: &str) -> bool {
    leading_number(text).1
}
