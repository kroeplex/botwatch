//! Regular expressions that a config gives, such as an exclude rule's `text` or an `include`
//! rule's patterns. They're compiled with backtracking, and translated where Rust's syntax
//! reads them differently, so a pattern that 0.x's Python `re` read, lookarounds and
//! backreferences included, means the same here, or fails to compile.

use std::fmt;
use std::iter::Peekable;
use std::str::Chars;

use fancy_regex::Regex;
use serde::Serialize;
use serde::Serializer;

/// Where Python's `$` matches, outside multiline mode: at the end, or before a newline that
/// ends the text. In multiline mode, Rust's own `$` matches before every newline, as Python's
/// does, so the same translation holds there.
const PYTHON_END: &str = r"(?:$|(?=\n\z))";

/// The inline flags Python's `re` takes, with `-` between those it sets and those it clears.
const FLAGS: &str = "aiLmsux-";

const NAMED_CHARACTER: &str =
    r"a named character such as \N{EM DASH} isn't supported: write the character itself";

const ASCII_FLAG: &str =
    r"the ASCII flag (?a) isn't supported: write [0-9] for \d, [A-Za-z0-9_] for \w, and so on";

/// A pattern as Python's `re` reads it, being written as Rust's syntax reads the same.
struct Translation<'text> {
    characters: Peekable<Chars<'text>>,
    translated: String,
    is_in_class: bool,

    /// Whether verbose mode, `(?x)`, is on in each group open, the innermost last.
    verbose: Vec<bool>,
}

impl<'text> Translation<'text> {
    fn new(text: &'text str) -> Self {
        Self {
            characters: text.chars().peekable(),
            translated: String::with_capacity(text.len()),
            is_in_class: false,
            verbose: vec![false],
        }
    }

    fn is_verbose(&self) -> bool {
        self.verbose.last().copied().unwrap_or_default()
    }

    /// The escape after a `\`: `\Z` as `\z`, Python's end of the text, and `\<` and `\>` as
    /// the literals they are in Python, where Rust reads word boundaries.
    fn escape(&mut self) -> Result<(), &'static str> {
        match self.characters.next() {
            Some('N') if self.characters.peek() == Some(&'{') => return Err(NAMED_CHARACTER),
            Some('Z') if !self.is_in_class => self.translated.push_str(r"\z"),
            Some(bracket @ ('<' | '>')) => self.translated.push(bracket),
            Some(escaped) => {
                self.translated.push('\\');
                self.translated.push(escaped);
            }
            None => self.translated.push('\\'),
        }

        Ok(())
    }

    /// The start of a character class. A `]` first in it, or first after its `^`, is itself a
    /// member.
    fn open_class(&mut self) {
        self.is_in_class = true;
        self.translated.push('[');

        if self.characters.next_if_eq(&'^').is_some() {
            self.translated.push('^');
        }

        if self.characters.next_if_eq(&']').is_some() {
            self.translated.push_str(r"\]");
        }
    }

    /// A character in a class. Python reads `[`, `&` and `~` there literally, where Rust reads
    /// a nested class and set operations, and in verbose mode keeps whitespace and `#`, which
    /// Rust ignores.
    fn in_class(&mut self, character: char) {
        let is_verbose = self.is_verbose();

        match character {
            ']' => {
                self.is_in_class = false;
                self.translated.push(']');
            }
            '[' | '&' | '~' => {
                self.translated.push('\\');
                self.translated.push(character);
            }
            '#' if is_verbose => self.translated.push_str(r"\#"),
            space if is_verbose && space.is_whitespace() => {
                self.translated
                    .push_str(&format!(r"\x{{{:x}}}", u32::from(space)));
            }
            other => self.translated.push(other),
        }
    }

    /// Skips a comment, up to the end of its line or its closing `)`, as both engines ignore it,
    /// so that nothing in it, such as a `[`, is read as part of the pattern.
    fn skip_comment(&mut self, end: char) {
        while let Some(character) = self.characters.next() {
            if character == end {
                if end == '\n' {
                    self.translated.push('\n');
                }

                break;
            }

            if character == '\\' {
                self.characters.next();
            }
        }
    }

    /// A group, after its `(`: a `(?#…)` comment is skipped, and inline flags such as `(?x)`
    /// or `(?x:…)` are read for verbose mode. Each other group keeps its opener's mode.
    fn group(&mut self) -> Result<(), &'static str> {
        let is_verbose = self.is_verbose();

        if self.characters.next_if_eq(&'?').is_none() {
            self.translated.push('(');
            self.verbose.push(is_verbose);
        } else if self.characters.next_if_eq(&'#').is_some() {
            self.skip_comment(')');
        } else {
            let mut flags = String::new();

            while let Some(flag) = self.characters.next_if(|flag| FLAGS.contains(*flag)) {
                flags.push(flag);
            }

            let (set, cleared) = flags.split_once('-').unwrap_or((&flags, ""));

            if set.contains('a') {
                return Err(ASCII_FLAG);
            }

            let verbose = if set.contains('x') {
                true
            } else {
                is_verbose && !cleared.contains('x')
            };

            self.translated.push_str("(?");
            self.translated.push_str(&flags);

            if self.characters.next_if_eq(&')').is_some() {
                self.translated.push(')');
                self.verbose.pop();
                self.verbose.push(verbose);
            } else {
                let is_scoped = self.characters.peek() == Some(&':');

                self.verbose
                    .push(if is_scoped { verbose } else { is_verbose });
            }
        }

        Ok(())
    }

    /// The translation, or why the pattern can't mean here what it did in 0.x.
    fn run(mut self) -> Result<String, &'static str> {
        while let Some(character) = self.characters.next() {
            match character {
                '\\' => self.escape()?,
                other if self.is_in_class => self.in_class(other),
                '[' => self.open_class(),
                '(' => self.group()?,
                ')' => {
                    self.translated.push(')');

                    if self.verbose.len() > 1 {
                        self.verbose.pop();
                    }
                }
                '#' if self.is_verbose() => self.skip_comment('\n'),
                '$' => self.translated.push_str(PYTHON_END),
                other => self.translated.push(other),
            }
        }

        Ok(self.translated)
    }
}

