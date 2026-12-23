//! Tcl's commands over texts: `string`, `format`, `scan`, `regexp`, `regsub`, `binary` and `clock`.

use super::commands::{place, span};
use super::run::{Interpreter, Run, fail, or_fail, usage};
use super::value::{Value, truth_word};
use crate::calendar::{self, Moment};
use crate::counted::Text;
use crate::pattern::group_text;
use crate::text::Layout;

/// Whether `text` fits a pattern of `*`, `?`, `[a-z]` and `\x`.
pub(super) fn fits_glob(pattern: &str, text: &str, ignores_case: bool) -> bool {
    let letters = |text: &str| -> Vec<char> { if ignores_case { text.to_lowercase().chars().collect() } else { text.chars().collect() } };
    let (pattern, text) = (letters(pattern), letters(text));
    let (mut at, mut here) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    loop {
        let step = match pattern.get(at) {
            Some('*') => {
                star = Some((at + 1, here));
                at += 1;
                continue;
            }
            None if here == text.len() => return true,
            None => None,
            Some(mark) => text.get(here).and_then(|letter| fits_one(&pattern, at, *mark, *letter)),
        };
        match (step, &mut star) {
            (Some(next), _) => {
                at = next;
                here += 1;
            }
            (None, Some((after, from))) if *from < text.len() => {
                *from += 1;
                (at, here) = (*after, *from);
            }
            _ => return false,
        }
    }
}

/// Where the pattern goes on after `letter` fits its part at `at`.
fn fits_one(pattern: &[char], at: usize, mark: char, letter: char) -> Option<usize> {
    match mark {
        '?' => Some(at + 1),
        '\\' => pattern.get(at + 1).filter(|escaped| **escaped == letter).map(|_| at + 2),
        '[' => {
            let mut next = at + 1;
            let mut fits = false;
            while let Some(first) = pattern.get(next).filter(|mark| **mark != ']') {
                let last = match (pattern.get(next + 1), pattern.get(next + 2)) {
                    (Some('-'), Some(last)) if *last != ']' => {
                        next += 2;
                        *last
                    }
                    _ => *first,
                };
                fits |= (*first.min(&last)..=*first.max(&last)).contains(&letter);
                next += 1;
            }
            fits.then_some(next + 1)
        }
        plain => (plain == letter).then_some(at + 1),
    }
}

fn is_class(class: &str, text: &str) -> Option<bool> {
    let all = |fits: fn(char) -> bool| text.chars().all(fits);
    let number = Value::from(text).numeric();
    Some(match class {
        "alnum" => all(char::is_alphanumeric),
        "alpha" => all(char::is_alphabetic),
        "ascii" => text.is_ascii(),
        "control" => all(char::is_control),
        "digit" => all(|letter| letter.is_ascii_digit()),
        "graph" => all(|letter| !letter.is_whitespace() && !letter.is_control()),
        "lower" => all(char::is_lowercase),
        "upper" => all(char::is_uppercase),
        "print" => all(|letter| !letter.is_control()),
        "punct" => all(|letter| !letter.is_alphanumeric() && !letter.is_whitespace() && !letter.is_control()),
        "space" => all(char::is_whitespace),
        "wordchar" => all(|letter| letter.is_alphanumeric() || letter == '_'),
        "xdigit" => all(|letter| letter.is_ascii_hexdigit()),
        "boolean" => text.is_empty() || Value::from(text).boolean().is_ok(),
        "true" => text.is_empty() || truth_word(text) == Some(true) || matches!(number, Some(Value::Integer(1))),
        "false" => text.is_empty() || truth_word(text) == Some(false) || matches!(number, Some(Value::Integer(0))),
        "double" => text.is_empty() || number.is_some(),
        "entier" => text.is_empty() || matches!(number, Some(Value::Integer(_))),
        "integer" | "wideinteger" => {
            let bits = if class == "integer" { 32 } else { 64 };
            text.is_empty() || matches!(number, Some(Value::Integer(number)) if number.unsigned_abs() < 1 << bits)
        }
        "list" => Value::from(text).to_list().is_ok(),
        "dict" => Value::from(text).to_dict().is_ok(),
        _ => return None,
    })
}

fn bytes_at(text: &str, letters: std::ops::Range<usize>) -> std::ops::Range<usize> {
    if text.is_ascii() {
        return letters.start.min(text.len())..letters.end.min(text.len());
    }
    let byte = |letter: usize| text.char_indices().nth(letter).map_or(text.len(), |(at, _)| at);
    byte(letters.start)..byte(letters.end)
}

fn length_of(text: &str) -> usize {
    if text.is_ascii() { text.len() } else { text.chars().count() }
}

