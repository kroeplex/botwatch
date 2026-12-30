//! The wait: how it goes on through quiet runs until there's something to read, who may have
//! one at a time, a config that changes meanwhile, what `--ack last` acknowledges, its
//! heartbeat, and its exit statuses.

use std::process::Child;
use std::process::Command;
use std::time::Duration;

use botwatch_conformance::config;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::harness::STATE;
use botwatch_conformance::process;
use botwatch_conformance::process::Finished;
use botwatch_conformance::process::Running;
use botwatch_conformance::record::Record;
use nix::sys::signal::Signal;

/// How long a config must be broken for before that ends a wait, at least.
const BROKEN_FOR: Duration = Duration::from_secs(4);

/// How long a wait may take to end, once it's told to, whatever hangs: less than another waits
/// for the state file.
const ENDS_WITHIN: Duration = Duration::from_secs(10);

/// How long it takes for a change to the config to count, if it only adds something, with some
/// to spare.
const SETTLED_FOR: Duration = Duration::from_secs(4);

/// A stand-in for an agent, of which a test needs only that it's a process: one that sleeps,
/// until the test ends.
struct Agent(Child);

impl Agent {
    fn start() -> Self {
        let child = Command::new("sleep").arg("120").spawn();

        Self(child.expect("starting a stand-in for an agent"))
    }

    /// Its PID, as `--owner` takes it.
    fn pid(&self) -> String {
        self.0.id().to_string()
    }

