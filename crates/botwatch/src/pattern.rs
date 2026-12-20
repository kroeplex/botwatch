//! Regular expressions that a config gives, such as an exclude rule's `text` or an `include`
//! rule's patterns. They're compiled with backtracking, and translated where Rust's syntax
//! reads them differently, so a pattern that 0.x's Python `re` read, lookarounds and
//! backreferences included, means the same here.

use std::fmt;

use fancy_regex::Regex;
use serde::Serialize;
use serde::Serializer;

/// Where Python's `$` matches, outside multiline mode: at the end, or before a newline that
/// ends the text. In multiline mode, Rust's own `$` matches before every newline, as Python's
/// does, so the same translation holds there.
const PYTHON_END: &str = r"(?:$|(?=\n\z))";

/// `text`, a pattern as Python's `re` reads it, written as Rust's syntax reads the same: `$`
/// as [`PYTHON_END`], `\Z` as `\z`, Python's end of the text, and a `[` inside a character
/// class escaped, as Python takes it literally there rather than opening a nested class.
fn translate(text: &str) -> String {
    let mut translated = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    let mut is_in_class = false;

    while let Some(character) = characters.next() {
        match character {
            '\\' => match characters.next() {
                Some('Z') if !is_in_class => translated.push_str(r"\z"),
                Some(escaped) => {
                    translated.push('\\');
                    translated.push(escaped);
                }
                None => translated.push('\\'),
            },
            '[' if is_in_class => translated.push_str(r"\["),
            '[' => {
                is_in_class = true;
                translated.push('[');

                // A `]` first in a class, or first after its `^`, is itself a member.
                if characters.next_if_eq(&'^').is_some() {
                    translated.push('^');
                }

                if characters.next_if_eq(&']').is_some() {
                    translated.push_str(r"\]");
                }
            }
            ']' if is_in_class => {
                is_in_class = false;
                translated.push(']');
            }
            '$' if !is_in_class => translated.push_str(PYTHON_END),
            other => translated.push(other),
        }
    }

    translated
}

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
        Self::compiled(text, &translate(text))
    }

    /// `text`, to match a whole text, as Python's `re.fullmatch` does.
    pub fn whole(text: &str) -> Result<Self, PatternError> {
        Self::compiled(text, &format!(r"\A(?:{})\z", translate(text)))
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
    fn search_reads_dollar_as_python_does() {
        let ends = Pattern::search("done$").unwrap();
        let line_ends = Pattern::search("(?m)^done$").unwrap();

        assert!(ends.is_match("done"));
        assert!(ends.is_match("done\n"));
        assert!(!ends.is_match("done\n\n"));
        assert!(!ends.is_match("done and dusted"));
        assert!(line_ends.is_match("done\nnext"));
    }

    #[test]
    fn whole_reads_dollar_and_end_as_python_does() {
        let dollar = Pattern::whole("done$").unwrap();
        let end = Pattern::whole(r"done\Z").unwrap();

        assert!(dollar.is_match("done"));
        assert!(!dollar.is_match("done\n"));
        assert!(end.is_match("done"));
        assert!(!Pattern::search(r"done\Z").unwrap().is_match("done\n"));
    }

    #[test]
    fn translate_leaves_literals_and_classes_as_python_reads_them() {
        assert_eq!(translate(r"\$5"), r"\$5");
        assert_eq!(translate("[$]"), "[$]");
        assert_eq!(translate("[]a]"), r"[\]a]");
        assert_eq!(translate("[^]a]"), r"[^\]a]");
        assert_eq!(translate("[[]"), r"[\[]");
        assert!(Pattern::whole("[[]").unwrap().is_match("["));
        assert!(Pattern::whole("[]a]+").unwrap().is_match("]a"));
    }

    #[test]
    fn search_refuses_junk() {
        let error = Pattern::search("(unclosed").err().unwrap();

        assert_eq!(error.to_string(), "not a regular expression: (unclosed");
    }
}
