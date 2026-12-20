//! Source types, registered by their config's `type`, each building all of its sources at
//! once, since a type's sources can depend on each other.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::Value;

use crate::config::Config;
use crate::config::SourceConfig;
use crate::source::BoxSource;
use crate::source::SourceError;

/// What every source is built with.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Context {
    /// Whether each source makes one look, for a peek.
    pub once: bool,

    /// The config file's directory, where a command runs unless it sets its own.
    pub config_directory: PathBuf,
}

/// The stored states of sources no longer configured that a type still needs, by key, each
/// with the key of the configured source that needs it: a save keeps the state until that
/// source's first update is saved, as a removed thread's is kept until its conversation's top
/// level has seeded from it.
pub type Keep = BTreeMap<String, String>;

/// The sources a type built, by key, and the stored states of sources no longer configured
/// that it still needs kept.
#[derive(Default)]
pub struct Built {
    pub sources: Vec<(String, BoxSource)>,
    pub keep: Keep,
}

/// Why the sources couldn't be built.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    /// No type is registered for a config's `type`.
    #[error("no source type {0} is registered")]
    Unregistered(String),

    /// A source couldn't be built.
    #[error("{key}")]
    Source {
        key: String,

        #[source]
        error: SourceError,
    },
}

/// A source type: it builds its sources from their configs and stored states.
///
/// FIXME: RFC 0026's registry: `build` takes each type's raw config, so the closed
/// `SourceConfig` enum moves to the CLI, and a type declares the services it `needs`.
pub trait SourceType: Send + Sync {
    /// The config's `type` it builds.
    fn kind(&self) -> &'static str;

    /// Builds every configured source of this type, each resolved, from the stored states of
    /// this type, by key.
    fn build(
        &self,
        configs: &[SourceConfig],
        stored: &BTreeMap<String, Value>,
        context: &Context,
    ) -> Result<Built, BuildError>;
}

/// A type whose sources are each built on their own, such as the file and command types.
pub struct Independent(pub &'static str);

impl SourceType for Independent {
    fn kind(&self) -> &'static str {
        self.0
    }

    fn build(
        &self,
        configs: &[SourceConfig],
        stored: &BTreeMap<String, Value>,
        context: &Context,
    ) -> Result<Built, BuildError> {
        let mut built = Built::default();

        for config in configs {
            let key = config.key();

            let source = config
                .watch(stored.get(&key), context.once, &context.config_directory)
                .map_err(|error| BuildError::Source {
                    key: key.clone(),
                    error,
                })?;

            built.sources.push((key, source));
        }

        Ok(built)
    }
}

/// The source types a program runs, by `type`.
#[derive(Default)]
pub struct Registry {
    types: BTreeMap<&'static str, Box<dyn SourceType>>,
}

impl Registry {
    /// Registers `source_type`, replacing any of the same `type`.
    pub fn register(&mut self, source_type: Box<dyn SourceType>) {
        self.types.insert(source_type.kind(), source_type);
    }

    /// Builds every source `config` watches, from `stored`, type by type, in the config's
    /// order.
    pub fn build(
        &self,
        config: &Config,
        stored: &BTreeMap<String, Value>,
        context: &Context,
    ) -> Result<Built, BuildError> {
        let mut by_type: BTreeMap<&str, Vec<SourceConfig>> = BTreeMap::new();

        for source in config.sources() {
            by_type
                .entry(source.kind())
                .or_default()
                .push(config.resolve(source));
        }

        let mut built = Built::default();

        for (kind, configs) in by_type {
            let source_type = self
                .types
                .get(kind)
                .ok_or_else(|| BuildError::Unregistered(kind.to_owned()))?;

            let of_type: BTreeMap<String, Value> = stored
                .iter()
                .filter(|(_key, state)| state.get("type").and_then(Value::as_str) == Some(kind))
                .map(|(key, state)| (key.clone(), state.clone()))
                .collect();

            let mut type_built = source_type.build(&configs, &of_type, context)?;
            built.sources.append(&mut type_built.sources);
            built.keep.append(&mut type_built.keep);
        }

        let order: Vec<String> = config.sources().iter().map(SourceConfig::key).collect();
        built
            .sources
            .sort_by_key(|(key, _source)| order.iter().position(|ordered| ordered == key));

        Ok(built)
    }
}
