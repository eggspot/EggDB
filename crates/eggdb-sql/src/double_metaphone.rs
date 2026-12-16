//! Lawrence Philips' Double Metaphone (C/C++ Users Journal, June 2000), as fuzzystrmatch's
//! `dmetaphone` and `dmetaphone_alt` give it (#360): a primary and an alternate key of up to
//! four letters each, written from the published description of the rules.

const KEY_LENGTH: usize = 4;

struct Coder {
    letters: Vec<char>,
    at: usize,
    primary: String,
    alternate: String,
    slavo_germanic: bool,
}

impl Coder {
    fn new(word: &str) -> Self {
        let letters: Vec<char> = word.chars().flat_map(char::to_uppercase).collect();
        let text: String = letters.iter().collect();
        let slavo_germanic = text.contains('W') || text.contains('K') || text.contains("CZ") || text.contains("WITZ");
        Self {
            letters,
            at: 0,
            primary: String::new(),
            alternate: String::new(),
            slavo_germanic,
        }
    }

    fn last(&self) -> usize {
        self.letters.len().saturating_sub(1)
    }

    fn letter(&self, at: isize) -> char {
        usize::try_from(at).ok().and_then(|at| self.letters.get(at)).copied().unwrap_or('\0')
    }

    fn offset(&self, by: isize) -> char {
        self.letter(self.at as isize + by)
    }

    fn is_vowel(&self, at: isize) -> bool {
        matches!(self.letter(at), 'A' | 'E' | 'I' | 'O' | 'U' | 'Y')
    }

    fn matches_at(&self, start: isize, options: &[&str]) -> bool {
        let Ok(start) = usize::try_from(start) else {
            return false;
        };
        options.iter().any(|option| {
            option.chars().enumerate().all(|(index, wanted)| match self.letters.get(start + index) {
                Some(found) => *found == wanted,
                None => wanted == ' ',
            })
        })
    }

    fn here(&self, by: isize, options: &[&str]) -> bool {
        self.matches_at(self.at as isize + by, options)
    }

    fn add(&mut self, both: &str) {
        self.add_two(both, both);
    }

    fn add_two(&mut self, primary: &str, alternate: &str) {
        self.primary.push_str(primary);
        self.alternate.push_str(alternate);
    }

    fn germanic_or_dutch(&self) -> bool {
        self.matches_at(0, &["VAN ", "VON "]) || self.matches_at(0, &["SCH"])
    }

    fn step_c(&mut self) -> usize {
        let at = self.at as isize;
        if at > 1
            && !self.is_vowel(at - 2)
            && self.here(-1, &["ACH"])
            && self.offset(2) != 'I'
            && (self.offset(2) != 'E' || self.here(-2, &["BACHER", "MACHER"]))
        {
            self.add("K");
            return 2;
        }
        if at == 0 && self.here(0, &["CAESAR"]) {
            self.add("S");
            return 2;
        }
        if self.here(0, &["CHIA"]) {
            self.add("K");
            return 2;
        }
        if self.here(0, &["CH"]) {
            if at > 0 && self.here(0, &["CHAE"]) {
                self.add_two("K", "X");
                return 2;
            }
            if at == 0
                && (self.here(1, &["HARAC", "HARIS"]) || self.here(1, &["HOR", "HYM", "HIA", "HEM"]))
                && !self.matches_at(0, &["CHORE"])
            {
                self.add("K");
                return 2;
            }
            if self.germanic_or_dutch()
                || self.here(-2, &["ORCHES", "ARCHIT", "ORCHID"])
                || self.here(2, &["T", "S"])
                || ((self.here(-1, &["A", "O", "U", "E"]) || at == 0)
                    && (self.here(2, &["L", "R", "N", "M", "B", "H", "F", "V", "W"]) || self.offset(2) == '\0' || self.offset(2) == ' '))
            {
                self.add("K");
            } else if at > 0 {
                if self.matches_at(0, &["MC"]) {
                    self.add("K");
                } else {
                    self.add_two("X", "K");
                }
            } else {
                self.add("X");
            }
            return 2;
        }
        if self.here(0, &["CZ"]) && !self.here(-2, &["WICZ"]) {
            self.add_two("S", "X");
            return 2;
        }
        if self.here(1, &["CIA"]) {
            self.add("X");
            return 3;
        }
        if self.here(0, &["CC"]) && !(at == 1 && self.letter(0) == 'M') {
            if self.here(2, &["I", "E", "H"]) && !self.here(2, &["HU"]) {
                if (at == 1 && self.letter(0) == 'A') || self.here(-1, &["UCCEE", "UCCES"]) {
                    self.add("KS");
                } else {
                    self.add("X");
                }
                return 3;
            }
            self.add("K");
            return 2;
        }
        if self.here(0, &["CK", "CG", "CQ"]) {
            self.add("K");
            return 2;
        }
        if self.here(0, &["CI", "CE", "CY"]) {
            if self.here(0, &["CIO", "CIE", "CIA"]) {
                self.add_two("S", "X");
            } else {
                self.add("S");
            }
            return 2;
        }
        self.add("K");
        if self.here(1, &[" C", " Q", " G"]) {
            3
        } else if self.here(1, &["C", "K", "Q"]) && !self.here(1, &["CE", "CI"]) {
            2
        } else {
            1
        }
    }

