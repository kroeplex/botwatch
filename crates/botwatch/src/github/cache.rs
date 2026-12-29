//! What each GitHub source last read, kept in a file beside the state file, so that a run's
//! first poll asks only for what has changed, as every later one does. The file can be lost
//! at any time: that costs one full read of each pull request.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::files;

/// The file's name, after the state file's own.
const SUFFIX: &str = ".github.json";

/// The version stamped on the file. Another version may read other fields of a page, so it
/// takes nothing from this one's file.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The file's permissions, as it holds what's said on private pull requests.
const MODE: u32 = 0o600;

/// A response as last read: an object, or one page of a list.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Page {
    /// What to ask again with. It holds only for the token it was got with.
    pub etag: String,

    /// What the client took from it: the fields it reads, of every item.
    pub content: Value,
}

/// A source's pages, by URL.
type Pages = BTreeMap<String, Page>;

/// What the file holds.
#[derive(Debug, Default, Deserialize, Serialize)]
struct Contents {
    version: String,

    /// Each source's pages, by its key.
    sources: BTreeMap<String, Pages>,
}

/// The version a file is stamped with, whatever else it holds.
#[derive(Deserialize)]
struct Stamp {
    version: String,
}

/// Reads the contents of the file at `path`: none if there's no file, or if another version
/// wrote it.
fn read(path: &Path) -> io::Result<Contents> {
    let text = match std::fs::read(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Contents::default()),
        text => text?,
    };

    let stamp: Stamp = serde_json::from_slice(&text)?;

    let contents = if stamp.version == VERSION {
        serde_json::from_slice(&text)?
    } else {
        Contents::default()
    };

    Ok(contents)
}

/// Writes `contents` over the file at `path`, through a temporary file whose name is fixed,
/// so that a run that ends partway leaves nothing that the next doesn't overwrite. It isn't
/// synced: a power cut can leave the file cut short, which costs what losing it does.
fn write(path: &Path, contents: &Contents) -> io::Result<()> {
    let temporary = files::suffixed(path, ".tmp");
    let text = serde_json::to_vec(contents)?;

    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(MODE)
        .open(&temporary)?;

    file.write_all(&text)?;

    std::fs::rename(&temporary, path)
}

/// Deletes the cache file of the state file at `state`, if there's one, for a run that watches
/// no pull request.
pub fn discard(state: &Path) {
    let path = files::suffixed(state, SUFFIX);

    match std::fs::remove_file(&path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            tracing::warn!("{}: {error}", path.display());
        }
        _ => {}
    }
}

/// The cache file of a run, which every GitHub source of the run shares. The run holds its
/// state file's lock, so no other run writes it. Failing to read or write it is a warning,
/// and nothing more.
pub struct CacheFile {
    path: PathBuf,
    contents: Mutex<Contents>,

    /// Whether a write has failed, which is said once.
    has_failed: AtomicBool,
}

impl CacheFile {
    /// The cache file of the state file at `state`, as the last run left it, without the
    /// sources that aren't among `keys`, which it's rid of at once.
    pub fn beside(state: &Path, keys: &BTreeSet<String>) -> Self {
        let path = files::suffixed(state, SUFFIX);

        let mut contents = read(&path).unwrap_or_else(|error| {
            tracing::warn!(
                "{}: {error}; reading each pull request in full",
                path.display()
            );

            Contents::default()
        });

        let held = contents.sources.len();

        contents.version = VERSION.to_owned();
        contents.sources.retain(|key, _pages| keys.contains(key));

        let file = Self {
            path,
            contents: Mutex::new(Contents::default()),
            has_failed: AtomicBool::new(false),
        };

        if contents.sources.len() < held {
            file.write(&contents);
        }

        Self {
            contents: Mutex::new(contents),
            ..file
        }
    }

    /// Writes `contents` over the file. Failing to is a warning, once.
    fn write(&self, contents: &Contents) {
        if let Err(error) = write(&self.path, contents)
            && !self.has_failed.swap(true, Ordering::Relaxed)
        {
            tracing::warn!(
                "{}: {error}; the next run reads each pull request in full",
                self.path.display()
            );
        }
    }

    fn pages(&self, source: &str) -> Pages {
        let contents = self.contents.lock().unwrap_or_else(PoisonError::into_inner);

        contents.sources.get(source).cloned().unwrap_or_default()
    }

    /// Replaces the pages of `source`, and writes the file, one write at a time.
    fn save(&self, source: String, pages: Pages) {
        let mut contents = self.contents.lock().unwrap_or_else(PoisonError::into_inner);

        contents.sources.insert(source, pages);

        self.write(&contents);
    }
}

/// The pages a source has read.
#[derive(Default)]
struct Read {
    /// Those its last successful poll used.
    last: Pages,

    /// Those used since.
    current: Pages,
}

/// One source's part of the cache: in the run's file, if there's one, and otherwise for as
/// long as the run lasts.
#[derive(Default)]
pub struct Cache {
    source: String,
    file: Option<Arc<CacheFile>>,
    read: Mutex<Read>,
}

