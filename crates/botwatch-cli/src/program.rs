//! The program that a wait runs, and the one that an upgrade has put in its place, which is
//! tried out on the wait before that goes on as it.

use std::env;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use anyhow::ensure;
use botwatch::command::supervisor::Group;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::task::JoinHandle;

/// How long the disks that a program is looked for on may take to answer, and then how long a
/// new one may take to say that it can go on with a wait.
const ANSWERS_WITHIN: Duration = Duration::from_secs(10);

/// The most bytes read of what a new program says to each of stdout and stderr.
const MOST_SAID: u64 = 4096;

/// How what [`READY`] says starts in every version. On macOS, an empty file, for one, runs as a
/// shell script that succeeds, so it takes more than that to tell that a program is botwatch.
const NAME: &str = "botwatch ";

/// What a program says if it can go on with a wait.
pub const READY: &str = concat!("botwatch ", env!("CARGO_PKG_VERSION"));

/// What tells a file from another, and from itself before it was written again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Identity {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
}

impl Identity {
    fn of(path: &Path) -> io::Result<Self> {
        let metadata = path.metadata()?;

        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        })
    }

    /// The file that this process runs.
    fn running() -> io::Result<Self> {
        // On Linux, this leads to the file itself, even once another has taken its path.
        let itself = Path::new("/proc/self/exe");

        if cfg!(target_os = "linux") {
            Self::of(itself)
        } else {
            Self::of(&env::current_exe()?)
        }
    }
}

/// A program's file, as a look-up of its name finds it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Found {
    path: PathBuf,
    identity: Identity,
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// The program that `name` runs, looked for as a shell does: in `directories`, a `PATH`, unless
/// it's a path itself.
fn find(name: &OsStr, directories: &OsStr) -> Option<Found> {
    let path = if name.as_bytes().contains(&b'/') {
        Some(PathBuf::from(name))
    } else {
        env::split_paths(directories)
            // An empty one stands for the working directory.
            .map(|directory| Path::new(".").join(directory).join(name))
            .find(|path| is_executable(path))
    };

    path.and_then(|path| {
        let identity = Identity::of(&path).ok()?;

        Some(Found { path, identity })
    })
}

/// What `stream` says until it closes, or its first [`MOST_SAID`] bytes.
async fn read(stream: Option<impl AsyncRead + Unpin>) -> String {
    let mut said = Vec::new();

    if let Some(stream) = stream {
        // Whatever arrived before it failed will do.
        let _ = stream.take(MOST_SAID).read_to_end(&mut said).await;
    }

    String::from_utf8_lossy(&said).trim().to_owned()
}

/// Has the program at `path` check that it can go on with the wait that `arguments` start.
/// Returns what it says if so. Dropped, it kills the program.
async fn check(path: &Path, arguments: &[OsString]) -> anyhow::Result<String> {
    let mut child = tokio::process::Command::new(path)
        .args(arguments)
        .arg("--check")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()?;

    let _group = Group::of(&child);
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());

    let checking = async { tokio::join!(read(stdout), read(stderr), child.wait()) };

    let (said, error, status) = tokio::time::timeout(ANSWERS_WITHIN, checking)
        .await
        .with_context(|| format!("no answer after {}s", ANSWERS_WITHIN.as_secs()))?;

    let status = status?;

    ensure!(status.success() || error.is_empty(), "{error}");
    ensure!(status.success(), "{status}");
    ensure!(said.starts_with(NAME), "it doesn't say that it's botwatch");

    Ok(said)
}

/// The program that a wait runs, by the name that it was started by.
#[derive(Debug)]
pub struct Program {
    name: OsString,
    running: Identity,

    /// The look-up under way, if one is, which a disk can have hang.
    looking: Option<JoinHandle<Option<Found>>>,

    /// The last one that couldn't go on with the wait, which stderr has been told of.
    refused: Option<Identity>,
}

impl Program {
    /// This process's program, unless a look-up of its name finds another file, or none. A
    /// process can be started by any name, and that of another program is no upgrade.
    pub fn current() -> Option<Self> {
        let name = env::args_os().next()?;
        let running = Identity::running().ok()?;
        let found = find(&name, &env::var_os("PATH").unwrap_or_default())?;

        (found.identity == running).then_some(Self {
            name,
            running,
            looking: None,
            refused: None,
        })
    }

    /// What its name finds now, looked up off the event loop, one look-up at a time.
    async fn look(&mut self) -> Option<Found> {
        let looking = self.looking.get_or_insert_with(|| {
            let name = self.name.clone();
            let directories = env::var_os("PATH").unwrap_or_default();

            tokio::task::spawn_blocking(move || find(&name, &directories))
        });

        let found = tokio::time::timeout(ANSWERS_WITHIN, looking).await.ok()?;
        self.looking = None;

        found.ok().flatten()
    }

