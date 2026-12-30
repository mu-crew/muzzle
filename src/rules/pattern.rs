//! A `match` regex, compiled only when something will run it.
//!
//! Compiling is most of what loading a config costs: 1,500 patterns took
//! ~340 ms to compile and ~19 ms to syntax-check, and `wrap`, `hook` and
//! `run` load the config on every call. So they compile the global list and
//! the tables that apply at their cwd, and only syntax-check the rest.

use std::sync::OnceLock;

use regex::Regex;

#[derive(Debug, Clone)]
pub struct Pattern {
    text: String,
    /// `None` inside when it doesn't compile, see [`Pattern::regex`].
    compiled: OnceLock<Option<Regex>>,
}

impl Pattern {
    /// Compiled now, so every error is found now.
    pub fn compiled(text: String) -> Result<Pattern, String> {
        let re = Regex::new(&text).map_err(|e| e.to_string())?;
        Ok(Pattern {
            text,
            compiled: OnceLock::from(Some(re)),
        })
    }

    /// Checked with the parser `regex` itself uses, so a syntax error reads
    /// the same as from [`Pattern::compiled`]. The one error it can't see
    /// is a pattern that compiles to more than `regex`'s size limit.
    pub fn syntax_checked(text: String) -> Result<Pattern, String> {
        regex_syntax::parse(&text).map_err(|e| e.to_string())?;
        Ok(Pattern {
            text,
            compiled: OnceLock::new(),
        })
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The regex, compiled on first use. `None`, which matches nothing, only
    /// for a [`Pattern::syntax_checked`] one over the size limit. No command
    /// gets there: each compiles the patterns of the cwd it resolves at load.
    pub fn regex(&self) -> Option<&Regex> {
        self.compiled
            .get_or_init(|| Regex::new(&self.text).ok())
            .as_ref()
    }

    #[cfg(test)]
    pub(crate) fn is_compiled(&self) -> bool {
        self.compiled.get().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syntax_check_reports_what_compiling_would() {
        let deep = "(".repeat(300) + &")".repeat(300);
        for bad in [
            "(",
            "[z-a]",
            r"\p{Nope}",
            "a{2,1}",
            r"(?-u)\xFF",
            "(?P<a>x)(?P<a>y)",
            r"\8",
            "(?=x)",
            &deep,
        ] {
            let full = Pattern::compiled(bad.into()).unwrap_err();
            let light = Pattern::syntax_checked(bad.into()).unwrap_err();
            assert_eq!(light, full, "{bad}");
        }
    }

    #[test]
    fn syntax_checked_compiles_on_first_use() {
        let p = Pattern::syntax_checked("car+go".into()).unwrap();
        assert_eq!(p.as_str(), "car+go");
        assert!(!p.is_compiled());
        assert!(p.regex().unwrap().is_match("carrgo"));
        assert!(p.is_compiled());
        assert!(Pattern::compiled("a".into()).unwrap().is_compiled());
    }

    #[test]
    fn over_the_size_limit_is_an_error_only_when_compiled() {
        let big = r"(\w{1000}){1000}";
        assert!(Pattern::compiled(big.into()).is_err());
        assert!(
            Pattern::syntax_checked(big.into())
                .unwrap()
                .regex()
                .is_none()
        );
    }
}
