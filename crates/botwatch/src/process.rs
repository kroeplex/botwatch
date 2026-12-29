//! Other processes on this machine: which of a wait's ancestors is the agent it's for, its
//! **owner**, and whether that's still there. A shell says nothing of whose command it runs, so
//! it's the nearest ancestor that isn't one, nor a program that only runs another, such as
//! `timeout`. If that's what runs people's shells and services, such as a terminal, no agent was
//! found, and it takes `--owner` to name one.

use std::fmt;
use std::io;

use serde::Deserialize;
use serde::Serialize;

/// Shells, which agents run commands through.
const SHELLS: [&str; 20] = [
    "ash",
    "bash",
    "busybox",
    "csh",
    "dash",
    "elvish",
    "fish",
    "ksh",
    "ksh93",
    "mksh",
    "nu",
    "osh",
    "pwsh",
    "rbash",
    "rksh",
    "sh",
    "tcsh",
    "yash",
    "zsh",
    "zsh-static",
];

/// Programs that run a command and stay until it ends, each time anew.
const WRAPPERS: [&str; 30] = [
    "bwrap",
    "caffeinate",
    "chroot",
    "coreutils",
    "doas",
    "env",
    "firejail",
    "flock",
    "gmake",
    "gtime",
    "gtimeout",
    "ionice",
    "just",
    "make",
    "nice",
    "nohup",
    "nsenter",
    "runuser",
    "script",
    "setsid",
    "stdbuf",
    "su",
    "sudo",
    "systemd-inhibit",
    "time",
    "timeout",
    "unshare",
    "uv",
    "uvx",
    "xargs",
];

/// What runs people's shells, and services: the system's first process, what keeps a container
/// up, service managers, remote logins and terminals. They outlive many a loop that waits, so
/// taking one for the agent would have a new loop acknowledge what the one before it was given.
const HOSTS: [&str; 34] = [
    "Alacritty",
    "SCREEN",
    "Terminal",
    "WezTerm",
    "alacritty",
    "atd",
    "catatonit",
    "cron",
    "crond",
    "docker-init",
    "dumb-init",
    "foot",
    "ghostty",
    "iTerm2",
    "init",
    "kitty",
    "konsole",
    "launchd",
    "login",
    "mosh-server",
    "pause",
    "runit",
    "runsv",
    "s6-supervise",
    "s6-svscan",
    "screen",
    "sleep",
    "sshd",
    "supervisord",
    "systemd",
    "tail",
    "tini",
    "xterm",
    "zellij",
];

/// How the names start of those whose names go on with a version, a role or a title.
const HOST_PREFIXES: [&str; 5] = ["gnome-terminal", "iTermServer", "sshd-", "tmux", "wezterm-"];

/// The most ancestors looked at.
const MAX_ANCESTORS: usize = 64;

/// A process, told from a later one with its PID by when it started.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Process {
    pub pid: i32,

    /// When it started, as the system has it. It's only for comparing.
    pub started: String,

    /// What it was called, for people. It changes as the process runs another program.
    pub name: String,
}

impl fmt::Display for Process {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} (process {})", self.name, self.pid)
    }
}

/// What the system says of a running process.
#[derive(Clone, Debug)]
struct Entry {
    process: Process,
    parent: i32,

    /// What else it's called: on Linux, a script's `name` is its own, and this is its shell's.
    alias: Option<String>,
}

impl Entry {
    /// Whether one of its names passes `is_one`.
    fn is_called(&self, is_one: impl Fn(&str) -> bool) -> bool {
        is_one(&self.process.name) || self.alias.as_deref().is_some_and(is_one)
    }

    /// Whether it only runs commands for whoever started it.
    fn is_between(&self) -> bool {
        self.is_called(|name| SHELLS.contains(&name) || WRAPPERS.contains(&name))
    }

    fn is_host(&self) -> bool {
        self.is_called(|name| {
            HOSTS.contains(&name) || HOST_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
        })
    }
}

/// Apple's `struct kinfo_proc`, of which `libc` has no definition: its size, and where the
/// fields read here are. It's part of the kernel's interface, the same on every 64-bit Mac.
#[cfg(target_vendor = "apple")]
mod kinfo {
    use std::ops::Range;

