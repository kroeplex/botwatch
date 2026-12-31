//! The process supervisor: one per run, a service that takes over each command a command
//! source leaves running as it's dropped, sending its process group SIGTERM, and as it closes
//! gives each its grace to exit, then sends SIGKILL to what's left and reaps it.

use std::ops::Deref;
use std::ops::DerefMut;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::process::Child;
use tokio::process::ChildStdout;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::config::ConfigError;
use crate::service::Needs;
use crate::service::Service;
use crate::service::ServiceType;
use crate::service::Services;
use crate::service::Started;
use crate::source::BoxError;

/// How long a command sent SIGTERM has to exit before its group is sent SIGKILL, and how long
/// closing the supervisor waits for the stderr of the commands it stops to close.
pub const GRACE: Duration = Duration::from_secs(3);

/// The name the process supervisor's service is started by.
pub const SERVICE: &str = "supervisor";

/// What [`Supervised`] holds until it's finished or dropped.
const HELD: &str = "a supervised command holds its process until it's finished or dropped";

/// A command's process group, sent SIGKILL when dropped, so that whatever is left of it, once
/// the command has exited or been stopped, doesn't outlive it.
pub struct Group(Option<i32>);

impl Group {
    /// The group of `child`, started in a process group of its own, which makes it the
    /// group's leader, so that its PID is the group's.
    pub fn of(child: &Child) -> Self {
        Self(child.id().and_then(|pid| i32::try_from(pid).ok()))
    }

    /// Sends `signal` to the group, ignoring one that has already gone.
    fn signal(&self, signal: i32) {
        if let Some(group) = self.0 {
            // SAFETY: `killpg` takes plain integers and touches no memory; at worst it fails
            // with `ESRCH` for a group that has gone, which is ignored.
            unsafe {
                libc::killpg(group, signal);
            }
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.signal(libc::SIGKILL);
    }
}

/// A command as it runs: its process, sent SIGKILL if it's dropped unreaped (`kill_on_drop`),
/// its process group, its stdout, the task forwarding its stderr, and when its group was sent
/// SIGTERM, if it has been.
pub(super) struct Process {
    pub(super) child: Child,
    group: Group,
    pub(super) stdout: ChildStdout,
    pub(super) forwarding: JoinHandle<()>,
    terminated_at: Option<Instant>,
}

impl Process {
    /// `child`, started in a process group of its own, with its stdout and the task
    /// forwarding its stderr.
    pub(super) fn new(child: Child, stdout: ChildStdout, forwarding: JoinHandle<()>) -> Self {
        let group = Group::of(&child);

        Self {
            child,
            group,
            stdout,
            forwarding,
            terminated_at: None,
        }
    }

