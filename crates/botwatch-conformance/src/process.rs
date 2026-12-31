//! Running the binary under test as a subprocess, never for longer than [`TIMEOUT`], and
//! stopping whatever is left of it when a test ends.

use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::os::unix::process::ExitStatusExt;
use std::process::Child;
use std::process::ChildStderr;
use std::process::ChildStdout;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::mpsc::Sender;
use std::time::Duration;
use std::time::Instant;

use nix::sys::signal::Signal;
use nix::unistd::Pid;

use crate::record;
use crate::record::Record;

/// The longest a process or a wait may take: generous, for a loaded machine.
pub const TIMEOUT: Duration = Duration::from_secs(60);

/// How long a process stopped with SIGTERM gets to close its commands before SIGKILL.
const GRACE: Duration = Duration::from_secs(5);

/// How often a wait checks on its condition.
const PACE: Duration = Duration::from_millis(20);

/// Held as a process that may go on for long starts. macOS makes a pipe first, and only then
/// keeps it from being inherited, so one that another thread starts in between would hold the
/// first one's output open for as long as it runs.
static STARTING: Mutex<()> = Mutex::new(());

/// Starts `command`, one at a time.
fn spawn(command: &mut Command) -> std::io::Result<Child> {
    let _starting = STARTING.lock().unwrap_or_else(PoisonError::into_inner);

    command.spawn()
}

/// The exit status a shell would report: the code, or 128 plus the signal that ended it.
fn code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .expect("a process that exited has a code or a signal")
}

/// Waits until `condition` holds, panicking with `what` if it doesn't within [`TIMEOUT`].
pub fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;

    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(PACE);
    }
}

/// Waits until `deadline` for `child` to exit, returning its status if it does.
fn wait_until(child: &mut Child, deadline: Instant) -> Option<ExitStatus> {
    let mut status = child.try_wait().expect("checking on a process");

    while status.is_none() && Instant::now() < deadline {
        std::thread::sleep(PACE);
        status = child.try_wait().expect("checking on a process");
    }

    status
}

/// Sends `signal` to `child`, returning whether it was still there to get it.
fn send(child: &Child, signal: Signal) -> bool {
    let pid = Pid::from_raw(i32::try_from(child.id()).expect("a PID fits an i32"));

    nix::sys::signal::kill(pid, signal).is_ok()
}

/// Whether the process with `pid` is still there, reaped or not.
pub fn is_running(pid: i32) -> bool {
    nix::sys::signal::kill(Pid::from_raw(pid), None).is_ok()
}

/// Stops `child` with SIGTERM, so that it stops its own commands, and with SIGKILL if it's
/// still running after [`GRACE`].
fn stop(child: &mut Child) {
    let signalled = send(child, Signal::SIGTERM);

    if signalled && wait_until(child, Instant::now() + GRACE).is_none() {
        child.kill().expect("killing a process");
        child.wait().expect("reaping a process");
    }
}

/// Sends each line `stdout` prints to `sender`, until it closes or nothing receives them.
fn forward_lines(stdout: ChildStdout, sender: &Sender<String>) {
    for line in BufReader::new(stdout).lines() {
        let line = line.expect("stdout is UTF-8");

        if sender.send(line).is_err() {
            break;
        }
    }
}

/// Everything `stderr` prints until it closes.
fn read_all(stderr: ChildStderr) -> String {
    let mut text = String::new();

    BufReader::new(stderr)
        .read_to_string(&mut text)
        .expect("stderr is UTF-8");

    text
}

/// A stand-in for an agent, of which a test needs only that it's a process: one that sleeps,
/// until the test ends.
pub struct Agent(Child);

impl Agent {
    pub fn start() -> Self {
        let child = spawn(Command::new("sleep").arg("120"));

        Self(child.expect("starting a stand-in for an agent"))
    }

    /// Its PID, as `--owner` takes it.
    pub fn pid(&self) -> String {
        self.0.id().to_string()
    }