    pub const SIZE: usize = 648;

    /// `kp_proc.p_starttime`: seconds, and then microseconds.
    pub const SECONDS: Range<usize> = 0..8;
    pub const MICROSECONDS: Range<usize> = 8..12;

    /// `kp_proc.p_stat`, a byte.
    pub const STATUS: usize = 36;

    /// `kp_proc.p_comm`, ending in a NUL.
    pub const NAME: Range<usize> = 243..260;

    /// `kp_eproc.e_ppid`.
    pub const PARENT: Range<usize> = 560..564;
}

/// What the kernel's `kinfo_proc` in `bytes` says of the process `pid`, or `None` for a zombie.
#[cfg(target_vendor = "apple")]
fn parse(pid: i32, bytes: &[u8; kinfo::SIZE]) -> Option<Entry> {
    let int = |range: std::ops::Range<usize>| {
        let field: Option<[u8; 4]> = bytes[range].try_into().ok();

        field.map(i32::from_ne_bytes)
    };

    let seconds: [u8; 8] = bytes[kinfo::SECONDS].try_into().ok()?;
    let seconds = i64::from_ne_bytes(seconds);
    let microseconds = int(kinfo::MICROSECONDS)?;

    let name = bytes[kinfo::NAME].split(|byte| *byte == 0).next()?;

    let entry = Entry {
        process: Process {
            pid,
            started: format!("{seconds}.{microseconds:06}"),
            name: String::from_utf8_lossy(name).into_owned(),
        },
        parent: int(kinfo::PARENT)?,
        alias: None,
    };

    (u32::from(bytes[kinfo::STATUS]) != libc::SZOMB).then_some(entry)
}

/// What the system says of the process `pid`, or `None` if there's none that's running. It asks
/// `sysctl`, as `ps` does, which tells of other users' processes too, and from a sandbox.
#[cfg(target_vendor = "apple")]
fn read(pid: i32) -> io::Result<Option<Entry>> {
    let mut bytes = [0u8; kinfo::SIZE];
    let mut size = bytes.len();
    let mut query = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];

    // SAFETY: the query and the buffer are valid for the lengths passed with them, and nothing
    // is set.
    let status = unsafe {
        libc::sysctl(
            query.as_mut_ptr(),
            query.len() as libc::c_uint,
            bytes.as_mut_ptr().cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };

    if status == -1 {
        return Err(io::Error::last_os_error());
    }

    // It succeeds, writing nothing, if there's no such process.
    Ok((size == bytes.len()).then(|| parse(pid, &bytes)).flatten())
}

/// What `stat`, a process's `/proc/PID/stat`, says of it, with `boot` naming the machine's
/// current boot, since the time in it counts from that, and `cmdline` its command line. `None`
/// for a zombie, or text that isn't a process's.
#[cfg(any(test, not(target_vendor = "apple")))]
fn parse_stat(stat: &str, cmdline: &str, boot: &str) -> Option<Entry> {
    // The name is in parentheses, and may have some of its own, or spaces.
    let (pid, rest) = stat.split_once(" (")?;
    let (name, rest) = rest.rsplit_once(") ")?;
    let fields: Vec<&str> = rest.split_whitespace().collect();

    let [state, parent] = [*fields.first()?, *fields.get(1)?];
    let ticks = fields.get(19)?;

    // A login shell's starts with a dash.
    let program = cmdline.split('\0').next().unwrap_or_default();
    let alias = program.rsplit('/').next()?.trim_start_matches('-');

    let entry = Entry {
        process: Process {
            pid: pid.parse().ok()?,
            started: format!("{ticks}@{boot}"),
            name: name.to_owned(),
        },
        parent: parent.parse().ok()?,
        alias: Some(alias.to_owned()),
    };

    (!matches!(state, "Z" | "X")).then_some(entry)
}

