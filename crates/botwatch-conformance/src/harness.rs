//! The fixture every test runs in: the binary under test, and a scratch directory for its
//! config, its state file and what it watches.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use tempfile::TempDir;

use crate::config;
use crate::process::Finished;
use crate::process::Running;

/// The variable naming the binary under test.
const BINARY: &str = "BOTWATCH_BIN";

/// The config a test's runs read, in its scratch directory.
pub const CONFIG: &str = "watch.yaml";

/// The state file a test's runs keep, in its scratch directory.
pub const STATE: &str = "state.yaml";

/// The binary that `BOTWATCH_BIN` names, a relative path being taken from the workspace's
/// root, where `cargo test` runs, or `None` when it's unset.
fn binary() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");

    std::env::var_os(BINARY).map(|binary| root.join(binary))
}

/// Writes `contents` to `path` through a temporary file and a rename, so that a run reading
/// it never sees it half-written.
fn replace(path: &Path, contents: &str) {
    let temporary = path.with_extension("tmp");

    std::fs::write(&temporary, contents).expect("writing a file");
    std::fs::rename(&temporary, path).expect("renaming a file into place");
}

/// The binary under test, and a scratch directory that's removed when the test ends.
pub struct Harness {
    binary: PathBuf,
    root: PathBuf,

    /// The environment variables set for every run, over the test's own.
    environment: RefCell<BTreeMap<String, String>>,

    _scratch: TempDir,
}

impl Harness {
    fn new(binary: PathBuf) -> Self {
        let scratch = tempfile::tempdir().expect("creating a scratch directory");

        // `add` makes a relative path absolute from the working directory, which the OS
        // reports with its symlinks resolved, as a temporary directory's often has.
        let root = std::fs::canonicalize(scratch.path()).expect("resolving the scratch path");

        Self {
            binary,
            root,
            environment: RefCell::default(),
            _scratch: scratch,
        }
    }

    /// Runs `body` on the binary under test in a fresh scratch directory. Each test that
    /// calls it is ignored unless asked for, as it needs `BOTWATCH_BIN`.
    pub fn test(body: impl FnOnce(&Self)) {
        let binary = binary().expect("BOTWATCH_BIN names the botwatch binary to test");

        body(&Self::new(binary));
    }

    /// The binary under test.
    pub fn binary(&self) -> &Path {
        &self.binary
    }

    /// The scratch directory, where the binary runs.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Sets the environment variable `name` to `value` for every run from now on, such as
    /// a token, or an API's base URL that points the binary at a fake.
    pub fn set_env(&self, name: &str, value: &str) {
        self.environment
            .borrow_mut()
            .insert(name.to_owned(), value.to_owned());
    }

    /// The path of `name` in the scratch directory.
    pub fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// The key of a file source on `name` in the scratch directory.
    pub fn file_key(&self, name: &str) -> String {
        format!("file:{}", self.path(name).display())
    }

    /// Writes `contents` to `name` in the scratch directory, returning its path.
    pub fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.path(name);

        std::fs::write(&path, contents).expect("writing a scratch file");

        path
    }

    /// Appends `contents` to `name` in the scratch directory, as a writer would.
    pub fn append(&self, name: &str, contents: &str) {
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.path(name))
            .expect("opening a scratch file");

        file.write_all(contents.as_bytes())
            .expect("appending to a scratch file");
    }

    /// Writes `config` as the config, as JSON, which is YAML.
    pub fn configure(&self, config: &serde_json::Value) {
        replace(&self.path(CONFIG), &config.to_string());
    }

    /// `name` in the scratch directory, parsed as YAML.
    pub fn yaml(&self, name: &str) -> serde_json::Value {
        let text = std::fs::read_to_string(self.path(name)).expect("reading a scratch file");

        serde_norway::from_str(&text).expect("parsing a scratch file as YAML")
    }

    /// The state file, parsed.
    pub fn state(&self) -> serde_json::Value {
        self.yaml(STATE)
    }

    /// The entries of the state file's buffer, none while it has none.
    pub fn buffer(&self) -> Vec<serde_json::Value> {
        self.state()["buffer"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// The state the state file holds for the source with `key`, or null while there's no
    /// state file, or none for it.
    pub fn source_state(&self, key: &str) -> serde_json::Value {
        let text = std::fs::read_to_string(self.path(STATE)).unwrap_or_default();
        let state: serde_json::Value = serde_norway::from_str(&text).unwrap_or_default();

        state["sources"][key].clone()
    }

    /// Whether the state file holds a state for the source with `key`, as it does once the
    /// source's starting checkpoint is saved.
    pub fn has_state_for(&self, key: &str) -> bool {
        !self.source_state(key).is_null()
    }

    /// Replaces the state file with `state`, written as JSON, which is YAML.
    pub fn replace_state(&self, state: &serde_json::Value) {
        replace(&self.path(STATE), &state.to_string());
    }

    /// A command running the binary with `arguments` in the scratch directory.
    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(&self.binary);
        command
            .args(arguments)
            .current_dir(&self.root)
            .envs(self.environment.borrow().iter());
        command
    }

    /// Starts the binary with `arguments`.
    pub fn start(&self, arguments: &[&str]) -> Running {
        Running::start(self.command(arguments))
    }

    /// Runs the binary with `arguments` to its end.
    pub fn run(&self, arguments: &[&str]) -> Finished {
        self.start(arguments).wait()
    }

    /// The arguments of a run on the config and the state file, with `extra` ones.
    fn watching<'a>(extra: &[&'a str]) -> Vec<&'a str> {
        [&["run", "--config", CONFIG, "--state", STATE], extra].concat()
    }

    /// Starts a run on the config and the state file, with `extra` arguments.
    pub fn start_watch(&self, extra: &[&str]) -> Running {
        self.start(&Self::watching(extra))
    }

    /// Runs a run on the config and the state file to its end, with its stdout closed.
    pub fn watch_with_stdout_closed(&self) -> Finished {
        Running::start_with_stdout_closed(self.command(&Self::watching(&[]))).wait()
    }

    /// Runs a run on the config and the state file, with `extra` arguments, to its end.
    pub fn watch(&self, extra: &[&str]) -> Finished {
        self.start_watch(extra).wait()
    }

    /// Starts a wait on the config and the state file, with `extra` arguments.
    pub fn start_wait(&self, extra: &[&str]) -> Running {
        self.start(&[&["wait", "--config", CONFIG, "--state", STATE], extra].concat())
    }

    /// Runs a wait on the config and the state file, with `extra` arguments, to its end.
    pub fn wait(&self, extra: &[&str]) -> Finished {
        self.start_wait(extra).wait()
    }

    /// What the lock's sidecar says, which is nothing while nobody holds the lock.
    pub fn sidecar(&self) -> String {
        std::fs::read_to_string(self.path(&format!("{STATE}.lock"))).unwrap_or_default()
    }

    /// Configures `source` alone, waiting up to `quiet_timeout` for it, and runs it on the
    /// state file to its end, expecting it to end normally.
    pub fn watch_alone(&self, source: &serde_json::Value, quiet_timeout: &str) -> Finished {
        self.configure(&config::watching(
            std::slice::from_ref(source),
            quiet_timeout,
        ));

        let finished = self.watch(&[]);

        finished.assert_code(0);

        finished
    }
}
