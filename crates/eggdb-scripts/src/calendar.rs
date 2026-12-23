//! Days and times of the Gregorian calendar, in UTC.

/// The days from 1970-01-01 to a date; `month` counts from 1 and may be past a year's end.
pub(crate) fn days_from_date(year: i64, month: i64, day: i64) -> i64 {
    let year = year + (month - 1).div_euclid(12);
    let month = (month - 1).rem_euclid(12) + 1;
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted.rem_euclid(400);
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The year, month and day `days` after 1970-01-01.
pub(crate) fn date_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 { month_from_march + 3 } else { month_from_march - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

pub(crate) const DAY_NAMES: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
pub(crate) const MONTH_NAMES: [&str; 12] =
    ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

/// A moment taken apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Moment {
    pub(crate) year: i64,
    /// From 1.
    pub(crate) month: i64,
    pub(crate) day: i64,
    pub(crate) hour: i64,
    pub(crate) minute: i64,
    pub(crate) second: i64,
    pub(crate) millisecond: i64,
    /// From 0, a Sunday.
    pub(crate) weekday: i64,
    /// From 0.
    pub(crate) day_of_year: i64,
}

impl Moment {
    pub(crate) fn of(milliseconds: i64) -> Self {
        let days = milliseconds.div_euclid(86_400_000);
        let rest = milliseconds.rem_euclid(86_400_000);
        let (year, month, day) = date_from_days(days);
        Self {
            year,
            month,
            day,
            hour: rest / 3_600_000,
            minute: rest / 60_000 % 60,
            second: rest / 1000 % 60,
            millisecond: rest % 1000,
            weekday: (days + 4).rem_euclid(7),
            day_of_year: days - days_from_date(year, 1, 1),
        }
    }

    pub(crate) fn milliseconds(&self) -> i64 {
        days_from_date(self.year, self.month, self.day) * 86_400_000
            + self.hour * 3_600_000
            + self.minute * 60_000
            + self.second * 1000
            + self.millisecond
    }

    pub(crate) fn day_name(&self) -> &'static str {
        DAY_NAMES.get(self.weekday as usize).copied().unwrap_or_default()
    }

    pub(crate) fn month_name(&self) -> &'static str {
        MONTH_NAMES.get(self.month as usize - 1).copied().unwrap_or_default()
    }

    /// The moment as `strftime` writes it.
    pub(crate) fn formatted(&self, pattern: &str) -> String {
        let mut out = String::new();
        let mut letters = pattern.chars();
        while let Some(letter) = letters.next() {
            if letter != '%' {
                out.push(letter);
                continue;
            }
            let hour = (self.hour + 11) % 12 + 1;
            let iso_week = || {
                let monday_based = (self.weekday + 6) % 7;
                let days = days_from_date(self.year, self.month, self.day);
                let (year, ..) = date_from_days(days - monday_based + 3);
                (year, (days - monday_based + 3 - days_from_date(year, 1, 1)) / 7 + 1)
            };
            match letters.next() {
                Some('Y') => out.push_str(&format!("{:04}", self.year)),
                Some('C') => out.push_str(&format!("{:02}", self.year.div_euclid(100))),
                Some('y') => out.push_str(&format!("{:02}", self.year.rem_euclid(100))),
                Some('m') => out.push_str(&format!("{:02}", self.month)),
                Some('d') => out.push_str(&format!("{:02}", self.day)),
                Some('e') => out.push_str(&format!("{:2}", self.day)),
                Some('H') => out.push_str(&format!("{:02}", self.hour)),
                Some('k') => out.push_str(&format!("{:2}", self.hour)),
                Some('I') => out.push_str(&format!("{hour:02}")),
                Some('l') => out.push_str(&format!("{hour:2}")),
                Some('M') => out.push_str(&format!("{:02}", self.minute)),
                Some('S') => out.push_str(&format!("{:02}", self.second)),
                Some('p') => out.push_str(if self.hour < 12 { "AM" } else { "PM" }),
                Some('j') => out.push_str(&format!("{:03}", self.day_of_year + 1)),
                Some('A') => out.push_str(self.day_name()),
                Some('a') => out.push_str(&self.day_name()[..3]),
                Some('B') => out.push_str(self.month_name()),
                Some('b' | 'h') => out.push_str(&self.month_name()[..3]),
                Some('u') => out.push_str(&((self.weekday + 6) % 7 + 1).to_string()),
                Some('w') => out.push_str(&self.weekday.to_string()),
                Some('U') => out.push_str(&format!("{:02}", (self.day_of_year + 7 - self.weekday) / 7)),
                Some('W') => out.push_str(&format!("{:02}", (self.day_of_year + 7 - (self.weekday + 6) % 7) / 7)),
                Some('G') => out.push_str(&iso_week().0.to_string()),
                Some('V') => out.push_str(&format!("{:02}", iso_week().1)),
                Some('s') => out.push_str(&(self.milliseconds().div_euclid(1000)).to_string()),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('z') => out.push_str("+0000"),
                Some('Z') => out.push_str("UTC"),
                Some('c') => out.push_str(&self.formatted("%a %b %e %H:%M:%S %Y")),
                Some('D' | 'x') => out.push_str(&self.formatted("%m/%d/%y")),
                Some('F') => out.push_str(&self.formatted("%Y-%m-%d")),
                Some('R') => out.push_str(&self.formatted("%H:%M")),
                Some('T' | 'X') => out.push_str(&self.formatted("%H:%M:%S")),
                Some('r') => out.push_str(&self.formatted("%I:%M:%S %p")),
                Some('%') => out.push('%'),
                Some(other) => {
                    out.push('%');
                    out.push(other);
                }
                None => out.push('%'),
            }
        }
        out
    }
}

