//! The index half of the put-back: each recorded path's entries given back,
//! or what was staged during the run kept with the run's own edit taken out.

use std::path::{Path, PathBuf};

use super::state::{Checkout, IndexEntry, read_index};
use super::{PutBack, git, git_output, merge_out_the_run};

/// A path's stage-0 entry, an intent-to-add one aside.
fn staged(entries: Option<&Vec<IndexEntry>>) -> Option<&IndexEntry> {
    entries.and_then(|n| n.iter().find(|e| e.stage == "0" && !e.intent_to_add))
}

/// A recorded path whose index entries the put-back looks at.
pub(super) struct IndexWork {
    pub(super) path: PathBuf,
    pub(super) rel: String,
    /// What the run last wrote to the file, when it wrote it.
    pub(super) written: Option<Vec<u8>>,
    /// The file's bytes before the run, when it existed.
    pub(super) before: Option<Vec<u8>>,
    /// Its index entries when the run recorded it.
    pub(super) was: Vec<IndexEntry>,
}

/// What the index does with a path, read against its entries now.
enum IndexStep {
    /// The entries are as the run found them, or something other than the
    /// run changed them without staging content.
    Keep,
    /// Give the recorded entries back.
    Restore,
    /// Content staged while the run went on, the run's own edit taken out
    /// of it: point the stage-0 entry at this blob.
    Stage { mode: String, oid: String },
    /// Content staged while the run went on whose change conflicts with the
    /// run's: give the recorded entries back and name the staged blob.
    RestoreNaming(String),
}

/// The run changes the index only by staging what it wrote for the bump
/// commit. An entry is given back when it holds the run's bytes; content
/// someone staged while the run went on keeps their change with the run's
/// own edit taken out (the same `git merge-file` the worktree gets), so
/// after a refusal the index never holds the run's rewrite.
fn index_step(
    top: &Path,
    work: &IndexWork,
    now: Option<&Vec<IndexEntry>>,
) -> Result<IndexStep, String> {
    if now.map_or(&[][..], Vec::as_slice) == work.was.as_slice() {
        return Ok(IndexStep::Keep);
    }
    let Some(now) = staged(now) else {
        return Ok(IndexStep::Keep);
    };
    let Some(written) = &work.written else {
        return Ok(IndexStep::Restore);
    };
    if now.oid == hash_object(top, &work.rel, written, false)? {
        return Ok(IndexStep::Restore);
    }
    let Some(before) = &work.before else {
        return Ok(IndexStep::RestoreNaming(now.oid.clone()));
    };
    // The merge reads all three sides as the index stores them: a smudged
    // staged copy (CRLF under `core.autocrlf`) beside the worktree's bytes
    // would differ on every line and read as a conflict.
    let staged_bytes = git(top, &["cat-file", "blob", &now.oid])?;
    let written = cleaned(top, &work.rel, written)?;
    let before = cleaned(top, &work.rel, before)?;
    match merge_out_the_run(top, &staged_bytes, &written, &before) {
        Ok(Some(merged)) => Ok(IndexStep::Stage {
            mode: now.mode.clone(),
            oid: stored_as_is(top, &merged)?,
        }),
        Ok(None) | Err(_) => Ok(IndexStep::RestoreNaming(now.oid.clone())),
    }
}

