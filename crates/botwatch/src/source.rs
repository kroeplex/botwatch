//! The source contract: a value whose pending `next` yields its next update, and the
//! type-erased form the engine selects over.

use std::error::Error;
use std::future::Future;

use futures::future::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Map;
use serde_json::Value;
use tokio::time::Instant;

use crate::network::Reach;

/// Any error, boxed, as a source or a poller fails with.
pub type BoxError = Box<dyn Error + Send + Sync>;

/// What a source delivers: zero or more events, and its full state after them. An update
/// without events is a checkpoint.
#[derive(Clone, Debug, PartialEq)]
pub struct Update<S, E> {
    /// Zero or more events, in source order.
    pub events: Vec<E>,

    /// The source's full state after these events.
    pub state: S,
}

impl<S, E> Update<S, E> {
    /// An update without events.
    pub fn checkpoint(state: S) -> Self {
        Self {
            events: Vec::new(),
            state,
        }
    }
}

/// Why a read of a source failed, short of failing the source.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Fault {
    /// What went wrong, as a record gives it.
    pub error: String,

    /// How far the read got on the network.
    pub reach: Reach,

    /// Whether another source reports it, such as an outage of a page that sources share.
    pub is_shared: bool,
}

impl Fault {
    /// A fault of the source's own, that `error` says, of a read that got as far as `reach`.
    pub fn new(error: String, reach: Reach) -> Self {
        Self {
            error,
            reach,
            is_shared: false,
        }
    }
}

/// What a source's `next` resolves to, short of failing.
#[derive(Clone, Debug, PartialEq)]
pub enum Step<S, E> {
    /// An update, which the run saves, then tells the source of with `saved`, before it calls
    /// `next` again.
    Update(Update<S, E>),

    /// The source has gone down, such as after three failed polls in a row, and keeps trying.
    /// The run reports it as `botwatch.source_down`. Coming back up writes nothing.
    Down(Fault),

    /// A read failed, short of taking the source down, or once it's down already.
    Failing(Fault),

    /// A read succeeded, whether or not it found anything new. Only a source the run
    /// [follows](Source::follow) says so, once for each time it's asked, before any update
    /// that read makes.
    Up,

    /// As [`Self::Up`], for a read that reached the source's service and left part of the source
    /// unread, so that there's no telling yet whether all of it works.
    Reached,

    /// A one-pass source has made its look.
    Done,
}

/// What a source's `next` resolves to.
pub type Next<S, E> = Result<Step<S, E>, SourceError>;

/// Why a source failed. It stays down for the rest of the run.
#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    /// Its stored state isn't one it can read.
    #[error("reading its stored state")]
    State(#[from] serde_json::Error),

    /// It failed, as its own error says.
    #[error(transparent)]
    Failed(BoxError),

    /// Its service was reached, and refused it, as its own error says.
    #[error(transparent)]
    Refused(BoxError),
}

impl SourceError {
    /// How far the read that failed it got on the network, as far as it says.
    pub fn reach(&self) -> Reach {
        match self {
            Self::Refused(_) => Reach::Reached,
            Self::Failed(_) | Self::State(_) => Reach::Unknown,
        }
    }
}

/// `error` and each error under it, joined with ": ", as a record or a log line gives it,
/// since an error's own message leaves out its causes.
pub fn chain(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();

    while let Some(cause) = source {
        text = format!("{text}: {cause}");
        source = cause.source();
    }

    text
}

/// A source that another has started beside itself, as a Slack channel's top level starts one
/// for a thread it follows.
pub struct Started<S> {
    /// Its key, under which its records are written and its state is saved.
    pub key: String,

    /// The state it starts from.
    pub state: S,

    pub source: BoxSource,
}

/// What a source does to the sources beside it with an update: those of its own type it
/// starts, and those that are over. The run saves both with the update, so that no kill
/// comes between them.
pub struct Changes<S> {
    /// The sources to run from here on, which no config names.
    pub started: Vec<Started<S>>,