/// Milliseconds since 1970 for a date with a time as people write them: ISO 8601, or words such
/// as `Dec 25, 1995 13:30 GMT+0200`.
pub(crate) fn parse(text: &str) -> Option<i64> {
    let text = text.trim();
    iso(text).or_else(|| worded(text))
}

fn iso(text: &str) -> Option<i64> {
    let (sign, rest) = match text.as_bytes().first()? {
        b'+' => (1, &text[1..]),
        b'-' => (-1, &text[1..]),
        _ => (1, text),
    };
    let digits = if rest.len() == text.len() { 4 } else { 6 };
    let year: i64 = number(rest.get(..digits)?)? * sign;
    let mut rest = &rest[digits..];
    let (mut month, mut day) = (1, 1);
    for part in [&mut month, &mut day] {
        if let Some(after) = rest.strip_prefix('-') {
            *part = number(after.get(..2)?)?;
            rest = &after[2..];
        }
    }
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let date = days_from_date(year, month, day) * 86_400_000;
    if rest.is_empty() {
        return Some(date);
    }
    let rest = rest.strip_prefix(['T', 't', ' '])?;
    clock(rest).map(|time| date + time)
}

fn number(digits: &str) -> Option<i64> {
    digits.bytes().all(|digit| digit.is_ascii_digit()).then(|| digits.parse().ok()).flatten()
}

/// `HH:MM[:SS[.fraction]]` with an offset, in milliseconds.
fn clock(text: &str) -> Option<i64> {
    let end = text.find(['Z', 'z', '+', '-', ' ']).unwrap_or(text.len());
    let (time, zone) = text.split_at(end);
    let mut parts = time.split(':');
    let hour = number(parts.next()?)?;
    let minute = number(parts.next()?)?;
    let (second, fraction) = parts.next().map_or(("0", ""), |second| second.split_once('.').unwrap_or((second, "")));
    let second = number(second)?;
    let fraction: String = fraction.chars().chain("000".chars()).take(3).collect();
    if hour > 24 || minute > 59 || second > 59 || parts.next().is_some() {
        return None;
    }
    Some((hour * 3600 + minute * 60 + second) * 1000 + number(&fraction)? - offset(zone.trim())?)
}