    /// Sends its group SIGTERM, unless it has been sent it already, and returns when its
    /// grace is up.
    fn terminate(&mut self) -> Instant {
        let terminated_at = *self.terminated_at.get_or_insert_with(|| {
            self.group.signal(libc::SIGTERM);

            Instant::now()
        });

        terminated_at + GRACE
    }
}

/// Reads and discards `stdout` until it closes, and then waits forever, so that racing it
/// against an exit waits for the exit, as stdout may close before it or long after.
async fn drain(stdout: &mut ChildStdout) {
    let _drained = tokio::io::copy(stdout, &mut tokio::io::sink()).await;

    futures::future::pending().await
}

/// Waits until `deadline` for `process` to exit, draining its stdout meanwhile, so that a
/// command that writes as it stops can't block on a full pipe.
async fn wait_until(process: &mut Process, deadline: Instant) {
    let Process { child, stdout, .. } = process;

    let exiting = async {
        tokio::select! {
            _waited = child.wait() => {}
            () = drain(stdout) => {}
        }
    };

    let _timed_out = tokio::time::timeout_at(deadline, exiting).await;
}

/// Stops each of `processes`, whether it's still running or not: SIGTERM to each one's group,
/// unless it was sent it already, up to [`GRACE`] from then for it to exit, then SIGKILL to
/// what's left of each group, and a reap. Fails with the first wait that failed, once it has
/// reaped the rest.
pub(super) async fn stop(processes: &mut [Process]) -> std::io::Result<()> {
    let exiting = processes.iter_mut().map(|process| {
        let deadline = process.terminate();

        wait_until(process, deadline)
    });

    futures::future::join_all(exiting).await;

    let mut reaped = Ok(());

    for process in processes.iter_mut() {
        process.group.signal(libc::SIGKILL);

        let waited = process.child.wait().await;

        reaped = reaped.and(waited.map(|_status| ()));
    }

    reaped
}

/// The process supervisor, shared by the sources it serves: it holds the commands they've
/// left running, sent SIGTERM, to finish stopping as it closes.
#[derive(Clone, Default)]
pub struct Supervisor {
    adopted: Arc<Mutex<Vec<Process>>>,
}

impl Supervisor {
    /// The run's supervisor, among its started `services`, for the type `kind`, which
    /// needs it.
    pub(crate) fn among<'services>(
        services: &'services Services,
        kind: &str,
    ) -> Result<&'services Self, ConfigError> {
        services.get(SERVICE).ok_or_else(|| ConfigError::Type {
            kind: kind.to_owned(),
            error: "the process supervisor isn't started".into(),
        })
    }

    /// Takes over `process`, a command its source has let go of, sending its group SIGTERM at
    /// once, unless it was sent it already, and reaping it as it closes.
    fn adopt(&self, mut process: Process) {
        process.terminate();

        self.adopted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(process);
    }

    /// Stops every command it has taken over, then waits until each one's grace is up for its
    /// stderr to close, abandoning what's still open then.
    async fn stop_adopted(&self) {
        let mut processes =
            std::mem::take(&mut *self.adopted.lock().unwrap_or_else(PoisonError::into_inner));

        if let Err(error) = stop(&mut processes).await {
            tracing::warn!("reaping a command: {error}");
        }

        // Each was sent SIGTERM as it was taken over, so `terminate` only says when its grace
        // is up.
        let forwarding = processes.iter_mut().map(|process| {
            let deadline = process.terminate();

            tokio::time::timeout_at(deadline, &mut process.forwarding)
        });

        futures::future::join_all(forwarding).await;

        for process in &processes {
            process.forwarding.abort();
        }
    }
}

impl Service for Supervisor {
    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move { self.stop_adopted().await })
    }
}

/// A command its source runs, which the supervisor takes over if it's dropped before it's
/// finished, as when its source is dropped as the run ends.
pub(super) struct Supervised {
    process: Option<Process>,
    supervisor: Supervisor,
}

impl Supervised {
    /// `process`, run under `supervisor`.
    pub(super) fn new(process: Process, supervisor: &Supervisor) -> Self {
        Self {
            process: Some(process),
            supervisor: supervisor.clone(),
        }
    }

    /// Lets go of the command once it has exited or been stopped: what it left in its group
    /// is sent SIGKILL, and the task forwarding its stderr, which runs until that closes, is
    /// returned.
    pub(super) fn finish(mut self) -> JoinHandle<()> {
        let Process { forwarding, .. } = self.process.take().expect(HELD);

        forwarding
    }
}

impl Deref for Supervised {
    type Target = Process;

    fn deref(&self) -> &Process {
        self.process.as_ref().expect(HELD)
    }
}

impl DerefMut for Supervised {
    fn deref_mut(&mut self) -> &mut Process {
        self.process.as_mut().expect(HELD)
    }
}

impl Drop for Supervised {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            self.supervisor.adopt(process);
        }
    }
}

/// The process supervisor, as a service.
pub struct SupervisorType;