    /// The keys of started sources whose states the run forgets: another's, or its own, as
    /// one that finds that what it watches is gone says.
    pub ended: Vec<String>,
}

impl<S> Changes<S> {
    pub fn is_empty(&self) -> bool {
        self.started.is_empty() && self.ended.is_empty()
    }
}

// Derived, it would ask for a default state, which starting nothing doesn't need.
impl<S> Default for Changes<S> {
    fn default() -> Self {
        Self {
            started: Vec::new(),
            ended: Vec::new(),
        }
    }
}

/// A source: one thing being watched.
///
/// The run calls `saved` right after it saves an update, before writing its records, and
/// calls `next` again only after that, so a source resumed after an update knows it was
/// saved. A source acknowledges what it reported to where its events come from in `saved`,
/// and what it drops unreported in `next`. A source can be dropped at any `.await`.
pub trait Source: Send {
    /// Its state, which only it interprets.
    type State: Serialize + DeserializeOwned + Send;

    /// Its events.
    type Event: Serialize + Send;

    /// The next step: an update, a change in whether it's up, or the end of a one-pass look.
    fn next(&mut self) -> impl Future<Output = Next<Self::State, Self::Event>> + Send;

    /// What it does to the sources beside it with the update it has just delivered, which the
    /// run takes in with that update: nothing, unless it says.
    fn changes(&mut self) -> Changes<Self::State> {
        Changes::default()
    }

    /// Tells the source that the run has saved the update it last delivered.
    fn saved(&mut self);

    /// Asks the source to say [`Step::Up`], or [`Step::Reached`] while part of it is unread, at
    /// its first read that succeeds from `from` on. The run asks it of a source that's broken,
    /// as far as it knows, since it would otherwise take the source's next failure for the one
    /// it knows of; and of one that uses the network, every few minutes, since that shows that
    /// the machine is online.
    fn follow(&mut self, from: Instant);
}

/// A step with its state and events as JSON values, as the engine handles them.
pub type ErasedStep = Step<Value, Value>;

/// A source whose state and events are JSON values, so that the engine works over any source
/// type, keyed by its config's `type`.
pub trait ErasedSource: Send {
    /// As [`Source::next`].
    fn next(&mut self) -> BoxFuture<'_, Result<ErasedStep, SourceError>>;

    /// As [`Source::changes`].
    fn changes(&mut self) -> Changes<Value> {
        Changes::default()
    }

    /// As [`Source::saved`].
    fn saved(&mut self);

    /// As [`Source::follow`].
    fn follow(&mut self, from: Instant);
}

/// A source the engine selects over.
pub type BoxSource = Box<dyn ErasedSource>;

/// A typed source, its state tagged with its type.
struct Erased<S> {
    kind: &'static str,
    source: S,

    /// What came with the update it has just delivered.
    changes: Changes<Value>,
}

/// `state` as an object with its `type` first, as a state file keeps it.
fn tag_state(kind: &str, state: Value) -> Value {
    let mut tagged = Map::new();
    tagged.insert("type".to_owned(), Value::String(kind.to_owned()));

    if let Value::Object(fields) = state {
        tagged.extend(fields);
    }

    Value::Object(tagged)
}

/// `step` with its state and events as JSON values.
fn erase_step<S: Serialize, E: Serialize>(
    kind: &str,
    step: Step<S, E>,
) -> Result<ErasedStep, SourceError> {
    let erased = match step {
        Step::Update(update) => {
            let events: Result<Vec<Value>, serde_json::Error> =
                update.events.iter().map(serde_json::to_value).collect();

            Step::Update(Update {
                events: events?,
                state: tag_state(kind, serde_json::to_value(&update.state)?),
            })
        }
        Step::Down(fault) => Step::Down(fault),
        Step::Failing(fault) => Step::Failing(fault),
        Step::Up => Step::Up,
        Step::Reached => Step::Reached,
        Step::Done => Step::Done,
    };

    Ok(erased)
}

