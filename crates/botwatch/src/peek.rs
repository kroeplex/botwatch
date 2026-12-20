//! The peek policy: one bounded look at a watch set, writing what a run would report and
//! changing nothing. It replays the buffer without marking it, then looks once at every
//! source, never telling one its update was saved, and never saves.

use std::collections::BTreeSet;
use std::time::Duration;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use serde::Serialize;
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::engine;
use crate::engine::Pending;
use crate::engine::Service;
use crate::pubsub::api::PubSubError;
use crate::pubsub::engine::Engine;
use crate::pubsub::engine::Outages;
use crate::record;
use crate::record::RunEvent;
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

    /// The peek's services, in the order they were started.
    pub services: Vec<Box<dyn Service>>,

    /// The Pub/Sub engine, if a source uses one, which reports what goes down, and tells a
    /// source cut off at the timeout.
    pub pubsub: Option<(Engine, Outages)>,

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
    RunEvent::SourceFailed {
        id: engine::failure_id(),
        time: Time::now(),
        error,
    }
    .to_value()
}

fn unchecked(reason: UncheckedReason) -> Value {
    let event = SourceUnchecked {
        kind: SOURCE_UNCHECKED,
        id: engine::failure_id(),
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
        SourceError::Failed(failure) => failure.downcast_ref::<PubSubError>(),
        SourceError::State(_) => None,
    };

    match failure {
        Some(PubSubError::DeadLetterPolicy(_)) => Some(UncheckedReason::DeadLetterPolicy),
        Some(PubSubError::MissingSubscription(_)) => Some(UncheckedReason::MissingSubscription),
        _ => None,
    }
}

/// Writes one source's step, returning the source to resume while it's still looking: after
/// a checkpoint, which a peek ignores, or after going down. A source that reported events,
/// finished, failed or panicked is done.
fn handle(
    look: &mut Look,
    key: &str,
    source: BoxSource,
    step: engine::StepResult,
) -> Option<BoxSource> {
    match step {
        Ok(Ok(Step::Update(update))) if update.events.is_empty() => Some(source),
        Ok(Ok(Step::Update(update))) => {
            look.deliver(key, update.events);

            None
        }
        Ok(Ok(Step::Down(error))) => {
            let down = RunEvent::SourceDown {
                id: engine::failure_id(),
                time: Time::now(),
                error,
            };

            look.report(key, down.to_value());

            Some(source)
        }
        Ok(Ok(Step::Done)) => None,
        Ok(Err(error)) => {
            match unchecked_reason(&error) {
                Some(reason) => look.report(key, unchecked(reason)),
                None => {
                    let message = source::chain(&error);

                    tracing::error!("source {key} failed: {message}");
                    look.report(key, failed(message));
                }
            }

            None
        }
        Err(payload) => {
            let message = engine::panic_message(payload.as_ref());
            tracing::error!("source {key} {message}");
            look.report(key, failed(message));

            None
        }
    }
}

/// Looks once at every source, all at once, until one would wake the caller, every one has
/// finished, `stop` is cancelled, or `timeout` passes, when each source still looking is
/// reported unchecked: `cut_off` for a Pub/Sub source whose pull was in flight as its feed
/// closed, and `timeout` for any other.
async fn look_at_sources(
    look: &mut Look,
    sources: Vec<(String, BoxSource)>,
    pubsub: Option<(Engine, Outages)>,
    timeout: Duration,
    stop: &CancellationToken,
) {
    let keys: Vec<String> = sources.iter().map(|(key, _source)| key.clone()).collect();
    let mut looking: BTreeSet<String> = keys.iter().cloned().collect();
    let (engine, mut outages) = pubsub.unzip();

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
            Some(outage) = engine::next_outage(&mut outages) => {
                let (key, event) = outage.into_event();

                look.report(&key, event.to_value());
            }
            Some((key, source, step)) = pending.next() => {
                match handle(look, &key, source, step) {
                    Some(source) => pending.push(engine::pend(key, source)),
                    None => {
                        looking.remove(&key);
                    }
                }
            }
        }
    }

    // Dropping the sources closes their feeds, which notes a pull cut off.
    drop(pending);

    let is_cut_off = |key: &str| engine.as_ref().is_some_and(|engine| engine.is_cut_off(key));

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

    if !look.is_woken {
        engine::start(&mut services, &stop).await;
        look_at_sources(&mut look, peek.sources, peek.pubsub, peek.timeout, &stop).await;
    }

    engine::close(services).await;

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

    use crate::source::ErasedSource;
    use crate::source::ErasedStep;
    use crate::source::SourceError;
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
            services: Vec::new(),
            pubsub: None,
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
            services: Vec::new(),
            pubsub: None,
            timeout: TIMEOUT,
        };
        let stop = CancellationToken::new();
        stop.cancel();

        let outcome = peek(plan, &[], Writer::spawn(Shared::default()), stop)
            .await
            .unwrap();

        assert_eq!(outcome, PeekOutcome::Stopped);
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
