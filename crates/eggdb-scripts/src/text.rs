//! Text helpers the languages share.

/// A floating-point number in the shortest form that reads back as itself, with an exponent
/// outside `1e-low` to `1e+high`: Python's `repr` with its `.0` when `keeps_point`, and
/// JavaScript's `String(number)` without.
pub(crate) fn number_text(number: f64, keeps_point: bool) -> String {
    let (low, high) = if keeps_point { (-5, 16) } else { (-7, 21) };
    if number.is_nan() {
        return if keeps_point { "nan" } else { "NaN" }.to_owned();
    }
    if number.is_infinite() {
        return match (keeps_point, number > 0.0) {
            (true, true) => "inf",
            (true, false) => "-inf",
            (false, true) => "Infinity",
            (false, false) => "-Infinity",
        }
        .to_owned();
    }
    if number == 0.0 {
        return match (keeps_point, number.is_sign_negative()) {
            (true, true) => "-0.0",
            (true, false) => "0.0",
            _ => "0",
        }
        .to_owned();
    }
    let scientific = format!("{number:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if exponent < low + 1 || exponent >= high {
        let sign = if exponent < 0 { '-' } else { '+' };
        let width = if keeps_point { 2 } else { 1 };
        return format!("{mantissa}e{sign}{:0width$}", exponent.unsigned_abs());
    }
    let plain = format!("{number}");
    if keeps_point && !plain.contains('.') { format!("{plain}.0") } else { plain }
}

/// How a `printf` directive or a format specification writes its value.
#[derive(Debug, Clone, Default)]
pub(crate) struct Layout {
    pub(crate) fill: Option<char>,
    pub(crate) align: Option<char>,
    pub(crate) sign: Option<char>,
    pub(crate) alternate: bool,
    pub(crate) zero: bool,
    pub(crate) width: usize,
    pub(crate) grouping: Option<char>,
    pub(crate) precision: Option<usize>,
    pub(crate) kind: Option<char>,
}

const MOST_WIDTH: usize = 1 << 20;

