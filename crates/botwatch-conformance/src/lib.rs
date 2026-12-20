//! Black-box conformance tests for a `botwatch` binary. Its tests, under `tests/`, run the
//! binary that `BOTWATCH_BIN` names on scratch configs and state files, against fakes of the
//! APIs it calls, and compare its records, exit statuses and state files with botwatch's
//! contract.
//! Each test is ignored unless asked for, since it needs a binary, such as the workspace's:
//! `BOTWATCH_BIN=target/debug/botwatch cargo test -p botwatch-conformance -- --include-ignored`.
//! The Google Cloud tests also need `openssl` on `PATH`, which generates their service
//! account's key, and the lock's test `python3`, which holds the lock.

pub mod transcript;
pub mod record;
pub mod process;
pub mod config;
pub mod clock;
pub mod fake;
pub mod harness;
pub mod adc;
pub mod pubsub;