    fn step_g(&mut self) -> usize {
        let at = self.at as isize;
        if self.offset(1) == 'H' {
            if at > 0 && !self.is_vowel(at - 1) {
                self.add("K");
                return 2;
            }
            if at == 0 {
                if self.offset(2) == 'I' {
                    self.add("J");
                } else {
                    self.add("K");
                }
                return 2;
            }
            if (at > 1 && self.here(-2, &["B", "H", "D"]))
                || (at > 2 && self.here(-3, &["B", "H", "D"]))
                || (at > 3 && self.here(-4, &["B", "H"]))
            {
                return 2;
            }
            if at > 2 && self.offset(-1) == 'U' && self.here(-3, &["C", "G", "L", "R", "T"]) {
                self.add("F");
            } else if at > 0 && self.offset(-1) != 'I' {
                self.add("K");
            }
            return 2;
        }
        if self.offset(1) == 'N' {
            if at == 1 && self.is_vowel(0) && !self.slavo_germanic {
                self.add_two("KN", "N");
            } else if !self.here(2, &["EY"]) && self.offset(1) != 'Y' && !self.slavo_germanic {
                self.add_two("N", "KN");
            } else {
                self.add("KN");
            }
            return 2;
        }
        if self.here(1, &["LI"]) && !self.slavo_germanic {
            self.add_two("KL", "L");
            return 2;
        }
        if at == 0
            && (self.offset(1) == 'Y'
                || self.here(1, &["ES", "EP", "EB", "EL", "EY", "IB", "IL", "IN", "IE", "EI", "ER"]))
        {
            self.add_two("K", "J");
            return 2;
        }
        if (self.here(1, &["ER"]) || self.offset(1) == 'Y')
            && !self.matches_at(0, &["DANGER", "RANGER", "MANGER"])
            && !self.here(-1, &["E", "I"])
            && !self.here(-1, &["RGY", "OGY"])
        {
            self.add_two("K", "J");
            return 2;
        }
        if self.here(1, &["E", "I", "Y"]) || self.here(-1, &["AGGI", "OGGI"]) {
            if self.germanic_or_dutch() || self.here(1, &["ET"]) {
                self.add("K");
            } else if self.here(1, &["IER "]) {
                self.add("J");
            } else {
                self.add_two("J", "K");
            }
            return 2;
        }
        self.add("K");
        if self.offset(1) == 'G' { 2 } else { 1 }
    }

    fn step_j(&mut self) -> usize {
        let at = self.at as isize;
        if self.here(0, &["JOSE"]) || self.matches_at(0, &["SAN "]) {
            if (at == 0 && (self.offset(4) == ' ' || self.offset(4) == '\0')) || self.matches_at(0, &["SAN "]) {
                self.add("H");
            } else {
                self.add_two("J", "H");
            }
            return 1;
        }
        if at == 0 {
            self.add_two("J", "A");
        } else if self.is_vowel(at - 1) && !self.slavo_germanic && matches!(self.offset(1), 'A' | 'O') {
            self.add_two("J", "H");
        } else if self.at == self.last() {
            self.add_two("J", "");
        } else if !self.here(1, &["L", "T", "K", "S", "N", "M", "B", "Z"]) && !self.here(-1, &["S", "K", "L"]) {
            self.add("J");
        }
        if self.offset(1) == 'J' { 2 } else { 1 }
    }