impl ServiceType for SupervisorType {
    fn name(&self) -> &'static str {
        SERVICE
    }

    fn needs(&self) -> Needs {
        Needs::new()
    }

    fn start<'a>(
        &'a self,
        _services: &'a Services,
        _stop: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Started, BoxError>> {
        let started = Started {
            service: Box::new(Supervisor::default()),
            reports: None,
        };

        Box::pin(async { Ok(started) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::Path;
    use std::process::Stdio;

    use tokio::io::AsyncBufReadExt;
    use tokio::io::BufReader;

    /// What a command that traps SIGTERM runs until it's sent it: up to 30s of `sleep 1`, in a
    /// loop rather than a `wait`, since once the signal ends what its last command waits on,
    /// sh can exit without running a pending trap.
    const WAITING: &str = "i=0; while [ $i -lt 30 ]; do sleep 1; i=$((i + 1)); done";

    /// A command that ignores SIGTERM, and sleeps for 30s.
    const STUBBORN: &str = "trap '' TERM; echo ready; exec sleep 30";

    fn is_alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// `script`, run with `sh` in `directory` in a process group of its own, as a command
    /// source runs its command, with no stderr to forward.
    fn start(script: &str, directory: &Path) -> Process {
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(directory)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let stdout = child.stdout.take().unwrap();

        Process::new(child, stdout, tokio::spawn(async {}))
    }

    /// `script` run under `supervisor`, once it has printed a line, as it does once it's
    /// ready to be stopped, and its PID.
    async fn ready(supervisor: &Supervisor, script: &str, directory: &Path) -> (Supervised, i32) {
        let mut supervised = Supervised::new(start(script, directory), supervisor);
        let pid = i32::try_from(supervised.child.id().unwrap()).unwrap();

        let mut line = String::new();
        BufReader::new(&mut supervised.stdout)
            .read_line(&mut line)
            .await
            .unwrap();

        (supervised, pid)
    }

    /// Runs `script` under `supervisor`, lets go of it once it's ready, and closes the
    /// supervisor. Returns the command's PID.
    async fn abandon_and_close(supervisor: Supervisor, script: &str, directory: &Path) -> i32 {
        let (supervised, pid) = ready(&supervisor, script, directory).await;

        drop(supervised);
        Box::new(supervisor).close().await;

        pid
    }

    #[tokio::test]
    async fn adopt_sends_sigterm_and_close_waits_for_the_command_to_exit() {
        let directory = tempfile::tempdir().unwrap();
        let script =
            format!("trap 'echo stopped > stopped.txt; exit 0' TERM; echo ready; {WAITING}");

        let pid = abandon_and_close(Supervisor::default(), &script, directory.path()).await;

        let stopped = std::fs::read_to_string(directory.path().join("stopped.txt")).unwrap();
        assert_eq!(stopped, "stopped\n");
        assert!(!is_alive(pid));
    }

    #[tokio::test]
    async fn close_drains_stdout_so_a_command_printing_as_it_stops_can_exit() {
        let directory = tempfile::tempdir().unwrap();
        let script = format!(
            "trap 'head -c 200000 /dev/zero; echo stopped > stopped.txt; exit 0' TERM; \
             echo ready; {WAITING}"
        );

        abandon_and_close(Supervisor::default(), &script, directory.path()).await;

        let stopped = std::fs::read_to_string(directory.path().join("stopped.txt")).unwrap();
        assert_eq!(stopped, "stopped\n");
    }

    #[tokio::test(start_paused = true)]
    async fn close_kills_a_command_that_ignores_sigterm_once_the_grace_is_up() {
        let directory = tempfile::tempdir().unwrap();

        let pid = abandon_and_close(Supervisor::default(), STUBBORN, directory.path()).await;

        assert!(!is_alive(pid));
    }

    #[tokio::test(start_paused = true)]
    async fn close_counts_the_grace_from_the_first_sigterm() {
        let directory = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::default();
        let (mut supervised, _pid) = ready(&supervisor, STUBBORN, directory.path()).await;

        supervised.terminate();
        tokio::time::sleep(Duration::from_secs(2)).await;
        drop(supervised);
        let closing = Instant::now();
        Box::new(supervisor).close().await;

        let waited = closing.elapsed();
        assert!(waited >= Duration::from_secs(1), "{waited:?}");
        assert!(waited < GRACE, "{waited:?}");
    }
}