    /// Ends it, as an agent's session ends.
    pub fn end(&mut self) {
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

/// A finished process: its exit status, as a shell reports it, and its output.
#[derive(Debug)]
pub struct Finished {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub elapsed: Duration,
}

impl Finished {
    /// The records on its stdout.
    pub fn records(&self) -> Vec<Record> {
        record::parse(&self.stdout)
    }

    /// Asserts that it exited with `code`, showing its stderr if it didn't.
    pub fn assert_code(&self, code: i32) {
        assert_eq!(
            self.code, code,
            "exit status {}, stderr:\n{}",
            self.code, self.stderr
        );
    }
}

/// The time left until `deadline`, or none once it has passed.
fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// The lines still to come on `lines`, waiting until `deadline` for its sender to close, as it
/// does once nothing holds the stdout it reads.
fn drain(lines: &Receiver<String>, deadline: Instant) -> Vec<String> {
    let mut drained = Vec::new();
    let mut next = lines.recv_timeout(remaining(deadline));

    while let Ok(line) = next {
        drained.push(line);
        next = lines.recv_timeout(remaining(deadline));
    }

    assert_eq!(
        next,
        Err(RecvTimeoutError::Disconnected),
        "stdout closes as the binary exits, so none of its commands outlived it holding it",
    );

    drained
}

/// A running process, whose stdout lines arrive as it prints them.
pub struct Running {
    child: Child,
    started: Instant,
    lines: Receiver<String>,
    received: Vec<String>,
    stderr: Receiver<String>,
}

impl Running {
    fn spawn(mut command: Command, read: bool) -> Self {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = spawn(&mut command).expect("starting the binary under test");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let (sender, lines) = std::sync::mpsc::channel();
        let (stderr_sender, stderr_text) = std::sync::mpsc::channel();

        if read {
            std::thread::spawn(move || forward_lines(stdout, &sender));
        } else {
            drop(stdout);
            drop(sender);
        }

        std::thread::spawn(move || stderr_sender.send(read_all(stderr)));

        Self {
            child,
            started: Instant::now(),
            lines,
            received: Vec::new(),
            stderr: stderr_text,
        }
    }

    /// Starts `command` with stdin closed and stdout and stderr captured.
    pub fn start(command: Command) -> Self {
        Self::spawn(command, true)
    }

    /// Starts `command` like [`Running::start`], but with its stdout closed, as when the
    /// caller reading it has gone.
    pub fn start_with_stdout_closed(command: Command) -> Self {
        Self::spawn(command, false)
    }

    /// The process's PID.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Whether it's still running.
    pub fn is_running(&mut self) -> bool {
        self.child
            .try_wait()
            .expect("checking on a process")
            .is_none()
    }

    /// The next record it prints, waiting up to [`TIMEOUT`] for it.
    pub fn next_record(&mut self) -> Record {
        let line = self
            .lines
            .recv_timeout(TIMEOUT)
            .expect("a record is printed within the timeout, before stdout closes");

        self.received.push(line.clone());

        let [record] = record::parse(&line)
            .try_into()
            .expect("one line holds one record");

        record
    }

    /// Sends it `signal`.
    pub fn signal(&self, signal: Signal) {
        assert!(send(&self.child, signal), "the process has gone");
    }

    /// Waits up to [`TIMEOUT`] for it to exit, stopping it and failing the test if it doesn't,
    /// and then up to [`GRACE`] for its stdout and stderr to close.
    pub fn wait(mut self) -> Finished {
        let status = wait_until(&mut self.child, self.started + TIMEOUT);
        let elapsed = self.started.elapsed();

        if status.is_none() {
            stop(&mut self.child);
        }

        let closing = Instant::now() + GRACE;
        let mut lines: Vec<String> = std::mem::take(&mut self.received);
        lines.extend(drain(&self.lines, closing));

        let stderr = self
            .stderr
            .recv_timeout(remaining(closing))
            .expect("stderr closes as the binary exits, so none of its commands outlived it");

        assert!(
            status.is_some(),
            "timed out after {TIMEOUT:?}, stderr:\n{stderr}"
        );

        Finished {
            code: code(status.expect("the process exited")),
            stdout: lines.iter().map(|line| format!("{line}\n")).collect(),
            stderr,
            elapsed,
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let running = matches!(self.child.try_wait(), Ok(None));

        if running {
            stop(&mut self.child);
        }
    }
}
