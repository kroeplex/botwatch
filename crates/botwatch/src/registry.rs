//! Source types, registered by their config's `type`. Each reads its own sources' settings
//! and defaults, declares the services its sources need, and builds all of its sources at
//! once, since a type's sources can depend on each other. A config is read and checked
//! through the registry, so it holds only the types registered.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;

use crate::config;
use crate::config::Config;
use crate::config::ConfigError;
use crate::config::SourceConfig;
use crate::files;
use crate::service;
use crate::service::Needs;
use crate::service::ServiceError;
use crate::service::ServiceType;
use crate::service::ServiceTypes;
use crate::service::Services;
use crate::settings::InvalidSetting;
use crate::source::BoxSource;

/// A configured source, as the run tracks it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Watched {
    /// Its key, derived from what it watches, such as `file:/home/me/session.jsonl`.
    pub key: String,

    /// How long it can go quiet before it's reported, if ever.
    pub quiet_after: Option<Duration>,
}

/// What sources are built for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Policy {
    /// A run, which saves each update, to a state file if it has one. A type whose sources
    /// need one, such as Pub/Sub's, which acknowledge what they consume only once it's saved,
    /// refuses to build without it.
    Run { has_state_file: bool },

    /// A peek, which looks once at each source and saves nothing, so a source holds nothing
    /// back under its delay.
    Peek,
}

/// A type's sources, as the config gives them.
#[derive(Clone, Debug, PartialEq)]
pub struct Configs {
    /// Each source's config, as written, in the config's order.
    pub sources: Vec<SourceConfig>,

    /// The type's defaults, as written, if the config gives any.
    pub defaults: Option<Value>,

    /// The config file's directory, where a command runs unless it sets its own.
    pub directory: PathBuf,
}

/// Stored source states, by key, each tagged with its type.
pub type Stored = BTreeMap<String, Value>;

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

/// A source type: it reads its sources' configs and its defaults, and builds all of its
/// sources at once, for a run or a peek.
pub trait SourceType: Send + Sync {
    /// The config's `type` it reads.
    fn kind(&self) -> &'static str;

    /// Checks the defaults a config gives every source of this type, as written.
    fn check_defaults(&self, defaults: &Value) -> Result<(), ConfigError>;

    /// How the run tracks a source of this type, from its config, which it checks, with
    /// `defaults`, the type's as written, applied.
    fn watched(
        &self,
        source: &SourceConfig,
        defaults: Option<&Value>,
    ) -> Result<Watched, ConfigError>;

    /// The services this type's sources need, such as the Pub/Sub engine.
    fn needs(&self, configs: &Configs) -> Needs;

    /// Builds this type's sources from their configs, every stored state of this type,
    /// configured or not, the policy and the services.
    fn build(
        &self,
        configs: Configs,
        stored: Stored,
        policy: Policy,
        services: &Services,
    ) -> Result<Built, ConfigError>;
}

/// Why a watch set's services or sources couldn't be started.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// A service couldn't be started.
    #[error(transparent)]
    Services(#[from] ServiceError),

    /// A source couldn't be built.
    #[error(transparent)]
    Sources(#[from] ConfigError),
}

/// The keys in `watched` that appear more than once, sorted.
fn duplicate_keys(watched: &[Watched]) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut duplicates = BTreeSet::new();

    for watched in watched {
        if !seen.insert(watched.key.clone()) {
            duplicates.insert(watched.key.clone());
        }
    }

    duplicates
}

/// The source and service types a program runs, by name.
#[derive(Default)]
pub struct Registry {
    types: BTreeMap<&'static str, Box<dyn SourceType>>,
    services: ServiceTypes,
}

impl Registry {
    /// Registers `source_type`, replacing any of the same `type`.
    pub fn register(&mut self, source_type: Box<dyn SourceType>) {
        self.types.insert(source_type.kind(), source_type);
    }

    /// Registers `service_type`, replacing any of the same name.
    pub fn register_service(&mut self, service_type: Box<dyn ServiceType>) {
        self.services.insert(service_type.name(), service_type);
    }

