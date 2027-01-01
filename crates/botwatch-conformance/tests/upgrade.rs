//! A wait whose program is replaced: when it goes on as the new one, what it takes along, and
//! what a new one that can't go on with it costs. Also `wait --check`, by which it tells.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use std::time::Instant;

use botwatch_conformance::config;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::harness::STATE;
use botwatch_conformance::process;
use botwatch_conformance::process::Agent;
use botwatch_conformance::process::Finished;
use botwatch_conformance::process::Running;
use nix::sys::signal::Signal;

/// The file in which a [`Harness`]'s new versions note the arguments of each start, on a line.
const STARTS: &str = "starts";

/// Long enough for a wait of quiet rounds to have looked for a new version more than once.
const LOOKS: Duration = Duration::from_millis(3500);

/// Configures a file source on `log.jsonl`, which is empty, each round waiting up to
/// `quiet_timeout`.
fn configure(harness: &Harness, quiet_timeout: &str) {
    let log = harness.write("log.jsonl", "");

    harness.configure(&config::watching(
        &[config::file_from_start(&log)],
        quiet_timeout,
    ));
}

/// Something happens at `log.jsonl`.
fn happen(harness: &Harness) {
    harness.append("log.jsonl", "{\"n\": 1}\n");
}

/// Asserts that `finished` ended with what [`happen`] did to read, once.
fn assert_read(finished: &Finished) {
    let numbers: Vec<Option<u64>> = finished
        .records()
        .iter()
        .map(|record| record.event["record"]["n"].as_u64())
        .collect();

    finished.assert_code(0);
    assert_eq!(numbers, [Some(1)]);
}

/// Puts an executable file at `path` in one go, in place of what's there.
fn install(path: &Path, text: &str) {
    let temporary = path.with_extension("new");

    std::fs::write(&temporary, text).expect("writing a program");
    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755))
        .expect("making it executable");
    std::fs::rename(&temporary, path).expect("putting it in place");
}

/// The botwatch under test, but as a file of its own, `bin/botwatch`.
fn install_first(harness: &Harness) -> PathBuf {
    let program = harness.path("bin/botwatch");

    std::fs::create_dir_all(harness.path("bin")).expect("making a directory");
    std::fs::copy(harness.binary(), &program).expect("copying the binary");

    program
}

/// A new version of it, as a script: one that notes its start, does what `first` says, and is
/// otherwise the botwatch under test.
fn new_version(harness: &Harness, first: &str) -> String {
    let binary = harness.binary().display();

    format!("#!/bin/sh\necho \"$*\" >> {STARTS}\n{first}\nexec '{binary}' \"$@\"\n")
}

/// How many times a new version has been started, to check on a wait, and to go on with it.
fn count_starts(harness: &Harness) -> (usize, usize) {
    let starts = std::fs::read_to_string(harness.path(STARTS)).unwrap_or_default();

    let checks = starts
        .lines()
        .filter(|start| start.ends_with(" --check"))
        .count();

    (checks, starts.lines().count() - checks)
}

fn wait_for_move(harness: &Harness) {
    process::wait_for("the wait to go on as the new version", || {
        count_starts(harness).1 == 1
    });
}

/// A command for a wait that runs `program`, called `name`, with `extra` arguments.
fn command(harness: &Harness, program: &Path, name: &str, extra: &[&str]) -> Command {
    let mut command = Command::new(program);

    command
        .arg0(name)
        .args(["wait", "--config", CONFIG, "--state", STATE])
        .args(extra)
        .current_dir(harness.root());

    command
}

/// Starts a wait by the path `program`, and waits until it has started its sources.
fn start(harness: &Harness, program: &Path, extra: &[&str]) -> Running {
    let name = program.to_str().expect("a UTF-8 path");
    let waiting = Running::start(command(harness, program, name, extra));

    settle(harness, &waiting);

    waiting
}

/// Waits until `waiting` holds the lock and has started its sources.
fn settle(harness: &Harness, waiting: &Running) {
    process::wait_for("the wait to take the lock and start", || {
        is_held_by(harness, waiting) && harness.has_state_for(&harness.file_key("log.jsonl"))
    });
}

