//! Black-box conformance tests for a `botwatch` binary. Its tests, under `tests/`, run the
//! binary that `BOTWATCH_BIN` names on scratch configs and state files, and compare its
//! records, exit statuses and state files with the contract every implementation keeps.
//! Without `BOTWATCH_BIN`, each test passes at once, saying why.

pub mod transcript;
pub mod record;
pub mod process;
pub mod config;
pub mod harness;
