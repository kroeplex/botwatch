//! The source contract: a value whose pending `next` yields its next update, and the
//! type-erased form the engine selects over.

use std::error::Error;
use std::future::Future;

use futures::future::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Map;
use serde_json::Value;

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

/// What a source's `next` resolves to, short of failing.
#[derive(Clone, Debug, PartialEq)]
pub enum Delivery<S, E> {
    /// An update, which the run saves before it calls `next` again.
    Update(Update<S, E>),

    /// The source has gone down, such as after three failed polls in a row, and keeps trying.
    /// The run reports it as `botwatch.source_down`.
    Down(String),
}

/// Why a source failed. It stays down for the rest of the run.
#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    /// Its stored state isn't one it can read.
    #[error("reading its stored state: {0}")]
    State(#[from] serde_json::Error),

    /// It failed, as its own error says.
    #[error(transparent)]
    Failed(BoxError),
}

/// A source: one thing being watched.
///
/// The run calls `next` again only once it has saved the last update, so a source resumed
/// after an update knows it was saved. A source can be dropped at any `.await`.
pub trait Source: Send {
    /// Its state, which only it interprets.
    type State: Serialize + DeserializeOwned + Send;

    /// Its events.
    type Event: Serialize + Send;

    /// The next delivery, or `None` once a one-pass source has made its look.
    fn next(
        &mut self,
    ) -> impl Future<Output = Result<Option<Delivery<Self::State, Self::Event>>, SourceError>> + Send;
}

/// A delivery with its state and events as JSON values, as the engine handles them.
pub type ErasedDelivery = Delivery<Value, Value>;

/// A source whose state and events are JSON values, so that the engine works over any source
/// type, keyed by its config's `type`.
pub trait ErasedSource: Send {
    /// As [`Source::next`].
    fn next(&mut self) -> BoxFuture<'_, Result<Option<ErasedDelivery>, SourceError>>;
}

/// A source the engine selects over.
pub type BoxSource = Box<dyn ErasedSource>;

/// A typed source, its state tagged with its type.
struct Erased<S> {
    kind: &'static str,
    source: S,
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

/// `delivery` with its state and events as JSON values.
fn erase_delivery<S: Serialize, E: Serialize>(
    kind: &str,
    delivery: Delivery<S, E>,
) -> Result<ErasedDelivery, SourceError> {
    let erased = match delivery {
        Delivery::Update(update) => {
            let events: Result<Vec<Value>, serde_json::Error> =
                update.events.iter().map(serde_json::to_value).collect();

            Delivery::Update(Update {
                events: events?,
                state: tag_state(kind, serde_json::to_value(&update.state)?),
            })
        }
        Delivery::Down(error) => Delivery::Down(error),
    };

    Ok(erased)
}

impl<S: Source> ErasedSource for Erased<S> {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<ErasedDelivery>, SourceError>> {
        Box::pin(async move {
            let delivery = self.source.next().await?;

            delivery
                .map(|delivery| erase_delivery(self.kind, delivery))
                .transpose()
        })
    }
}

/// `source`, type-erased, with its states tagged as `kind`.
pub fn erase<S: Source + 'static>(kind: &'static str, source: S) -> BoxSource {
    Box::new(Erased { kind, source })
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

        async fn next(&mut self) -> Result<Option<Delivery<Position, Value>>, SourceError> {
            self.0 += 1;

            Ok(Some(Delivery::Update(Update {
                events: vec![serde_json::json!({"type": "test.counted", "n": self.0})],
                state: Position { offset: self.0 },
            })))
        }
    }

    #[tokio::test]
    async fn erase_tags_the_state_with_its_type() {
        let mut source = erase("counter", Counter(0));

        let delivery = source.next().await.unwrap();

        let expected = Delivery::Update(Update {
            events: vec![serde_json::json!({"type": "test.counted", "n": 1})],
            state: serde_json::json!({"type": "counter", "offset": 1}),
        });
        assert_eq!(delivery, Some(expected));
    }

    #[test]
    fn untag_state_reads_its_own_type_only() {
        let stored = serde_json::json!({"type": "counter", "offset": 7});

        let own: Option<Position> = untag_state("counter", Some(&stored)).unwrap();
        let other: Option<Position> = untag_state("file", Some(&stored)).unwrap();

        assert_eq!(own, Some(Position { offset: 7 }));
        assert_eq!(other, None);
    }
}