    fn step_s(&mut self) -> usize {
        let at = self.at as isize;
        if self.here(-1, &["ISL", "YSL"]) {
            return 1;
        }
        if at == 0 && self.here(0, &["SUGAR"]) {
            self.add_two("X", "S");
            return 1;
        }
        if self.here(0, &["SH"]) {
            if self.here(1, &["HEIM", "HOEK", "HOLM", "HOLZ"]) {
                self.add("S");
            } else {
                self.add("X");
            }
            return 2;
        }
        if self.here(0, &["SIO", "SIA"]) || self.here(0, &["SIAN"]) {
            if self.slavo_germanic {
                self.add("S");
            } else {
                self.add_two("S", "X");
            }
            return 3;
        }
        if (at == 0 && self.here(1, &["M", "N", "L", "W"])) || self.here(1, &["Z"]) {
            self.add_two("S", "X");
            return if self.here(1, &["Z"]) { 2 } else { 1 };
        }
        if self.here(0, &["SC"]) {
            if self.offset(2) == 'H' {
                if self.here(3, &["OO", "ER", "EN", "UY", "ED", "EM"]) {
                    if self.here(3, &["ER", "EN"]) {
                        self.add_two("X", "SK");
                    } else {
                        self.add("SK");
                    }
                } else if at == 0 && !self.is_vowel(3) && self.letter(3) != 'W' {
                    self.add_two("X", "S");
                } else {
                    self.add("X");
                }
                return 3;
            }
            if self.here(2, &["I", "E", "Y"]) {
                self.add("S");
            } else {
                self.add("SK");
            }
            return 3;
        }
        if self.at == self.last() && self.here(-2, &["AI", "OI"]) {
            self.add_two("", "S");
        } else {
            self.add("S");
        }
        if self.here(1, &["S", "Z"]) { 2 } else { 1 }
    }

    fn step_w(&mut self) -> usize {
        let at = self.at as isize;
        if self.here(0, &["WR"]) {
            self.add("R");
            return 2;
        }
        if at == 0 && (self.is_vowel(1) || self.here(0, &["WH"])) {
            if self.is_vowel(1) {
                self.add_two("A", "F");
            } else {
                self.add("A");
            }
        }
        if (self.at == self.last() && self.is_vowel(at - 1))
            || self.here(-1, &["EWSKI", "EWSKY", "OWSKI", "OWSKY"])
            || self.matches_at(0, &["SCH"])
        {
            self.add_two("", "F");
            return 1;
        }
        if self.here(0, &["WICZ", "WITZ"]) {
            self.add_two("TS", "FX");
            return 4;
        }
        1
    }