impl Layout {
    /// Reads `%`'s flags, width, precision and letter after the percent sign, taking `*` from
    /// `star`; answers how many bytes of `text` it used.
    pub(crate) fn parse_printf(text: &str, star: &mut dyn FnMut() -> i64) -> Option<(Self, usize)> {
        let mut layout = Self::default();
        let mut characters = text.char_indices().peekable();
        while let Some((_, flag)) = characters.next_if(|(_, flag)| matches!(flag, '-' | '+' | ' ' | '#' | '0')) {
            match flag {
                '-' => layout.align = Some('<'),
                '#' => layout.alternate = true,
                '0' => layout.zero = true,
                sign => {
                    if layout.sign != Some('+') {
                        layout.sign = Some(sign);
                    }
                }
            }
        }
        let mut number = |characters: &mut std::iter::Peekable<std::str::CharIndices<'_>>| {
            if characters.next_if(|(_, letter)| *letter == '*').is_some() {
                return star();
            }
            let mut number = 0i64;
            while let Some((_, digit)) = characters.next_if(|(_, digit)| digit.is_ascii_digit()) {
                number = number.saturating_mul(10).saturating_add(i64::from(digit as u32 - '0' as u32));
            }
            number
        };
        let width = number(&mut characters);
        if width < 0 {
            layout.align = Some('<');
        }
        layout.width = usize::try_from(width.unsigned_abs()).unwrap_or(MOST_WIDTH).min(MOST_WIDTH);
        if characters.next_if(|(_, letter)| *letter == '.').is_some() {
            let precision = number(&mut characters);
            layout.precision = usize::try_from(precision).ok().map(|precision| precision.min(MOST_WIDTH));
        }
        while characters.next_if(|(_, letter)| matches!(letter, 'l' | 'h' | 'q' | 'L')).is_some() {}
        let (at, kind) = characters.next()?;
        layout.kind = Some(kind);
        Some((layout, at + kind.len_utf8()))
    }

    /// Reads a format specification of Python's `format`.
    pub(crate) fn parse_specification(text: &str) -> Option<Self> {
        let mut layout = Self::default();
        let letters: Vec<char> = text.chars().collect();
        let mut at = 0;
        let is_align = |letter: Option<&char>| letter.is_some_and(|letter| matches!(letter, '<' | '>' | '^' | '='));
        if is_align(letters.get(1)) {
            layout.fill = letters.first().copied();
            layout.align = letters.get(1).copied();
            at = 2;
        } else if is_align(letters.first()) {
            layout.align = letters.first().copied();
            at = 1;
        }
        if let Some(sign) = letters.get(at).filter(|letter| matches!(letter, '+' | '-' | ' ')) {
            layout.sign = Some(*sign);
            at += 1;
        }
        if letters.get(at) == Some(&'#') {
            layout.alternate = true;
            at += 1;
        }
        if letters.get(at) == Some(&'0') {
            layout.zero = true;
            at += 1;
        }
        let number = |at: &mut usize| {
            let mut number = 0usize;
            while let Some(digit) = letters.get(*at).and_then(|letter| letter.to_digit(10)) {
                number = number.saturating_mul(10).saturating_add(digit as usize);
                *at += 1;
            }
            number.min(MOST_WIDTH)
        };
        layout.width = number(&mut at);
        if let Some(mark) = letters.get(at).filter(|letter| matches!(letter, ',' | '_')) {
            layout.grouping = Some(*mark);
            at += 1;
        }
        if letters.get(at) == Some(&'.') {
            at += 1;
            layout.precision = Some(number(&mut at));
        }
        layout.kind = letters.get(at).copied();
        (at + usize::from(layout.kind.is_some()) == letters.len()).then_some(layout)
    }

    fn padded(&self, body: String, default_align: char) -> String {
        let length = body.chars().count();
        if length >= self.width {
            return body;
        }
        let missing = self.width - length;
        let fill = self.fill.unwrap_or(' ');
        let (before, after) = match self.align.unwrap_or(default_align) {
            '<' => (0, missing),
            '^' => (missing / 2, missing - missing / 2),
            _ => (missing, 0),
        };
        let run = |count: usize| std::iter::repeat_n(fill, count).collect::<String>();
        format!("{}{body}{}", run(before), run(after))
    }

    pub(crate) fn text(&self, text: &str) -> String {
        let body = match self.precision {
            Some(most) => text.chars().take(most).collect(),
            None => text.to_owned(),
        };
        self.padded(body, '>')
    }

    fn numeric(&self, negative: bool, digits: String) -> String {
        let sign = match (negative, self.sign) {
            (true, _) => "-",
            (false, Some('+')) => "+",
            (false, Some(' ')) => " ",
            _ => "",
        };
        let digits = match self.grouping {
            Some(mark) => grouped(&digits, mark),
            None => digits,
        };
        let inside = self.zero && self.align.is_none() || self.align == Some('=');
        if inside {
            let fill = if self.zero { '0' } else { self.fill.unwrap_or(' ') };
            let missing = self.width.saturating_sub(sign.len() + digits.chars().count());
            return format!("{sign}{}{digits}", std::iter::repeat_n(fill, missing).collect::<String>());
        }
        self.padded(format!("{sign}{digits}"), '>')
    }

    pub(crate) fn integer(&self, number: i128) -> String {
        let size = number.unsigned_abs();
        let digits = match self.kind {
            Some('x') => format!("{}{size:x}", if self.alternate { "0x" } else { "" }),
            Some('X') => format!("{}{size:X}", if self.alternate { "0X" } else { "" }),
            Some('o') => format!("{}{size:o}", if self.alternate { "0o" } else { "" }),
            Some('b') => format!("{}{size:b}", if self.alternate { "0b" } else { "" }),
            _ => format!("{size:0>width$}", width = self.precision.unwrap_or(0)),
        };
        self.numeric(number < 0, digits)
    }

    pub(crate) fn float(&self, number: f64) -> String {
        let size = number.abs();
        if !number.is_finite() {
            let word = if number.is_nan() { "nan" } else { "inf" };
            return self.numeric(number < 0.0, word.to_owned());
        }
        let precision = self.precision.unwrap_or(6);
        let digits = match self.kind {
            Some('e' | 'E') => exponent_form(size, precision),
            Some('g' | 'G') => general_form(size, precision.max(1), self.alternate),
            Some('%') => format!("{:.precision$}%", size * 100.0),
            _ => format!("{size:.precision$}"),
        };
        let digits = if self.kind.is_some_and(|kind| kind.is_ascii_uppercase()) { digits.to_uppercase() } else { digits };
        self.numeric(number.is_sign_negative() && number != 0.0, digits)
    }
}