fn is_held_by(harness: &Harness, waiting: &Running) -> bool {
    harness.sidecar().contains(&format!(" {}\n", waiting.pid()))
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_goes_on_as_the_program_that_replaces_its_own() {
    Harness::test(|harness| {
        configure(harness, config::ASLEEP);
        let program = install_first(harness);
        let waiting = start(harness, &program, &["--ack", "last"]);

        install(&program, &new_version(harness, ""));
        wait_for_move(harness);
        settle(harness, &waiting);
        std::thread::sleep(LOOKS);
        happen(harness);
        let finished = waiting.wait();

        assert_read(&finished);
        assert_eq!(count_starts(harness), (1, 1));
        assert_eq!(harness.sidecar(), "");

        // It's said once that there was nothing to acknowledge, by the first version.
        assert_eq!(finished.stderr.lines().count(), 1, "{}", finished.stderr);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_follows_its_name_on_the_path_to_where_a_link_now_leads() {
    Harness::test(|harness| {
        configure(harness, config::ASLEEP);
        let first = install_first(harness);
        let second = harness.path("second");
        install(&second, &new_version(harness, ""));

        let links = harness.path("links");
        let link = links.join("botwatch");
        std::fs::create_dir(&links).expect("making a directory");
        std::os::unix::fs::symlink(&first, &link).expect("making a link");

        let path = std::env::var("PATH").expect("a PATH");
        let mut command = command(harness, &link, "botwatch", &[]);
        command.env("PATH", format!("{}:{path}", links.display()));
        let waiting = Running::start(command);
        settle(harness, &waiting);

        let moved = links.join("moved");
        std::os::unix::fs::symlink(&second, &moved).expect("making a link");
        std::fs::rename(&moved, &link).expect("moving the link");
        wait_for_move(harness);
        happen(harness);

        assert_read(&waiting.wait());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_never_runs_another_program_whose_name_it_has() {
    Harness::test(|harness| {
        configure(harness, config::ASLEEP);
        let program = install_first(harness);
        install(&harness.path("bin/agent"), &new_version(harness, ""));

        let mut command = command(harness, &program, "agent", &[]);
        command.env("PATH", harness.path("bin"));
        let waiting = Running::start(command);
        settle(harness, &waiting);

        std::thread::sleep(LOOKS);
        install(&harness.path("bin/agent"), &new_version(harness, "true"));
        std::thread::sleep(LOOKS);
        happen(harness);

        assert_read(&waiting.wait());
        assert_eq!(count_starts(harness), (0, 0));
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_goes_on_as_it_is_beside_a_program_that_cant_take_over() {
    let programs = [
        // It has no `--check`, or can't read the config.
        "#!/bin/sh\necho 'no such option' >&2\nexit 2\n",
        // It isn't botwatch.
        "#!/bin/sh\necho hello\n",
        "These are my notes.\n",
        "",
    ];

    for program_text in programs {
        Harness::test(|harness| {
            configure(harness, config::ASLEEP);
            let program = install_first(harness);
            let waiting = start(harness, &program, &[]);

            install(&program, program_text);
            std::thread::sleep(LOOKS);
            let is_held = is_held_by(harness, &waiting);
            happen(harness);
            let finished = waiting.wait();

            assert!(is_held, "{program_text}");
            assert_read(&finished);
            assert_eq!(
                finished
                    .stderr
                    .matches("not moving to the new version")
                    .count(),
                1,
                "{program_text}: {}",
                finished.stderr
            );
        });
    }
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_tries_a_program_again_that_couldnt_take_over() {
    Harness::test(|harness| {
        configure(harness, config::ASLEEP);
        let program = install_first(harness);
        let waiting = start(harness, &program, &[]);

        install(&program, &new_version(harness, "[ -e mended ] || exit 2"));
        process::wait_for("the wait to try it twice", || count_starts(harness).0 >= 2);
        let moved_early = count_starts(harness).1;
        harness.write("mended", "");
        wait_for_move(harness);
        happen(harness);

        assert_eq!(moved_early, 0);
        assert_read(&waiting.wait());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_program_that_hangs_holds_a_wait_up_for_a_while_and_no_signal_at_all() {
    Harness::test(|harness| {
        configure(harness, config::ASLEEP);
        let hanging = new_version(harness, "sleep 300 & echo $! > sleeper; wait");
        let sleeper = || {
            let text = std::fs::read_to_string(harness.path("sleeper")).unwrap_or_default();

            text.trim().parse::<i32>().ok()
        };

        let program = install_first(harness);
        let waiting = start(harness, &program, &[]);
        install(&program, &hanging);
        process::wait_for("the program to start", || sleeper().is_some());
        let started = Instant::now();
        happen(harness);
        let finished = waiting.wait();

        assert_read(&finished);
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_eq!(count_starts(harness), (1, 0));

        std::fs::remove_file(harness.path("sleeper")).expect("removing a scratch file");
        let program = install_first(harness);
        let waiting = start(harness, &program, &["--ack", "last"]);
        install(&program, &hanging);
        process::wait_for("the program to start", || sleeper().is_some());
        let left = sleeper().expect("the program noted what it started");
        let told = Instant::now();
        waiting.signal(Signal::SIGTERM);

        waiting.wait().assert_code(143);
        assert!(told.elapsed() < Duration::from_secs(5));
        process::wait_for("what the program started to be gone", || {
            !process::is_running(left)
        });
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_signal_still_ends_a_wait_that_is_about_to_move() {
    Harness::test(|harness| {
        configure(harness, config::ASLEEP);
        let config = std::fs::read(harness.path(CONFIG)).expect("reading the config");
        let program = install_first(harness);
        let waiting = start(harness, &program, &[]);

        // The new version can take over, but a read of the config hangs from then on.
        let hang = format!("rm {CONFIG}; mkfifo {CONFIG}; echo botwatch 9.9.9; touch tried; exit");
        let first = format!("case \"$*\" in *--check) {hang};; esac");
        install(&program, &new_version(harness, &first));
        process::wait_for("the wait to try it", || harness.path("tried").exists());
        std::thread::sleep(Duration::from_millis(500));
        waiting.signal(Signal::SIGTERM);
        std::thread::sleep(Duration::from_millis(500));

        // A wait that's still reading the config now finds it as it was, and would move.
        let opened = OpenOptions::new()
            .write(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(harness.path(CONFIG));

        if let Ok(mut fifo) = opened {
            fifo.write_all(&config).expect("writing the config");
        }

        waiting.wait().assert_code(143);
        assert_eq!(count_starts(harness), (1, 0));
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_keeps_its_place_if_the_new_program_wont_start_after_all() {
    Harness::test(|harness| {
        configure(harness, config::ASLEEP);
        let program = install_first(harness);
        let waiting = start(harness, &program, &[]);

        install(&program, &new_version(harness, "chmod a-x \"$0\""));
        process::wait_for("the wait to try it", || count_starts(harness).0 == 1);
        std::thread::sleep(LOOKS);
        let is_held = is_held_by(harness, &waiting);
        happen(harness);
        let finished = waiting.wait();

        assert!(is_held);
        assert_eq!(count_starts(harness), (1, 0));
        assert_read(&finished);
        assert!(
            finished.stderr.contains("not moving to the new version"),
            "{}",
            finished.stderr
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_that_has_moved_is_still_for_the_same_agent() {
    Harness::test(|harness| {
        configure(harness, config::ASLEEP);
        let program = install_first(harness);
        let mut agent = Agent::start();
        let owner = agent.pid();
        let waiting = start(harness, &program, &["--owner", &owner]);

        install(&program, &new_version(harness, ""));
        wait_for_move(harness);
        settle(harness, &waiting);
        let second = harness.wait(&["--owner", &owner]);
        agent.end();

        second.assert_code(3);
        waiting.wait().assert_code(4);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_that_has_moved_has_its_heartbeat_when_it_was_due() {
    Harness::test(|harness| {
        configure(harness, config::ASLEEP);
        let program = install_first(harness);
        let waiting = start(
            harness,
            &program,
            &["--heartbeat", "15s", "--heartbeat-by", "1h"],
        );

        let settled = Instant::now();
        std::thread::sleep(Duration::from_secs(4));
        install(&program, &new_version(harness, ""));
        let finished = waiting.wait();
        let ended = settled.elapsed();

        finished.assert_code(124);
        assert_eq!(count_starts(harness), (1, 1));
        assert!(finished.elapsed >= Duration::from_secs(15));

        // Counted from the move, it would come 19 seconds in at the earliest.
        assert!(ended < Duration::from_secs(19));
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_config_that_only_the_new_version_reads_doesnt_end_a_wait() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        let program = install_first(harness);
        let waiting = start(harness, &program, &[]);

        let ready = "case \"$*\" in *--check) echo botwatch 9.9.9; exit;; esac";
        install(
            &program,
            &new_version(harness, &format!("{ready}\nexit 77")),
        );
        harness.write(CONFIG, "sources: []\nadded_in_a_later_version: true\n");
        let finished = waiting.wait();

        finished.assert_code(77);
        assert_eq!(count_starts(harness), (1, 1));
        assert_eq!(finished.stderr, "");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_wait_doesnt_move_while_a_source_is_missing_from_the_config_for_a_moment() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "");
        let alerts = harness.write("alerts.jsonl", "");
        let [log, alerts] = [&log, &alerts].map(|path| config::file(path));
        harness.configure(&config::watching(&[log.clone(), alerts], config::ASLEEP));
        let program = install_first(harness);
        let waiting = start(harness, &program, &[]);

        harness.configure(&config::watching(&[log], config::ASLEEP));
        install(&program, &new_version(harness, ""));
        process::wait_for("the wait to try it twice", || count_starts(harness).0 >= 2);
        harness.append("alerts.jsonl", "{\"n\": 1}\n");

        // One that had moved would no longer watch it.
        assert_read(&waiting.wait());
        assert_eq!(count_starts(harness).1, 0);
    });
}

/// The command of `wait --check` on the config and the state file.
fn check(harness: &Harness, extra: &[&str]) -> Finished {
    harness.wait(&[&["--check"], extra].concat())
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn check_says_which_version_is_ready_and_leaves_a_running_wait_alone() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        let waiting = harness.start_wait(&[]);
        settle(harness, &waiting);
        let read = |name: &str| std::fs::read_to_string(harness.path(name)).ok();
        let before = (read(STATE), harness.sidecar());

        let checked = check(harness, &["--ack", "last", "--heartbeat", "1s"]);
        let after = (read(STATE), harness.sidecar());
        happen(harness);

        checked.assert_code(0);
        assert_eq!(checked.stdout, harness.run(&["--version"]).stdout);
        assert_eq!(after, before);
        assert_read(&waiting.wait());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn check_writes_nothing_and_runs_no_token_command() {
    Harness::test(|harness| {
        harness.write(
            CONFIG,
            "tokens:\n  slack: [touch, ran]\nsources:\n- type: slack\n  conversation: C0123456789\n",
        );
        let names = || {
            let mut names: Vec<_> = std::fs::read_dir(harness.root())
                .expect("listing the scratch directory")
                .map(|entry| entry.expect("listing the scratch directory").file_name())
                .collect();
            names.sort();

            names
        };
        let before = names();

        check(harness, &[]).assert_code(0);

        // As 0.x wrote it, which a run would convert.
        let state = "sources: {}\nnext_seq: 1785600200042\n";
        harness.write(STATE, state);
        check(harness, &[]).assert_code(0);
        let after = std::fs::read_to_string(harness.path(STATE)).expect("reading the state");
        std::fs::remove_file(harness.path(STATE)).expect("removing the state");

        assert_eq!(after, state);
        assert_eq!(names(), before);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn check_exits_2_for_what_a_wait_would() {
    Harness::test(|harness| {
        let refuses = |extra: &[&str], why: &str| {
            let checked = check(harness, extra);

            checked.assert_code(2);
            assert_eq!(checked.stdout, "");
            assert!(checked.stderr.contains(why), "{}", checked.stderr);
        };

        configure(harness, config::AWAKE);
        refuses(
            &["--heartbeat", "1h", "--heartbeat-by", "1h"],
            "--heartbeat-by",
        );
        refuses(&["--owner", "999999999"], "no such process");
        harness.write(STATE, "version: 999\n");
        refuses(&[], "bad state file");
        std::fs::remove_file(harness.path(STATE)).expect("removing the state");

        harness.set_env("SLACK_TOKEN", "");
        harness.write(
            CONFIG,
            "sources:\n- type: slack\n  conversation: C0123456789\n",
        );
        refuses(&[], "SLACK_TOKEN");
        harness.write(CONFIG, "sources: [");
        refuses(&[], "bad config");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn check_reads_each_place_that_the_config_goes_by() {
    Harness::test(|harness| {
        configure(harness, config::AWAKE);
        let file = harness.file_key("log.jsonl");
        let thread = "slack:C0123456789/1785600000.000200";
        let place = |key: &str, fields: &str| {
            format!("version: 1\nsources:\n  {key}: {{{fields}}}\ngeneration: 1f2e3d4c5b6a7988\n")
        };

        // As a later version may have left it.
        harness.write(STATE, &place(&file, "type: file, added_later: 1"));
        let later = check(harness, &[]);
        harness.write(STATE, &place(&file, "type: file, offset: far"));
        let own = check(harness, &[]);
        harness.write(STATE, &place(thread, "type: slack, after: long ago"));
        let unused = check(harness, &[]);
        harness.set_env("SLACK_TOKEN", "xoxb-invented");
        harness.write(
            CONFIG,
            "sources:\n- type: slack\n  conversation: C0123456789\n  follow_threads: {}\n",
        );
        let followed = check(harness, &[]);

        later.assert_code(0);

        for (refused, key, value) in [(own, file.as_str(), "far"), (followed, thread, "long ago")] {
            refused.assert_code(2);
            assert_eq!(refused.stdout, "");
            assert!(refused.stderr.contains(key), "{}", refused.stderr);
            assert!(refused.stderr.contains(value), "{}", refused.stderr);
        }

        // Nothing in this config goes by it.
        unused.assert_code(0);
    });
}