    fn step(&mut self) -> usize {
        let at = self.at as isize;
        let doubled = |coder: &Self, letters: &[char]| if letters.contains(&coder.offset(1)) { 2 } else { 1 };
        match self.offset(0) {
            'A' | 'E' | 'I' | 'O' | 'U' | 'Y' => {
                if at == 0 {
                    self.add("A");
                }
                1
            }
            'B' => {
                self.add("P");
                doubled(self, &['B'])
            }
            'Ç' => {
                self.add("S");
                1
            }
            'C' => self.step_c(),
            'D' => {
                if self.here(0, &["DG"]) {
                    if self.here(2, &["I", "E", "Y"]) {
                        self.add("J");
                        3
                    } else {
                        self.add("TK");
                        2
                    }
                } else {
                    self.add("T");
                    if self.here(0, &["DT", "DD"]) { 2 } else { 1 }
                }
            }
            'F' => {
                self.add("F");
                doubled(self, &['F'])
            }
            'G' => self.step_g(),
            'H' => {
                if (at == 0 || self.is_vowel(at - 1)) && self.is_vowel(at + 1) {
                    self.add("H");
                    2
                } else {
                    1
                }
            }
            'J' => self.step_j(),
            'K' => {
                self.add("K");
                doubled(self, &['K'])
            }
            'L' => {
                if self.offset(1) == 'L' {
                    let last = self.last() as isize;
                    if (at == self.letters.len() as isize - 3 && self.here(-1, &["ILLO", "ILLA", "ALLE"]))
                        || ((self.matches_at(last - 1, &["AS", "OS"]) || self.matches_at(last, &["A", "O"]))
                            && self.here(-1, &["ALLE"]))
                    {
                        self.add_two("L", "");
                    } else {
                        self.add("L");
                    }
                    2
                } else {
                    self.add("L");
                    1
                }
            }
            'M' => {
                self.add("M");
                if (self.here(-1, &["UMB"]) && (self.at + 1 == self.last() || self.here(2, &["ER"])))
                    || self.offset(1) == 'M'
                {
                    2
                } else {
                    1
                }
            }
            'N' => {
                self.add("N");
                doubled(self, &['N'])
            }
            'Ñ' => {
                self.add("N");
                1
            }
            'P' => {
                if self.offset(1) == 'H' {
                    self.add("F");
                    2
                } else {
                    self.add("P");
                    doubled(self, &['P', 'B'])
                }
            }
            'Q' => {
                self.add("K");
                doubled(self, &['Q'])
            }
            'R' => {
                if self.at == self.last()
                    && !self.slavo_germanic
                    && self.here(-2, &["IE"])
                    && !self.here(-4, &["ME", "MA"])
                {
                    self.add_two("", "R");
                } else {
                    self.add("R");
                }
                doubled(self, &['R'])
            }
            'S' => self.step_s(),
            'T' => {
                if self.here(0, &["TION"]) || self.here(0, &["TIA", "TCH"]) {
                    self.add("X");
                    3
                } else if self.here(0, &["TH"]) || self.here(0, &["TTH"]) {
                    if self.here(2, &["OM", "AM"]) || self.germanic_or_dutch() {
                        self.add("T");
                    } else {
                        self.add_two("0", "T");
                    }
                    2
                } else {
                    self.add("T");
                    doubled(self, &['T', 'D'])
                }
            }
            'V' => {
                self.add("F");
                doubled(self, &['V'])
            }
            'W' => self.step_w(),
            'X' => {
                if !(self.at == self.last() && (self.here(-3, &["IAU", "EAU"]) || self.here(-2, &["AU", "OU"]))) {
                    self.add("KS");
                }
                doubled(self, &['C', 'X'])
            }
            'Z' => {
                if self.offset(1) == 'H' {
                    self.add("J");
                    2
                } else {
                    if self.here(1, &["ZO", "ZI", "ZA"]) || (self.slavo_germanic && at > 0 && self.offset(-1) != 'T') {
                        self.add_two("S", "TS");
                    } else {
                        self.add("S");
                    }
                    doubled(self, &['Z'])
                }
            }
            _ => 1,
        }
    }

    fn run(mut self) -> (String, String) {
        if self.matches_at(0, &["GN", "KN", "PN", "WR", "PS"]) {
            self.at = 1;
        }
        if self.letter(0) == 'X' {
            self.add("S");
            self.at = 1;
        }
        while self.at < self.letters.len()
            && (self.primary.chars().count() < KEY_LENGTH || self.alternate.chars().count() < KEY_LENGTH)
        {
            self.at += self.step();
        }
        let cut = |key: String| key.chars().take(KEY_LENGTH).collect::<String>();
        (cut(self.primary), cut(self.alternate))
    }
}

/// The primary and alternate Double Metaphone keys of `word`.
pub(crate) fn double_metaphone(word: &str) -> (String, String) {
    Coder::new(word).run()
}

#[cfg(test)]
mod tests {
    use super::double_metaphone;

    #[test]
    fn keys_follow_philips_examples() {
        assert_eq!(double_metaphone("gumbo"), ("KMP".to_owned(), "KMP".to_owned()));
        assert_eq!(double_metaphone("Smith"), ("SM0".to_owned(), "XMT".to_owned()));
        assert_eq!(double_metaphone("Thomas"), ("TMS".to_owned(), "TMS".to_owned()));
        assert_eq!(double_metaphone("Xavier").0, "SF");
        assert_eq!(double_metaphone(""), (String::new(), String::new()));
    }
}