fn exponent_form(size: f64, precision: usize) -> String {
    let text = format!("{size:.precision$e}");
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    format!("{mantissa}e{}{:02}", if exponent < 0 { '-' } else { '+' }, exponent.unsigned_abs())
}

fn general_form(size: f64, precision: usize, keeps_zeros: bool) -> String {
    let scientific = exponent_form(size, precision - 1);
    let exponent: i32 = scientific.split_once('e').and_then(|(_, exponent)| exponent.parse().ok()).unwrap_or(0);
    let trimmed = |text: &str| {
        if keeps_zeros || !text.contains('.') {
            text.to_owned()
        } else {
            text.trim_end_matches('0').trim_end_matches('.').to_owned()
        }
    };
    if exponent < -4 || i64::from(exponent) >= precision as i64 {
        let (mantissa, rest) = scientific.split_once('e').unwrap_or((&scientific, "+00"));
        return format!("{}e{rest}", trimmed(mantissa));
    }
    let decimals = usize::try_from(precision as i64 - 1 - i64::from(exponent)).unwrap_or(0);
    trimmed(&format!("{size:.decimals$}"))
}

fn grouped(digits: &str, mark: char) -> String {
    let whole_length = digits.find(|letter: char| !letter.is_ascii_digit()).unwrap_or(digits.len());
    let (whole, rest) = digits.split_at(whole_length);
    let mut text = String::with_capacity(digits.len() + whole.len() / 3);
    for (at, digit) in whole.chars().enumerate() {
        if at > 0 && (whole.len() - at).is_multiple_of(3) {
            text.push(mark);
        }
        text.push(digit);
    }
    text.push_str(rest);
    text
}

#[cfg(test)]
mod tests {
    use super::{Layout, number_text};

    fn printf(text: &str, number: f64) -> String {
        let (layout, used) = Layout::parse_printf(text, &mut || 0).unwrap();
        assert_eq!(used, text.len());
        if matches!(layout.kind, Some('d' | 'x' | 'o' | 'b' | 'X')) {
            layout.integer(number as i128)
        } else {
            layout.float(number)
        }
    }

    #[test]
    fn numbers_print_in_their_shortest_form() {
        for (number, python, javascript) in [
            (1.0, "1.0", "1"),
            (0.1, "0.1", "0.1"),
            (1e16, "1e+16", "10000000000000000"),
            (1e21, "1e+21", "1e+21"),
            (1.5e-7, "1.5e-07", "1.5e-7"),
            (0.0001, "0.0001", "0.0001"),
        ] {
            assert_eq!(number_text(number, true), python);
            assert_eq!(number_text(number, false), javascript);
        }
    }

    #[test]
    fn directives_follow_printf() {
        assert_eq!(printf("05d", 42.0), "00042");
        assert_eq!(printf("-5d", 42.0), "42   ");
        assert_eq!(printf("+.2f", 3.14159), "+3.14");
        assert_eq!(printf("g", 100000.0), "100000");
        assert_eq!(printf("g", 1e10), "1e+10");
        assert_eq!(printf("x", 255.0), "ff");
        assert_eq!(printf(".3e", 1234.5), "1.234e+03");
    }

    #[test]
    fn specifications_follow_python() {
        let write = |specification: &str, number: i128| Layout::parse_specification(specification).unwrap().integer(number);
        assert_eq!(write(",", 1_234_567), "1,234,567");
        assert_eq!(write("08", -42), "-0000042");
        assert_eq!(write("*^7", 5), "***5***");
        assert_eq!(write("#x", 255), "0xff");
        assert!(Layout::parse_specification("5z5").is_none());
    }
}
