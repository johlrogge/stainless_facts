//! Atomic replacement of a file: write a temporary file next to it, flush
//! it to disk and rename it over the destination.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Numbers the temporary files of [`write_atomically`] within a process.
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Replace the file at `path` atomically with what `write` writes.
///
/// `write` is given a new temporary file next to `path`, named
/// `<path>.<tag>.tmp.<process id>.<sequence>` (or `<path>.tmp.<process
/// id>.<sequence>` if `tag` is empty). The sequence number is unique within
/// the process, so concurrent calls from several threads or processes never
/// share a temporary file. Once `write` returns, the temporary file is
/// flushed to disk (`sync_all`) and renamed over `path`. A reader of `path`
/// therefore sees either the old file or the new one, never a mix, and a
/// crash leaves at worst a stray temporary file. No lock is taken: if
/// several calls race, the last rename wins.
///
/// On Unix, if `path` already exists, its permission bits are copied to the
/// temporary file, so replacing a file does not change its mode. Ownership
/// is not copied. On other platforms the new file gets the default
/// permissions.
///
/// With `sync_dir`, the parent directory is also flushed after the rename
/// (on Unix; elsewhere this does nothing), so the rename itself survives a
/// crash.
///
/// # Errors
///
/// Any I/O error, including one returned by `write`. If the error happens
/// before the rename, the temporary file is removed and `path` is
/// unchanged. An error from flushing the directory comes after the rename:
/// `path` has then been replaced, but the replacement may not survive a
/// crash.
pub(crate) fn write_atomically(
    path: &Path,
    tag: &str,
    write: impl FnOnce(&mut File) -> io::Result<()>,
    sync_dir: bool,
) -> io::Result<()> {
    let tmp = temp_path(path, tag);
    let result = write_temp(path, &tmp, write).and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return result;
    }
    if sync_dir {
        sync_parent_dir(path)?;
    }
    Ok(())
}

/// A fresh temporary path next to `path`; see [`write_atomically`].
fn temp_path(path: &Path, tag: &str) -> PathBuf {
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut tmp: OsString = path.as_os_str().to_owned();
    if !tag.is_empty() {
        tmp.push(".");
        tmp.push(tag);
    }
    tmp.push(format!(".tmp.{}.{sequence}", std::process::id()));
    PathBuf::from(tmp)
}

/// Create `tmp`, let `write` fill it, copy the permissions of `dest` (if it
/// exists, on Unix) and flush it to disk.
fn write_temp(
    dest: &Path,
    tmp: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let mut file = File::create(tmp)?;
    write(&mut file)?;
    copy_permissions(dest, &file)?;
    file.sync_all()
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
        let tmp = temp_path(Path::new("dir/side.idx"), "");
        let name = tmp.file_name().unwrap().to_str().unwrap();
        let prefix = format!("side.idx.tmp.{}.", std::process::id());
        assert!(name.starts_with(&prefix), "{name}");
    }

    #[test]
    fn temporary_names_are_unique() {
        let a = temp_path(Path::new("x"), "t");
        let b = temp_path(Path::new("x"), "t");
        assert_ne!(a, b);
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
