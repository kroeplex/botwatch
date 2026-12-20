//! Services: per-run resources that sources share, such as a process supervisor. Each is
//! registered by its name, started before any source, after the services it needs, and
//! closed after every source is dropped, in reverse.

use std::any::Any;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use futures::future::BoxFuture;

use crate::source::BoxError;

/// A per-run resource that sources share, which a source type finds by its name in
/// [`Services`] as it builds them.
pub trait Service: Any + Send + Sync {
    /// Closes it, once every source is dropped.
    fn close(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// The services a source type's sources, or another service, need, by name.
pub type Needs = BTreeSet<&'static str>;

/// The services a run or a peek started, in the order they were started.
#[derive(Default)]
pub struct Services {
    started: Vec<(&'static str, Box<dyn Service>)>,
}

impl Services {
    /// The service started as `name`, if it was, and it's an `S`.
    pub fn get<S: Service>(&self, name: &str) -> Option<&S> {
        let (_name, service) = self
            .started
            .iter()
            .find(|(started, _service)| *started == name)?;

        let service: &dyn Any = service.as_ref();

        service.downcast_ref()
    }

    /// Whether the service `name` has been started.
    fn has(&self, name: &str) -> bool {
        self.started
            .iter()
            .any(|(started, _service)| *started == name)
    }

    /// Closes every service, in the reverse of the order they were started.
    pub async fn close(self) {
        for (_name, service) in self.started.into_iter().rev() {
            service.close().await;
        }
    }
}

/// A kind of service: it starts the service, once for a run or a peek.
pub trait ServiceType: Send + Sync {
    /// The name a source type's [`Needs`] give it by.
    fn name(&self) -> &'static str;

    /// The services it needs started before it.
    fn needs(&self) -> Needs;

    /// Starts it, with the services it needs.
    fn start(&self, services: &Services) -> Result<Box<dyn Service>, BoxError>;
}

/// The service types a program can start, by name.
pub type ServiceTypes = BTreeMap<&'static str, Box<dyn ServiceType>>;

/// Why the services couldn't be started.
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    /// No service type is registered for a name something needs.
    #[error("no service {0} is registered")]
    Unregistered(String),

    /// A service needs itself, through the services it needs.
    #[error("service {0} needs itself")]
    Cycle(String),

    /// A service failed as it started.
    #[error("starting {name}")]
    Start {
        name: String,

        #[source]
        error: BoxError,
    },
}

/// Starts `name` into `services`, after the services it needs, unless it's started already.
/// `starting` holds the services being started, which `name` can't need.
fn start_service(
    types: &ServiceTypes,
    name: &str,
    starting: &mut BTreeSet<&'static str>,
    services: &mut Services,
) -> Result<(), ServiceError> {
    let service_type = types
        .get(name)
        .ok_or_else(|| ServiceError::Unregistered(name.to_owned()))?;

    let name = service_type.name();

    if starting.contains(name) {
        return Err(ServiceError::Cycle(name.to_owned()));
    }

    if !services.has(name) {
        starting.insert(name);

        for need in service_type.needs() {
            start_service(types, need, starting, services)?;
        }

        let service = service_type
            .start(services)
            .map_err(|error| ServiceError::Start {
                name: name.to_owned(),
                error,
            })?;

        services.started.push((name, service));
        starting.remove(name);
    }

    Ok(())
}

/// Starts every service in `needs`, from `types`, each after the services it needs. If one
/// fails, those started are closed again.
pub async fn start(types: &ServiceTypes, needs: &Needs) -> Result<Services, ServiceError> {
    let mut services = Services::default();
    let mut starting = BTreeSet::new();

    let started = needs
        .iter()
        .try_for_each(|name| start_service(types, name, &mut starting, &mut services));

    match started {
        Ok(()) => Ok(services),
        Err(error) => {
            services.close().await;

            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;
    use std::sync::Mutex;

    /// What the test services did, in order, such as `started supervisor`.
    type Log = Arc<Mutex<Vec<String>>>;

    struct Logged {
        name: &'static str,
        log: Log,
    }

    impl Service for Logged {
        fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
            Box::pin(async move {
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("closed {}", self.name));
            })
        }
    }

    /// A service type that logs what it does, needing `needs`, and failing to start if told
    /// to.
    struct LoggedType {
        name: &'static str,
        needs: Vec<&'static str>,
        fails: bool,
        log: Log,
    }

    impl ServiceType for LoggedType {
        fn name(&self) -> &'static str {
            self.name
        }

        fn needs(&self) -> Needs {
            self.needs.iter().copied().collect()
        }

        fn start(&self, services: &Services) -> Result<Box<dyn Service>, BoxError> {
            let is_ready = self.needs.iter().all(|need| services.has(need));
            assert!(is_ready, "{} started before what it needs", self.name);

            if self.fails {
                return Err("no credentials".into());
            }

            self.log
                .lock()
                .unwrap()
                .push(format!("started {}", self.name));

            Ok(Box::new(Logged {
                name: self.name,
                log: Arc::clone(&self.log),
            }))
        }
    }

    fn types(entries: &[(&'static str, &[&'static str], bool)], log: &Log) -> ServiceTypes {
        entries
            .iter()
            .map(|(name, needs, fails)| {
                let service_type: Box<dyn ServiceType> = Box::new(LoggedType {
                    name,
                    needs: needs.to_vec(),
                    fails: *fails,
                    log: Arc::clone(log),
                });

                (*name, service_type)
            })
            .collect()
    }

    #[tokio::test]
    async fn start_starts_each_service_once_after_its_needs_and_close_reverses() {
        let log = Log::default();
        let types = types(
            &[
                ("doorbell", &["pubsub"], false),
                ("pubsub", &[], false),
                ("supervisor", &[], false),
            ],
            &log,
        );

        let services = start(&types, &Needs::from(["doorbell", "pubsub", "supervisor"]))
            .await
            .unwrap();
        let found: Option<&Logged> = services.get("pubsub");
        let found = found.map(|service| service.name);
        services.close().await;

        assert_eq!(found, Some("pubsub"));
        assert_eq!(
            *log.lock().unwrap(),
            [
                "started pubsub",
                "started doorbell",
                "started supervisor",
                "closed supervisor",
                "closed doorbell",
                "closed pubsub",
            ]
        );
    }

    #[tokio::test]
    async fn start_closes_what_it_started_when_one_fails() {
        let log = Log::default();
        let types = types(
            &[("doorbell", &["pubsub"], true), ("pubsub", &[], false)],
            &log,
        );

        let failed = start(&types, &Needs::from(["doorbell"])).await;

        assert!(matches!(failed, Err(ServiceError::Start { name, .. }) if name == "doorbell"));
        assert_eq!(*log.lock().unwrap(), ["started pubsub", "closed pubsub"]);
    }

    #[tokio::test]
    async fn start_refuses_an_unregistered_service_and_a_cycle() {
        let log = Log::default();
        let types = types(
            &[("ring", &["bell"], false), ("bell", &["ring"], false)],
            &log,
        );

        let unregistered = start(&types, &Needs::from(["pubsub"])).await;
        let cycle = start(&types, &Needs::from(["ring"])).await;

        assert!(matches!(unregistered, Err(ServiceError::Unregistered(name)) if name == "pubsub"));
        assert!(matches!(cycle, Err(ServiceError::Cycle(name)) if name == "ring"));
    }
}
