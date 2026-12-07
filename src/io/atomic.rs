//! Atomic replacement of a file: write a temporary file next to it, flush
//! it to disk and rename it over the destination.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Numbers the temporary files of [`write_atomically`] within a process.
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// How many temporary names [`write_atomically`] tries before giving up
/// because each one is already taken.
const MAX_TEMP_ATTEMPTS: usize = 16;

/// Replace the file at `path` atomically with what `write` writes.
///
/// `write` is given a new temporary file next to `path`, named
/// `<path>.<tag>.tmp.<process id>.<sequence>` (or `<path>.tmp.<process
/// id>.<sequence>` if `tag` is empty), where the sequence number comes from
/// a counter shared by all calls in the process. The temporary file is
/// created exclusively (`create_new`): if a file already exists at the name
/// (such as a stray left by a crashed process whose id was reused), it is
/// left untouched and the next sequence number is tried, up to 16 names.
/// So no two calls ever share a temporary file, and no existing file is
/// truncated or removed. Once `write` returns, the temporary file is
/// flushed to disk (`sync_all`) and renamed over `path`. A reader of `path`
/// therefore sees either the old file or the new one, never a mix, and a
/// crash leaves at worst a stray temporary file. No lock is taken: if
/// several calls race, the last rename wins.
///
/// On Unix, if `path` already exists, its permission bits are copied to the
/// temporary file, so replacing a file does not change its mode. Ownership
/// is not copied. On other platforms the new file gets the default
/// permissions, and renaming over a read-only destination may fail (as on
/// Windows).
///
/// If `path` is a symbolic link, the rename replaces the link itself with a
/// regular file; the file it pointed to is left as it was.
///
/// With `sync_dir`, the parent directory is also flushed after the rename
/// (on Unix; elsewhere this does nothing), so the rename itself survives a
/// crash.
///
/// # Errors
///
/// Any I/O error, including one returned by `write`, and
/// [`io::ErrorKind::AlreadyExists`] if all 16 temporary names are taken.
/// If the error happens before the rename (or `write` panics), the
/// temporary file this call created is removed and `path` is unchanged. An
/// error from flushing the directory comes after the rename: `path` has
/// then been replaced, but the replacement may not survive a crash.
pub(crate) fn write_atomically(
    path: &Path,
    tag: &str,
    write: impl FnOnce(&mut File) -> io::Result<()>,
    sync_dir: bool,
) -> io::Result<()> {
    write_atomically_numbered(&SEQUENCE, path, tag, write, sync_dir)
}

/// [`write_atomically`], taking temporary sequence numbers from `sequence`.
fn write_atomically_numbered(
    sequence: &AtomicU64,
    path: &Path,
    tag: &str,
    write: impl FnOnce(&mut File) -> io::Result<()>,
    sync_dir: bool,
) -> io::Result<()> {
    let (mut temp, mut file) = create_temp(sequence, path, tag)?;
    write(&mut file)?;
    copy_permissions(path, &file)?;
    file.sync_all()?;
    faults::hit(faults::Stage::AfterTempSync)?;
    drop(file);
    faults::hit(faults::Stage::BeforeRename)?;
    std::fs::rename(&temp.path, path)?;
    temp.renamed = true;
    faults::hit(faults::Stage::AfterRename)?;
    if sync_dir {
        sync_parent_dir(path)?;
    }
    Ok(())
}

