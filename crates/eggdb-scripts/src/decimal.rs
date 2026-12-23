use std::cmp::Ordering;

const MOST_SCALE: u32 = 28;

/// An exact decimal number: `coefficient / 10^scale`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Decimal {
    pub(crate) coefficient: i128,
    pub(crate) scale: u32,
}

fn power(exponent: u32) -> Option<i128> {
    10i128.checked_pow(exponent)
}

impl Decimal {
    pub(crate) fn from_integer(number: i128) -> Self {
        Self { coefficient: number, scale: 0 }
    }

    /// The number `text` writes; `None` when it is none, or has more digits than fit.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (mantissa, exponent) = match text.find(['e', 'E']) {
            Some(at) => (text.get(..at)?, text.get(at + 1..)?.parse::<i32>().ok()?),
            None => (text, 0),
        };
        let (negative, digits) = match mantissa.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, mantissa.strip_prefix('+').unwrap_or(mantissa)),
        };
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        if whole.is_empty() && fraction.is_empty() || !whole.bytes().chain(fraction.bytes()).all(|digit| digit.is_ascii_digit()) {
            return None;
        }
        let mut coefficient = 0i128;
        for digit in whole.bytes().chain(fraction.bytes()) {
            coefficient = coefficient.checked_mul(10)?.checked_add(i128::from(digit - b'0'))?;
        }
        if negative {
            coefficient = -coefficient;
        }
        let scale = i32::try_from(fraction.len()).ok()?.checked_sub(exponent)?;
        if scale < 0 {
            return Some(Self { coefficient: coefficient.checked_mul(power(scale.unsigned_abs())?)?, scale: 0 });
        }
        Some(Self { coefficient, scale: scale.unsigned_abs() })
    }

    pub(crate) fn text(&self) -> String {
        let digits = self.coefficient.unsigned_abs().to_string();
        let sign = if self.coefficient < 0 { "-" } else { "" };
        let scale = self.scale as usize;
        if scale == 0 {
            return format!("{sign}{digits}");
        }
        let padded = format!("{digits:0>width$}", width = scale + 1);
        let (whole, fraction) = padded.split_at(padded.len() - scale);
        format!("{sign}{whole}.{fraction}")
    }

    pub(crate) fn number(&self) -> f64 {
        self.text().parse().unwrap_or(f64::NAN)
    }

    fn aligned(self, other: Self) -> Option<(i128, i128, u32)> {
        let scale = self.scale.max(other.scale);
        Some((
            self.coefficient.checked_mul(power(scale - self.scale)?)?,
            other.coefficient.checked_mul(power(scale - other.scale)?)?,
            scale,
        ))
    }

    pub(crate) fn add(self, other: Self) -> Option<Self> {
        let (left, right, scale) = self.aligned(other)?;
        Some(Self { coefficient: left.checked_add(right)?, scale })
    }

    pub(crate) fn subtract(self, other: Self) -> Option<Self> {
        self.add(Self { coefficient: other.coefficient.checked_neg()?, scale: other.scale })
    }

    pub(crate) fn multiply(self, other: Self) -> Option<Self> {
        let product = Self {
            coefficient: self.coefficient.checked_mul(other.coefficient)?,
            scale: self.scale.checked_add(other.scale)?,
        };
        if product.scale > MOST_SCALE { product.rounded(MOST_SCALE) } else { Some(product) }
    }

    /// The quotient with up to 28 digits after the point; `None` for a division by zero or a
    /// quotient that doesn't fit.
    pub(crate) fn divide(self, other: Self) -> Option<Self> {
        if other.coefficient == 0 {
            return None;
        }
        let (left, right, _) = self.aligned(other)?;
        let mut quotient = left.checked_div(right)?;
        let mut remainder = left.checked_rem(right)?;
        let mut scale = 0;
        while remainder != 0 && scale < MOST_SCALE {
            let Some(next) = remainder.checked_mul(10) else {
                break;
            };
            let Some(longer) = quotient.checked_mul(10).and_then(|quotient| quotient.checked_add(next / right)) else {
                break;
            };
            quotient = longer;
            remainder = next % right;
            scale += 1;
        }
        Some(Self { coefficient: quotient, scale })
    }

    pub(crate) fn remainder(self, other: Self) -> Option<Self> {
        let (left, right, scale) = self.aligned(other)?;
        Some(Self { coefficient: left.checked_rem(right)?, scale })
    }

    /// The number with `scale` digits after the point, halves going to the even digit.
    pub(crate) fn rounded(self, scale: u32) -> Option<Self> {
        if scale >= self.scale {
            return Some(Self { coefficient: self.coefficient.checked_mul(power(scale - self.scale)?)?, scale });
        }
        let unit = power(self.scale - scale)?;
        let (quotient, remainder) = (self.coefficient / unit, self.coefficient % unit);
        let twice = remainder.unsigned_abs().checked_mul(2)?;
        let goes_up = match twice.cmp(&unit.unsigned_abs()) {
            Ordering::Greater => true,
            Ordering::Equal => quotient % 2 != 0,
            Ordering::Less => false,
        };
        let step = if self.coefficient < 0 { -1 } else { 1 };
        Some(Self { coefficient: if goes_up { quotient + step } else { quotient }, scale })
    }

    /// The whole part, dropping the digits after the point.
    pub(crate) fn whole(self) -> i128 {
        power(self.scale).map_or(0, |unit| self.coefficient / unit)
    }

    pub(crate) fn compare(self, other: Self) -> Ordering {
        match self.aligned(other) {
            Some((left, right, _)) => left.cmp(&right),
            None => self.number().total_cmp(&other.number()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Decimal;

    fn decimal(text: &str) -> Decimal {
        Decimal::parse(text).unwrap()
    }

    #[test]
    fn decimals_keep_their_digits() {
        assert_eq!(decimal("1.10").add(decimal("2.2")).unwrap().text(), "3.30");
        assert_eq!(decimal("0.1").multiply(decimal("0.2")).unwrap().text(), "0.02");
        assert_eq!(decimal("1").divide(decimal("8")).unwrap().text(), "0.125");
        assert_eq!(decimal("-0.05").text(), "-0.05");
        assert_eq!(decimal("2.5").rounded(0).unwrap().text(), "2");
        assert_eq!(decimal("3.5").rounded(0).unwrap().text(), "4");
        assert_eq!(decimal("12e2").text(), "1200");
        assert!(decimal("1.0").compare(decimal("1")).is_eq());
        assert!(Decimal::parse("one").is_none());
        assert!(decimal("1").divide(decimal("0")).is_none());
    }
}