/// The text of the file of the process `pid` at `path`, or `None` once it's gone.
#[cfg(not(target_vendor = "apple"))]
fn read_proc(path: &str) -> io::Result<Option<String>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// What the system says of the process `pid`, or `None` if there's none that's running.
#[cfg(not(target_vendor = "apple"))]
fn read(pid: i32) -> io::Result<Option<Entry>> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let stat = read_proc(&format!("/proc/{pid}/stat"))?;
    let cmdline = read_proc(&format!("/proc/{pid}/cmdline"))?.unwrap_or_default();

    Ok(stat.and_then(|stat| parse_stat(&stat, &cmdline, boot.trim())))
}

impl Process {
    /// The running process `pid`, or `None` if there's none.
    pub fn find(pid: i32) -> io::Result<Option<Self>> {
        Ok(read(pid)?.map(|entry| entry.process))
    }

    /// This process.
    pub fn current() -> io::Result<Self> {
        let pid = i32::try_from(std::process::id()).map_err(io::Error::other)?;

        Self::find(pid)?.ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    /// Whether it's the same process as `other`, whatever either was called.
    pub fn is(&self, other: &Self) -> bool {
        (self.pid, &self.started) == (other.pid, &other.started)
    }

    /// Whether it has ended, as far as the system says.
    pub fn is_gone(&self) -> bool {
        Self::find(self.pid).is_ok_and(|found| !found.is_some_and(|found| found.is(self)))
    }
}

/// The agent among the process `parent` and its ancestors, each as `read` has it: the nearest
/// that isn't between an agent and its command, unless that's a host.
fn nearest_agent(parent: i32, read: impl Fn(i32) -> Option<Entry>) -> Option<Process> {
    let read = |pid: i32| (pid > 0).then(|| read(pid)).flatten();

    std::iter::successors(read(parent), |entry| read(entry.parent))
        .take(MAX_ANCESTORS)
        .find(|entry| !entry.is_between())
        .filter(|entry| !entry.is_host())
        .map(|entry| entry.process)
}

/// The agent that this process was started for, if one is found among its ancestors.
pub fn find_agent() -> Option<Process> {
    let parent = i32::try_from(std::os::unix::process::parent_id()).ok()?;

    nearest_agent(parent, |pid| read(pid).ok().flatten())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeMap;
    use std::process::Command;

    /// The agent found from the process 100, whose ancestors are `names`, nearest first, each
    /// on Linux maybe with its shell's name too, as `wait.sh/bash`. Each one's PID is one lower,
    /// but for the last one's, which is 1.
    fn find(names: &[&str]) -> Option<String> {
        let last = names.len() - 1;

        let entries: BTreeMap<i32, Entry> = (0..)
            .zip(names)
            .map(|(i, names)| {
                let pid = |i: usize| if i == last { 1 } else { 100 - i as i32 };
                let (name, alias) = match names.split_once('/') {
                    Some((name, alias)) => (name, Some(alias.to_owned())),
                    None => (*names, None),
                };

                let entry = Entry {
                    process: Process {
                        pid: pid(i),
                        started: "1785600000.000200".to_owned(),
                        name: name.to_owned(),
                    },
                    parent: if i == last { 0 } else { pid(i + 1) },
                    alias,
                };

                (pid(i), entry)
            })
            .collect();

        let first = if last == 0 { 1 } else { 100 };

        nearest_agent(first, |pid| entries.get(&pid).cloned()).map(|process| process.name)
    }

    #[test]
    fn nearest_agent_skips_shells_and_what_only_runs_a_command() {
        let chains: [&[&str]; 6] = [
            &["claude", "zsh", "login", "Terminal", "launchd"],
            &["bash", "zsh", "claude", "disclaimer", "launchd"],
            &["gtimeout", "bash", "claude", "launchd"],
            &["sudo", "sh", "claude", "launchd"],
            &["uv", "make", "sh", "claude", "launchd"],
            &["wait.sh/bash", "bash", "claude", "systemd"],
        ];

        for chain in chains {
            assert_eq!(find(chain).as_deref(), Some("claude"), "{chain:?}");
        }
    }

    #[test]
    fn nearest_agent_takes_the_process_that_keeps_a_container_up_if_its_an_agent() {
        assert_eq!(find(&["sh", "node"]).as_deref(), Some("node"));
        assert_eq!(find(&["python3"]).as_deref(), Some("python3"));
    }

    #[test]
    fn nearest_agent_finds_none_below_what_runs_shells_and_services() {
        let chains: [&[&str]; 9] = [
            &["launchd"],
            &["loop.sh/bash", "systemd"],
            &["zsh", "login", "Terminal", "launchd"],
            &["zsh", "tmux: server", "systemd"],
            &["zsh", "iTermServer-3.5.", "iTerm2", "launchd"],
            &["bash", "sshd-session", "sshd", "systemd"],
            &["sh", "cron", "systemd"],
            &["sh", "sleep"],
            &["bash", "sh"],
        ];

        for chain in chains {
            assert_eq!(find(chain), None, "{chain:?}");
        }
    }

    #[test]
    fn nearest_agent_stops_where_an_ancestor_cannot_be_read() {
        assert_eq!(nearest_agent(100, |_pid| None), None);
        assert_eq!(nearest_agent(0, |_pid| None), None);
    }

    #[test]
    fn find_tells_a_running_process_from_one_that_has_ended() {
        let mut child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let pid = i32::try_from(child.id()).unwrap();

        let running = Process::find(pid).unwrap().unwrap();
        let was_gone = running.is_gone();
        child.kill().unwrap();

        // Until it's reaped, it's a zombie.
        while !running.is_gone() {
            std::thread::yield_now();
        }

        child.wait().unwrap();

        assert!(!was_gone);
        assert_eq!(running.name, "sleep");
        assert!(running.is_gone());
        assert_eq!(Process::find(pid).unwrap(), None);
    }

    #[test]
    fn is_tells_a_process_from_a_later_one_with_its_pid() {
        let agent = Process::current().unwrap();
        let renamed = Process {
            name: "claude".to_owned(),
            ..agent.clone()
        };
        let earlier = Process {
            started: "1785600000.000200".to_owned(),
            ..agent.clone()
        };

        assert!(agent.is(&renamed));
        assert!(!agent.is(&earlier));
        assert!(!agent.is_gone());
        assert!(earlier.is_gone());
    }

    #[test]
    fn read_finds_the_parent_that_the_system_says() {
        let entry = read(i32::try_from(std::process::id()).unwrap())
            .unwrap()
            .unwrap();

        assert_eq!(
            u32::try_from(entry.parent).unwrap(),
            std::os::unix::process::parent_id()
        );
        assert!(read(entry.parent).unwrap().is_some());
    }

    const BOOT: &str = "5c1f3a52-8f0d-4c39-9c7e-0f2b6f3d9a11";

    /// A process's `/proc/PID/stat`, of one called `name` in the state `state`.
    fn stat(name: &str, state: &str) -> String {
        format!(
            "812 ({name}) {state} 700 812 812 0 -1 4194304 2103 0 0 0 11 4 0 0 20 0 9 0 481516 \
             1073741824 5120 18446744073709551615 1 1 0 0 0 0 0 4096 2 0 0 0 17 3 0 0 0 0 0\n"
        )
    }

    #[test]
    fn parse_stat_reads_a_process_whatever_its_name_holds() {
        let named = parse_stat(&stat("tmux: (server) 1", "S"), "tmux\0new\0", BOOT).unwrap();
        let script = parse_stat(&stat("wait.sh", "S"), "/bin/bash\0./wait.sh\0", BOOT).unwrap();
        let login = parse_stat(&stat("bash", "S"), "-bash\0", BOOT).unwrap();

        assert_eq!(named.process.name, "tmux: (server) 1");
        assert_eq!(named.process.pid, 812);
        assert_eq!(named.process.started, format!("481516@{BOOT}"));
        assert_eq!(named.parent, 700);
        assert!(named.is_host());
        assert!(script.is_between());
        assert_eq!(login.alias.as_deref(), Some("bash"));
    }

    #[test]
    fn parse_stat_takes_a_zombie_for_gone() {
        assert!(parse_stat(&stat("claude", "Z"), "", BOOT).is_none());
        assert!(parse_stat("", "", BOOT).is_none());
    }
}