impl Cache {
    /// The part of the source whose key is `source`, from what `file` holds of it.
    pub fn of(source: String, file: Option<Arc<CacheFile>>) -> Self {
        let last = file
            .as_ref()
            .map(|file| file.pages(&source))
            .unwrap_or_default();

        let read = Read {
            last,
            current: Pages::new(),
        };

        Self {
            source,
            file,
            read: Mutex::new(read),
        }
    }

    /// The page at `url`, as last read.
    pub fn find(&self, url: &str) -> Option<Page> {
        let read = self.read.lock().unwrap_or_else(PoisonError::into_inner);

        read.current
            .get(url)
            .or_else(|| read.last.get(url))
            .cloned()
    }

    /// Keeps `page` as what's at `url`, as a poll has just found.
    pub fn keep(&self, url: &str, page: Page) {
        let mut read = self.read.lock().unwrap_or_else(PoisonError::into_inner);

        read.current.insert(url.to_owned(), page);
    }

    /// Ends a poll that succeeded: only the pages used since the last such poll are kept, and
    /// they're saved if they aren't the same.
    pub async fn settle(&self) {
        let changed = {
            let mut read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
            let current = std::mem::take(&mut read.current);
            let has_changed = current != read.last;

            read.last = current;

            has_changed.then(|| read.last.clone())
        };

        if let (Some(file), Some(pages)) = (&self.file, changed) {
            let file = Arc::clone(file);
            let source = self.source.clone();

            // Its failures are warnings already, and a panic there costs one full read.
            let _ = tokio::task::spawn_blocking(move || file.save(source, pages)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::unix::fs::PermissionsExt;

    use serde_json::json;

    const SOURCE: &str = "github:octo-org/octo-repo#26";

    const URL: &str = "https://api.github.com/repos/octo-org/octo-repo/pulls/26/reviews";

    fn page(etag: &str) -> Page {
        Page {
            etag: etag.to_owned(),
            content: json!([{"id": 1}]),
        }
    }

    /// The source's part of the cache beside `state`, as a run that watches it alone opens it.
    fn open(state: &Path) -> Cache {
        let file = CacheFile::beside(state, &BTreeSet::from([SOURCE.to_owned()]));

        Cache::of(SOURCE.to_owned(), Some(Arc::new(file)))
    }

    /// Leaves `page(etag)` at `url` in the cache beside `state`, as a poll does.
    async fn leave(state: &Path, url: &str, etag: &str) {
        let cache = open(state);

        cache.keep(url, page(etag));
        cache.settle().await;
    }

    #[tokio::test]
    async fn settle_keeps_a_page_for_the_next_run_readable_by_its_user_alone() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state.yaml");

        leave(&state, URL, "\"a\"").await;

        let path = directory.path().join("state.yaml.github.json");
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(open(&state).find(URL), Some(page("\"a\"")));
        assert_eq!(mode & 0o777, MODE);
    }

    #[tokio::test]
    async fn settle_drops_what_the_poll_did_not_use() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state.yaml");
        leave(&state, "https://api.github.com/old", "\"a\"").await;

        leave(&state, URL, "\"b\"").await;

        let cache = open(&state);
        assert_eq!(cache.find("https://api.github.com/old"), None);
        assert_eq!(cache.find(URL), Some(page("\"b\"")));
    }

    #[tokio::test]
    async fn settle_writes_nothing_after_an_idle_poll() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state.yaml");
        leave(&state, URL, "\"a\"").await;
        let path = files::suffixed(&state, SUFFIX);
        let cache = open(&state);
        std::fs::remove_file(&path).unwrap();

        cache.keep(URL, cache.find(URL).unwrap());
        cache.settle().await;

        assert!(!path.exists());
    }

    #[tokio::test]
    async fn settle_survives_a_file_it_cannot_write() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("missing").join("state.yaml");
        let cache = open(&state);

        cache.keep(URL, page("\"a\""));
        cache.settle().await;

        assert_eq!(cache.find(URL), Some(page("\"a\"")));
    }

    #[tokio::test]
    async fn beside_takes_nothing_from_a_file_cut_short_or_of_another_version() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state.yaml");
        let path = files::suffixed(&state, SUFFIX);
        leave(&state, URL, "\"a\"").await;
        let whole = std::fs::read_to_string(&path).unwrap();
        let older = whole.replace(VERSION, "0.0.1");

        for text in ["", &whole[..whole.len() / 2], "[]", older.as_str()] {
            std::fs::write(&path, text).unwrap();

            assert_eq!(open(&state).find(URL), None, "{text:?}");
        }
    }

    #[tokio::test]
    async fn beside_rids_the_file_of_a_source_no_longer_watched() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state.yaml");
        leave(&state, URL, "\"a\"").await;

        CacheFile::beside(
            &state,
            &BTreeSet::from(["github:octo-org/octo-repo#27".to_owned()]),
        );

        let text = std::fs::read_to_string(files::suffixed(&state, SUFFIX)).unwrap();
        assert!(!text.contains("octo-repo"), "{text}");
        assert_eq!(open(&state).find(URL), None);
    }

    #[tokio::test]
    async fn discard_deletes_the_file_if_there_is_one() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state.yaml");
        leave(&state, URL, "\"a\"").await;

        discard(&state);
        discard(&state);

        assert!(!files::suffixed(&state, SUFFIX).exists());
    }
}