/// Fault injection for crash tests: a test installs a hook on its own
/// thread, and the code under test calls [`hit`](faults::hit) at named
/// stages. Outside tests, `hit` does nothing.
pub(crate) mod faults {
    /// A point where a test can inject a fault.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) enum Stage {
        /// A prune holds the stream's lock and has checked its identity.
        Locked,
        /// A prune has written part of its temporary file.
        MidWrite,
        /// [`write_atomically`](super::write_atomically) has flushed its
        /// temporary file.
        AfterTempSync,
        /// [`write_atomically`](super::write_atomically) is about to rename.
        BeforeRename,
        /// [`write_atomically`](super::write_atomically) has renamed, and
        /// has not flushed the directory yet.
        AfterRename,
    }

    #[cfg(test)]
    type Hook = Box<dyn FnMut(Stage) -> std::io::Result<()>>;

    #[cfg(test)]
    thread_local! {
        static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
    }

    /// Install `hook` for this thread, replacing any other.
    #[cfg(test)]
    pub(crate) fn install(hook: impl FnMut(Stage) -> std::io::Result<()> + 'static) {
        HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    }

    /// Remove this thread's hook.
    #[cfg(test)]
    pub(crate) fn clear() {
        HOOK.with(|h| *h.borrow_mut() = None);
    }

    /// Run this thread's hook at `stage`, if any. A hook may fail or panic.
    #[cfg(test)]
    pub(crate) fn hit(stage: Stage) -> std::io::Result<()> {
        // Taken out while it runs, so a panicking hook is not re-entered.
        let hook = HOOK.with(|h| h.borrow_mut().take());
        let Some(mut hook) = hook else {
            return Ok(());
        };
        let result = hook(stage);
        HOOK.with(|h| *h.borrow_mut() = Some(hook));
        result
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) fn hit(_: Stage) -> std::io::Result<()> {
        Ok(())
    }
}

/// A temporary file created by this call, removed on drop unless it was
/// renamed, so that it is cleaned up on error and on panic.
struct OwnTemp {
    path: PathBuf,
    renamed: bool,
}

impl Drop for OwnTemp {
    fn drop(&mut self) {
        if !self.renamed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Create a new temporary file next to `path`, skipping names that are
/// taken; see [`write_atomically`].
fn create_temp(sequence: &AtomicU64, path: &Path, tag: &str) -> io::Result<(OwnTemp, File)> {
    let mut last_error = None;
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let tmp = temp_path_for(path, tag, sequence.fetch_add(1, Ordering::Relaxed));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => {
                let temp = OwnTemp {
                    path: tmp,
                    renamed: false,
                };
                return Ok((temp, file));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last_error = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists)))
}

/// The temporary path next to `path` with sequence number `n`; see
/// [`write_atomically`].
fn temp_path_for(path: &Path, tag: &str, n: u64) -> PathBuf {
    let mut tmp: OsString = path.as_os_str().to_owned();
    if !tag.is_empty() {
        tmp.push(".");
        tmp.push(tag);
    }
    tmp.push(format!(".tmp.{}.{n}", std::process::id()));
    PathBuf::from(tmp)
}

