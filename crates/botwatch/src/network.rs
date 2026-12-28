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

/// What a run knows of the network, from the sources it reads that use it.
#[derive(Debug)]
pub struct Network {
    /// How each such source's last try went, by key.
    tries: BTreeMap<String, Reach>,

    /// How long the run was online before `online_since`, or in all while it's offline.
    counted: Duration,

    /// Since when the machine has looked online, while it does.
    online_since: Option<Instant>,
}

impl Network {
    /// The network as a run finds it at `now`, `tries` giving how the last try of each source
    /// that uses it went, in an earlier run.
    pub fn new(tries: BTreeMap<String, Reach>, now: Instant) -> Self {
        let mut network = Self {
            tries,
            counted: Duration::ZERO,
            online_since: None,
        };

        network.settle(now);

        network
    }

    /// Whether the machine looks offline: a source failed to connect at its last try, and none
    /// reached its service at its own.
    pub fn is_offline(&self) -> bool {
        let is_any = |wanted: Reach| self.tries.values().any(|reach| *reach == wanted);

        is_any(Reach::Unconnected) && !is_any(Reach::Reached)
    }

    /// How long the run has been online by `now`. It goes by a clock that stops while the
    /// machine sleeps.
    pub fn online_for(&self, now: Instant) -> Duration {
        let since = self
            .online_since
            .map_or(Duration::ZERO, |since| now.saturating_duration_since(since));

        self.counted + since
    }

    /// Starts or stops the time online, by how the last tries went.
    fn settle(&mut self, now: Instant) {
        self.counted = self.online_for(now);
        self.online_since = (!self.is_offline()).then_some(now);
    }

    /// Takes in how far the last try of the source `key` got, if it's one that uses the
    /// network. It replaces what the try before showed, even if there's no telling, so that a
    /// source that has come to fail for another reason doesn't keep the machine offline.
    pub fn note(&mut self, key: &str, reach: Reach, now: Instant) {
        if let Some(last) = self.tries.get_mut(key) {
            *last = reach;
            self.settle(now);
        }
    }

    /// Whether the source `key` failed to connect at its last try.
    pub fn is_unconnected(&self, key: &str) -> bool {
        self.tries.get(key) == Some(&Reach::Unconnected)
    }

    /// Whether the run needs to hear when a read of the source `key` succeeds, since it uses
    /// the network and hasn't reached its service at its last try, as far as the run knows.
    pub fn is_awaiting(&self, key: &str) -> bool {
        self.tries
            .get(key)
            .is_some_and(|reach| *reach != Reach::Reached)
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
        let offline = network.is_offline();
        network.note(GITHUB, Reach::Reached, start + 40 * MINUTE);

        assert!(offline);
        assert!(!network.is_offline());
        assert_eq!(network.online_for(start + 45 * MINUTE), 15 * MINUTE);
    }

    /// A 503, an error answer and a timeout after connecting all come from the service.
    #[test]
    fn is_offline_takes_a_source_that_fails_otherwise_for_online() {
        let start = Instant::now();
        let mut network = network(&[SLACK, GITHUB], start);

        network.note(SLACK, Reach::Unconnected, start);
        let alone = network.is_offline();
        network.note(GITHUB, Reach::Reached, start);

        assert!(alone);
        assert!(!network.is_offline());
    }

    /// As when the command that prints a source's token fails once the machine is back online.
    #[test]
    fn is_offline_goes_by_no_try_before_the_last() {
        let start = Instant::now();
        let mut network = network(&[GITHUB], start);

        network.note(GITHUB, Reach::Unconnected, start);
        network.note(GITHUB, Reach::Unknown, start + MINUTE);

        assert!(!network.is_offline());
        assert_eq!(network.online_for(start + 5 * MINUTE), 4 * MINUTE);
    }

    #[test]
    fn is_offline_needs_a_source_that_uses_the_network() {
        let start = Instant::now();
        let mut network = network(&[], start);

        network.note("command:deploys", Reach::Unconnected, start);

        assert!(!network.is_offline());
        assert_eq!(network.online_for(start + MINUTE), MINUTE);
    }
}
