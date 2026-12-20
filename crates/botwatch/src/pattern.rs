//! Regular expressions that a config gives, such as an exclude rule's `text`. They're compiled
//! with backtracking, so a pattern that 0.x's Python `re` read, lookarounds and backreferences
//! included, means the same here.

use std::fmt;

use fancy_regex::Regex;
use serde::Serialize;
use serde::Serializer;

/// Text that isn't a regular expression.
#[derive(Debug, thiserror::Error)]
#[error("not a regular expression: {text}")]
pub struct PatternError {
    pub text: String,

    #[source]
    pub source: fancy_regex::Error,
}

/// A regular expression a config gives, written back as the text it was given.
#[derive(Clone)]
pub struct Pattern {
    text: String,
    regex: Regex,
}

impl Pattern {
    /// `text` compiled as `regex` is.
    fn compiled(text: &str, regex: &str) -> Result<Self, PatternError> {
        let regex = Regex::new(regex).map_err(|error| PatternError {
            text: text.to_owned(),
            source: error,
        })?;

        Ok(Self {
            text: text.to_owned(),
            regex,
        })
    }

    /// `text`, to be searched for anywhere in a text, as Python's `re.search` does.
    pub fn search(text: &str) -> Result<Self, PatternError> {
        Self::compiled(text, text)
    }

    /// `text`, to match a whole text, as Python's `re.fullmatch` does.
    pub fn whole(text: &str) -> Result<Self, PatternError> {
        Self::compiled(text, &format!(r"\A(?:{text})\z"))
    }

    /// The text it was given.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether it matches `text`. One that backtracks too long to tell is logged, and counts
    /// as not matching.
    pub fn is_match(&self, text: &str) -> bool {
        self.regex.is_match(text).unwrap_or_else(|error| {
            tracing::warn!("matching {}: {error}", self.text);

            false
        })
    }
}

impl fmt::Debug for Pattern {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("Pattern").field(&self.text).finish()
    }
}

impl PartialEq for Pattern {
    fn eq(&self, other: &Self) -> bool {
        self.regex.as_str() == other.regex.as_str()
    }
}

impl Serialize for Pattern {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_reads_a_lookahead() {
        let untagged = Pattern::search(r"^(?!\[_Operator_ )").unwrap();

        assert!(untagged.is_match("Deploying 2.225.0 to stage"));
        assert!(!untagged.is_match("[_Operator_ o5xzj_] Deploying 2.225.0 to stage"));
    }

    #[test]
    fn search_reads_a_backreference() {
        let doubled = Pattern::search(r"\b(\w+) \1\b").unwrap();

        assert!(doubled.is_match("fixed the the typo"));
        assert!(!doubled.is_match("fixed the typo"));
    }

    #[test]
    fn whole_matches_only_the_whole_text() {
        let either = Pattern::whole("assistant|user").unwrap();

        assert!(either.is_match("user"));
        assert!(!either.is_match("username"));
        assert_eq!(either.as_str(), "assistant|user");
    }

    #[test]
    fn search_refuses_junk() {
        let error = Pattern::search("(unclosed").err().unwrap();

        assert_eq!(error.to_string(), "not a regular expression: (unclosed");
    }
}