/// `changes` with their states as JSON values, tagged as `kind`.
fn erase_changes<S: Serialize>(
    kind: &str,
    changes: Changes<S>,
) -> Result<Changes<Value>, SourceError> {
    let started: Result<Vec<Started<Value>>, serde_json::Error> = changes
        .started
        .into_iter()
        .map(|started| {
            Ok(Started {
                key: started.key,
                state: tag_state(kind, serde_json::to_value(&started.state)?),
                source: started.source,
            })
        })
        .collect();

    Ok(Changes {
        started: started?,
        ended: changes.ended,
    })
}

impl<S: Source> ErasedSource for Erased<S> {
    fn next(&mut self) -> BoxFuture<'_, Result<ErasedStep, SourceError>> {
        Box::pin(async move {
            let step = self.source.next().await?;

            if matches!(step, Step::Update(_)) {
                self.changes = erase_changes(self.kind, self.source.changes())?;
            }

            erase_step(self.kind, step)
        })
    }

    fn changes(&mut self) -> Changes<Value> {
        std::mem::take(&mut self.changes)
    }

    fn saved(&mut self) {
        self.source.saved();
    }

    fn follow(&mut self, from: Instant) {
        self.source.follow(from);
    }
}

/// `source`, type-erased, with its states tagged as `kind`.
pub fn erase<S: Source + 'static>(kind: &'static str, source: S) -> BoxSource {
    Box::new(Erased {
        kind,
        source,
        changes: Changes::default(),
    })
}

/// A stored state as `kind`'s typed state, or `None` without one, or for a state of another
/// type, which its key rules out.
pub fn untag_state<S: DeserializeOwned>(
    kind: &str,
    stored: Option<&Value>,
) -> Result<Option<S>, serde_json::Error> {
    let fields = stored
        .and_then(Value::as_object)
        .filter(|fields| fields.get("type").and_then(Value::as_str) == Some(kind));

    fields
        .map(|fields| {
            let mut untagged = fields.clone();
            untagged.remove("type");

            serde_json::from_value(Value::Object(untagged))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde::Deserialize;

    #[derive(Debug, Deserialize, PartialEq, Serialize)]
    #[serde(deny_unknown_fields)]
    struct Position {
        offset: u64,
    }

    struct Counter(u64);

    impl Source for Counter {
        type State = Position;

        type Event = Value;

        async fn next(&mut self) -> Next<Position, Value> {
            self.0 += 1;

            Ok(Step::Update(Update {
                events: vec![serde_json::json!({"type": "test.counted", "n": self.0})],
                state: Position { offset: self.0 },
            }))
        }

        fn saved(&mut self) {}

        fn follow(&mut self, _from: Instant) {}
    }

    #[tokio::test]
    async fn erase_tags_the_state_with_its_type() {
        let mut source = erase("counter", Counter(0));

        let step = source.next().await.unwrap();

        let expected = Step::Update(Update {
            events: vec![serde_json::json!({"type": "test.counted", "n": 1})],
            state: serde_json::json!({"type": "counter", "offset": 1}),
        });
        assert_eq!(step, expected);
    }

    #[test]
    fn untag_state_reads_its_own_type_only() {
        let stored = serde_json::json!({"type": "counter", "offset": 7});

        let own: Option<Position> = untag_state("counter", Some(&stored)).unwrap();
        let other: Option<Position> = untag_state("file", Some(&stored)).unwrap();

        assert_eq!(own, Some(Position { offset: 7 }));
        assert_eq!(other, None);
    }

    #[test]
    fn chain_gives_each_cause_once() {
        let stored = serde_json::json!({"type": "counter", "offset": "7"});
        let unreadable = untag_state::<Position>("counter", Some(&stored)).unwrap_err();

        assert_eq!(
            chain(&SourceError::from(unreadable)),
            r#"reading its stored state: invalid type: string "7", expected u64"#
        );
    }
}
