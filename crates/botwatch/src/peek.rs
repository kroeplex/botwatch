//! The peek policy: one bounded look at a watch set, writing what a run would report and
//! changing nothing. It replays the buffer without marking it, then looks once at every
//! source, never telling one its update was saved, and never saves.

use std::collections::BTreeSet;
use std::time::Duration;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use futures::stream::SelectAll;
use serde::Serialize;
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::engine;
use crate::engine::Pending;
use crate::pubsub;
use crate::pubsub::api::PubSubError;
use crate::pubsub::engine::Engine;
use crate::record;
use crate::record::RunEvent;
use crate::service::Notice;
use crate::service::Reports;
use crate::service::Services;
use crate::source;
use crate::source::BoxSource;
use crate::source::SourceError;
use crate::source::Step;
use crate::state::Buffered;
use crate::time::Time;
use crate::writer::OutputError;
use crate::writer::Writer;

/// How long a peek looks by default: long enough for a credentials token, a subscription's
/// lookup and a pull, which can take several seconds.
pub const TIMEOUT: Duration = Duration::from_secs(10);

/// The `type` of a source a peek didn't fully look at.
pub const SOURCE_UNCHECKED: &str = "botwatch.source_unchecked";

/// Why a peek didn't fully look at a source.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UncheckedReason {
    /// A Pub/Sub subscription with a dead-letter policy, under which a hand-back counts as a
    /// delivery attempt, so it isn't pulled.
    DeadLetterPolicy,

    /// A Pub/Sub subscription that doesn't exist, which a look never creates.
    MissingSubscription,

    /// A Pub/Sub pull request was in flight at the timeout.
    CutOff,

    /// It hadn't finished its look by the timeout.
    Timeout,
}

/// A peek didn't fully look at a source, so it may hold something a run would report.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct SourceUnchecked {
    #[serde(rename = "type")]
    kind: &'static str,

    id: String,
    time: Time,
    reason: UncheckedReason,
}

/// One line of a peek's output: a run's record, with a `seq` only on a replay, since a peek
/// issues none.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PeekRecord {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,

    pub replay: bool,

    /// Whether a run would wake the caller with it.
    pub wake: bool,

    pub source: String,
    pub event: Value,
}

/// How a peek ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeekOutcome {
    /// It wrote a record that would wake the caller.
    Woken,

    /// Every source finished its look and found nothing.
    Nothing,

    /// A source failed, or wasn't fully looked at.
    Incomplete,

    /// Its stop token ended it, as a newer run's signal does.
    Stopped,
}

/// Everything a peek looks at.
pub struct Peek {
    /// The sources, built for one look, by key, in the config's order.
    pub sources: Vec<(String, BoxSource)>,

    /// The peek's services, closed once every source is dropped: the Pub/Sub engine among
    /// them, if a source uses one, tells a source cut off at the timeout.
    pub services: Services,

    /// How long it looks.
    pub timeout: Duration,
}

/// What a peek has written so far.
struct Look {
    writer: Writer,
    is_woken: bool,
    is_incomplete: bool,
}

impl Look {
    fn write(&mut self, record: &PeekRecord) {
        // A record holds only JSON values, which always serialize.
        let line = serde_json::to_string(record).unwrap_or_default() + "\n";

        self.writer.write(line);
        self.is_woken = self.is_woken || record.wake;
    }

    /// Writes `buffer` as a run replays it, marking nothing.
    fn replay(&mut self, buffer: &[Buffered]) {
        for entry in buffer {
            self.write(&PeekRecord {
                seq: Some(entry.seq),
                replay: true,
                wake: !entry.replayed && record::wakes(&entry.event),
                source: entry.source.clone(),
                event: entry.event.clone(),
            });
        }
    }

    /// Writes an update's events, each of which would wake the caller.
    fn deliver(&mut self, key: &str, events: Vec<Value>) {
        for event in events {
            self.write(&PeekRecord {
                seq: None,
                replay: false,
                wake: true,
                source: key.to_owned(),
                event,
            });
        }
    }

    /// Writes that a source's look fell short.
    fn report(&mut self, key: &str, event: Value) {
        self.write(&PeekRecord {
            seq: None,
            replay: false,
            wake: false,
            source: key.to_owned(),
            event,
        });

        self.is_incomplete = true;
    }

