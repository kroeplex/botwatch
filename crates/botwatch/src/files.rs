//! Local files: the atomic write a config and a state file are saved with, the files named
//! beside them, the lock on a config's directory, and random text for temporary names and
//! fresh ids.

use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Read;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;

/// The permissions a new config or state file gets, before the umask.
pub const NEW_FILE_MODE: u32 = 0o644;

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

/// `path` with `suffix` after its file name, such as `state.yaml.lock` beside `state.yaml`.
pub fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);

    path.with_file_name(name)
}

/// `path` with a symlink followed to its target, so that a write goes through it. A path
/// that doesn't exist yet is kept as it is.
fn resolve_target(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Syncs `file` with a barrier (`F_BARRIERFSYNC`): its data goes to the drive, and nothing
/// written after it reaches the disk before it. A signal's interruption is retried.
#[cfg(target_vendor = "apple")]
fn barrier(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    loop {
        // SAFETY: the descriptor is open for the duration of the call, and the command takes
        // no argument.
        let status = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) };

        let synced = if status == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        };

        match synced {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            synced => break synced,
        }
    }
}

/// Whether a barrier failed because the file system refused it, as one without barriers
/// does, rather than because its sync failed. Neither `ENOTSUP` nor `ENOTTY` has an
/// [`io::ErrorKind`] of its own, so this reads the raw error.
#[cfg(target_vendor = "apple")]
fn is_refused(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL)
    )
}

/// Syncs `file`, written to be renamed into place, as far as the rename needs: a barrier, so
/// that nothing written after it, the rename included, reaches the disk before it. The
/// directory's sync after the rename, an `F_FULLFSYNC`, flushes the drive's whole cache, so a
/// full sync here too would flush it twice. A file system that refuses a barrier gets the
/// full sync instead; a barrier that fails otherwise fails the save, since a sync retried
/// after a failed write can succeed without the data written.
#[cfg(target_vendor = "apple")]
fn sync_for_rename(file: &File) -> io::Result<()> {
    match barrier(file) {
        Err(error) if is_refused(&error) => file.sync_all(),
        synced => synced,
    }
}

/// Syncs `file`'s data, written to be renamed into place, as the rename needs: what makes
/// the rename durable, its directory's sync, doesn't sync the file.
#[cfg(not(target_vendor = "apple"))]
fn sync_for_rename(file: &File) -> io::Result<()> {
    file.sync_data()
}

/// Writes `text` to a new temporary file in `directory`, synced for its rename, with `mode`,
/// and returns its path.
fn write_temporary(directory: &Path, name: &str, text: &str, mode: u32) -> io::Result<PathBuf> {
    let temporary = directory.join(format!(".{name}.{}", random_hex(4)?));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temporary)?;

    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| sync_for_rename(&file));

    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);

        return Err(error);
    }

    Ok(temporary)
}

/// Writes `text` to a temporary file beside `path`, then renames it over `path`, so a reader
/// sees the old file or the new one, never a torn one. Once it returns, the new file is on
/// disk: the rename is made durable by syncing the directory, once, and the file is synced
/// before it only as far as that needs. An existing file's permissions carry over; a new
/// file is created with `new_mode`, as the umask narrows it. A symlink is written through, to
/// its target.
pub fn write_atomically(path: &Path, text: &str, new_mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let target = std::path::absolute(resolve_target(path))?;
    let directory = target.parent().unwrap_or(Path::new("/"));
    let name = target
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());

    let existing = std::fs::metadata(&target)
        .map(|metadata| metadata.permissions().mode())
        .ok();

    let temporary = write_temporary(directory, &name, text, existing.unwrap_or(new_mode))?;

    // An existing file's mode is set again, since the umask may have narrowed it.
    let restored = existing.map_or(Ok(()), |mode| {
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(mode))
    });
    let renamed = restored.and_then(|()| std::fs::rename(&temporary, &target));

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

        write_atomically(&path, "new\n", NEW_FILE_MODE).unwrap();

        let names: Vec<_> = std::fs::read_dir(directory.path()).unwrap().collect();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn write_atomically_keeps_an_existing_files_mode_and_gives_a_new_one_its_own() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let existing = directory.path().join("state.yaml");
        let new = directory.path().join("state.yaml.0x");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        std::fs::write(&existing, "old\n").unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o640)).unwrap();

        write_atomically(&existing, "new\n", 0o600).unwrap();
        write_atomically(&new, "new\n", 0o600).unwrap();

        assert_eq!(mode(&existing), 0o640);
        assert_eq!(mode(&new) & !0o600, 0);
    }

    #[test]
    fn suffixed_puts_the_suffix_after_the_file_name() {
        assert_eq!(
            suffixed(Path::new("/home/me/.botwatch/state.yaml"), ".lock"),
            Path::new("/home/me/.botwatch/state.yaml.lock")
        );
    }

    #[test]
    fn write_atomically_writes_through_a_symlink() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("real.yaml");
        let link = directory.path().join("link.yaml");
        std::fs::write(&target, "old\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        write_atomically(&link, "new\n", NEW_FILE_MODE).unwrap();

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

        write_atomically(&relative, "new\n", NEW_FILE_MODE).unwrap();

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

    #[cfg(target_vendor = "apple")]
    #[test]
    fn barrier_syncs_a_written_file() {
        let directory = tempfile::tempdir().unwrap();
        let mut file = File::create(directory.path().join("state.yaml")).unwrap();
        file.write_all(b"new\n").unwrap();

        barrier(&file).unwrap();
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn is_refused_takes_an_unsupported_barrier_but_not_a_failed_sync() {
        let refused = [libc::ENOTSUP, libc::EOPNOTSUPP, libc::ENOTTY, libc::EINVAL];
        let failed = [libc::EIO, libc::ENOSPC, libc::EBADF];

        assert!(
            refused
                .into_iter()
                .all(|errno| is_refused(&io::Error::from_raw_os_error(errno)))
        );
        assert!(
            !failed
                .into_iter()
                .any(|errno| is_refused(&io::Error::from_raw_os_error(errno)))
        );
    }
}
