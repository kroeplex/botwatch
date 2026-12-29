//! Whether the machine looks offline, by how the last tries of a run's sources went, and how
//! long the run has been online, which is what an outage's time goes by.

use std::collections::BTreeMap;
use std::time::Duration;

use tokio::time::Instant;

/// How far a source's read got on the network.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reach {
    /// It reached its service, whatever came of it, such as an error or no answer in time.
    Reached,

    /// No connection could be made, as on a machine that's offline.
    Unconnected,

    /// There's no telling, as for a command, or a call with no token to make it with.
    Unknown,
}

/// How long a try that reached its service shows that the machine is online. After that,
/// there's no telling by it, so that a source that's seldom read, or that its service has
/// refused, doesn't keep the machine online once the network has gone.
pub const REACHED_FOR: Duration = Duration::from_secs(15 * 60);

/// How long after such a try the run asks for word of the source's next one, so that a source
/// that goes on working goes on showing it.
const ASK_AFTER: Duration = Duration::from_secs(5 * 60);

/// A source's last try.
#[derive(Debug)]
struct Try {
    reach: Reach,
    at: Instant,
}

/// What a run knows of the network, from the sources it reads that use it.
#[derive(Debug)]
pub struct Network {
    /// Each such source's last try, by key.
    tries: BTreeMap<String, Try>,

    /// How long the run had been online at `counted_at`.
    counted: Duration,

    /// When a source was last tried, or if none has been, when the run began.
    counted_at: Instant,
}

impl Network {
    /// The network as a run finds it at `now`, `tries` giving how the last try of each source
    /// that uses it went, in an earlier run.
    pub fn new(tries: BTreeMap<String, Reach>, now: Instant) -> Self {
        let tries = tries
            .into_iter()
            .map(|(key, reach)| (key, Try { reach, at: now }))
            .collect();

        Self {
            tries,
            counted: Duration::ZERO,
            counted_at: now,
        }
    }

    /// Until when the machine looks online if no source is tried again, or `None` if it goes
    /// on looking so. It looks offline while a source couldn't connect at its last try, and
    /// none has reached its service at its own in the last [`REACHED_FOR`].
    fn online_until(&self) -> Option<Instant> {
        let is_any_unconnected = self
            .tries
            .values()
            .any(|last| last.reach == Reach::Unconnected);

        let shown_until = self
            .tries
            .values()
            .filter(|last| last.reach == Reach::Reached)
            .map(|last| last.at + REACHED_FOR)
            .max();

        is_any_unconnected.then(|| shown_until.unwrap_or(self.counted_at))
    }

    /// Whether the machine looks offline at `now`.
    pub fn is_offline(&self, now: Instant) -> bool {
        self.online_until().is_some_and(|until| until <= now)
    }

    /// How long the run has been online by `now`. It goes by a clock that stops while the
    /// machine sleeps.
    pub fn online_for(&self, now: Instant) -> Duration {
        let until = self.online_until().map_or(now, |until| until.min(now));

        self.counted + until.saturating_duration_since(self.counted_at)
    }

    /// Takes in how far the last try of the source `key` got, if it's one that uses the
    /// network. It replaces what the try before showed, even if there's no telling, so that a
    /// source that has come to fail for another reason doesn't keep the machine offline.
    pub fn note(&mut self, key: &str, reach: Reach, now: Instant) {
        let online_for = self.online_for(now);

        if let Some(last) = self.tries.get_mut(key) {
            *last = Try { reach, at: now };
            self.counted = online_for;
            self.counted_at = now;
        }
    }

    /// Whether the source `key` failed to connect at its last try.
    pub fn is_unconnected(&self, key: &str) -> bool {
        self.tries
            .get(key)
            .is_some_and(|last| last.reach == Reach::Unconnected)
    }

    /// From when the run needs to hear that a read of the source `key` succeeds, if it's one
    /// that uses the network: at once, unless its last try reached its service.
    pub fn ask_from(&self, key: &str) -> Option<Instant> {
        self.tries.get(key).map(|last| match last.reach {
            Reach::Reached => last.at + ASK_AFTER,
            Reach::Unconnected | Reach::Unknown => last.at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLACK: &str = "slack:C0123456789";

    const GITHUB: &str = "github:octo-org/octo-repo#26";

    const MINUTE: Duration = Duration::from_secs(60);

    /// A network that `keys` use, none of which has been tried.
    fn network(keys: &[&str], now: Instant) -> Network {
        let tries = keys
            .iter()
            .map(|key| ((*key).to_owned(), Reach::Unknown))
            .collect();

        Network::new(tries, now)
    }

    #[test]
    fn online_for_leaves_out_the_time_no_source_can_connect() {
        let start = Instant::now();
        let mut network = network(&[SLACK, GITHUB], start);

        network.note(SLACK, Reach::Reached, start);
        network.note(GITHUB, Reach::Unconnected, start + 5 * MINUTE);
        network.note(SLACK, Reach::Unconnected, start + 10 * MINUTE);
        let offline = network.is_offline(start + 10 * MINUTE);
        network.note(GITHUB, Reach::Reached, start + 40 * MINUTE);

        assert!(offline);
        assert!(!network.is_offline(start + 40 * MINUTE));
        assert_eq!(network.online_for(start + 45 * MINUTE), 15 * MINUTE);
    }

    /// GitHub has refused the source, say, which isn't read again.
    #[test]
    fn online_for_counts_a_try_that_reached_its_service_for_15_minutes() {
        let start = Instant::now();
        let mut network = network(&[SLACK, GITHUB], start);

        network.note(GITHUB, Reach::Reached, start);
        network.note(SLACK, Reach::Unconnected, start + MINUTE);
        let before = network.is_offline(start + 14 * MINUTE);
        let after = network.is_offline(start + 15 * MINUTE);
        let online_for = network.online_for(start + 60 * MINUTE);
        network.note(SLACK, Reach::Unconnected, start + 70 * MINUTE);

        assert!(!before);
        assert!(after);
        assert_eq!(online_for, 15 * MINUTE);
        assert_eq!(network.online_for(start + 80 * MINUTE), 15 * MINUTE);
    }

    /// A 503, an error answer and a timeout after connecting all come from the service.
    #[test]
    fn is_offline_takes_a_source_that_fails_otherwise_for_online() {
        let start = Instant::now();
        let mut network = network(&[SLACK, GITHUB], start);

        network.note(SLACK, Reach::Unconnected, start);
        let alone = network.is_offline(start);
        network.note(GITHUB, Reach::Reached, start);

        assert!(alone);
        assert!(!network.is_offline(start));
    }

    /// As when the command that prints a source's token fails once the machine is back online.
    #[test]
    fn is_offline_goes_by_no_try_before_the_last() {
        let start = Instant::now();
        let mut network = network(&[GITHUB], start);

        network.note(GITHUB, Reach::Unconnected, start);
        network.note(GITHUB, Reach::Unknown, start + MINUTE);

        assert!(!network.is_offline(start + MINUTE));
        assert_eq!(network.online_for(start + 5 * MINUTE), 4 * MINUTE);
    }

    #[test]
    fn is_offline_needs_a_source_that_uses_the_network() {
        let start = Instant::now();
        let mut network = network(&[], start);

        network.note("command:deploys", Reach::Unconnected, start);

        assert!(!network.is_offline(start));
        assert_eq!(network.online_for(start + MINUTE), MINUTE);
    }
}
