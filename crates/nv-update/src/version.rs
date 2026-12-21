//! Version numbers: `0.1.0`, `26.11.1`, `26.11.1-alpha`, `v0.1.0-alpha.3`, `1.2` (missing parts are 0), `1.2.3+build` (build part ignored).
//!
//! Comparison follows semantic versioning: the numbers first (part by part), then a version with a pre-release (`-alpha`) is lower than the
//! same version without one, and pre-releases compare identifier by identifier (numbers numerically and lower than words, words by ASCII
//! order, a shorter list lower when it is a prefix of the other). So `0.1.0-alpha.9 < 0.1.0-alpha.10 < 0.1.0-beta < 0.1.0 < 26.11.1-alpha`.

use std::cmp::Ordering;
use std::fmt;

/// A parsed version. `Display` gives it back without the `v` and without the build part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    numbers: Vec<u64>,
    pre: Vec<Ident>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Ident {
    Num(u64),
    Word(String),
}

impl Version {
    /// Parses a version; `None` when it is not one (empty, letters in the numbers, more than six numbers, empty identifiers).
    pub fn parse(s: &str) -> Option<Version> {
        let s = s.trim();
        let s = s.strip_prefix(['v', 'V']).unwrap_or(s);
        let s = s.split_once('+').map_or(s, |(a, _)| a);
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (s, None),
        };
        let mut numbers = Vec::new();
        for part in core.split('.') {
            if part.is_empty() || part.len() > 18 || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            numbers.push(part.parse().ok()?);
        }
        if numbers.is_empty() || numbers.len() > 6 {
            return None;
        }
        let mut ids = Vec::new();
        if let Some(p) = pre {
            for id in p.split('.') {
                if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                    return None;
                }
                if id.bytes().all(|b| b.is_ascii_digit()) && id.len() <= 18 {
                    ids.push(Ident::Num(id.parse().ok()?));
                } else {
                    ids.push(Ident::Word(id.to_owned()));
                }
            }
        }
        Some(Version { numbers, pre: ids })
    }

    /// A pre-release (`-alpha`, `-rc.1` ...), or anything before the first release (`0.x`).
    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty() || self.number(0) == 0
    }

    fn number(&self, i: usize) -> u64 {
        self.numbers.get(i).copied().unwrap_or(0)
    }
}

impl Ord for Ident {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Ident::Num(a), Ident::Num(b)) => a.cmp(b),
            (Ident::Num(_), Ident::Word(_)) => Ordering::Less,
            (Ident::Word(_), Ident::Num(_)) => Ordering::Greater,
            (Ident::Word(a), Ident::Word(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for Ident {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        let n = self.numbers.len().max(other.numbers.len());
        for i in 0..n {
            match self.number(i).cmp(&other.number(i)) {
                Ordering::Equal => {}
                o => return o,
            }
        }
        match (self.pre.is_empty(), other.pre.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => self.pre.cmp(&other.pre),
        }
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let nums: Vec<String> = self.numbers.iter().map(u64::to_string).collect();
        write!(f, "{}", nums.join("."))?;
        if !self.pre.is_empty() {
            let ids: Vec<String> = self
                .pre
                .iter()
                .map(|i| match i {
                    Ident::Num(n) => n.to_string(),
                    Ident::Word(w) => w.clone(),
                })
                .collect();
            write!(f, "-{}", ids.join("."))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap_or_else(|| panic!("{s} should parse"))
    }

    #[test]
    fn parses_the_forms_we_use() {
        assert_eq!(v("0.1.0").to_string(), "0.1.0");
        assert_eq!(v("v0.1.0-alpha.3").to_string(), "0.1.0-alpha.3");
        assert_eq!(v("26.11.1-alpha").to_string(), "26.11.1-alpha");
        assert_eq!(v(" 1.2 ").to_string(), "1.2");
        assert_eq!(v("1.2.3+git.abc").to_string(), "1.2.3");
        assert!(v("26.11.1-alpha").is_prerelease());
        assert!(!v("26.11.1").is_prerelease());
        assert!(v("0.0.1").is_prerelease(), "before the first release");
        for bad in [
            "",
            "v",
            "1..2",
            "1.x",
            "a.b.c",
            "1.2.3-",
            "1.2.3-al..pha",
            "1.2.3-α",
            "1.2.3.4.5.6.7",
            "-alpha",
        ] {
            assert!(Version::parse(bad).is_none(), "{bad:?} should not parse");
        }
    }

    #[test]
    fn orders_like_semantic_versioning() {
        let ordered = [
            "0.0.9",
            "0.1.0-alpha",
            "0.1.0-alpha.2",
            "0.1.0-alpha.10",
            "0.1.0-alpha.beta",
            "0.1.0-beta",
            "0.1.0-rc.1",
            "0.1.0",
            "0.1.1",
            "0.2",
            "1.0.0",
            "26.11.1-alpha",
            "26.11.1",
            "26.11.2-alpha",
            "26.12.0",
            "27.1.0",
        ];
        for w in ordered.windows(2) {
            if let [a, b] = w {
                assert!(v(a) < v(b), "{a} < {b}");
                assert!(v(b) > v(a), "{b} > {a}");
            }
        }
    }

    /// The program's scheme YEAR.MONTH.N[-tag] (D17.60), and the version before the first release.
    #[test]
    fn year_month_versions_compare_by_number_and_tag() {
        let ordered = [
            "0.0.1",
            "26.9.1",
            "26.11.1-alpha",
            "26.11.1-beta",
            "26.11.1-rc",
            "26.11.1",
            "26.11.2-alpha",
            "26.12.1-alpha",
            "26.12.1-beta",
            "26.12.1",
            "27.1.1-alpha",
        ];
        for w in ordered.windows(2) {
            if let [a, b] = w {
                assert!(v(a) < v(b), "{a} < {b}");
            }
        }
        assert_eq!(
            v("v26.11.1-alpha").cmp(&v("26.11.1-alpha")),
            Ordering::Equal
        );
        assert!(
            v("26.10.1") < v("26.11.1-alpha"),
            "a later month wins even against a pre-release"
        );
    }

    #[test]
    fn missing_parts_are_zero_and_build_and_v_are_ignored() {
        assert_eq!(v("1.2").cmp(&v("1.2.0")), Ordering::Equal);
        assert_eq!(v("v1.2.0+abc").cmp(&v("1.2")), Ordering::Equal);
        assert!(v("1.2.0.1") > v("1.2"));
    }
}