    /// Writes `notice`, about the source `key`, unless it's of a failed read alone, since the
    /// source is still looking.
    fn take_notice(&mut self, key: &str, notice: Notice) {
        match notice {
            Notice::Failing(_) => {}
            Notice::Down(fault) => {
                self.report(key, RunEvent::source_down(fault.error).to_value());
            }
            Notice::Event(event) => self.report(key, event.to_value()),
        }
    }

    fn outcome(&self) -> PeekOutcome {
        if self.is_woken {
            PeekOutcome::Woken
        } else if self.is_incomplete {
            PeekOutcome::Incomplete
        } else {
            PeekOutcome::Nothing
        }
    }
}

fn failed(error: String) -> Value {
    RunEvent::source_failed(error).to_value()
}

fn unchecked(reason: UncheckedReason) -> Value {
    let event = SourceUnchecked {
        kind: SOURCE_UNCHECKED,
        id: record::failure_id(),
        time: Time::now(),
        reason,
    };

    // A struct of strings and a time always serializes.
    serde_json::to_value(event).unwrap_or(Value::Null)
}

/// Why a source's failure means its look couldn't be made, if it does: a Pub/Sub
/// subscription that's missing, or has a dead-letter policy.
fn unchecked_reason(error: &SourceError) -> Option<UncheckedReason> {
    let failure = match error {
        SourceError::Failed(failure) | SourceError::Refused(failure) => {
            failure.downcast_ref::<PubSubError>()
        }
        SourceError::State(_) => None,
    };

    match failure {
        Some(PubSubError::DeadLetterPolicy(_)) => Some(UncheckedReason::DeadLetterPolicy),
        Some(PubSubError::MissingSubscription(_)) => Some(UncheckedReason::MissingSubscription),
        _ => None,
    }
}

/// What a source's step leaves a peek to look at: the source itself, while it's still
/// looking, and the sources it started, by key.
#[derive(Default)]
struct Rest {
    source: Option<BoxSource>,
    started: Vec<(String, BoxSource)>,
}

impl Rest {
    /// `source` still looking, having started none.
    fn of(source: BoxSource) -> Self {
        Self {
            source: Some(source),
            started: Vec::new(),
        }
    }
}

/// Writes one source's step, returning what there still is to look at. A source looks on
/// after a checkpoint, of which a peek takes in only the sources it starts, or after going
/// down. One that reported events, finished, failed or panicked is done.
fn handle(look: &mut Look, key: &str, mut source: BoxSource, step: engine::StepResult) -> Rest {
    match step {
        Ok(Ok(Step::Update(update))) if update.events.is_empty() => Rest {
            started: source
                .changes()
                .started
                .into_iter()
                .map(|started| (started.key, started.source))
                .collect(),
            source: Some(source),
        },
        Ok(Ok(Step::Update(update))) => {
            look.deliver(key, update.events);

            Rest::default()
        }
        Ok(Ok(Step::Down(fault))) => {
            look.take_notice(key, Notice::Down(fault));

            Rest::of(source)
        }
        Ok(Ok(Step::Failing(_) | Step::Up | Step::Reached)) => Rest::of(source),
        Ok(Ok(Step::Done)) => Rest::default(),
        Ok(Err(error)) => {
            match unchecked_reason(&error) {
                Some(reason) => look.report(key, unchecked(reason)),
                None => {
                    let message = source::chain(&error);

                    tracing::error!("source {key} failed: {message}");
                    look.report(key, failed(message));
                }
            }

            Rest::default()
        }
        Err(payload) => {
            let message = engine::panic_message(payload.as_ref());
            tracing::error!("source {key} {message}");
            look.report(key, failed(message));

            Rest::default()
        }
    }
}

