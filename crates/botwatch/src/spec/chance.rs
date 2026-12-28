//! Choices for the specs whose cases each follow from a seed, so that a failure reproduces.

use std::time::Duration;

/// Choices that follow from a seed, by SplitMix64.
pub struct Chance(u64);

impl Chance {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);

        let mixed = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);

        mixed ^ (mixed >> 31)
    }

    /// One of `choices`.
    pub fn pick<T: Copy>(&mut self, choices: &[T]) -> T {
        choices[usize::try_from(self.next() % choices.len() as u64).expect("a small index")]
    }

    /// Up to `limit`, to the second.
    pub fn within(&mut self, limit: Duration) -> Duration {
        Duration::from_secs(self.next() % limit.as_secs().max(1))
    }
}