    /// The type registered as `kind`.
    fn source_type(&self, kind: &str) -> Result<&dyn SourceType, ConfigError> {
        self.types
            .get(kind)
            .map(AsRef::as_ref)
            .ok_or_else(|| ConfigError::Unregistered(kind.to_owned()))
    }

    /// How the run tracks `source`, one of `config`'s, as its type reads it.
    fn track(&self, config: &Config, source: &SourceConfig) -> Result<Watched, ConfigError> {
        let kind = source.kind();

        self.source_type(kind)?
            .watched(source, config.defaults_of(kind))
    }

    /// `source`'s key, as its type derives it, with `config`'s defaults.
    pub fn key(&self, config: &Config, source: &SourceConfig) -> Result<String, ConfigError> {
        Ok(self.track(config, source)?.key)
    }

    /// Every source `config` watches, as the run tracks it, in the config's order.
    pub fn watched(&self, config: &Config) -> Result<Vec<Watched>, ConfigError> {
        config
            .sources()
            .iter()
            .map(|source| self.track(config, source))
            .collect()
    }

    /// Checks `config` against the registered types: each type's defaults, each source's
    /// settings, and no source watched twice.
    pub fn check(&self, config: &Config) -> Result<(), ConfigError> {
        for (kind, defaults) in config.defaults.iter().flatten() {
            self.source_type(kind)?.check_defaults(defaults)?;
        }

        let duplicates = duplicate_keys(&self.watched(config)?);

        if duplicates.is_empty() {
            Ok(())
        } else {
            let listed: Vec<String> = duplicates.into_iter().collect();

            Err(ConfigError::Invalid(InvalidSetting(format!(
                "sources watched twice: {}",
                listed.join(", ")
            ))))
        }
    }

    /// Parses and checks a config, as JSON or YAML.
    pub fn parse(&self, text: &str, is_json: bool) -> Result<Config, ConfigError> {
        let config = Config::parse(text, is_json)?;
        self.check(&config)?;

        Ok(config)
    }

    /// Reads and checks a config file: JSON when `path` ends in `.json`, and YAML otherwise.
    pub fn load(&self, path: &Path) -> Result<Config, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;

