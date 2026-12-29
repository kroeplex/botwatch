//! Services: per-run resources that sources share, such as the Pub/Sub engine. Each is
//! registered by its name, started before any source, after the services it needs, and
//! closed after every source is dropped, in reverse. A service reports what goes wrong to
//! the run, which writes it as it happens.

use std::any::Any;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::PoisonError;

use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::stream::SelectAll;
use tokio_util::sync::CancellationToken;

use crate::record::RunEvent;
use crate::source::BoxError;
use crate::source::Fault;

/// A per-run resource that sources share, which a source type finds by its name in
/// [`Services`] as it builds them.
pub trait Service: Any + Send + Sync {
    /// Opens it, once the run has replayed its buffer, before any source starts, such as the
    /// doorbell's subscription, which a message posted after a source's opening poll has to
    /// ring: nothing, unless it says.
    fn open(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    /// Closes it, once every source is dropped.
    fn close(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// What a service has to tell the run, as it happens.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Notice {
    /// A read of a source failed, short of taking the source down, or once it's down already.
    Failing(Fault),

    /// A source has gone down, and keeps trying.
    Down(Fault),

    /// An event for the run to write, with a `seq`, and never to buffer.
    Event(RunEvent),
}

/// What a service reports to the run as it happens, such as a subscription gone down, each
/// with the key of the source it's about, or that it's written under.
pub type Reports = BoxStream<'static, (String, Notice)>;

/// A service as it started: itself, and what it reports to the run, if anything.
pub struct Started {
    pub service: Box<dyn Service>,
    pub reports: Option<Reports>,
}

/// The services a source type's sources, or another service, need, by name.
pub type Needs = BTreeSet<&'static str>;

/// The services a run or a peek started, in the order they were started, and what they
/// report.
#[derive(Default)]
pub struct Services {
    started: Vec<(&'static str, Box<dyn Service>)>,

    // Behind a lock, so that a service starting can be lent the services, which a stream
    // alone, not being `Sync`, would forbid.
    reports: Mutex<Vec<Reports>>,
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

    /// Adds `started`, the service `name`, after those started before it.
    fn add(&mut self, name: &'static str, started: Started) {
        self.started.push((name, started.service));

        self.reports
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(started.reports);
    }

    /// Services that have started none, reporting `reports`, for tests of what drains them.
    #[cfg(test)]
    pub(crate) fn reporting(reports: Reports) -> Self {
        Self {
            started: Vec::new(),
            reports: Mutex::new(vec![reports]),
        }
    }

    /// What every service reports to the run, merged, for the run or the peek to drain beside
    /// its select. It's taken once: a second call gives nothing.
    pub fn reports(&mut self) -> SelectAll<Reports> {
        let reports = self
            .reports
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);

        futures::stream::select_all(std::mem::take(reports))
    }

    /// Opens every service, in the order they were started, unless `stop` ends the wait
    /// first.
    pub async fn open(&mut self, stop: &CancellationToken) {
        for (_name, service) in &mut self.started {
            tokio::select! {
                () = stop.cancelled() => {}
                () = service.open() => {}
            }
        }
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

    /// Whether a run starts it whether or not a source type needs it, as the doorbell a
    /// config sets: not, unless it says.
    fn is_wanted(&self) -> bool {
        false
    }

    /// Starts it, with the services it needs, ending any wait, such as for a subscription to
    /// come up, once `stop` is cancelled.
    fn start<'a>(
        &'a self,
        services: &'a Services,
        stop: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Started, BoxError>>;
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

/// Adds the service type `name`, from `types`, to `ordered`, after the service types it
/// needs, unless it's there already. `visiting` holds those whose needs are being added,
/// which `name` can't be one of.
fn visit<'types>(
    types: &'types ServiceTypes,
    name: &str,
    visiting: &mut BTreeSet<&'static str>,
    ordered: &mut Vec<&'types dyn ServiceType>,
) -> Result<(), ServiceError> {
    let service_type = types
        .get(name)
        .ok_or_else(|| ServiceError::Unregistered(name.to_owned()))?;

    let name = service_type.name();

    if visiting.contains(name) {
        return Err(ServiceError::Cycle(name.to_owned()));
    }

    let is_ordered = ordered.iter().any(|ordered| ordered.name() == name);

    if !is_ordered {
        visiting.insert(name);

        for need in service_type.needs() {
            visit(types, need, visiting, ordered)?;
        }

        visiting.remove(name);
        ordered.push(service_type.as_ref());
    }

    Ok(())
}

/// The service types of `needs`, and of the services they need, from `types`, each after
/// those it needs.
fn order<'types>(
    types: &'types ServiceTypes,
    needs: &Needs,
) -> Result<Vec<&'types dyn ServiceType>, ServiceError> {
    let mut visiting = BTreeSet::new();
    let mut ordered = Vec::new();

    for name in needs {
        visit(types, name, &mut visiting, &mut ordered)?;
    }

    Ok(ordered)
}

/// Starts every service in `needs`, from `types`, each after the services it needs, ending
/// any start's wait once `stop` is cancelled. If one fails, those started are closed again.
pub async fn start(
    types: &ServiceTypes,
    needs: &Needs,
    stop: &CancellationToken,
) -> Result<Services, ServiceError> {
    let mut services = Services::default();

    for service_type in order(types, needs)? {
        let name = service_type.name();

        match service_type.start(&services, stop).await {
            Ok(started) => services.add(name, started),
            Err(error) => {
                services.close().await;

                return Err(ServiceError::Start {
                    name: name.to_owned(),
                    error,
                });
            }
        }
    }

    Ok(services)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::network::Reach;

    use std::sync::Arc;
    use std::sync::Mutex;

    use futures::StreamExt;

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

    /// A service type that logs what it does, needing `needs`, failing to start if told to,
    /// and reporting a source down as it starts.
    struct LoggedType {
        name: &'static str,
        needs: Vec<&'static str>,
        fails: bool,
        log: Log,
    }

    /// A source gone down, as a service reports it.
    fn down(key: &str) -> (String, Notice) {
        let fault = Fault::new("HTTP 503: down".to_owned(), Reach::Reached);

        (key.to_owned(), Notice::Down(fault))
    }

    impl ServiceType for LoggedType {
        fn name(&self) -> &'static str {
            self.name
        }

        fn needs(&self) -> Needs {
            self.needs.iter().copied().collect()
        }

        fn start<'a>(
            &'a self,
            services: &'a Services,
            stop: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<Started, BoxError>> {
            Box::pin(async move {
                let is_ready = self.needs.iter().all(|need| services.has(need));
                assert!(is_ready, "{} started before what it needs", self.name);
                assert!(!stop.is_cancelled());

                if self.fails {
                    return Err("no credentials".into());
                }

                self.log
                    .lock()
                    .unwrap()
                    .push(format!("started {}", self.name));

                let reports: Reports = Box::pin(futures::stream::iter([down(&format!(
                    "pubsub:{}",
                    self.name
                ))]));

                Ok(Started {
                    service: Box::new(Logged {
                        name: self.name,
                        log: Arc::clone(&self.log),
                    }),
                    reports: Some(reports),
                })
            })
        }
    }