    /// Says on stderr that the wait doesn't go on as `found`, and `why`, once for each file.
    fn refuse(&mut self, found: &Found, why: &str) {
        if self.refused != Some(found.identity) {
            eprintln!(
                "botwatch: not moving to the new version at {}, which can't take over: {why}",
                found.path.display()
            );
        }

        self.refused = Some(found.identity);
    }

    /// The program that has taken this one's place, if there's one, and it can go on with the
    /// wait that `arguments` start.
    pub async fn find_successor(&mut self, arguments: &[OsString]) -> Option<Found> {
        let running = self.running;
        let found = self
            .look()
            .await
            .filter(|found| found.identity != running)?;

        match check(&found.path, arguments).await {
            Ok(said) => {
                tracing::info!("{} can take over: {said}", found.path.display());

                // It may have been replaced again meanwhile.
                self.look().await.filter(|again| *again == found)
            }
            Err(error) => {
                self.refuse(&found, &format!("{error:#}"));

                None
            }
        }
    }

    /// Has this process go on as `successor`, started by the same name with `arguments`. So it
    /// returns only if that fails.
    pub fn become_successor(&mut self, successor: &Found, arguments: &[OsString]) {
        let error = std::process::Command::new(&successor.path)
            .arg0(&self.name)
            .args(arguments)
            .exec();

        // SAFETY: ignoring a signal runs no code. It was ignored from the start, as Rust has
        // it, and `exec` has undone that for the new program.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };

        self.refuse(successor, &error.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes an executable file at `path` that holds `text`.
    fn write_program(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn find_takes_the_first_program_of_that_name_on_the_path() {
        let scratch = tempfile::tempdir().unwrap();
        let [first, second, third] = ["1", "2", "3"].map(|name| scratch.path().join(name));
        std::fs::create_dir_all(first.join("botwatch")).unwrap();
        write_program(&second.join("botwatch"), "second");
        write_program(&third.join("botwatch"), "third");
        std::fs::write(second.join("notes"), "not a program").unwrap();

        let directories = env::join_paths([&first, &second, &third]).unwrap();
        let find = |name: &OsStr| find(name, &directories).map(|found| found.path);
        let by_path = third.join("botwatch");

        assert_eq!(find("botwatch".as_ref()), Some(second.join("botwatch")));
        assert_eq!(find(by_path.as_os_str()), Some(by_path));
        assert_eq!(find("notes".as_ref()), None);
        assert_eq!(find("other".as_ref()), None);
    }

    #[test]
    fn a_file_is_another_once_its_written_again_or_replaced() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("botwatch");
        let link = scratch.path().join("link");
        write_program(&path, "one");
        std::os::unix::fs::symlink(&path, &link).unwrap();

        let first = Identity::of(&path).unwrap();
        let through_link = Identity::of(&link).unwrap();
        write_program(&path, "another");
        let rewritten = Identity::of(&link).unwrap();
        write_program(&scratch.path().join("new"), "another");
        std::fs::rename(scratch.path().join("new"), &path).unwrap();
        let replaced = Identity::of(&link).unwrap();

        assert_eq!(through_link, first);
        assert_ne!(rewritten, first);
        assert_ne!(replaced, rewritten);
    }

    /// Why a program that holds `text` can't take over, if it can't.
    async fn find_objection(text: &str) -> Option<String> {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("botwatch");
        write_program(&path, text);

        let checked = check(&path, &["wait".into()]).await;

        checked.err().map(|error| format!("{error:#}"))
    }

    #[tokio::test]
    async fn check_takes_a_program_only_if_it_says_that_its_botwatch() {
        let ready = "#!/bin/sh\n[ \"$*\" = 'wait --check' ] && echo botwatch 9.9.9\n";
        let refusing = "#!/bin/sh\necho botwatch 9.9.9\necho bad config >&2\nexit 2\n";
        let silent = "#!/bin/sh\nexit 2\n";
        let endless = "#!/bin/sh\nexec yes\n";

        assert_eq!(find_objection(ready).await, None);
        assert_eq!(find_objection(refusing).await.unwrap(), "bad config");
        assert_eq!(find_objection(silent).await.unwrap(), "exit status: 2");
        assert!(find_objection(endless).await.is_some());
        assert!(find_objection("").await.is_some());

        for other in ["#!/bin/sh\n", "#!/bin/sh\necho hello\n"] {
            let objection = find_objection(other).await.unwrap();

            assert_eq!(objection, "it doesn't say that it's botwatch", "{other:?}");
        }
    }
}