/// Looks once at every source, all at once, and at each that one of them starts, until one
/// would wake the caller, every one has finished, `stop` is cancelled, or `timeout` passes,
/// when each source still looking is reported unchecked. Beside them, it writes each of
/// `reports` as it comes.
async fn look_at_sources(
    look: &mut Look,
    sources: Vec<(String, BoxSource)>,
    mut reports: SelectAll<Reports>,
    pubsub_engine: Option<Engine>,
    timeout: Duration,
    stop: &CancellationToken,
) {
    let mut keys: Vec<String> = sources.iter().map(|(key, _source)| key.clone()).collect();
    let mut looking: BTreeSet<String> = keys.iter().cloned().collect();

    let mut pending: FuturesUnordered<Pending> = sources
        .into_iter()
        .map(|(key, source)| engine::pend(key, source))
        .collect();

    let deadline = Instant::now() + timeout;
    let mut is_timed_out = false;

    while !pending.is_empty() && !look.is_woken {
        tokio::select! {
            biased;

            () = stop.cancelled() => break,
            () = tokio::time::sleep_until(deadline) => {
                is_timed_out = true;

                break;
            }
            (key, notice) = engine::next_report(&mut reports) => look.take_notice(&key, notice),
            Some((key, source, step)) = pending.next() => {
                let rest = handle(look, &key, source, step);

                match rest.source {
                    Some(source) => pending.push(engine::pend(key, source)),
                    None => {
                        looking.remove(&key);
                    }
                }

                for (key, source) in rest.started {
                    keys.push(key.clone());
                    looking.insert(key.clone());
                    pending.push(engine::pend(key, source));
                }
            }
        }
    }

    // Dropping the sources closes their feeds, which notes a pull cut off.
    drop(pending);

    let is_cut_off = |key: &str| {
        pubsub_engine
            .as_ref()
            .is_some_and(|pubsub_engine| pubsub_engine.is_cut_off(key))
    };

    for key in keys
        .iter()
        .filter(|key| is_timed_out && looking.contains(*key))
    {
        let reason = if is_cut_off(key) {
            UncheckedReason::CutOff
        } else {
            UncheckedReason::Timeout
        };

        look.report(key, unchecked(reason));
    }
}