#[cfg(unix)]
fn copy_permissions(dest: &Path, file: &File) -> io::Result<()> {
    match std::fs::metadata(dest) {
        Ok(meta) => file.set_permissions(meta.permissions()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(not(unix))]
fn copy_permissions(_dest: &Path, _file: &File) -> io::Result<()> {
    Ok(())
}

/// The directory containing `path`: its parent, or `.` for a bare file name.
fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

#[cfg(unix)]
fn sync_parent_dir(path: &Path) -> io::Result<()> {
    File::open(parent_dir(path))?.sync_all()
}

#[cfg(not(unix))]
fn sync_parent_dir(path: &Path) -> io::Result<()> {
    let _ = parent_dir(path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn writes_a_new_file_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");

        write_atomically(&path, "test", |f| f.write_all(b"hello"), true).unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        assert_eq!(names(dir.path()), vec!["out".to_string()]);
    }

    #[test]
    fn replaces_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        std::fs::write(&path, b"old contents").unwrap();

        write_atomically(&path, "test", |f| f.write_all(b"new"), false).unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(names(dir.path()), vec!["out".to_string()]);
    }

    #[test]
    fn a_failing_writer_leaves_no_temporary_file_and_the_destination_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        std::fs::write(&path, b"old contents").unwrap();

        let result = write_atomically(
            &path,
            "test",
            |f| {
                f.write_all(b"half")?;
                Err(io::Error::other("boom"))
            },
            true,
        );

        let e = result.unwrap_err();
        assert_eq!(e.to_string(), "boom");
        assert_eq!(std::fs::read(&path).unwrap(), b"old contents");
        assert_eq!(names(dir.path()), vec!["out".to_string()]);
    }

    #[test]
    fn the_temporary_file_is_named_after_the_path_tag_and_process() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let prefix = format!("out.prune.tmp.{}.", std::process::id());

        let mut seen = Vec::new();
        write_atomically(
            &path,
            "prune",
            |_| {
                seen = names(dir.path());
                Ok(())
            },
            false,
        )
        .unwrap();

        assert_eq!(seen.len(), 1, "{seen:?}");
        let sequence = seen[0].strip_prefix(&prefix).expect(&seen[0]);
        assert!(sequence.parse::<u64>().is_ok(), "{seen:?}");
    }

    #[test]
    fn an_empty_tag_is_left_out_of_the_temporary_name() {
        let tmp = temp_path_for(Path::new("dir/side.idx"), "", 7);
        let name = tmp.file_name().unwrap().to_str().unwrap();
        assert_eq!(name, format!("side.idx.tmp.{}.7", std::process::id()));
    }

    #[test]
    fn concurrent_calls_use_different_temporary_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let sequence = AtomicU64::new(0);
        let (a, fa) = create_temp(&sequence, &path, "t").unwrap();
        let (b, fb) = create_temp(&sequence, &path, "t").unwrap();
        assert_ne!(a.path, b.path);
        drop((fa, fb));
        // Not renamed, so dropping the guards removes both.
        drop((a, b));
        assert!(names(dir.path()).is_empty());
    }

    /// Write a stray file at the temporary name `sequence` would give first.
    fn stray_at_next_temp_name(path: &Path, tag: &str, sequence: &AtomicU64) -> PathBuf {
        let next = sequence.load(Ordering::Relaxed);
        let stray = temp_path_for(path, tag, next);
        std::fs::write(&stray, b"someone else's").unwrap();
        stray
    }

    #[test]
    fn a_file_at_the_first_temporary_name_is_left_alone_and_the_write_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        std::fs::write(&path, b"old").unwrap();
        let sequence = AtomicU64::new(0);
        let stray = stray_at_next_temp_name(&path, "test", &sequence);

        write_atomically_numbered(&sequence, &path, "test", |f| f.write_all(b"new"), false)
            .unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(std::fs::read(&stray).unwrap(), b"someone else's");
        let stray_name = stray.file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(names(dir.path()), vec!["out".to_string(), stray_name]);
    }

    #[test]
    fn a_failing_write_after_a_name_collision_removes_only_its_own_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let sequence = AtomicU64::new(0);
        let stray = stray_at_next_temp_name(&path, "test", &sequence);

        let result = write_atomically_numbered(
            &sequence,
            &path,
            "test",
            |_| Err(io::Error::other("boom")),
            false,
        );

        assert!(result.is_err());
        assert_eq!(std::fs::read(&stray).unwrap(), b"someone else's");
        let stray_name = stray.file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(names(dir.path()), vec![stray_name]);
    }

    #[test]
    fn a_panicking_writer_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        std::fs::write(&path, b"old").unwrap();

        let result = std::panic::catch_unwind(|| {
            let _ = write_atomically(&path, "test", |_| panic!("writer panicked"), false);
        });

        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(names(dir.path()), vec!["out".to_string()]);
    }

    #[test]
    fn creating_the_temporary_file_gives_up_after_a_bounded_number_of_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let sequence = AtomicU64::new(0);
        for n in 0..MAX_TEMP_ATTEMPTS as u64 {
            std::fs::write(temp_path_for(&path, "t", n), b"").unwrap();
        }

        let result = write_atomically_numbered(&sequence, &path, "t", |_| Ok(()), false);

        let e = result.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert!(!path.exists());
        assert_eq!(names(dir.path()).len(), MAX_TEMP_ATTEMPTS);
    }

    #[test]
    fn the_parent_of_a_bare_file_name_is_the_current_directory() {
        assert_eq!(parent_dir(Path::new("facts.stream")), Path::new("."));
        assert_eq!(parent_dir(Path::new("a/facts.stream")), Path::new("a"));
    }

    #[cfg(unix)]
    #[test]
    fn permissions_of_the_destination_are_preserved() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();

        write_atomically(&path, "test", |f| f.write_all(b"new"), true).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_destination_is_replaced_and_stays_read_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();

        // The mode is copied after writing, through the open handle.
        write_atomically(&path, "test", |f| f.write_all(b"new"), false).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o444);
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }
}
