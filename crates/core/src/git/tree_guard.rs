//! The working tree as it stood before a version writeback, put back when
//! the writeback stops before its commit.

use anyhow::{Context as _, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::{git_capture_in, git_output_in};

/// The changes `git status` reported in the checkout holding a directory
/// before a run wrote anything, with the bytes of each changed file.
///
/// [`TreeGuard::put_back`] returns every other path to what HEAD holds and
/// writes each listed file's bytes back, so a writeback that stops (a
/// `cargo update` that fails, a changelog that does not render) leaves the
/// tree as the run found it, uncommitted changes of the operator's own
/// included.
pub struct TreeGuard {
    top: PathBuf,
    before: BTreeMap<String, Option<Vec<u8>>>,
}

impl TreeGuard {
    /// Read the status of the checkout holding `dir`.
    pub fn take(dir: &Path) -> Result<Self> {
        let top = PathBuf::from(git_output_in(dir, &["rev-parse", "--show-toplevel"])?);
        let before = changed_paths(&top)?
            .into_iter()
            .map(|(path, _)| {
                let bytes = std::fs::read(top.join(&path)).ok();
                (path, bytes)
            })
            .collect();
        Ok(Self { top, before })
    }

    /// Put the tree back as [`take`](Self::take) found it and return the
    /// paths it put back, relative to the checkout, sorted.
    pub fn put_back(&self) -> Result<Vec<String>> {
        let mut restored = Vec::new();
        let mut from_head = Vec::new();
        for (path, kind) in changed_paths(&self.top)? {
            let full = self.top.join(&path);
            match self.before.get(&path) {
                Some(bytes) => {
                    if std::fs::read(&full).ok() != *bytes {
                        match bytes {
                            Some(bytes) => std::fs::write(&full, bytes),
                            None => std::fs::remove_file(&full),
                        }
                        .with_context(|| format!("put back {path}"))?;
                        restored.push(path);
                    }
                }
                None if kind == Kind::Untracked => {
                    std::fs::remove_file(&full).with_context(|| format!("remove {path}"))?;
                    restored.push(path);
                }
                None if kind == Kind::Added => {
                    git_output_in(&self.top, &["rm", "-q", "--cached", "--", &path])?;
                    std::fs::remove_file(&full).with_context(|| format!("remove {path}"))?;
                    restored.push(path);
                }
                None => from_head.push(path),
            }
        }
        if !from_head.is_empty() {
            let mut args = vec!["checkout", "HEAD", "--"];
            args.extend(from_head.iter().map(String::as_str));
            git_output_in(&self.top, &args)?;
            restored.extend(from_head);
        }
        restored.sort();
        Ok(restored)
    }

    /// Run `write`; when it fails, put the tree back and name every file put
    /// back after its error.
    pub fn on_error<T>(&self, write: impl FnOnce() -> Result<T>) -> Result<T> {
        write().map_err(|e| match self.put_back() {
            Ok(restored) if restored.is_empty() => e,
            Ok(restored) => e.context(format!(
                "the run put back what it rewrote, leaving the tree as it found it: {}",
                restored.join(", ")
            )),
            Err(put_back) => e.context(format!(
                "the run could not put back what it rewrote ({put_back:#}); see `git status`"
            )),
        })
    }
}

/// How a path `git status` reports differs from HEAD.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Not in the index.
    Untracked,
    /// In the index, not in HEAD.
    Added,
    /// In HEAD, changed in the index or the tree.
    Changed,
}

/// Every path `git status` reports in the checkout at `top`, relative to
/// it, with how it differs from HEAD.
fn changed_paths(top: &Path) -> Result<Vec<(String, Kind)>> {
    let out = git_capture_in(
        top,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    if !out.status.success() {
        anyhow::bail!(
            "git status failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut entries = text.split('\0').filter(|e| !e.is_empty());
    let mut paths = Vec::new();
    while let Some(entry) = entries.next() {
        let Some((status, path)) = entry.split_at_checked(3) else {
            continue;
        };
        // A rename's entry is followed by the path it was renamed from.
        if status.starts_with('R') || status.starts_with('C') {
            entries.next();
        }
        let kind = match status.as_bytes()[0] {
            b'?' => Kind::Untracked,
            b'A' => Kind::Added,
            _ => Kind::Changed,
        };
        paths.push((path.to_string(), kind));
    }
    Ok(paths)
}
