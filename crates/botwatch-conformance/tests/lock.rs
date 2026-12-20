//! The lock's wait: a newer run that can't end the holder of its state file's lock waits up
//! to 10s for it, then exits 2.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use botwatch_conformance::config;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::harness::STATE;
use botwatch_conformance::process;
use botwatch_conformance::process::Running;

/// How long a newer run waits for the lock before it gives up.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// A holder of the lock that ignores SIGTERM: it takes an `flock` on the sidecar, writes its
/// host and PID there as a run does, and holds the lock until the release file appears, for
/// at most 40s. It's Python, for its `flock` and `gethostname`, so the test needs `python3`.
const HOLDER: &str = r#"
import fcntl, os, signal, socket, sys, time

signal.signal(signal.SIGTERM, signal.SIG_IGN)
sidecar, release = sys.argv[1], sys.argv[2]

with open(sidecar, 'a+') as lock:
    fcntl.flock(lock, fcntl.LOCK_EX)
    lock.truncate(0)
    lock.write(f'{socket.gethostname()} {os.getpid()}\n')
    lock.flush()

    for _ in range(400):
        if os.path.exists(release):
            break

        time.sleep(0.1)
"#;

/// Starts a holder of the lock on the state file, releasing it once `release` appears.
fn hold_lock(harness: &Harness, release: &Path) -> Running {
    let sidecar = harness.path(&format!("{STATE}.lock"));
    let mut command = Command::new("python3");
    command.arg("-c").arg(HOLDER).arg(&sidecar).arg(release);

    let holder = Running::start(command);

    process::wait_for("the holder to take the lock", || {
        std::fs::read_to_string(&sidecar).is_ok_and(|text| !text.is_empty())
    });

    holder
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn newer_run_exits_2_when_the_locks_holder_ignores_sigterm() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "");

        harness.configure(&config::watching(&[config::file(&log)], config::ASLEEP));
        let release = harness.path("release");
        let holder = hold_lock(harness, &release);

        let finished = harness.watch(&[]);

        harness.write("release", "");
        holder.wait().assert_code(0);
        finished.assert_code(2);
        assert_eq!(finished.records(), []);
        assert!(finished.elapsed >= LOCK_WAIT);
        assert!(!harness.path(STATE).exists());
    });
}