/// An offset from UTC such as `Z`, `+02:00`, `GMT-0530`, in milliseconds.
fn offset(zone: &str) -> Option<i64> {
    let zone = zone.trim_start_matches("GMT").trim_start_matches("UTC");
    if zone.is_empty() || zone.eq_ignore_ascii_case("Z") {
        return Some(0);
    }
    let sign = if zone.starts_with('-') { -1 } else { 1 };
    let digits: String = zone.strip_prefix(['+', '-'])?.chars().filter(|letter| *letter != ':').collect();
    let (hours, minutes) = if digits.len() <= 2 { (number(&digits)?, 0) } else { (number(digits.get(..2)?)?, number(digits.get(2..4)?)?) };
    Some(sign * (hours * 60 + minutes) * 60_000)
}

fn worded(text: &str) -> Option<i64> {
    let (mut year, mut month, mut day) = (None, None, None);
    let mut time = 0;
    let text = text.split_once('(').map_or(text, |(before, _)| before);
    for word in text.split([' ', ',']).filter(|word| !word.is_empty()) {
        if word.contains(':') {
            time += clock(word)?;
        } else if word.contains('/') {
            let parts: Vec<i64> = word.split('/').map(number).collect::<Option<_>>()?;
            let [first, second, third] = parts.as_slice() else {
                return None;
            };
            (month, day, year) = if *first > 31 { (Some(*second), Some(*third), Some(*first)) } else { (Some(*first), Some(*second), Some(*third)) };
        } else if let Some(number) = number(word) {
            if day.is_none() && number <= 31 { day = Some(number) } else { year = Some(number) }
        } else if let Some(at) = MONTH_NAMES.iter().position(|name| word.len() >= 3 && name.to_lowercase().starts_with(&word.to_lowercase())) {
            month = Some(at as i64 + 1);
        } else if word.starts_with("GMT") || word.starts_with("UTC") || word.starts_with(['+', '-']) {
            time -= offset(word)?;
        } else if word.eq_ignore_ascii_case("PM") {
            time += if time / 3_600_000 == 12 { 0 } else { 12 * 3_600_000 };
        } else if word.eq_ignore_ascii_case("AM") {
            time -= if time / 3_600_000 == 12 { 12 * 3_600_000 } else { 0 };
        } else if !DAY_NAMES.iter().any(|name| word.len() >= 3 && name.to_lowercase().starts_with(&word.to_lowercase())) && word != "Z" {
            return None;
        }
    }
    let month = month.filter(|month| (1..=12).contains(month))?;
    Some(days_from_date(year?, month, day.unwrap_or(1)) * 86_400_000 + time)
}

#[cfg(test)]
mod tests {
    use super::{Moment, days_from_date, parse};

    #[test]
    fn days_and_dates_are_each_others_inverse() {
        assert_eq!(days_from_date(1970, 1, 1), 0);
        assert_eq!(days_from_date(2000, 3, 1), 11_017);
        assert_eq!(days_from_date(2024, 14, 1), days_from_date(2025, 2, 1));
        for milliseconds in [0, -1, 951_782_400_000, 1_766_448_000_123, -62_135_596_800_000] {
            assert_eq!(Moment::of(milliseconds).milliseconds(), milliseconds);
        }
    }

    #[test]
    fn moments_print_and_read_back() {
        let moment = Moment::of(951_782_400_000);
        assert_eq!(moment.formatted("%Y-%m-%d %H:%M:%S %a %j"), "2000-02-29 00:00:00 Tue 060");
        assert_eq!(moment.formatted("%G-W%V-%u"), "2000-W09-2");
        assert_eq!(parse("2000-02-29"), Some(951_782_400_000));
        assert_eq!(parse("2000-02-29T01:00:00+01:00"), Some(951_782_400_000));
        assert_eq!(parse("Tue, 29 Feb 2000 00:00:00 GMT"), Some(951_782_400_000));
        assert_eq!(parse("Feb 29, 2000"), Some(951_782_400_000));
        assert_eq!(parse("not a date"), None);
    }
}
