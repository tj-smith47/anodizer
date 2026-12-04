//! Crash-safe file writes.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

/// Atomically write `contents` to `path`.
///
/// `fs::write` truncates the target and then streams bytes into it, so a crash
/// (or a full disk) partway through leaves a half-written, corrupt file — fatal
/// when the target is a release artifact, manifest, or checksum that downstream
/// tooling trusts. This instead writes to a uniquely-named temp file in the
/// SAME directory as the target (so the final `rename` is a same-filesystem,
/// atomic operation), `fsync`s that file, renames it over `path`, and then
/// `fsync`s the parent directory so the rename itself is durable (a crash after
/// the rename returns but before the directory entry is flushed could otherwise
/// lose it). The rename either fully succeeds or leaves the previous contents
/// intact; readers never observe a partial write. The temp file is removed on
/// any error before the rename, so a failed write does not litter the directory.
/// The directory `fsync` is best-effort: a platform that rejects it (or has no
/// such concept) does not fail the write.
pub fn atomic_write(path: &Path, contents: &[u8]) -> io::Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
    let dir = dir.unwrap_or_else(|| Path::new("."));

    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "atomic_write: path has no file name: {}",
                crate::path_util::display_path(path)
            ),
        )
    })?;

    // A process-id + nanosecond suffix keeps concurrent writers to distinct
    // targets in the same directory from colliding on the temp name.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut tmp_name = file_name.to_os_string();
    tmp_name.push(format!(".{}.{}.tmp", std::process::id(), nanos));
    let tmp_path = dir.join(tmp_name);

    let write_result = (|| -> io::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(contents)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    // Durably flush the rename: fsync the parent directory so a crash right
    // after this call cannot lose the new directory entry. Best-effort — some
    // filesystems/platforms reject an fsync on a directory handle, which must
    // not fail an otherwise-successful write.
    if let Ok(dir_handle) = File::open(dir) {
        let _ = dir_handle.sync_all();
    }

    Ok(())
}

/// Atomically write a string to `path`. Convenience wrapper over
/// [`atomic_write`].
pub fn atomic_write_str(path: &Path, contents: &str) -> io::Result<()> {
    atomic_write(path, contents.as_bytes())
}

/// Remove what a run that was ended while it wrote `path` left beside it:
/// [`atomic_write`] writes `<name>.<pid>.<nanos>.tmp` first and
/// renames it, and a run killed between the two leaves that file in the
/// dist, where a publisher's glob would pick it up.
pub fn remove_interrupted_writes(path: &Path) {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file = entry.file_name();
        let leftover = file
            .to_str()
            .and_then(|f| f.strip_prefix(name))
            .and_then(|rest| rest.strip_prefix('.'))
            .and_then(|rest| rest.strip_suffix(".tmp"))
            .and_then(|ids| ids.split_once('.'))
            .is_some_and(|(pid, nanos)| {
                let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
                digits(pid) && digits(nanos)
            });
        if leftover {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_full_contents_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("release.txt");
        atomic_write(&target, b"full contents here").unwrap();

        assert_eq!(fs::read_to_string(&target).unwrap(), "full contents here");

        // No leftover temp file: the directory should contain exactly the
        // target and nothing matching the `.tmp` suffix.
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["release.txt".to_string()]);
        assert!(
            !entries.iter().any(|n| n.ends_with(".tmp")),
            "temp file was left behind: {entries:?}"
        );
    }

    #[test]
    fn overwrites_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("manifest.yaml");
        fs::write(&target, "old").unwrap();
        atomic_write_str(&target, "new value").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new value");
    }
}