/// The object id git gives `bytes` as the file `rel`, its attributes
/// (a clean filter, line endings) applied; `write` stores the object.
fn hash_object(top: &Path, rel: &str, bytes: &[u8], write: bool) -> Result<String, String> {
    let mut args = vec!["hash-object", "--stdin", "--path", rel];
    if write {
        args.push("-w");
    }
    let out = git_output(top, &args, Some(bytes))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `bytes` as git stores them for the file `rel`, its clean filter and line
/// ending conversion applied.
fn cleaned(top: &Path, rel: &str, bytes: &[u8]) -> Result<Vec<u8>, String> {
    let oid = hash_object(top, rel, bytes, true)?;
    git(top, &["cat-file", "blob", &oid])
}

/// Store `bytes` already in the index's form, with no filter applied.
fn stored_as_is(top: &Path, bytes: &[u8]) -> Result<String, String> {
    let out = git_output(
        top,
        &["hash-object", "-w", "--stdin", "--no-filters"],
        Some(bytes),
    )?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Give each path its recorded index entries back, or keep what was staged
/// during the run as [`index_step`] decides.
pub(super) fn restore_index(checkout: &Checkout, paths: &[IndexWork], outcome: &mut PutBack) {
    if paths.is_empty() {
        return;
    }
    let now = match read_index(&checkout.top) {
        Ok(now) => now,
        Err(why) => {
            for work in paths {
                index_failed(outcome, &work.path, &why);
            }
            return;
        }
    };
    let top = &checkout.top;
    for work in paths {
        let rel = &work.rel;
        let restore = || match work.was.as_slice() {
            [] => drop_index_entry(top, rel),
            entries => restore_entries(top, rel, entries),
        };
        let result = match index_step(top, work, now.get(rel)) {
            Err(why) => Err(why),
            Ok(IndexStep::Keep) => continue,
            Ok(IndexStep::Restore) => restore(),
            Ok(IndexStep::Stage { mode, oid }) => restore_entries(
                top,
                rel,
                &[IndexEntry {
                    mode,
                    oid,
                    stage: "0".to_string(),
                    intent_to_add: false,
                }],
            ),
            Ok(IndexStep::RestoreNaming(oid)) => restore().and_then(|()| {
                Err(format!(
                    "what was staged during the run changed the run's own lines, so the index holds what it held before the run; the staged copy is blob {oid} (`git cat-file -p {oid}`)"
                ))
            }),
        };
        match result {
            Ok(()) => {
                let named = outcome.restored.contains(&work.path)
                    || outcome.merged.contains(&work.path)
                    || outcome.left.iter().any(|(p, _)| *p == work.path);
                if !named {
                    outcome.restored.push(work.path.clone());
                }
            }
            Err(why) => index_failed(outcome, &work.path, &why),
        }
    }
}

/// Name `path` as left for its index entry, once: a file put back or
/// merged moves to the left list, and one already there gets the reason
/// added.
pub(super) fn index_failed(outcome: &mut PutBack, path: &Path, why: &str) {
    let file = if outcome.restored.iter().any(|p| p == path) {
        "the file is put back; "
    } else if outcome.merged.iter().any(|p| p == path) {
        "the run's rewrite is undone in the file and the change made after it kept; "
    } else {
        ""
    };
    let why = format!("{file}index entry: {why}");
    outcome.restored.retain(|p| p != path);
    outcome.merged.retain(|p| p != path);
    match outcome.left.iter_mut().find(|(p, _)| p == path) {
        Some((_, reason)) => {
            reason.push_str("; ");
            reason.push_str(&why);
        }
        None => outcome.left.push((path.to_path_buf(), why)),
    }
}

/// Take `rel` out of the index. `update-index` reads a plain path, so the
/// path goes in as `./<rel>`: a name starting `:(literal)` is then never
/// read by [`crate::git::shown_git_text`] as a literal pathspec the run made.
pub(super) fn drop_index_entry(top: &Path, rel: &str) -> Result<(), String> {
    git(
        top,
        &[
            "update-index",
            "--force-remove",
            "--",
            &crate::git::magic_free_path(rel),
        ],
    )
    .map(drop)
}

/// Replace the index entries of `rel` with `entries`: every stage of an
/// unmerged path through `update-index --index-info`, which takes a mode-0
/// line to drop what the path holds now, and an intent-to-add entry through
/// `git add -N`, which `--index-info` cannot write.
fn restore_entries(top: &Path, rel: &str, entries: &[IndexEntry]) -> Result<(), String> {
    let zero = "0".repeat(entries.first().map_or(40, |e| e.oid.len()));
    let mut input = format!("0 {zero}\t{rel}\0");
    for e in entries.iter().filter(|e| !e.intent_to_add) {
        input.push_str(&format!("{} {} {}\t{rel}\0", e.mode, e.oid, e.stage));
    }
    let args = ["update-index", "-z", "--index-info"];
    let out = git_output(top, &args, Some(input.as_bytes()))?;
    if !out.status.success() {
        return Err(crate::git::shown_git_text(
            String::from_utf8_lossy(&out.stderr).trim(),
            &args,
        ));
    }
    if entries.iter().any(|e| e.intent_to_add) {
        git(
            top,
            &["add", "-N", "--", &crate::git::literal_pathspec(rel)],
        )?;
    }
    Ok(())
}
