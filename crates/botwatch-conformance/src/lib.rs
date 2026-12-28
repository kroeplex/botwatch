//! Black-box conformance tests for a `botwatch` binary: its tests, under `tests/`, run the
//! binary `BOTWATCH_BIN` names against fakes of the APIs it calls, and compare its records,
//! exit statuses and state files with botwatch's contract. Each is ignored unless asked for,
//! which `scripts/ci` does. The Google Cloud tests also need `openssl` on `PATH`, for their
//! service account's key, and the lock's test needs `python3`, to run its lock holder.

pub mod transcript;
pub mod record;
pub mod process;
pub mod config;
pub mod docs;
pub mod clock;
pub mod fake;
pub mod harness;
pub mod adc;
pub mod pubsub;