        self.parse(&text, config::is_json(path))
    }

    /// Writes `config` atomically, as JSON when `path` ends in `.json` and as YAML otherwise,
    /// once it reads back as a config that checks.
    pub fn save(&self, config: &Config, path: &Path) -> Result<(), ConfigError> {
        let is_json = config::is_json(path);
        let text = config.to_text(is_json)?;
        self.parse(&text, is_json)?;

        files::write_atomically(path, &text).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })
    }

    /// The source in `config` with `key`, if it's watched.
    pub fn find<'config>(
        &self,
        config: &'config Config,
        key: &str,
    ) -> Option<&'config SourceConfig> {
        config
            .sources()
            .iter()
            .find(|source| self.key(config, source).is_ok_and(|found| found == key))
    }

    /// `config` with `source` added, or replacing the one with its key in place.
    pub fn with_source(
        &self,
        config: &Config,
        source: SourceConfig,
    ) -> Result<Config, ConfigError> {
        let key = self.key(config, &source)?;
        let mut sources = config.sources().to_vec();

        let existing = sources
            .iter_mut()
            .find(|existing| self.key(config, existing).is_ok_and(|found| found == key));

        match existing {
            Some(existing) => *existing = source,
            None => sources.push(source),
        }

        Ok(Config {
            sources: Some(sources),
            ..config.clone()
        })
    }

    /// `config` without the sources whose keys are in `keys`.
    pub fn without(&self, config: &Config, keys: &BTreeSet<String>) -> Config {
        let sources = config
            .sources()
            .iter()
            .filter(|source| {
                self.key(config, source)
                    .is_ok_and(|key| !keys.contains(&key))
            })
            .cloned()
            .collect();

        Config {
            sources: Some(sources),
            ..config.clone()
        }
    }

    /// `config`'s sources by type, each with its type, its defaults and `directory`, in the
    /// order of the types' names.
    fn by_type(
        &self,
        config: &Config,
        directory: &Path,
    ) -> Result<Vec<(&dyn SourceType, Configs)>, ConfigError> {
        let mut by_type: BTreeMap<&str, Vec<SourceConfig>> = BTreeMap::new();

        for source in config.sources() {
            by_type
                .entry(source.kind())
                .or_default()
                .push(source.clone());
        }

        by_type
            .into_iter()
            .map(|(kind, sources)| {
                let configs = Configs {
                    sources,
                    defaults: config.defaults_of(kind).cloned(),
                    directory: directory.to_path_buf(),
                };

                Ok((self.source_type(kind)?, configs))
            })
            .collect()
    }

    /// Builds the sources of each type in `by_type`, from its stored states in `stored`, in
    /// `config`'s order, keeping the stored states each type still needs.
    fn build(
        &self,
        config: &Config,
        by_type: Vec<(&dyn SourceType, Configs)>,
        stored: &Stored,
        policy: Policy,
        services: &Services,
    ) -> Result<Built, ConfigError> {
        let mut sources = Vec::new();
        let mut keep = Keep::new();

        for (source_type, configs) in by_type {
            let kind = source_type.kind();

            let of_type: Stored = stored
                .iter()
                .filter(|(_key, state)| state.get("type").and_then(Value::as_str) == Some(kind))
                .map(|(key, state)| (key.clone(), state.clone()))
                .collect();

            let built = source_type.build(configs, of_type, policy, services)?;

            sources.extend(built.sources);
            keep.extend(built.keep);
        }

        let order: Vec<String> = self
            .watched(config)?
            .into_iter()
            .map(|watched| watched.key)
            .collect();

        let position = |key: &String| order.iter().position(|ordered| ordered == key);

        sources.sort_by(|(left, _left), (right, _right)| {
            position(left)
                .cmp(&position(right))
                .then_with(|| left.cmp(right))
        });

        Ok(Built { sources, keep })
    }

    /// Starts every source `config` watches, from `stored`, for `policy`: first the services
    /// their types need, then the sources, type by type, in the config's order. A command
    /// runs in `directory`, the config file's, unless it sets its own. If a source can't be
    /// built, the services are closed again.
    pub async fn start(
        &self,
        config: &Config,
        directory: &Path,
        stored: &Stored,
        policy: Policy,
    ) -> Result<(Services, Built), StartError> {
        let by_type = self.by_type(config, directory)?;

        let needs: Needs = by_type
            .iter()
            .flat_map(|(source_type, configs)| source_type.needs(configs))
            .collect();

        let services = service::start(&self.services, &needs).await?;

        match self.build(config, by_type, stored, policy, &services) {
            Ok(built) => Ok((services, built)),
            Err(error) => {
                services.close().await;

                Err(error.into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;
    use std::sync::Mutex;

    use futures::future::BoxFuture;
    use serde::Deserialize;

    use crate::duration::Span;
    use crate::service::Service;
    use crate::source::BoxError;
    use crate::source::ErasedSource;
    use crate::source::ErasedStep;
    use crate::source::SourceError;

    /// What the test types and service did, in order.
    type Log = Arc<Mutex<Vec<String>>>;

    /// A source that never takes a step.
    struct Idle;

    impl ErasedSource for Idle {
        fn next(&mut self) -> BoxFuture<'_, Result<ErasedStep, SourceError>> {
            Box::pin(futures::future::pending())
        }

        fn saved(&mut self) {}
    }

    struct Clock(Log);

    impl Service for Clock {
        fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
            Box::pin(async move { self.0.lock().unwrap().push("closed clock".to_owned()) })
        }
    }

    struct ClockType(Log);

    impl ServiceType for ClockType {
        fn name(&self) -> &'static str {
            "clock"
        }

        fn needs(&self) -> Needs {
            Needs::new()
        }

        fn start(&self, _services: &Services) -> Result<Box<dyn Service>, BoxError> {
            self.0.lock().unwrap().push("started clock".to_owned());

            Ok(Box::new(Clock(Arc::clone(&self.0))))
        }
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct NamedConfig {
        name: String,

        #[serde(default)]
        quiet_after: Option<Span>,
    }

    #[derive(Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct NamedDefaults {
        #[serde(default)]
        quiet_after: Option<Span>,
    }

    /// A test type whose sources are named, keyed `<kind>:<name>`, with a `quiet_after` its
    /// defaults can give. They need the clock; one named `broken` can't be built, and one
    /// named `needs-state` can't be built for a run without a state file; the type
    /// keeps each state of its own no longer configured for its first source, and logs the
    /// stored states it's given.
    struct Named {
        kind: &'static str,
        log: Log,
    }

    impl SourceType for Named {
        fn kind(&self) -> &'static str {
            self.kind
        }

        fn check_defaults(&self, defaults: &Value) -> Result<(), ConfigError> {
            let _defaults: NamedDefaults = serde_json::from_value(defaults.clone())?;

            Ok(())
        }

        fn watched(
            &self,
            source: &SourceConfig,
            defaults: Option<&Value>,
        ) -> Result<Watched, ConfigError> {
            let config: NamedConfig = source.read()?;

            let defaults: Option<NamedDefaults> = defaults
                .map(|defaults| serde_json::from_value(defaults.clone()))
                .transpose()?;

            let quiet_after = config
                .quiet_after
                .or(defaults.unwrap_or_default().quiet_after);

            Ok(Watched {
                key: format!("{}:{}", self.kind, config.name),
                quiet_after: quiet_after.map(|Span(duration)| duration),
            })
        }

        fn needs(&self, _configs: &Configs) -> Needs {
            Needs::from(["clock"])
        }

        fn build(
            &self,
            configs: Configs,
            stored: Stored,
            policy: Policy,
            services: &Services,
        ) -> Result<Built, ConfigError> {
            let clock: Option<&Clock> = services.get("clock");
            assert!(clock.is_some(), "built without the clock");

            self.log.lock().unwrap().extend(stored.keys().cloned());

            let mut sources: Vec<(String, BoxSource)> = Vec::new();

            for source in &configs.sources {
                let key = self.watched(source, None)?.key;

                if key.ends_with(":broken") {
                    return Err(InvalidSetting("cannot be built".to_owned()).into());
                }

                if key.ends_with(":needs-state")
                    && policy
                        == (Policy::Run {
                            has_state_file: false,
                        })
                {
                    return Err(InvalidSetting("needs --state".to_owned()).into());
                }

                sources.push((key, Box::new(Idle)));
            }

            let first = sources.first().map(|(key, _source)| key.clone());

            let keep = stored
                .into_keys()
                .filter(|key| {
                    !sources
                        .iter()
                        .any(|(configured, _source)| configured == key)
                })
                .filter_map(|key| Some((key, first.clone()?)))
                .collect();

            Ok(Built { sources, keep })
        }
    }

    fn registry(log: &Log) -> Registry {
        let mut registry = Registry::default();

        for kind in ["counter", "tally"] {
            registry.register(Box::new(Named {
                kind,
                log: Arc::clone(log),
            }));
        }

        registry.register_service(Box::new(ClockType(Arc::clone(log))));

        registry
    }

    const CONFIG: &str = r#"{
        "defaults": {"counter": {"quiet_after": "3d"}},
        "sources": [
            {"type": "counter", "name": "b"},
            {"type": "tally", "name": "a", "quiet_after": "1h"},
            {"type": "counter", "name": "a"}
        ]
    }"#;

    fn keys(built: &Built) -> Vec<&str> {
        built
            .sources
            .iter()
            .map(|(key, _source)| key.as_str())
            .collect()
    }

    #[test]
    fn watched_reads_each_source_with_its_types_defaults() {
        let registry = registry(&Log::default());
        let config = registry.parse(CONFIG, true).unwrap();

        let watched = registry.watched(&config).unwrap();

        let tracked: Vec<(&str, Option<Duration>)> = watched
            .iter()
            .map(|watched| (watched.key.as_str(), watched.quiet_after))
            .collect();
        assert_eq!(
            tracked,
            [
                ("counter:b", Some(Duration::from_secs(3 * 86_400))),
                ("tally:a", Some(Duration::from_secs(3600))),
                ("counter:a", Some(Duration::from_secs(3 * 86_400))),
            ]
        );
    }

    #[test]
    fn parse_refuses_unregistered_types_bad_defaults_and_a_source_watched_twice() {
        let registry = registry(&Log::default());

        let source = registry.parse(r#"{"sources": [{"type": "slack"}]}"#, true);
        let defaults = registry.parse(r#"{"defaults": {"slack": {}}}"#, true);
        let bad = registry.parse(r#"{"defaults": {"tally": {"max_line": 1}}}"#, true);
        let twice = registry.parse(
            r#"{"sources": [{"type": "tally", "name": "a"}, {"type": "tally", "name": "a"}]}"#,
            true,
        );

        assert!(matches!(source, Err(ConfigError::Unregistered(kind)) if kind == "slack"));
        assert!(matches!(defaults, Err(ConfigError::Unregistered(kind)) if kind == "slack"));
        assert!(matches!(bad, Err(ConfigError::Json(_))));
        assert!(matches!(twice, Err(ConfigError::Invalid(_))));
    }

    #[test]
    fn with_source_replaces_in_place_and_without_removes() {
        let registry = registry(&Log::default());
        let config = registry.parse(CONFIG, true).unwrap();
        let replacement: SourceConfig = serde_json::from_value(
            serde_json::json!({"type": "counter", "name": "b", "quiet_after": "1m"}),
        )
        .unwrap();

        let replaced = registry.with_source(&config, replacement.clone()).unwrap();
        let removed = registry.without(&config, &BTreeSet::from(["tally:a".to_owned()]));

        assert_eq!(replaced.sources()[0], replacement);
        assert_eq!(replaced.sources().len(), 3);
        assert_eq!(removed.sources().len(), 2);
        assert!(registry.find(&removed, "tally:a").is_none());
    }

    #[tokio::test]
    async fn start_builds_each_type_from_its_own_states_in_the_configs_order() {
        let log = Log::default();
        let registry = registry(&log);
        let config = registry.parse(CONFIG, true).unwrap();
        let stored: Stored = serde_json::from_value(serde_json::json!({
            "counter:b": {"type": "counter"},
            "counter:gone": {"type": "counter"},
            "file:/var/log/app.jsonl": {"type": "file"},
            "tally:gone": {"type": "tally"},
        }))
        .unwrap();

        let (services, built) = registry
            .start(
                &config,
                Path::new("/home/me"),
                &stored,
                Policy::Run {
                    has_state_file: true,
                },
            )
            .await
            .unwrap();
        services.close().await;

        assert_eq!(keys(&built), ["counter:b", "tally:a", "counter:a"]);
        assert_eq!(
            *log.lock().unwrap(),
            [
                "started clock",
                "counter:b",
                "counter:gone",
                "tally:gone",
                "closed clock",
            ]
        );
        assert_eq!(
            built.keep,
            Keep::from([
                ("counter:gone".to_owned(), "counter:b".to_owned()),
                ("tally:gone".to_owned(), "tally:a".to_owned()),
            ])
        );
    }

    #[tokio::test]
    async fn start_closes_the_services_when_a_source_cannot_be_built() {
        let log = Log::default();
        let registry = registry(&log);
        let config = registry
            .parse(
                r#"{"sources": [{"type": "tally", "name": "broken"}]}"#,
                true,
            )
            .unwrap();

        let started = registry
            .start(&config, Path::new("/home/me"), &Stored::new(), Policy::Peek)
            .await;

        assert!(matches!(started, Err(StartError::Sources(_))));
        assert_eq!(*log.lock().unwrap(), ["started clock", "closed clock"]);
    }

    #[tokio::test]
    async fn start_lets_a_type_refuse_a_run_without_a_state_file() {
        let registry = registry(&Log::default());
        let config = registry
            .parse(
                r#"{"sources": [{"type": "tally", "name": "needs-state"}]}"#,
                true,
            )
            .unwrap();
        let stored = Stored::new();
        let start = |policy| registry.start(&config, Path::new("/home/me"), &stored, policy);

        let stateless = start(Policy::Run {
            has_state_file: false,
        })
        .await;
        let stateful = start(Policy::Run {
            has_state_file: true,
        })
        .await;
        let peek = start(Policy::Peek).await;

        assert!(matches!(stateless, Err(StartError::Sources(_))));
        assert!(stateful.is_ok());
        assert!(peek.is_ok());
    }
}