    /// Ends it, as an agent's session ends.
    fn end(&mut self) {
        self.0.kill().expect("ending the agent");
        self.0.wait().expect("reaping the agent");
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        // It's gone already, if the test ended it.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Configures a file source on `log.jsonl`, which is empty, each round waiting up to
/// `quiet_timeout`.
fn configure(harness: &Harness, quiet_timeout: &str) {
    let log = harness.write("log.jsonl", "");

    harness.configure(&config::watching(
        &[config::file_from_start(&log)],
        quiet_timeout,
    ));
}

/// Something happens at `log.jsonl`: its `number`th record.
fn happen(harness: &Harness, number: u64) {
    harness.append("log.jsonl", &format!("{{\"n\": {number}}}\n"));
}

/// Has any read of the file `name` hang from now on, as one on a network disk that has gone
/// away does: a pipe that nothing writes to takes its place.
fn hang(harness: &Harness, name: &str) {
    let pipe = harness.path("pipe");
    let made = Command::new("mkfifo").arg(&pipe).status();

    assert!(made.expect("running mkfifo").success());
    std::fs::rename(&pipe, harness.path(name)).expect("putting the pipe in place");
}

/// Waits until `waiting` holds the lock and has started its sources.
fn settle(harness: &Harness, waiting: &Running) {
    let pid = format!(" {}\n", waiting.pid());

    process::wait_for("the wait to take the lock and start", || {
        harness.sidecar().contains(&pid) && harness.has_state_for(&harness.file_key("log.jsonl"))
    });
}

/// Starts a wait with `extra` arguments, and waits until it holds the lock.
fn start_wait(harness: &Harness, extra: &[&str]) -> Running {
    let waiting = harness.start_wait(extra);
    settle(harness, &waiting);

    waiting
}

/// The `n` of each record.
fn numbers(records: &[Record]) -> Vec<Option<u64>> {
    records
        .iter()
        .map(|record| record.event["record"]["n"].as_u64())
        .collect()
}

/// Asserts that `finished` ended with something to read: the records of `log.jsonl` with these
/// numbers.
fn assert_read(finished: &Finished, expected: &[u64]) {
    let expected: Vec<Option<u64>> = expected.iter().copied().map(Some).collect();

    finished.assert_code(0);
    assert_eq!(numbers(&finished.records()), expected);
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn wait_goes_on_through_quiet_runs_until_something_happens() {
    Harness::test(|harness| {
        configure(harness, config::ASLEEP);

        let waiting = start_wait(harness, &["--ack", "last"]);
        std::thread::sleep(config::ASLEEP_FOR * 5 / 2);
        happen(harness, 1);
        let finished = waiting.wait();

        assert_read(&finished, &[1]);
        assert!(finished.elapsed >= config::ASLEEP_FOR * 5 / 2);
        assert_eq!(finished.stderr.lines().count(), 1, "{}", finished.stderr);
        assert_eq!(harness.buffer().len(), 1);
        assert_eq!(harness.sidecar(), "");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn wait_holds_the_lock_from_one_round_to_the_next() {
    Harness::test(|harness| {
        configure(harness, "100ms");
        let waiting = start_wait(harness, &[]);

        let busy: Vec<i32> = (0..20)
            .map(|_look| {
                harness
                    .run(&["peek", "--config", CONFIG, "--state", STATE])
                    .code
            })
            .collect();

        waiting.signal(Signal::SIGTERM);
        waiting.wait().assert_code(143);
        assert_eq!(busy, [3; 20]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn wait_says_once_that_a_source_is_broken_when_thats_not_news() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "");
        harness.configure(&config::watching(
            &[
                config::file_from_start(&log),
                config::command("deploys", &["false"]),
            ],
            config::ASLEEP,
        ));

        let waiting = start_wait(harness, &[]);
        std::thread::sleep(config::ASLEEP_FOR * 7 / 2);
        happen(harness, 1);
        let finished = waiting.wait();

        let records = finished.records();
        let kinds: Vec<(&str, bool)> = records
            .iter()
            .map(|record| (record.kind(), record.wake))
            .collect();

        finished.assert_code(0);
        assert_eq!(
            kinds,
            [
                ("botwatch.source_down", false),
                ("file.record_appended", true)
            ]
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn wait_tells_of_a_broken_source_until_its_acknowledged() {
    Harness::test(|harness| {
        std::fs::create_dir(harness.path("directory")).expect("creating a directory");
        let log = harness.write("log.jsonl", "");
        harness.configure(&config::watching(
            &[
                config::file_from_start(&harness.path("directory")),
                config::file_from_start(&log),
            ],
            config::ASLEEP,
        ));

        let told: Vec<Record> = (0..4)
            .flat_map(|_turn_that_fails| {
                let finished = harness.wait(&[]);
                finished.assert_code(0);

                finished.records()
            })
            .collect();

        // Now it's acknowledged, so that only something else ends the wait.
        let waiting = harness.start_wait(&["--ack", "last"]);
        std::thread::sleep(config::ASLEEP_FOR * 5 / 2);
        happen(harness, 1);
        let handled = waiting.wait();

        let marks: Vec<(&str, bool, bool)> = told
            .iter()
            .map(|record| (record.kind(), record.replay, record.wake))
            .collect();
        let failed = "botwatch.source_failed";

        assert_eq!(
            marks,
            [
                (failed, false, true),
                (failed, true, true),
                (failed, true, false),
                (failed, true, false),
            ]
        );
        handled.assert_code(0);
        assert_eq!(numbers(&handled.records()), [None, Some(1)]);
        assert!(handled.elapsed >= config::ASLEEP_FOR * 5 / 2);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_second_wait_for_the_same_agent_exits_3_and_leaves_the_first_alone() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        let first = start_wait(harness, &[]);
        let before = harness.sidecar();

        let second = harness.wait(&[]);
        let after = harness.sidecar();
        happen(harness, 1);

        second.assert_code(3);
        assert_eq!(second.stdout, "");
        assert!(
            second.stderr.contains("already waiting"),
            "{}",
            second.stderr
        );
        assert_eq!(after, before);
        assert_read(&first.wait(), &[1]);
    });
}

/// Starts a wait in a shell that a shell starts, neither of which ends before it does.
fn start_in_shells(harness: &Harness) -> Running {
    let botwatch = harness.binary().display().to_string();
    let script = format!("'{botwatch}' wait --config {CONFIG} --state {STATE}; exit $?");
    let mut command = Command::new("sh");
    command
        .args(["-c", "sh -c \"$1\"; exit $?", "sh", &script])
        .current_dir(harness.root());

    Running::start(command)
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn wait_finds_the_agent_behind_the_shells_that_started_it() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        let first = start_in_shells(harness);
        process::wait_for("the wait to take the lock", || {
            !harness.sidecar().is_empty()
        });

        let directly = harness.wait(&[]);
        let in_shells = start_in_shells(harness).wait();
        happen(harness, 1);

        directly.assert_code(3);
        in_shells.assert_code(3);
        assert_read(&first.wait(), &[1]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_for_another_agent_takes_over_and_the_first_exits_3() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        let agents = [Agent::start(), Agent::start()];
        let first = start_wait(harness, &["--owner", &agents[0].pid()]);

        let second = start_wait(harness, &["--owner", &agents[1].pid()]);
        let taken_over = first.wait();
        happen(harness, 1);

        taken_over.assert_code(3);
        assert_eq!(taken_over.stdout, "");
        assert!(
            taken_over.stderr.contains("another wait has taken over"),
            "{}",
            taken_over.stderr
        );
        assert_read(&second.wait(), &[1]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn waits_for_many_agents_at_once_leave_one() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        let agents: Vec<Agent> = (0..5).map(|_agent| Agent::start()).collect();

        let mut waits: Vec<Running> = agents
            .iter()
            .map(|agent| harness.start_wait(&["--owner", &agent.pid()]))
            .collect();

        process::wait_for("all but one to end", || {
            let running = waits.iter_mut().map(Running::is_running);

            running.filter(|is_running| *is_running).count() == 1
        });
        happen(harness, 1);
        let mut finished: Vec<Finished> = waits.into_iter().map(Running::wait).collect();
        finished.sort_by_key(|finished| finished.code);

        let codes: Vec<i32> = finished.iter().map(|finished| finished.code).collect();

        assert_eq!(codes, [0, 3, 3, 3, 3]);
        assert_read(&finished[0], &[1]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_that_replaces_takes_over_from_one_for_the_same_agent() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        let first = start_wait(harness, &[]);

        let second = start_wait(harness, &["--replace"]);
        happen(harness, 1);

        first.wait().assert_code(3);
        assert_read(&second.wait(), &[1]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_and_a_run_each_take_over_from_the_other() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        let first = start_wait(harness, &[]);

        let run = harness.start_watch(&[]);
        first.wait().assert_code(143);
        settle(harness, &run);
        let second = start_wait(harness, &[]);
        run.wait().assert_code(143);
        happen(harness, 1);

        assert_read(&second.wait(), &[1]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_taken_over_with_events_leaves_them_to_the_next() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        let mut edited = harness.yaml(CONFIG);
        edited["linger"] = serde_json::json!("3s");
        harness.configure(&edited);
        let agents = [Agent::start(), Agent::start()];
        let mut first = start_wait(harness, &["--owner", &agents[0].pid()]);
        happen(harness, 1);
        first.next_record();

        let second = harness.wait(&["--owner", &agents[1].pid(), "--ack", "last"]);

        first.wait().assert_code(3);
        assert_read(&second, &[1]);
        assert!(second.records()[0].replay);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_ends_with_its_agent() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        let mut agent = Agent::start();
        let waiting = start_wait(harness, &["--owner", &agent.pid()]);

        agent.end();
        let finished = waiting.wait();

        finished.assert_code(4);
        assert_eq!(finished.stdout, "");
        assert!(
            finished.stderr.contains("--owner"),
            "it says what to do if that wasn't the agent: {}",
            finished.stderr
        );
        assert_eq!(harness.sidecar(), "");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_starts_as_one_that_was_told_to_stop_is_ending() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);

        // It has a command to close, so that it takes a moment to end.
        let log = harness.path("log.jsonl");
        let slow = "trap 'sleep 1; echo > ended; exit 0' TERM; echo > started; \
                    while :; do sleep 0.05; done";
        harness.configure(&config::watching(
            &[
                config::file_from_start(&log),
                config::command("slow", &["sh", "-c", slow]),
            ],
            config::AWAKE,
        ));
        let first = start_wait(harness, &[]);
        process::wait_for("the command to start", || harness.path("started").exists());

        first.signal(Signal::SIGTERM);
        std::thread::sleep(Duration::from_millis(200));
        let second = harness.start_wait(&[]);
        happen(harness, 1);

        first.wait().assert_code(143);
        assert!(
            harness.path("ended").exists(),
            "its command got the time to end"
        );
        assert_read(&second.wait(), &[1]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_changed_config_takes_effect_while_a_wait_goes_on() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        let waiting = start_wait(harness, &[]);
        let alerts = harness.write("alerts.jsonl", "");

        // `add` starts a new source from now.
        let added = harness.run(&[
            "add",
            "--config",
            CONFIG,
            "file",
            alerts.to_str().expect("the path is UTF-8"),
        ]);
        let key = harness.file_key("alerts.jsonl");
        process::wait_for("the source to be watched", || harness.has_state_for(&key));
        harness.append("alerts.jsonl", "{\"n\": 1}\n");
        let finished = waiting.wait();

        added.assert_code(0);
        assert_read(&finished, &[1]);
        assert_eq!(finished.records()[0].source, key);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_changed_config_waits_for_a_round_with_events() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        let mut edited = harness.yaml(CONFIG);
        edited["linger"] = serde_json::json!("4s");
        harness.configure(&edited);
        let mut waiting = start_wait(harness, &[]);
        happen(harness, 1);
        waiting.next_record();

        let alerts = harness.write("alerts.jsonl", "{\"n\": 3}\n");
        edited["sources"] = serde_json::json!([
            config::file_from_start(&harness.path("log.jsonl")),
            config::file_from_start(&alerts),
        ]);
        harness.configure(&edited);
        std::thread::sleep(Duration::from_millis(2500));
        happen(harness, 2);
        let first = waiting.wait();
        let second = harness.wait(&["--ack", "last"]);

        assert_read(&first, &[1, 2]);
        assert_read(&second, &[3]);
    });
}

/// Configures a file source on each of `log.jsonl` and `alerts.jsonl`, from now, and returns the
/// config's text up to the second.
fn configure_two(harness: &Harness) -> String {
    let sources = ["log.jsonl", "alerts.jsonl"].map(|name| config::file(&harness.write(name, "")));

    let lines: Vec<String> = sources
        .iter()
        .map(|source| format!("- {source}\n"))
        .collect();

    let half = format!(
        "quiet_timeout: {}\nlinger: {}\nsources:\n{}",
        config::AWAKE,
        config::LINGER,
        lines[0]
    );

    harness.write(CONFIG, &format!("{half}{}", lines[1]));

    half
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_config_written_in_two_goes_loses_no_event() {
    Harness::test(|harness| {
        let half = configure_two(harness);
        let whole = std::fs::read_to_string(harness.path(CONFIG)).expect("reading the config");
        let waiting = start_wait(harness, &[]);

        harness.write(CONFIG, &half);
        std::thread::sleep(SETTLED_FOR);
        harness.append("alerts.jsonl", "{\"n\": 1}\n");
        harness.write(CONFIG, &whole);

        // Without the first, this ends the wait.
        std::thread::sleep(SETTLED_FOR);
        happen(harness, 2);

        assert_eq!(numbers(&waiting.wait().records())[0], Some(1));
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_source_removed_and_soon_added_again_loses_no_event() {
    Harness::test(|harness| {
        configure_two(harness);
        let key = harness.file_key("alerts.jsonl");
        let alerts = harness.path("alerts.jsonl").display().to_string();
        let waiting = start_wait(harness, &[]);

        let removed = harness.run(&["remove", "--config", CONFIG, &key]);
        std::thread::sleep(SETTLED_FOR);
        harness.append("alerts.jsonl", "{\"n\": 1}\n");
        let added = harness.run(&["add", "--config", CONFIG, "file", &alerts]);

        // Without the first, this ends the wait.
        std::thread::sleep(SETTLED_FOR);
        happen(harness, 2);

        removed.assert_code(0);
        added.assert_code(0);
        assert_eq!(numbers(&waiting.wait().records())[0], Some(1));
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_config_that_hangs_ends_a_wait_and_holds_nothing_up_until_then() {
    Harness::test(|harness| {
        configure(harness, config::ASLEEP);
        let good = harness.yaml(CONFIG);
        let mut agent = Agent::start();
        let owner = agent.pid();

        // Starts a wait and has its config hang.
        let start = || {
            harness.configure(&good);
            let waiting = start_wait(harness, &["--owner", &owner, "--ack", "last"]);
            hang(harness, CONFIG);
            std::thread::sleep(Duration::from_millis(1500));

            waiting
        };

        let waiting = start();
        happen(harness, 1);
        assert_read(&waiting.wait(), &[1]);

        let waiting = start();
        waiting.signal(Signal::SIGTERM);
        waiting.wait().assert_code(143);

        let waiting = start();
        let hanging = std::time::Instant::now();
        let finished = waiting.wait();
        finished.assert_code(2);
        assert!(hanging.elapsed() < 2 * BROKEN_FOR);
        assert!(
            finished.stderr.contains("bad config watch.yaml"),
            "{}",
            finished.stderr
        );

        let waiting = start();
        agent.end();
        waiting.wait().assert_code(4);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_can_be_stopped_as_it_starts_on_a_config_that_hangs() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        hang(harness, CONFIG);

        for (signal, status) in [(Signal::SIGTERM, 143), (Signal::SIGINT, 130)] {
            let waiting = harness.start_wait(&[]);
            std::thread::sleep(Duration::from_secs(1));
            waiting.signal(signal);
            let finished = waiting.wait();

            finished.assert_code(status);
            assert!(finished.elapsed < BROKEN_FOR);
        }

        let finished = harness.wait(&[]);

        finished.assert_code(2);
        assert!(finished.elapsed >= BROKEN_FOR);
        assert!(finished.elapsed < 2 * BROKEN_FOR);
        assert!(
            finished.stderr.contains("bad config watch.yaml"),
            "{}",
            finished.stderr
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_state_file_that_hangs_holds_no_wait_up_for_long() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        hang(harness, STATE);

        let start = |extra: &[&str]| {
            let waiting = harness.start_wait(extra);
            let pid = format!(" {}\n", waiting.pid());
            process::wait_for("the wait to take the lock", || {
                harness.sidecar().contains(&pid)
            });

            (waiting, std::time::Instant::now())
        };

        let (waiting, told) = start(&[]);
        waiting.signal(Signal::SIGTERM);
        waiting.wait().assert_code(143);
        assert!(told.elapsed() < ENDS_WITHIN);

        let (waiting, started) = start(&["--heartbeat", "1s"]);
        waiting.wait().assert_code(124);
        assert!(started.elapsed() < Duration::from_secs(5) + ENDS_WITHIN);

        // The config is on the same disk.
        let (waiting, told) = start(&[]);
        hang(harness, CONFIG);
        waiting.wait().assert_code(2);
        assert!(told.elapsed() < 2 * BROKEN_FOR + ENDS_WITHIN);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_broken_config_ends_a_wait_once_it_stays_broken() {
    Harness::test(|harness| {
        configure(harness, config::ASLEEP);
        let good = harness.yaml(CONFIG);
        let waiting = start_wait(harness, &[]);

        // Not for long enough.
        harness.write(CONFIG, "sources: [");
        std::thread::sleep(Duration::from_secs(2));
        harness.configure(&good);
        std::thread::sleep(BROKEN_FOR);
        let is_waiting = harness.sidecar().contains(&format!(" {}\n", waiting.pid()));

        harness.write(CONFIG, "sources: [");
        let broken = std::time::Instant::now();
        let finished = waiting.wait();

        assert!(is_waiting);
        assert!(broken.elapsed() >= BROKEN_FOR);
        finished.assert_code(2);
        assert_eq!(finished.stdout, "");
        assert!(
            finished.stderr.contains("bad config watch.yaml"),
            "{}",
            finished.stderr
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn ack_last_acknowledges_what_the_same_agent_was_given() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        let agent = Agent::start();
        let usual = ["--owner", &agent.pid(), "--ack", "last"];
        happen(harness, 1);
        let first = harness.wait(&usual);
        happen(harness, 2);

        let second = harness.wait(&usual);
        happen(harness, 3);
        let third = harness.wait(&usual);

        assert_read(&first, &[1]);
        assert!(
            first.stderr.contains("acknowledges nothing"),
            "{}",
            first.stderr
        );
        assert_read(&second, &[2]);
        assert_eq!(second.stderr, "");
        assert_read(&third, &[3]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn ack_last_leaves_a_resumed_session_what_the_closed_one_may_not_have_read() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        let mut closed = Agent::start();
        happen(harness, 1);
        let unread = harness.wait(&["--owner", &closed.pid(), "--ack", "last"]);
        closed.end();
        let resumed = Agent::start();
        let usual = ["--owner", &resumed.pid(), "--ack", "last"];

        let again = harness.wait(&usual);
        happen(harness, 2);
        let next = harness.wait(&usual);

        assert_read(&unread, &[1]);
        assert_read(&again, &[1]);
        assert!(again.records()[0].replay);
        assert!(
            again.stderr.contains("acknowledges nothing"),
            "{}",
            again.stderr
        );
        assert_read(&next, &[2]);
    });
}

/// Changes the config's linger.
fn configure_linger(harness: &Harness, linger: &str) {
    let mut edited = harness.yaml(CONFIG);
    edited["linger"] = serde_json::json!(linger);
    harness.configure(&edited);
}

/// Has a wait print two events, each saved before the next, and ends it with `signal` before
/// it's done, so that nobody was woken to read them.
fn assert_comes_again_after(harness: &Harness, signal: Signal, code: i32) {
    configure(harness, config::AWAKE);
    configure_linger(harness, "30s");
    let mut ended = start_wait(harness, &[]);
    happen(harness, 1);
    ended.next_record();
    happen(harness, 2);
    ended.next_record();
    ended.signal(signal);
    ended.wait().assert_code(code);
    configure_linger(harness, config::LINGER);

    let finished = harness.wait(&["--ack", "last"]);

    assert_read(&finished, &[1, 2]);
    assert!(finished.records().iter().all(|record| record.replay));
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn ack_last_acknowledges_nothing_a_stopped_wait_printed() {
    Harness::test(|harness| assert_comes_again_after(harness, Signal::SIGTERM, 143));
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn ack_last_acknowledges_nothing_a_killed_wait_printed() {
    Harness::test(|harness| assert_comes_again_after(harness, Signal::SIGKILL, 137));
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_plain_run_keeps_what_ack_last_goes_by() {
    Harness::test(|harness| {
        configure(harness, config::ASLEEP);
        happen(harness, 1);
        assert_read(&harness.wait(&[]), &[1]);

        harness.watch(&[]).assert_code(0);
        happen(harness, 2);
        let finished = harness.wait(&["--ack", "last"]);

        assert_read(&finished, &[2]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn ack_takes_a_seq_as_a_run_does() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        happen(harness, 1);
        let first = harness.wait(&[]);
        let seq = first.records()[0].seq().to_string();
        happen(harness, 2);

        let finished = harness.wait(&["--ack", &seq]);

        assert_read(&finished, &[2]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn wait_exits_with_the_signal_that_stops_it_in_any_round() {
    Harness::test(|harness| {
        configure(harness, config::ASLEEP);

        for (signal, status) in [(Signal::SIGTERM, 143), (Signal::SIGINT, 130)] {
            let waiting = start_wait(harness, &[]);
            std::thread::sleep(config::ASLEEP_FOR * 3 / 2);
            waiting.signal(signal);

            let finished = waiting.wait();

            finished.assert_code(status);
            assert_eq!(finished.stdout, "");
        }

        happen(harness, 1);
        assert_read(&harness.wait(&[]), &[1]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_with_nothing_to_read_ends_with_its_heartbeat() {
    Harness::test(|harness| {
        // Shorter than one round, and longer than several.
        for quiet_timeout in [config::AWAKE, "300ms"] {
            configure(harness, quiet_timeout);

            let finished = harness.wait(&["--heartbeat", "1s", "--heartbeat-by", "1h"]);

            finished.assert_code(124);
            assert_eq!(finished.stdout, "");
            assert_eq!(finished.stderr, "");
            assert!(finished.elapsed >= Duration::from_secs(1));
            assert_eq!(harness.sidecar(), "");
        }
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_with_something_to_read_has_no_heartbeat() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        configure_linger(harness, "3s");
        happen(harness, 1);

        // The heartbeat comes due as the round lingers.
        assert_read(&harness.wait(&["--heartbeat", "2s"]), &[1]);

        // What nobody has acknowledged wakes the agent once more, and from then on, it's there
        // to read once the round ends.
        configure_linger(harness, config::LINGER);
        assert_read(&harness.wait(&[]), &[1]);
        assert_read(&harness.wait(&["--heartbeat", "1s"]), &[1]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn wait_exits_2_for_something_to_fix() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);

        let no_state = harness.run(&["wait", "--config", CONFIG]);
        let no_owner = harness.wait(&["--owner", "2147483647"]);
        let bad_ack = harness.wait(&["--ack", "latest"]);
        let no_time = harness.wait(&["--heartbeat", "0s"]);
        let too_late = harness.wait(&["--heartbeat", "1h", "--heartbeat-by", "55m"]);
        let no_heartbeat = harness.wait(&["--heartbeat-by", "1h"]);
        harness.write(STATE, "sources: [");
        let bad_state = harness.wait(&[]);
        harness.write(CONFIG, "sources: [");
        let bad_config = harness.wait(&[]);

        let bad_arguments = [no_state, no_owner, bad_ack, no_time, too_late, no_heartbeat];

        for finished in bad_arguments.into_iter().chain([bad_state, bad_config]) {
            finished.assert_code(2);
            assert_eq!(finished.stdout, "");
            assert_ne!(finished.stderr, "");
        }
    });
}