/// `text`, a pattern as Python's `re` reads it, written as Rust's syntax reads the same: `$` as
/// [`PYTHON_END`], `\Z` as `\z`, `\<` and `\>` as literals, `[`, `&` and `~` in a class
/// escaped, as Python takes them literally there, and comments left out. A named character,
/// `\N{…}`, or the ASCII flag, `(?a)`, is refused, as Rust has neither.
fn translate(text: &str) -> Result<String, &'static str> {
    Translation::new(text).run()
}

/// Text that isn't a regular expression, or is one that can't mean here what it did in 0.x.
#[derive(Debug, thiserror::Error)]
pub enum PatternError {
    /// It doesn't compile.
    #[error("not a regular expression: {text}")]
    Invalid {
        text: String,

        #[source]
        source: fancy_regex::Error,
    },

    /// It uses a feature of Python's `re` that Rust's syntax lacks.
    #[error("{text}: {reason}")]
    Unsupported { text: String, reason: &'static str },
}

/// A regular expression a config gives, written back as the text it was given.
#[derive(Clone)]
pub struct Pattern {
    text: String,
    regex: Regex,
}

impl Pattern {
    /// `text`, translated, compiled as `wrap` makes the translation a regular expression.
    fn compiled(text: &str, wrap: fn(&str) -> String) -> Result<Self, PatternError> {
        let translated = translate(text).map_err(|reason| PatternError::Unsupported {
            text: text.to_owned(),
            reason,
        })?;

        let regex = Regex::new(&wrap(&translated)).map_err(|source| PatternError::Invalid {
            text: text.to_owned(),
            source,
        })?;

        Ok(Self {
            text: text.to_owned(),
            regex,
        })
    }

    /// `text`, to be searched for anywhere in a text, as Python's `re.search` does.
    pub fn search(text: &str) -> Result<Self, PatternError> {
        Self::compiled(text, str::to_owned)
    }

    /// `text`, to match a whole text, as Python's `re.fullmatch` does.
    pub fn whole(text: &str) -> Result<Self, PatternError> {
        Self::compiled(text, |translated| format!(r"\A(?:{translated})\z"))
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

impl Eq for Pattern {}

impl Serialize for Pattern {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(pattern: &str, text: &str) -> bool {
        Pattern::whole(pattern).unwrap().is_match(text)
    }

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
        assert!(matches("done$", "done"));
        assert!(!matches("done$", "done\n"));
        assert!(matches(r"done\Z", "done"));
        assert!(!Pattern::search(r"done\Z").unwrap().is_match("done\n"));
    }

    #[test]
    fn search_reads_angle_brackets_as_literals() {
        let html_comment = Pattern::search(r"^\<!--").unwrap();

        assert!(html_comment.is_match("<!-- bot -->"));
        assert!(matches(r"[\<\>]+", "<>"));
    }

    #[test]
    fn whole_reads_a_class_as_python_does() {
        assert_eq!(translate(r"\$5").unwrap(), r"\$5");
        assert_eq!(translate("[$]").unwrap(), "[$]");
        assert_eq!(translate("[^]a]").unwrap(), r"[^\]a]");
        assert!(matches("[[]", "["));
        assert!(matches("[]a]+", "]a"));
        assert!(matches("[a&&b]", "&"));
        assert!(matches("[~~]", "~"));
    }

    #[test]
    fn whole_skips_comments_as_python_does() {
        let verbose = "(?x) a  # [ opens a class\n [b-z]+$";

        assert!(Pattern::search(verbose).unwrap().is_match("abc"));
        assert!(matches("(?#[ is no class)a[b]", "ab"));
        assert!(matches("(?x)[ #]+", " #"));
        assert!(matches("(?x:a b) c", "ab c"));
    }

    #[test]
    fn search_refuses_what_rust_cannot_read() {
        let named = Pattern::search(r"\N{EM DASH}").err().unwrap();
        let ascii = Pattern::search(r"(?ai)\w+").err().unwrap();

        assert_eq!(
            named.to_string(),
            format!(r"\N{{EM DASH}}: {NAMED_CHARACTER}")
        );
        assert_eq!(ascii.to_string(), format!(r"(?ai)\w+: {ASCII_FLAG}"));
    }

    #[test]
    fn search_refuses_junk() {
        let error = Pattern::search("(unclosed").err().unwrap();

        assert_eq!(error.to_string(), "not a regular expression: (unclosed");
    }
}
