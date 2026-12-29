//! Regular expressions that a config gives, such as an exclude rule's `text` or an `include`
//! rule's patterns, in the `regex` crate's syntax. It has no lookarounds or backreferences,
//! so a pattern with either fails the config, saying so.

use std::fmt;

use regex::Regex;
use regex_syntax::ast::ErrorKind;
use regex_syntax::ast::parse::Parser;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;

use crate::source;

/// Text that isn't a regular expression a config can give.
#[derive(Debug, thiserror::Error)]
pub enum PatternError {
    /// It uses what the `regex` crate's syntax lacks: lookarounds or backreferences.
    #[error("{feature} aren't supported, since patterns use the regex crate's syntax: {text}")]
    Unsupported { text: String, feature: &'static str },

    /// It doesn't compile.
    #[error("not a regular expression: {text}")]
    Invalid {
        text: String,

        #[source]
        source: regex::Error,
    },
}

/// What `text` uses that the `regex` crate's syntax lacks, if that's why it doesn't parse:
/// lookarounds, such as `(?!…)`, or backreferences, such as `\1`.
fn unsupported(text: &str) -> Option<&'static str> {
    let error = Parser::new().parse(text).err()?;

    match error.kind() {
        ErrorKind::UnsupportedLookAround => Some("lookarounds"),
        ErrorKind::UnsupportedBackreference => Some("backreferences"),
        _ => None,
    }
}

/// A regular expression a config gives, written back as the text it was given.
#[derive(Clone)]
pub struct Pattern {
    text: String,
    regex: Regex,
}

impl Pattern {
    /// `text`, compiled as `wrap` makes it a regular expression.
    fn compiled(text: &str, wrap: fn(&str) -> String) -> Result<Self, PatternError> {
        let regex = Regex::new(&wrap(text)).map_err(|source| match unsupported(text) {
            Some(feature) => PatternError::Unsupported {
                text: text.to_owned(),
                feature,
            },
            None => PatternError::Invalid {
                text: text.to_owned(),
                source,
            },
        })?;

        Ok(Self {
            text: text.to_owned(),
            regex,
        })
    }

    /// `text`, to be searched for anywhere in a text.
    pub fn search(text: &str) -> Result<Self, PatternError> {
        Self::compiled(text, str::to_owned)
    }

    /// `text`, to match a whole text.
    pub fn whole(text: &str) -> Result<Self, PatternError> {
        Self::compiled(text, |text| format!(r"\A(?:{text})\z"))
    }

    /// The text it was given.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether it matches `text`.
    pub fn is_match(&self, text: &str) -> bool {
        self.regex.is_match(text)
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

impl Eq for Pattern {}

impl Serialize for Pattern {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text)
    }
}

/// A regular expression that a config gives to search for anywhere in a text.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Search(Pattern);

impl Search {
    /// The pattern as written.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Whether it's found in `text`.
    pub fn is_match(&self, text: &str) -> bool {
        self.0.is_match(text)
    }
}

impl<'de> Deserialize<'de> for Search {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;

        Pattern::search(&text)
            .map(Self)
            .map_err(|error| serde::de::Error::custom(source::chain(&error)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_finds_the_pattern_anywhere() {
        let tagged = Pattern::search(r"\[_Operator_ ").unwrap();

        assert!(tagged.is_match("Deployed. [_Operator_ o5xzj_]"));
        assert!(!tagged.is_match("Deployed 2.225.0 to stage"));
    }

    #[test]
    fn whole_matches_only_the_whole_text() {
        let either = Pattern::whole("assistant|user").unwrap();

        assert!(either.is_match("user"));
        assert!(!either.is_match("username"));
        assert_eq!(either.as_str(), "assistant|user");
    }

    #[test]
    fn search_reads_the_regex_crates_syntax() {
        let ends = Pattern::search("done$").unwrap();
        let line_ends = Pattern::search("(?m)^done$").unwrap();
        let word = Pattern::search(r"\<the\>").unwrap();

        assert!(ends.is_match("done"));
        assert!(!ends.is_match("done\n"));
        assert!(line_ends.is_match("done\nnext"));
        assert!(word.is_match("fixed the typo"));
        assert!(!word.is_match("fixed other typos"));
    }

    #[test]
    fn search_refuses_a_lookaround_saying_so() {
        let ahead = Pattern::search(r"^(?!\[_Operator_ )").err().unwrap();
        let behind = Pattern::whole(r"(?<=v)[0-9.]+").err().unwrap();

        assert_eq!(
            ahead.to_string(),
            r"lookarounds aren't supported, since patterns use the regex crate's syntax: ^(?!\[_Operator_ )"
        );
        assert!(matches!(
            behind,
            PatternError::Unsupported {
                feature: "lookarounds",
                ..
            }
        ));
    }

    #[test]
    fn search_refuses_a_backreference_saying_so() {
        let doubled = Pattern::search(r"\b(\w+) \1\b").err().unwrap();

        assert_eq!(
            doubled.to_string(),
            r"backreferences aren't supported, since patterns use the regex crate's syntax: \b(\w+) \1\b"
        );
    }

    #[test]
    fn search_refuses_junk() {
        let error = Pattern::search("(unclosed").err().unwrap();

        assert_eq!(error.to_string(), "not a regular expression: (unclosed");
    }
}
