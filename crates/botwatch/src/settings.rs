//! What source configs share: local paths, the defaults of the local source types, and the
//! checks on their settings that serde can't express.

use std::fmt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde_json::Value;

use crate::duration;
use crate::duration::Span;

/// A setting outside the values it takes.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct InvalidSetting(pub String);

/// A local path, absolute and normalized without resolving symlinks, such as
/// `/home/me/log.jsonl`.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct LocalPath(String);

impl LocalPath {
    /// `text` normalized as `os.path.normpath` does: without `.`, doubled slashes or a
    /// trailing slash, and with each `..` taking the component before it. Refuses a relative
    /// path.
    pub fn parse(text: &str) -> Result<Self, InvalidSetting> {
        let path = Path::new(text);

        if !path.is_absolute() {
            return Err(InvalidSetting(format!("not an absolute path: {text}")));
        }

        let mut normalized = PathBuf::from("/");

        for component in path.components() {
            match component {
                Component::Normal(name) => normalized.push(name),
                Component::ParentDir => {
                    normalized.pop();
                }
                Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
            }
        }

        Ok(Self(normalized.to_string_lossy().into_owned()))
    }

    /// The path as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The path.
    pub fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }
}

impl fmt::Display for LocalPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Serialize for LocalPath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for LocalPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;

        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// Settings for every source of a local type, file or git. They have no defaults for which
/// records to report: rules are OR'd, so a default would widen each source rather than
/// narrow it.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalDefaults {
    /// The poll interval of each source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval: Option<Span>,

    /// The delay of each source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<Span>,

    /// The `quiet_after` of each source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,
}

impl LocalDefaults {
    /// The defaults a config gives every source of a local type, read from `written`, as the
    /// config writes them, or none without it.
    pub fn read(written: Option<&Value>) -> Result<Self, serde_json::Error> {
        let defaults: Option<Self> = written
            .map(|written| serde_json::from_value(written.clone()))
            .transpose()?;

        Ok(defaults.unwrap_or_default())
    }
}

/// Checks that `value`, the setting `name`, is more than zero, if given.
pub fn check_positive(name: &str, value: Option<Span>) -> Result<(), InvalidSetting> {
    match value {
        Some(Span(duration)) if duration.is_zero() => {
            Err(InvalidSetting(format!("{name} is more than 0s")))
        }
        _ => Ok(()),
    }
}

/// Checks that a `quiet_after`, if given, is more than zero and at most
/// [`duration::MAX_QUIET_AFTER`].
pub fn check_quiet_after(value: Option<Span>) -> Result<(), InvalidSetting> {
    check_positive("quiet_after", value)?;

    match value {
        Some(Span(duration)) if duration > duration::MAX_QUIET_AFTER => Err(InvalidSetting(
            format!("quiet_after is at most {}", Span(duration::MAX_QUIET_AFTER)),
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    #[test]
    fn parse_normalizes_without_resolving_symlinks() {
        let path = LocalPath::parse("/home/me//logs/./../session.jsonl/").unwrap();

        assert_eq!(path.as_str(), "/home/me/session.jsonl");
    }

    #[test]
    fn parse_refuses_a_relative_path() {
        assert!(LocalPath::parse("logs/session.jsonl").is_err());
    }

    #[test]
    fn check_quiet_after_bounds_it() {
        assert!(check_quiet_after(Some(Span(Duration::from_secs(86_400)))).is_ok());
        assert!(check_quiet_after(Some(Span(Duration::ZERO))).is_err());
        assert!(check_quiet_after(Some(Span(Duration::from_secs(u64::MAX / 2)))).is_err());
        assert!(check_quiet_after(None).is_ok());
    }
}