    impl Services {
        fn has(&self, name: &str) -> bool {
            self.started
                .iter()
                .any(|(started, _service)| *started == name)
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
        let needs = Needs::from(["doorbell", "pubsub", "supervisor"]);

        let mut services = start(&types, &needs, &CancellationToken::new())
            .await
            .unwrap();
        let found: Option<&Logged> = services.get("pubsub");
        let found = found.map(|service| service.name);
        let reported: Vec<String> = services.reports().map(|(key, _notice)| key).collect().await;
        services.close().await;

        assert_eq!(found, Some("pubsub"));
        assert_eq!(
            reported.iter().collect::<BTreeSet<_>>(),
            BTreeSet::from([
                &"pubsub:doorbell".to_owned(),
                &"pubsub:pubsub".to_owned(),
                &"pubsub:supervisor".to_owned(),
            ])
        );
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

        let failed = start(
            &types,
            &Needs::from(["doorbell"]),
            &CancellationToken::new(),
        )
        .await;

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
        let stop = CancellationToken::new();

        let unregistered = start(&types, &Needs::from(["pubsub"]), &stop).await;
        let cycle = start(&types, &Needs::from(["ring"]), &stop).await;

        assert!(matches!(unregistered, Err(ServiceError::Unregistered(name)) if name == "pubsub"));
        assert!(matches!(cycle, Err(ServiceError::Cycle(name)) if name == "ring"));
        assert!(log.lock().unwrap().is_empty());
    }
}
