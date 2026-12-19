//! Local files: the atomic write a config and a state file are saved with, the lock on a
//! config's directory, and random text for temporary names and fresh ids.

use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Read;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;

/// The permissions a new file gets, before the umask.
const NEW_FILE_MODE: u32 = 0o644;

/// `count` random bytes, from the system's source of randomness.
pub fn random_bytes(count: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; count];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;

    Ok(bytes)
}

/// `bytes` as lowercase hex.
pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `count` random bytes as hex.
pub fn random_hex(count: usize) -> io::Result<String> {
    random_bytes(count).map(|bytes| to_hex(&bytes))
}

/// A fresh random id: a version 4 UUID, as 32 hex digits.
pub fn fresh_id() -> io::Result<String> {
    let mut bytes = random_bytes(16)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    Ok(to_hex(&bytes))
}

/// `path` with a symlink followed to its target, so that a write goes through it. A path
/// that doesn't exist yet is kept as it is.
fn resolve_target(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Writes `text` to a new temporary file in `directory`, synced, with `mode`, and returns its
/// path.
fn write_temporary(directory: &Path, name: &str, text: &str, mode: u32) -> io::Result<PathBuf> {
    let temporary = directory.join(format!(".{name}.{}", random_hex(4)?));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temporary)?;

    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());

    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);

        return Err(error);
    }

    Ok(temporary)
}

/// Writes `text` to a temporary file beside `path`, then renames it over `path`, so a reader
/// sees the old file or the new one, never a torn one. Both the file and the rename are
/// synced to disk, the rename by syncing the directory. An existing file's permissions carry
/// over, and a symlink is written through, to its target.
pub fn write_atomically(path: &Path, text: &str) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let target = std::path::absolute(resolve_target(path))?;
    let directory = target.parent().unwrap_or(Path::new("/"));
    let name = target
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());

    let mode = std::fs::metadata(&target)
        .map(|metadata| metadata.permissions().mode())
        .unwrap_or(NEW_FILE_MODE);

    let temporary = write_temporary(directory, &name, text, mode)?;

    // An existing file's mode is set again, since the umask may have narrowed it.
    let renamed = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(mode))
        .and_then(|()| std::fs::rename(&temporary, &target));

    if let Err(error) = renamed {
        let _ = std::fs::remove_file(&temporary);

        return Err(error);
    }

    File::open(directory)?.sync_all()
}

/// Holds an exclusive lock on `path`'s directory, which leaves no file behind, until the
/// returned file is dropped, so that concurrent edits of a config don't lose each other's
/// changes.
pub fn lock_directory(path: &Path) -> io::Result<File> {
    let absolute = std::path::absolute(path)?;
    let directory = absolute.parent().unwrap_or(Path::new("/"));

    let file = File::open(directory)?;
    file.lock()?;

    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomically_replaces_the_file_and_leaves_no_temporary() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");
        std::fs::write(&path, "old\n").unwrap();

        write_atomically(&path, "new\n").unwrap();

        let names: Vec<_> = std::fs::read_dir(directory.path()).unwrap().collect();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn write_atomically_writes_through_a_symlink() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("real.yaml");
        let link = directory.path().join("link.yaml");
        std::fs::write(&target, "old\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        write_atomically(&link, "new\n").unwrap();

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new\n");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn write_atomically_takes_a_relative_path() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");
        let relative = pathdiff(&path);

        write_atomically(&relative, "new\n").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
    }

    /// `path` relative to the current directory, through `..` as far as needed.
    fn pathdiff(path: &Path) -> PathBuf {
        let current = std::env::current_dir().unwrap();
        let depth = current.components().count() - 1;
        let up: PathBuf = std::iter::repeat_n("..", depth).collect();

        up.join(path.strip_prefix("/").unwrap())
    }

    #[test]
    fn fresh_id_is_32_hex_digits() {
        let id = fresh_id().unwrap();

        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|digit| digit.is_ascii_hexdigit()));
    }
}