/// Peeks at `peek`'s sources after replaying `buffer`, writing [`PeekRecord`]s to `writer`,
/// and returns how it ended. A replay that would wake the caller settles it before any source
/// is looked at. Cancelling `stop` ends the look, and the wait for the output's reader, and
/// the peek ends stopped.
pub async fn peek(
    peek: Peek,
    buffer: &[Buffered],
    writer: Writer,
    stop: CancellationToken,
) -> Result<PeekOutcome, OutputError> {
    let mut look = Look {
        writer,
        is_woken: false,
        is_incomplete: false,
    };

    look.replay(buffer);

    let mut services = peek.services;
    let reports = services.reports();
    let pubsub_engine: Option<Engine> = services.get(pubsub::engine::SERVICE).cloned();

    if !look.is_woken {
        services.open(&stop).await;

        let sources = peek.sources;
        look_at_sources(
            &mut look,
            sources,
            reports,
            pubsub_engine,
            peek.timeout,
            &stop,
        )
        .await;
    }

    services.close().await;

    let drained = tokio::select! {
        () = stop.cancelled() => None,
        drained = look.writer.drain() => Some(drained),
    };

    let outcome = match drained {
        None => PeekOutcome::Stopped,
        Some(drained) => {
            drained?;

            if stop.is_cancelled() {
                PeekOutcome::Stopped
            } else {
                look.outcome()
            }
        }
    };

    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::VecDeque;
    use std::io;
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::Mutex;

    use futures::future::BoxFuture;

    use crate::network::Reach;
    use crate::source::Changes;
    use crate::source::ErasedSource;
    use crate::source::ErasedStep;
    use crate::source::Fault;
    use crate::source::SourceError;
    use crate::source::Started;
    use crate::source::Update;

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);

            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Shared {
        fn lines(&self) -> Vec<Value> {
            let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();

            text.lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
    }

    /// A source that takes scripted steps, then waits forever, and must never be told it's
    /// saved.
    struct Script {
        steps: VecDeque<Result<ErasedStep, String>>,
    }

    impl ErasedSource for Script {
        fn next(&mut self) -> BoxFuture<'_, Result<ErasedStep, SourceError>> {
            Box::pin(async move {
                match self.steps.pop_front() {
                    Some(Ok(step)) => Ok(step),
                    Some(Err(error)) => Err(SourceError::Failed(error.into())),
                    None => futures::future::pending().await,
                }
            })
        }

        fn saved(&mut self) {
            panic!("a peek told a source it was saved");
        }

        fn follow(&mut self, _from: Instant) {
            panic!("a peek followed a source");
        }
    }

    const KEY: &str = "file:/home/me/session.jsonl";

    fn checkpoint() -> ErasedStep {
        Step::Update(Update::checkpoint(
            serde_json::json!({"type": "file", "offset": 0}),
        ))
    }

    fn appended(offset: u64) -> ErasedStep {
        Step::Update(Update {
            events: vec![serde_json::json!({
                "type": "file.record_appended",
                "id": format!("0:{offset}"),
                "time": "2026-08-01T16:00:00.000Z",
                "offset": offset,
                "record": {"type": "assistant"},
            })],
            state: serde_json::json!({"type": "file", "offset": offset + 10}),
        })
    }

    fn buffered(replayed: bool) -> Buffered {
        Buffered {
            seq: 1_785_600_200_041,
            source: KEY.to_owned(),
            replayed,
            event: serde_json::json!({"type": "file.record_appended", "id": "0:0"}),
        }
    }

    async fn peek_with(
        steps: Vec<Result<ErasedStep, String>>,
        buffer: &[Buffered],
    ) -> (PeekOutcome, Vec<Value>) {
        let source: BoxSource = Box::new(Script {
            steps: steps.into(),
        });

        let plan = Peek {
            sources: vec![(KEY.to_owned(), source)],
            services: Services::default(),
            timeout: Duration::from_millis(100),
        };
        let out = Shared::default();

        let outcome = peek(
            plan,
            buffer,
            Writer::spawn(out.clone()),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        (outcome, out.lines())
    }

    #[tokio::test]
    async fn peek_settles_on_a_replay_that_wakes() {
        let (outcome, lines) = peek_with(vec![Ok(appended(10))], &[buffered(false)]).await;

        assert_eq!(outcome, PeekOutcome::Woken);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["seq"], 1_785_600_200_041u64);
        assert_eq!(lines[0]["replay"], true);
    }

    #[tokio::test]
    async fn peek_ends_at_the_first_update_with_events() {
        let steps = vec![Ok(checkpoint()), Ok(appended(0)), Ok(appended(10))];

        let (outcome, lines) = peek_with(steps, &[buffered(true)]).await;

        assert_eq!(outcome, PeekOutcome::Woken);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["wake"], false);
        assert_eq!(lines[1]["event"]["id"], "0:0");
        assert!(lines[1].get("seq").is_none());
    }

    /// A source that delivers a checkpoint, starting `started` with it, and is done.
    struct Starting(Option<Started<Value>>);

    impl ErasedSource for Starting {
        fn next(&mut self) -> BoxFuture<'_, Result<ErasedStep, SourceError>> {
            let is_done = self.0.is_none();

            Box::pin(async move { Ok(if is_done { Step::Done } else { checkpoint() }) })
        }

        fn changes(&mut self) -> Changes<Value> {
            Changes {
                started: self.0.take().into_iter().collect(),
                ended: Vec::new(),
            }
        }

        fn saved(&mut self) {
            panic!("a peek told a source it was saved");
        }

        fn follow(&mut self, _from: Instant) {
            panic!("a peek followed a source");
        }
    }

    /// Peeks at a source that starts one that takes `steps`.
    async fn peek_starting(steps: Vec<ErasedStep>) -> (PeekOutcome, Vec<Value>) {
        let started = Started {
            key: "file:/home/me/started.jsonl".to_owned(),
            state: Value::Null,
            source: Box::new(Script {
                steps: steps.into_iter().map(Ok).collect(),
            }),
        };
        let plan = Peek {
            sources: vec![(KEY.to_owned(), Box::new(Starting(Some(started))))],
            services: Services::default(),
            timeout: Duration::from_millis(100),
        };
        let out = Shared::default();

        let outcome = peek(
            plan,
            &[],
            Writer::spawn(out.clone()),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        (outcome, out.lines())
    }

    #[tokio::test]
    async fn peek_looks_at_a_source_that_another_starts() {
        let (found, found_lines) = peek_starting(vec![checkpoint(), appended(0)]).await;
        let (nothing, _lines) = peek_starting(vec![checkpoint(), Step::Done]).await;
        let (unchecked, unchecked_lines) = peek_starting(vec![checkpoint()]).await;

        assert_eq!(found, PeekOutcome::Woken);
        assert_eq!(found_lines[0]["source"], "file:/home/me/started.jsonl");
        assert_eq!(nothing, PeekOutcome::Nothing);
        assert_eq!(unchecked, PeekOutcome::Incomplete);
        assert_eq!(unchecked_lines[0]["source"], "file:/home/me/started.jsonl");
        assert_eq!(unchecked_lines[0]["event"]["type"], SOURCE_UNCHECKED);
    }

    #[tokio::test]
    async fn peek_finds_nothing_once_every_source_is_done() {
        let (outcome, lines) = peek_with(vec![Ok(checkpoint()), Ok(Step::Done)], &[]).await;

        assert_eq!(outcome, PeekOutcome::Nothing);
        assert!(lines.is_empty());
    }

    #[tokio::test]
    async fn peek_is_incomplete_after_a_failure() {
        let steps = vec![Ok(checkpoint()), Err("exit status 1".to_owned())];

        let (outcome, lines) = peek_with(steps, &[]).await;

        assert_eq!(outcome, PeekOutcome::Incomplete);
        assert_eq!(lines[0]["event"]["type"], record::SOURCE_FAILED);
        assert_eq!(lines[0]["event"]["error"], "exit status 1");
        assert!(lines[0].get("seq").is_none());
    }

    #[tokio::test]
    async fn peek_reports_a_source_still_looking_at_the_timeout_unchecked() {
        let (outcome, lines) = peek_with(vec![Ok(checkpoint())], &[]).await;

        assert_eq!(outcome, PeekOutcome::Incomplete);
        assert_eq!(lines[0]["event"]["type"], SOURCE_UNCHECKED);
        assert_eq!(lines[0]["event"]["reason"], "timeout");
        assert_eq!(lines[0]["wake"], false);
    }

    #[tokio::test]
    async fn peek_ends_stopped_on_its_token() {
        let source: BoxSource = Box::new(Script {
            steps: VecDeque::new(),
        });
        let plan = Peek {
            sources: vec![(KEY.to_owned(), source)],
            services: Services::default(),
            timeout: TIMEOUT,
        };
        let stop = CancellationToken::new();
        stop.cancel();

        let outcome = peek(plan, &[], Writer::spawn(Shared::default()), stop)
            .await
            .unwrap();

        assert_eq!(outcome, PeekOutcome::Stopped);
    }

    #[tokio::test]
    async fn peek_writes_what_its_services_report_while_it_looks() {
        let source: BoxSource = Box::new(Script {
            steps: vec![Ok(checkpoint())].into(),
        });
        let fault = Fault::new("HTTP 503: down".to_owned(), Reach::Reached);
        let reports: Reports = Box::pin(futures::stream::iter([
            (KEY.to_owned(), Notice::Failing(fault.clone())),
            (KEY.to_owned(), Notice::Down(fault)),
        ]));
        let plan = Peek {
            sources: vec![(KEY.to_owned(), source)],
            services: Services::reporting(reports),
            timeout: Duration::from_millis(100),
        };
        let out = Shared::default();

        let outcome = peek(
            plan,
            &[],
            Writer::spawn(out.clone()),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let lines = out.lines();
        let kinds: Vec<&Value> = lines.iter().map(|line| &line["event"]["type"]).collect();
        assert_eq!(outcome, PeekOutcome::Incomplete);
        assert_eq!(kinds, [record::SOURCE_DOWN, SOURCE_UNCHECKED]);
        assert_eq!(lines[0]["wake"], false);
    }

    #[test]
    fn unchecked_reason_reads_a_pubsub_look_that_cannot_be_made() {
        let failed = |error: PubSubError| SourceError::Failed(Box::new(error));

        let missing = failed(PubSubError::MissingSubscription(
            "projects/my-project/subscriptions/alerts does not exist".to_owned(),
        ));
        let lettered = failed(PubSubError::DeadLetterPolicy(
            "projects/my-project/subscriptions/alerts has a dead-letter policy".to_owned(),
        ));
        let down = failed(PubSubError::Failed("HTTP 503: down".to_owned()));

        assert_eq!(
            unchecked_reason(&missing),
            Some(UncheckedReason::MissingSubscription)
        );
        assert_eq!(
            unchecked_reason(&lettered),
            Some(UncheckedReason::DeadLetterPolicy)
        );
        assert_eq!(unchecked_reason(&down), None);
        assert_eq!(
            serde_json::to_value(UncheckedReason::CutOff).unwrap(),
            "cut_off"
        );
    }
}