impl Interpreter<'_> {
    pub(super) fn text_command(&mut self, name: &str, words: &[Value]) -> Run<Value> {
        match name {
            "string" => match words.split_first() {
                Some((what, rest)) => self.string(&what.to_text(), rest),
                None => usage("string subcommand ?arg ...?"),
            },
            "format" => match words.split_first() {
                Some((format, values)) => self.formatted(&format.to_text(), values),
                None => usage("format formatString ?arg ...?"),
            },
            "scan" => self.scan(words),
            "regexp" => self.find_pattern(words),
            "regsub" => self.replace_pattern(words),
            "binary" => self.binary(words),
            "clock" => self.clock(words),
            _ => match words {
                [what, .., text] if matches!(&*what.to_text(), "convertto" | "convertfrom") => {
                    let text = text.to_text();
                    Ok(Value::text(if &*what.to_text() == "convertto" {
                        text.bytes().map(char::from).collect::<String>()
                    } else {
                        String::from_utf8_lossy(&binary_bytes(&text)).into_owned()
                    }))
                }
                _ => Ok("utf-8".into()),
            },
        }
    }

    fn string(&mut self, what: &str, words: &[Value]) -> Run<Value> {
        let first = words.first().map_or_else(|| Text::from(""), Value::to_text);
        self.spend(first.len() as u64 / 32)?;
        self.room(first.len())?;
        match (what, words) {
            ("length", [_]) => Ok(Value::count(length_of(&first))),
            ("bytelength", [_]) => Ok(Value::count(first.len())),
            ("index", [_, index]) => {
                let at = place(index, length_of(&first))?;
                let letter = usize::try_from(at).ok().and_then(|at| if first.is_ascii() { first.as_bytes().get(at).map(|byte| char::from(*byte)) } else { first.chars().nth(at) });
                Ok(letter.map_or_else(Value::default, |letter| Value::text(letter.to_string())))
            }
            ("range", [_, from, to]) => {
                let length = length_of(&first);
                let range = bytes_at(&first, span(place(from, length)?, place(to, length)?, length));
                Ok(Value::from(first.get(range).unwrap_or_default()))
            }
            ("replace", [_, from, to, rest @ ..]) => {
                let length = length_of(&first);
                let (from, to) = (place(from, length)?, place(to, length)?);
                if to < from.max(0) || from >= length as i128 {
                    return Ok(Value::Text(first));
                }
                let range = bytes_at(&first, span(from, to, length));
                let new = rest.first().map_or_else(|| Text::from(""), Value::to_text);
                let mut text = first.to_string();
                text.replace_range(range, &new);
                Ok(Value::text(text))
            }
            ("insert", [_, index, new]) => {
                let length = length_of(&first);
                let is_from_end = index.to_text().starts_with("end");
                let at = usize::try_from((place(index, length)? + i128::from(is_from_end)).max(0)).unwrap_or(usize::MAX).min(length);
                let mut text = first.to_string();
                text.insert_str(bytes_at(&first, at..at).start, &new.to_text());
                Ok(Value::text(text))
            }
            ("equal" | "compare", [options @ .., left, right]) => {
                let (mut left, mut right) = (left.to_text().to_string(), right.to_text().to_string());
                let mut options = options.iter();
                while let Some(option) = options.next() {
                    match &*option.to_text() {
                        "-nocase" => (left, right) = (left.to_lowercase(), right.to_lowercase()),
                        "-length" => {
                            let most = or_fail(options.next().map_or(Ok(-1), Value::integer))?;
                            if let Ok(most) = usize::try_from(most) {
                                left = left.chars().take(most).collect();
                                right = right.chars().take(most).collect();
                            }
                        }
                        other => return fail(format!("bad option \"{other}\": must be -nocase or -length")),
                    }
                }
                Ok(Value::Integer(if what == "equal" { i128::from(left == right) } else { left.cmp(&right) as i128 }))
            }
            ("match", [options @ .., pattern, text]) if options.len() < 2 => {
                Ok(Value::truth(fits_glob(&pattern.to_text(), &text.to_text(), !options.is_empty())))
            }
            ("first" | "last", [_, text, rest @ ..]) => {
                let text = text.to_text();
                let length = length_of(&text);
                let limit = rest.first().map(|index| place(index, length)).transpose()?;
                let found = if first.is_empty() {
                    None
                } else if what == "first" {
                    let start = usize::try_from(limit.unwrap_or(0).max(0)).unwrap_or(usize::MAX).min(length);
                    let start = bytes_at(&text, start..start).start;
                    text.get(start..).and_then(|rest| rest.find(&*first)).map(|at| start + at)
                } else {
                    let end = usize::try_from(limit.map_or(length as i128, |last| last + 1).max(0)).unwrap_or(usize::MAX).min(length);
                    let end = bytes_at(&text, end..end).start;
                    text.get(..end).and_then(|before| before.rfind(&*first))
                };
                Ok(found.map_or(Value::Integer(-1), |at| Value::count(length_of(text.get(..at).unwrap_or_default()))))
            }
            ("tolower" | "toupper" | "totitle", [_, rest @ ..]) => {
                let change = |part: &str| match what {
                    "tolower" => part.to_lowercase(),
                    "toupper" => part.to_uppercase(),
                    _ => {
                        let mut letters = part.chars();
                        letters.next().map_or_else(String::new, |first| first.to_uppercase().to_string() + &letters.as_str().to_lowercase())
                    }
                };
                if rest.is_empty() {
                    return Ok(Value::text(change(&first)));
                }
                let length = length_of(&first);
                let from = place(rest.first().unwrap_or(&Value::Integer(0)), length)?;
                let to = rest.get(1).map(|last| place(last, length)).transpose()?.unwrap_or(from);
                let range = bytes_at(&first, span(from, to, length));
                let mut text = first.to_string();
                let new = change(first.get(range.clone()).unwrap_or_default());
                text.replace_range(range, &new);
                Ok(Value::text(text))
            }
            ("trim" | "trimleft" | "trimright", [_, rest @ ..]) => {
                let marks = rest.first().map(Value::to_text);
                let is_mark = |letter: char| marks.as_ref().map_or(letter.is_whitespace() || letter == '\0', |marks| marks.contains(letter));
                Ok(Value::from(match what {
                    "trim" => first.trim_matches(is_mark),
                    "trimleft" => first.trim_start_matches(is_mark),
                    _ => first.trim_end_matches(is_mark),
                }))
            }
            ("repeat", [_, count]) => {
                let count = usize::try_from(or_fail(count.integer())?.max(0)).unwrap_or(usize::MAX);
                self.room(first.len().saturating_mul(count))?;
                Ok(Value::text(first.repeat(count)))
            }
            ("reverse", [_]) => Ok(Value::text(first.chars().rev().collect::<String>())),
            ("cat", _) => {
                let mut text = String::new();
                for word in words {
                    let word = word.to_text();
                    self.room(text.len() + word.len())?;
                    text.push_str(&word);
                }
                Ok(Value::text(text))
            }
            ("map", [options @ .., pairs, text]) => {
                let ignores_case = !options.is_empty();
                let pairs = or_fail(pairs.to_list())?;
                let (pairs, odd) = pairs.items().as_chunks::<2>();
                if !odd.is_empty() {
                    return fail("char map list unbalanced");
                }
                let pairs: Vec<(Text, Text)> = pairs.iter().map(|[from, to]| (from.to_text(), to.to_text())).collect();
                let text = text.to_text();
                self.spend((text.len() as u64).saturating_mul(pairs.len() as u64) / 8)?;
                let mut out = String::with_capacity(text.len());
                let mut rest: &str = &text;
                while let Some(letter) = rest.chars().next() {
                    let found = pairs.iter().find(|(from, _)| {
                        !from.is_empty()
                            && rest.get(..from.len()).is_some_and(|start| *start == **from || ignores_case && start.to_lowercase() == from.to_lowercase())
                    });
                    match found {
                        Some((from, to)) => {
                            out.push_str(to);
                            rest = rest.get(from.len()..).unwrap_or_default();
                            self.room(out.len())?;
                        }
                        None => {
                            out.push(letter);
                            rest = rest.get(letter.len_utf8()..).unwrap_or_default();
                        }
                    }
                }
                Ok(Value::text(out))
            }
            ("is", [class, options @ .., text]) => {
                let (class, text) = (class.to_text(), text.to_text());
                let is_strict = options.iter().any(|option| &*option.to_text() == "-strict");
                if is_strict && text.is_empty() {
                    return Ok(Value::truth(false));
                }
                match is_class(&class, &text) {
                    Some(fits) => Ok(Value::truth(fits)),
                    None => fail(format!("bad class \"{}\"", &*class)),
                }
            }
            ("wordstart" | "wordend", [_, index]) => {
                let letters: Vec<char> = first.chars().collect();
                let at = usize::try_from(place(index, letters.len())?.max(0)).unwrap_or(0).min(letters.len());
                let is_word = |at: usize| letters.get(at).is_some_and(|letter| letter.is_alphanumeric() || *letter == '_');
                let mut edge = at;
                if what == "wordstart" {
                    while edge > 0 && is_word(at) && is_word(edge - 1) {
                        edge -= 1;
                    }
                } else {
                    while is_word(edge) {
                        edge += 1;
                    }
                    edge = edge.max((at + 1).min(letters.len()));
                }
                Ok(Value::count(edge))
            }
            _ => fail(format!(
                "unknown or ambiguous subcommand \"{what}\": must be bytelength, cat, compare, equal, first, index, insert, is, last, length, map, match, range, repeat, replace, reverse, tolower, totitle, toupper, trim, trimleft, trimright, wordend, or wordstart"
            )),
        }
    }

    fn formatted(&mut self, format: &str, values: &[Value]) -> Run<Value> {
        let mut out = String::new();
        let mut rest = format;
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
            if digits > 0 && rest.get(digits..).is_some_and(|after| after.starts_with('$')) {
                next = rest.get(..digits).and_then(|digits| digits.parse::<usize>().ok()).unwrap_or(1).saturating_sub(1);
                rest = rest.get(digits + 1..).unwrap_or_default();
            }
            let mut star = || {
                let value = values.get(next).and_then(|value| value.integer().ok()).unwrap_or(0);
                next += 1;
                value.clamp(-(1 << 20), 1 << 20) as i64
            };
            let Some((layout, used)) = Layout::parse_printf(rest, &mut star) else {
                return fail("format string ended in middle of field specifier");
            };
            let is_wide = rest.get(..used).unwrap_or_default().contains('l');
            rest = rest.get(used..).unwrap_or_default();
            let Some(value) = values.get(next) else { return fail("not enough arguments for all format specifiers") };
            next += 1;
            self.room(out.len() + layout.width.max(layout.precision.unwrap_or(0)))?;
            match layout.kind {
                Some('s') => out.push_str(&layout.text(&value.to_text())),
                Some('c') => {
                    let letter = u32::try_from(or_fail(value.integer())?).ok().and_then(char::from_u32).unwrap_or('\u{fffd}');
                    out.push_str(&layout.text(&letter.to_string()));
                }
                Some(kind @ ('d' | 'i' | 'u' | 'x' | 'X' | 'o' | 'b')) => {
                    let number = match value.numeric() {
                        Some(Value::Number(number)) if number.is_finite() => number as i128,
                        _ => or_fail(value.integer())?,
                    };
                    let is_signed = matches!(kind, 'd' | 'i');
                    let number = match (is_signed, is_wide) {
                        (true, _) => number,
                        (false, true) => i128::from(number as u64),
                        (false, false) => i128::from(number as u32),
                    };
                    let kind = if matches!(kind, 'i' | 'u') { 'd' } else { kind };
                    out.push_str(&Layout { kind: Some(kind), ..layout }.integer(number));
                }
                Some('e' | 'E' | 'f' | 'g' | 'G') => out.push_str(&layout.float(or_fail(value.number())?)),
                Some(other) => return fail(format!("bad field specifier \"{other}\"")),
                None => return fail("format string ended in middle of field specifier"),
            }
        }
        out.push_str(rest);
        Ok(Value::text(out))
    }

    fn scan(&mut self, words: &[Value]) -> Run<Value> {
        let [text, format, names @ ..] = words else { return usage("scan string format ?varName ...?") };
        let (text, format) = (text.to_text(), format.to_text());
        let mut rest: &str = &text;
        let mut marks = format.chars().peekable();
        let mut found: Vec<Option<Value>> = Vec::new();
        let mut is_over = false;
        while let Some(mark) = marks.next() {
            if mark.is_whitespace() {
                rest = rest.trim_start();
                continue;
            }
            if mark != '%' || marks.next_if_eq(&'%').is_some() {
                match rest.strip_prefix(mark) {
                    Some(after) if !is_over => rest = after,
                    _ => is_over = true,
                }
                continue;
            }
            let is_skipped = marks.next_if_eq(&'*').is_some();
            let mut width = 0usize;
            while let Some(digit) = marks.next_if(char::is_ascii_digit) {
                width = width.saturating_mul(10).saturating_add(digit as usize - '0' as usize);
            }
            while marks.next_if(|size| matches!(size, 'l' | 'h' | 'L')).is_some() {}
            let Some(kind) = marks.next() else { return fail("bad scan conversion character") };
            let width = if width == 0 { usize::MAX } else { width };
            if !matches!(kind, 'c' | '[' | 'n') {
                rest = rest.trim_start();
            }
            let take = |rest: &str, fits: &dyn Fn(usize, char) -> bool| {
                rest.char_indices().enumerate().take(width).find(|(count, (_, letter))| !fits(*count, *letter)).map_or_else(
                    || rest.char_indices().nth(width).map_or(rest.len(), |(at, _)| at),
                    |(_, (at, _))| at,
                )
            };
            let sign = |count: usize, letter: char| count == 0 && matches!(letter, '+' | '-');
            let (length, value) = match kind {
                'd' | 'u' | 'i' => {
                    let length = take(rest, &|count, letter| sign(count, letter) || letter.is_ascii_digit());
                    let digits = rest.get(..length).unwrap_or_default();
                    (length, digits.trim_start_matches('+').parse::<i128>().ok().map(Value::Integer))
                }
                'x' | 'X' | 'o' | 'b' => {
                    let radix = match kind {
                        'o' => 8,
                        'b' => 2,
                        _ => 16,
                    };
                    let prefix = if radix == 16 && rest.to_ascii_lowercase().starts_with("0x") { 2 } else { 0 };
                    let digits = rest.get(prefix..).unwrap_or_default();
                    let length = take(digits, &|_, letter| letter.is_digit(radix));
                    (prefix + length, i128::from_str_radix(digits.get(..length).unwrap_or_default(), radix).ok().map(Value::Integer))
                }
                'e' | 'f' | 'g' | 'E' | 'G' => {
                    let mut length = take(rest, &|count, letter| sign(count, letter) || letter.is_ascii_digit() || matches!(letter, '.' | 'e' | 'E' | '+' | '-'));
                    while length > 0 && rest.get(..length).is_some_and(|text| text.parse::<f64>().is_err()) {
                        length -= 1;
                    }
                    (length, rest.get(..length).and_then(|text| text.parse::<f64>().ok()).map(Value::Number))
                }
                's' => {
                    let length = take(rest, &|_, letter| !letter.is_whitespace());
                    (length, (length > 0).then(|| Value::from(rest.get(..length).unwrap_or_default())))
                }
                'c' => {
                    let letter = rest.chars().next();
                    (letter.map_or(0, char::len_utf8), letter.map(|letter| Value::Integer(i128::from(u32::from(letter)))))
                }
                'n' => (0, Some(Value::count(length_of(&text) - length_of(rest)))),
                '[' => {
                    let is_negated = marks.next_if_eq(&'^').is_some();
                    let mut set = vec!['['];
                    set.extend(marks.next_if_eq(&']').map(|_| ']'));
                    let has_bracket = set.len() > 1;
                    set.truncate(1);
                    set.extend(marks.by_ref().take_while(|mark| *mark != ']'));
                    set.push(']');
                    let length = take(rest, &|_, letter| (fits_one(&set, 0, '[', letter).is_some() || has_bracket && letter == ']') != is_negated);
                    (length, (length > 0).then(|| Value::from(rest.get(..length).unwrap_or_default())))
                }
                other => return fail(format!("bad scan conversion character \"{other}\"")),
            };
            let value = value.filter(|_| !is_over);
            is_over |= value.is_none();
            if value.is_some() {
                rest = rest.get(length..).unwrap_or_default();
            }
            if !is_skipped {
                found.push(value);
            }
        }
        if names.is_empty() {
            return Ok(Value::list(found.into_iter().map(Option::unwrap_or_default).collect()));
        }
        if names.len() != found.len() {
            return fail("different numbers of variable names and field specifiers");
        }
        let count = found.iter().flatten().count();
        for (name, value) in names.iter().zip(found) {
            if let Some(value) = value {
                self.write(&name.to_text(), value)?;
            }
        }
        Ok(if count == 0 && text.is_empty() { Value::Integer(-1) } else { Value::count(count) })
    }

    fn find_pattern(&mut self, words: &[Value]) -> Run<Value> {
        let (mut flags, mut is_all, mut is_inline, mut gives_places, mut start) = (String::new(), false, false, false, None);
        let mut rest = words;
        while let Some((first, after)) = rest.split_first() {
            rest = after;
            match &*first.to_text() {
                "-nocase" => flags.push('i'),
                "-line" => flags.push_str("ml"),
                "-lineanchor" => flags.push('m'),
                "-linestop" => flags.push('l'),
                "-expanded" => flags.push('x'),
                "-all" => is_all = true,
                "-inline" => is_inline = true,
                "-indices" => gives_places = true,
                "-start" => {
                    start = rest.first().cloned();
                    rest = rest.get(1..).unwrap_or_default();
                }
                "--" => break,
                option if option.starts_with('-') && words.len() > 2 && after.len() >= 2 => return fail(format!("bad option \"{option}\": must be -all, -expanded, -indices, -inline, -line, -lineanchor, -linestop, -nocase, -start, or --")),
                _ => {
                    rest = words.get(words.len() - after.len() - 1..).unwrap_or_default();
                    break;
                }
            }
        }
        let [pattern, text, names @ ..] = rest else {
            return usage("regexp ?-option ...? exp string ?matchVar? ?subMatchVar ...?");
        };
        let (pattern, text) = (self.pattern(&pattern.to_text(), &flags)?, text.to_text());
        let start = self.start_of(start.as_ref(), &text)?;
        let mut all = Vec::new();
        let mut from = start;
        while from <= text.len() {
            let Some(spans) = self.matched(|steps| pattern.find(&text, from, false, steps))? else { break };
            let (at, end) = spans.first().copied().flatten().unwrap_or((text.len(), text.len()));
            all.push(spans);
            if !is_all {
                break;
            }
            from = if end > at { end } else { end + text.get(end..).and_then(|rest| rest.chars().next()).map_or(1, char::len_utf8) };
        }
        let shown = |spans: &crate::pattern::Spans, group: usize| {
            if !gives_places {
                return Value::from(group_text(&text, spans, group).unwrap_or_default());
            }
            let (from, to) = match spans.get(group).copied().flatten() {
                Some((from, to)) => {
                    let start = length_of(text.get(..from).unwrap_or_default()) as i128;
                    (start, start + length_of(text.get(from..to).unwrap_or_default()) as i128 - 1)
                }
                None => (-1, -1),
            };
            Value::list(vec![Value::Integer(from), Value::Integer(to)])
        };
        if is_inline {
            if !names.is_empty() {
                return fail("regexp match variables not allowed when using -inline");
            }
            return Ok(Value::list(all.iter().flat_map(|spans| (0..spans.len()).map(|group| shown(spans, group)).collect::<Vec<_>>()).collect()));
        }
        if let Some(last) = all.last() {
            for (group, name) in names.iter().enumerate() {
                self.write(&name.to_text(), shown(last, group))?;
            }
        }
        Ok(Value::count(all.len()))
    }

    fn start_of(&self, index: Option<&Value>, text: &str) -> Run<usize> {
        let Some(index) = index else { return Ok(0) };
        let length = length_of(text);
        let at = usize::try_from(place(index, length)?.max(0)).unwrap_or(usize::MAX).min(length);
        Ok(bytes_at(text, at..at).start)
    }

    fn replace_pattern(&mut self, words: &[Value]) -> Run<Value> {
        let (mut flags, mut is_all, mut calls, mut start) = (String::new(), false, false, None);
        let mut rest = words;
        while let Some((first, after)) = rest.split_first() {
            rest = after;
            match &*first.to_text() {
                "-nocase" => flags.push('i'),
                "-line" => flags.push_str("ml"),
                "-lineanchor" => flags.push('m'),
                "-linestop" => flags.push('l'),
                "-expanded" => flags.push('x'),
                "-all" => is_all = true,
                "-command" => calls = true,
                "-start" => {
                    start = rest.first().cloned();
                    rest = rest.get(1..).unwrap_or_default();
                }
                "--" => break,
                _ => {
                    rest = words.get(words.len() - after.len() - 1..).unwrap_or_default();
                    break;
                }
            }
        }
        let [pattern, text, new, names @ ..] = rest else {
            return usage("regsub ?-option ...? exp string subSpec ?varName?");
        };
        let (pattern, text, written) = (self.pattern(&pattern.to_text(), &flags)?, text.to_text(), new.to_text());
        let start = self.start_of(start.as_ref(), &text)?;
        let mut out = String::new();
        let (mut copied, mut from, mut count) = (0, start, 0);
        while from <= text.len() {
            let Some(spans) = self.matched(|steps| pattern.find(&text, from, false, steps))? else { break };
            let (at, end) = spans.first().copied().flatten().unwrap_or((text.len(), text.len()));
            out.push_str(text.get(copied..at).unwrap_or_default());
            if calls {
                let mut call = or_fail(new.to_list())?.items().to_vec();
                call.extend((0..spans.len()).map(|group| Value::from(group_text(&text, &spans, group).unwrap_or_default())));
                out.push_str(&self.call(call)?.to_text());
            } else {
                let mut letters = written.chars();
                while let Some(letter) = letters.next() {
                    match letter {
                        '&' => out.push_str(group_text(&text, &spans, 0).unwrap_or_default()),
                        '\\' => match letters.next() {
                            Some(digit) if digit.is_ascii_digit() => {
                                out.push_str(group_text(&text, &spans, digit as usize - '0' as usize).unwrap_or_default());
                            }
                            Some(mark @ ('&' | '\\')) => out.push(mark),
                            Some(other) => out.extend(['\\', other]),
                            None => out.push('\\'),
                        },
                        letter => out.push(letter),
                    }
                }
            }
            self.room(out.len() + text.len())?;
            copied = end;
            count += 1;
            if !is_all {
                break;
            }
            from = if end > at { end } else { end + text.get(end..).and_then(|rest| rest.chars().next()).map_or(1, char::len_utf8) };
        }
        out.push_str(text.get(copied..).unwrap_or_default());
        match names.first() {
            Some(name) => {
                self.write(&name.to_text(), Value::text(out))?;
                Ok(Value::Integer(count))
            }
            None => Ok(Value::text(out)),
        }
    }

    fn binary(&mut self, words: &[Value]) -> Run<Value> {
        const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let Some((what, rest)) = words.split_first() else { return usage("binary subcommand ?arg ...?") };
        let what = what.to_text();
        let kind = rest.first().map_or_else(|| Text::from(""), Value::to_text);
        let data = rest.last().map_or_else(|| Text::from(""), Value::to_text);
        self.room(data.len().saturating_mul(4))?;
        match (&*what, &*kind) {
            ("encode", "hex") => Ok(Value::text(binary_bytes(&data).iter().map(|byte| format!("{byte:02x}")).collect::<String>())),
            ("decode", "hex") => {
                let digits: Vec<u8> = data.chars().filter_map(|digit| digit.to_digit(16)).map(|digit| digit as u8).collect();
                Ok(Value::text(digits.as_chunks::<2>().0.iter().map(|[high, low]| char::from(high << 4 | low)).collect::<String>()))
            }
            ("encode", "base64") => {
                let mut out = String::new();
                for group in binary_bytes(&data).chunks(3) {
                    let bits = group.iter().chain([&0, &0]).take(3).fold(0u32, |bits, byte| bits << 8 | u32::from(*byte));
                    for at in 0..4 {
                        let digit = DIGITS.get((bits >> (18 - at * 6) & 63) as usize).copied().unwrap_or(b'A');
                        out.push(if at <= group.len() { char::from(digit) } else { '=' });
                    }
                }
                Ok(Value::text(out))
            }
            ("decode", "base64") => {
                let mut out = String::new();
                let (mut bits, mut count) = (0u32, 0);
                for letter in data.bytes().filter(|letter| !letter.is_ascii_whitespace() && *letter != b'=') {
                    let Some(digit) = DIGITS.iter().position(|known| *known == letter) else {
                        return fail(format!("invalid base64 character \"{}\"", char::from(letter)));
                    };
                    bits = bits << 6 | digit as u32;
                    count += 6;
                    if count >= 8 {
                        count -= 8;
                        out.push(char::from((bits >> count) as u8));
                    }
                }
                Ok(Value::text(out))
            }
            ("format", _) => self.binary_format(&kind, rest.get(1..).unwrap_or_default()),
            ("scan", _) => match rest {
                [data, format, names @ ..] => self.binary_scan(&data.to_text(), &format.to_text(), names),
                _ => usage("binary scan value formatString ?varName ...?"),
            },
            _ => fail(format!("unknown or ambiguous subcommand \"{}\": must be decode, encode, format, or scan", &*what)),
        }
    }

    fn binary_format(&mut self, format: &str, values: &[Value]) -> Run<Value> {
        let mut values = values.iter();
        let mut out: Vec<u8> = Vec::new();
        for (letter, count) in fields(format) {
            if let Some(Some(count)) = count {
                self.room(count.saturating_mul(8))?;
            }
            if letter == 'x' {
                out.resize(out.len() + count.flatten().unwrap_or(1), 0);
                continue;
            }
            let Some(value) = values.next() else { return fail("not enough arguments for all format specifiers") };
            match letter {
                'a' | 'A' => {
                    let bytes = binary_bytes(&value.to_text());
                    let length = match count {
                        None => 1,
                        Some(None) => bytes.len(),
                        Some(Some(length)) => length,
                    };
                    let start = out.len();
                    out.extend(bytes.iter().take(length));
                    out.resize(start + length, if letter == 'A' { b' ' } else { 0 });
                }
                'H' | 'h' => {
                    let digits: Vec<u8> = value.to_text().chars().filter_map(|digit| digit.to_digit(16)).map(|digit| digit as u8).collect();
                    let length = match count {
                        None => 1,
                        Some(None) => digits.len(),
                        Some(Some(length)) => length,
                    };
                    let digits: Vec<u8> = digits.into_iter().chain(std::iter::repeat(0)).take(length).collect();
                    for pair in digits.chunks(2) {
                        let (first, second) = (pair.first().copied().unwrap_or(0), pair.get(1).copied().unwrap_or(0));
                        out.push(if letter == 'H' { first << 4 | second } else { second << 4 | first });
                    }
                }
                _ => {
                    let Some((size, is_big, is_float)) = number_field(letter) else { return fail(format!("bad field specifier \"{letter}\"")) };
                    let listed;
                    let items: &[Value] = match count {
                        None => std::slice::from_ref(value),
                        Some(count) => {
                            listed = or_fail(value.to_list())?;
                            let wanted = count.unwrap_or(listed.items().len());
                            match listed.items().get(..wanted) {
                                Some(items) => items,
                                None => return fail("number of elements in list does not match count"),
                            }
                        }
                    };
                    for item in items {
                        let bits = match (is_float, size) {
                            (true, 4) => u64::from((or_fail(item.number())? as f32).to_bits()),
                            (true, _) => or_fail(item.number())?.to_bits(),
                            (false, _) => or_fail(item.integer())? as u64,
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
        Ok(Value::text(out.into_iter().map(char::from).collect::<String>()))
    }

    fn binary_scan(&mut self, data: &str, format: &str, names: &[Value]) -> Run<Value> {
        let bytes = binary_bytes(data);
        let mut rest: &[u8] = &bytes;
        let mut names = names.iter();
        let mut done_fields = 0;
        for (letter, count) in fields(format) {
            if letter == 'x' {
                rest = rest.get(count.flatten().unwrap_or(1).min(rest.len())..).unwrap_or_default();
                continue;
            }
            let (value, used) = match letter {
                'a' | 'A' => {
                    let length = match count {
                        None => 1,
                        Some(None) => rest.len(),
                        Some(Some(length)) => length,
                    };
                    let Some(part) = rest.get(..length) else { break };
                    let part = if letter == 'A' { part.trim_ascii_end() } else { part };
                    (Value::text(part.iter().map(|byte| char::from(*byte)).collect::<String>()), length)
                }
                'H' | 'h' => {
                    let digits = match count {
                        None => 1,
                        Some(None) => rest.len() * 2,
                        Some(Some(digits)) => digits,
                    };
                    let used = digits.div_ceil(2);
                    let Some(part) = rest.get(..used) else { break };
                    let mut text = String::new();
                    for byte in part {
                        let shown = format!("{byte:02x}");
                        text.push_str(&if letter == 'H' { shown } else { shown.chars().rev().collect() });
                    }
                    text.truncate(digits);
                    (Value::text(text), used)
                }
                _ => {
                    let Some((size, is_big, is_float)) = number_field(letter) else { return fail(format!("bad field specifier \"{letter}\"")) };
                    let wanted = match count {
                        None => 1,
                        Some(None) => rest.len() / size,
                        Some(Some(wanted)) => wanted,
                    };
                    let Some(part) = rest.get(..wanted.saturating_mul(size)) else { break };
                    let numbers = part.chunks(size).map(|chunk| {
                        let join = |bits: u64, byte: &u8| bits << 8 | u64::from(*byte);
                        let bits = if is_big { chunk.iter().fold(0, join) } else { chunk.iter().rev().fold(0, join) };
                        let unused = 64 - size as u32 * 8;
                        match (is_float, size) {
                            (true, 4) => Value::Number(f64::from(f32::from_bits(bits as u32))),
                            (true, _) => Value::Number(f64::from_bits(bits)),
                            _ => Value::Integer(i128::from((bits << unused) as i64 >> unused)),
                        }
                    });
                    let mut numbers: Vec<Value> = numbers.collect();
                    let value = if count.is_none() { numbers.pop().unwrap_or_default() } else { Value::list(numbers) };
                    (value, wanted * size)
                }
            };
            let Some(name) = names.next() else { return fail("not enough arguments for all format specifiers") };
            self.write(&name.to_text(), value)?;
            rest = rest.get(used..).unwrap_or_default();
            done_fields += 1;
        }
        Ok(Value::count(done_fields))
    }

    fn clock(&mut self, words: &[Value]) -> Run<Value> {
        let Some((what, rest)) = words.split_first() else { return usage("clock subcommand ?arg ...?") };
        let now = self.host.now();
        let option = |name: &str| rest.windows(2).find(|pair| pair.first().is_some_and(|known| &*known.to_text() == name)).and_then(|pair| pair.get(1)).map(Value::to_text);
        let seconds_of = |value: &Value| or_fail(value.integer()).map(|seconds| seconds.clamp(-100_000_000_000, 100_000_000_000) as i64);
        match (&*what.to_text(), rest) {
            ("seconds", _) => Ok(Value::Integer(now as i128)),
            ("milliseconds", _) => Ok(Value::Integer((now * 1e3) as i128)),
            ("microseconds" | "clicks", _) => Ok(Value::Integer((now * 1e6) as i128)),
            ("format", [time, ..]) => {
                let format = option("-format").unwrap_or_else(|| Text::from("%a %b %d %H:%M:%S %Z %Y"));
                Ok(Value::text(Moment::of(seconds_of(time)? * 1000).formatted(&format)))
            }
            ("scan", [text, ..]) => {
                let text = text.to_text();
                let found = match option("-format") {
                    Some(format) => scanned_time(&text, &format),
                    None => calendar::parse(&text).map(|milliseconds| milliseconds.div_euclid(1000)),
                };
                match found {
                    Some(seconds) => Ok(Value::Integer(seconds.into())),
                    None => fail(format!("unable to convert date-time string \"{}\"", &*text)),
                }
            }
            ("add", [time, steps @ ..]) => {
                let mut seconds = seconds_of(time)?;
                for [count, unit] in steps.as_chunks::<2>().0 {
                    if count.to_text().starts_with('-') && count.integer().is_err() {
                        continue;
                    }
                    let count = or_fail(count.integer())?.clamp(-10_000_000_000, 10_000_000_000) as i64;
                    let unit = unit.to_text();
                    let size = match unit.trim_end_matches('s') {
                        "second" | "sec" => 1,
                        "minute" | "min" => 60,
                        "hour" => 3600,
                        "day" => 86_400,
                        "week" => 604_800,
                        "month" | "year" => {
                            let count = count.clamp(-1_000_000, 1_000_000);
                            seconds = months_later(seconds, if unit.starts_with('y') { count * 12 } else { count });
                            continue;
                        }
                        other => return fail(format!("unknown unit \"{other}\", must be years, months, weeks, days, hours, minutes or seconds")),
                    };
                    seconds = seconds.saturating_add(count.saturating_mul(size));
                }
                Ok(Value::Integer(seconds.into()))
            }
            (other, _) => fail(format!("unknown or ambiguous subcommand \"{other}\": must be add, clicks, format, microseconds, milliseconds, scan, or seconds")),
        }
    }
}

fn months_later(seconds: i64, months: i64) -> i64 {
    let moment = Moment::of(seconds.clamp(-100_000_000_000, 100_000_000_000) * 1000);
    let total = moment.year * 12 + moment.month - 1 + months;
    let (year, month) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    let first = calendar::days_from_date(year, month, 1);
    let next = calendar::days_from_date(year + i64::from(month == 12), month % 12 + 1, 1);
    (first + moment.day.min(next - first) - 1) * 86_400 + moment.hour * 3600 + moment.minute * 60 + moment.second
}

/// Reads a time by a format of `strftime`'s letters.
fn scanned_time(text: &str, format: &str) -> Option<i64> {
    let (mut year, mut month, mut day, mut hour, mut minute, mut second) = (1970, 1, 1, 0, 0, 0);
    let mut is_afternoon = None;
    let mut zone = 0;
    let mut rest = text.trim_start();
    let expanded = format.replace("%T", "%H:%M:%S").replace("%D", "%m/%d/%Y").replace("%F", "%Y-%m-%d").replace("%R", "%H:%M");
    let mut marks = expanded.chars();
    while let Some(mark) = marks.next() {
        if mark.is_whitespace() {
            rest = rest.trim_start();
            continue;
        }
        if mark != '%' {
            rest = rest.strip_prefix(mark)?;
            continue;
        }
        let kind = marks.next()?;
        let mut number = |most: usize| {
            rest = rest.trim_start();
            let length = rest.bytes().take(most).take_while(u8::is_ascii_digit).count();
            let number = rest.get(..length)?.parse::<i64>().ok()?;
            rest = rest.get(length..)?;
            Some(number)
        };
        match kind {
            'Y' => year = number(4)?,
            'y' => {
                let short = number(2)?;
                year = short + if short < 69 { 2000 } else { 1900 };
            }
            'm' | 'N' => month = number(2)?,
            'd' | 'e' => day = number(2)?,
            'H' | 'k' | 'I' | 'l' => hour = number(2)?,
            'M' => minute = number(2)?,
            'S' => second = number(2)?,
            's' => return number(18),
            'b' | 'B' | 'h' | 'a' | 'A' => {
                let names: &[&str] = if matches!(kind, 'a' | 'A') { &calendar::DAY_NAMES } else { &calendar::MONTH_NAMES };
                let length = rest.find(|letter: char| !letter.is_alphabetic()).unwrap_or(rest.len());
                let word = rest.get(..length)?.to_lowercase();
                let at = names.iter().position(|name| word.len() >= 3 && name.to_lowercase().starts_with(&word))?;
                if !matches!(kind, 'a' | 'A') {
                    month = at as i64 + 1;
                }
                rest = rest.get(length..)?;
            }
            'p' | 'P' => {
                is_afternoon = Some(rest.get(..2)?.eq_ignore_ascii_case("pm"));
                rest = rest.get(2..)?;
            }
            'z' | 'Z' => {
                let length = rest.find(char::is_whitespace).unwrap_or(rest.len());
                let word = rest.get(..length)?;
                rest = rest.get(length..)?;
                if let Some(digits) = word.strip_prefix(['+', '-']) {
                    let digits: String = digits.chars().filter(char::is_ascii_digit).collect();
                    let minutes = digits.get(..2)?.parse::<i64>().ok()? * 60 + digits.get(2..4).map_or(Some(0), |minutes| minutes.parse().ok())?;
                    zone = if word.starts_with('-') { -minutes } else { minutes };
                } else if !matches!(word.to_ascii_uppercase().as_str(), "UTC" | "GMT" | "Z") {
                    return None;
                }
            }
            '%' => rest = rest.strip_prefix('%')?,
            _ => return None,
        }
    }
    if let Some(is_afternoon) = is_afternoon {
        hour = hour % 12 + if is_afternoon { 12 } else { 0 };
    }
    let is_time = rest.trim().is_empty() && (1..=12).contains(&month) && (1..=31).contains(&day) && hour < 25 && minute < 60 && second < 61;
    is_time.then(|| calendar::days_from_date(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - zone * 60)
}

/// The bytes of a binary text: one for each character up to `U+00FF`, else its UTF-8.
pub(super) fn binary_bytes(text: &str) -> Vec<u8> {
    if text.chars().all(|letter| u32::from(letter) < 256) {
        text.chars().map(|letter| letter as u8).collect()
    } else {
        text.as_bytes().to_vec()
    }
}

/// The letters of a binary format with their counts: none, `*` as `Some(None)`, or a number.
fn fields(format: &str) -> Vec<(char, Option<Option<usize>>)> {
    let mut found = Vec::new();
    let mut letters = format.chars().filter(|letter| !letter.is_whitespace()).peekable();
    while let Some(letter) = letters.next() {
        letters.next_if_eq(&'u');
        let mut count = None;
        if letters.next_if_eq(&'*').is_some() {
            count = Some(None);
        } else {
            let mut number: Option<usize> = None;
            while let Some(digit) = letters.next_if(char::is_ascii_digit) {
                number = Some(number.unwrap_or(0).saturating_mul(10).saturating_add(digit as usize - '0' as usize));
            }
            if number.is_some() {
                count = Some(number);
            }
        }
        found.push((letter, count));
    }
    found
}

/// A number field's size, whether its high byte comes first and whether it is a real number.
fn number_field(letter: char) -> Option<(usize, bool, bool)> {
    Some(match letter {
        'c' => (1, false, false),
        's' | 't' => (2, false, false),
        'S' => (2, true, false),
        'i' | 'n' => (4, false, false),
        'I' => (4, true, false),
        'w' | 'm' => (8, false, false),
        'W' => (8, true, false),
        'r' | 'f' => (4, false, true),
        'R' => (4, true, true),
        'q' | 'd' => (8, false, true),
        'Q' => (8, true, true),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::{fits_glob, months_later, scanned_time};

    #[test]
    fn patterns_fit_as_file_names_do() {
        for (pattern, text, fits) in [
            ("*.txt", "a.txt", true),
            ("a?c", "abc", true),
            ("a?c", "ac", false),
            ("[a-c]*[0-9]", "beta7", true),
            ("[a-c]*[0-9]", "delta7", false),
            ("a\\*b", "a*b", true),
            ("a\\*b", "axb", false),
            ("*a*a*a*b", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", false),
            ("", "", true),
        ] {
            assert_eq!(fits_glob(pattern, text, false), fits, "{pattern} on {text}");
        }
        assert!(fits_glob("HEN*", "hens", true));
    }

    #[test]
    fn times_are_read_by_their_format() {
        assert_eq!(scanned_time("2024-02-29 12:30:00", "%Y-%m-%d %H:%M:%S"), Some(1_709_209_800));
        assert_eq!(scanned_time("29 Feb 2024 01:00 PM +0100", "%d %b %Y %I:%M %p %z"), Some(1_709_208_000));
        assert_eq!(scanned_time("not a date", "%Y-%m-%d"), None);
        assert_eq!(months_later(1_706_659_200, 1), 1_709_164_800);
    }
}
