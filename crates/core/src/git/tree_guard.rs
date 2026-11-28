//! The files a version writeback wrote, each recorded before its first
//! write, put back when the writeback stops before its commit.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

mod state;

pub use state::EditState;
#[cfg(test)]
use state::parse_index;
use state::{
    Checkout, IndexEntry, path_edit_state, read_checkout, read_index, read_path_index, rel_in,
};

/// A version writeback's record of every file it wrote, with the bytes and
/// the index entry each held before the first write.
///
/// [`TreeGuard::on_error`] runs the writeback; when it fails, panics, or the
/// run is ended by `SIGINT`/`SIGTERM` before the bump commit, each recorded
/// file gets its bytes back (a file the writeback created is removed) and
/// its index entry back, so the operator's own staging survives. A file the
/// writeback did not write (an edit an editor, a build script or a hook made
/// while it ran) is never touched.
///
/// A write is recorded through [`record_before_write`] or [`write_recorded`]
/// on the thread that took the guard. A dry run writes nothing, so its guard
/// records nothing and puts nothing back.
pub struct TreeGuard {
    journal: Arc<Mutex<Journal>>,
    finished: bool,
}

/// What a file held before the writeback first wrote it.
enum Before {
    Absent,
    Bytes(Vec<u8>),
    /// A read that failed for another reason than a missing file; the file
    /// is left as it is and named.
    Unreadable(String),
}

struct Entry {
    path: PathBuf,
    before: Before,
    /// How the file differed from `HEAD` when it was recorded, so a commit
    /// of it would carry edits the writeback did not make.
    edited: Option<EditState>,
    /// The bytes the writeback's last write left in the file, so a change
    /// made after it (a hook, a tool, the operator) is told from its own.
    written: Option<Vec<u8>>,
    /// The path's index entries when it was recorded (empty when the index
    /// did not hold it), so a change staged while the run went on, the
    /// worktree left alone (`git add -p`), is told from the run's own
    /// staging; `None` outside a checkout. Git's words when they could not be
    /// read, so the put-back names the entry it cannot give back.
    index_before: Option<Result<Vec<IndexEntry>, String>>,
}

/// An edit a bump commit would carry that the run did not make.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignEdit {
    /// The file differed from `HEAD` when the writeback first recorded it.
    BeforeTheWriteback,
    /// The file changed while the run went on: after the writeback wrote
    /// it, or after the plan pass found it clean and before the writeback
    /// first wrote it (a lockstep run writes its version files after
    /// `cargo update`).
    DuringTheRun,
}

impl std::fmt::Display for ForeignEdit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::BeforeTheWriteback => "held uncommitted changes before the version writeback",
            Self::DuringTheRun => "changed during the run",
        })
    }
}

struct Journal {
    dir: PathBuf,
    checkout: Option<Option<Checkout>>,
    entries: Vec<Entry>,
    /// A plan pass ([`TreeGuard::plan`]): every write is recorded and none
    /// is made.
    planning: bool,
    /// Set by the put-back: no write is recorded or made after it, so a
    /// writeback still running as the run ends cannot write over a file
    /// the exit path has just put back.
    closed: bool,
    /// The files the plan pass before this writeback recorded clean: one of
    /// them found edited when the writeback records it changed during the
    /// run.
    planned_clean: Vec<PathBuf>,
}

thread_local! {
    /// The guards taken on this thread, innermost last.
    static CURRENT: std::cell::RefCell<Vec<Arc<Mutex<Journal>>>> = const { std::cell::RefCell::new(Vec::new()) };
    /// The directory of the last plan pass on this thread and the files it
    /// recorded clean, taken by the next [`TreeGuard::take`] of that
    /// directory.
    static PLANNED: std::cell::RefCell<Option<(PathBuf, Vec<PathBuf>)>> = const { std::cell::RefCell::new(None) };
}

/// Every guard not yet finished, on any thread, for the exit path.
static OPEN: Mutex<Vec<Weak<Mutex<Journal>>>> = Mutex::new(Vec::new());

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl TreeGuard {
    /// Start recording the writes of a writeback rooted at `dir`.
    pub fn take(dir: &Path) -> Self {
        let planned_clean = PLANNED
            .with(|p| p.borrow_mut().take())
            .filter(|(planned, _)| planned == dir)
            .map(|(_, clean)| clean)
            .unwrap_or_default();
        let journal = Arc::new(Mutex::new(Journal {
            dir: dir.to_path_buf(),
            checkout: None,
            entries: Vec::new(),
            planning: false,
            closed: false,
            planned_clean,
        }));
        CURRENT.with(|c| c.borrow_mut().push(journal.clone()));
        let mut open = lock(&OPEN);
        open.retain(|w| w.strong_count() > 0);
        open.push(Arc::downgrade(&journal));
        Self {
            journal,
            finished: false,
        }
    }

    /// Run `write` as a plan pass: each write it would make is recorded
    /// and none is made, and a tool it would run to write a file (see
    /// [`planning`]) is not run. Returns `write`'s result and every file it
    /// would have written over uncommitted changes, with how each differs
    /// from `HEAD`, in the order first recorded. Nothing is put back, since
    /// nothing was written.
    pub fn plan<T>(
        dir: &Path,
        write: impl FnOnce() -> anyhow::Result<T>,
    ) -> (anyhow::Result<T>, Vec<(PathBuf, EditState)>) {
        let journal = Arc::new(Mutex::new(Journal {
            dir: dir.to_path_buf(),
            checkout: None,
            entries: Vec::new(),
            planning: true,
            closed: false,
            planned_clean: Vec::new(),
        }));
        CURRENT.with(|c| c.borrow_mut().push(journal.clone()));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(write));
        CURRENT.with(|c| c.borrow_mut().retain(|j| !Arc::ptr_eq(j, &journal)));
        let result = result.unwrap_or_else(|p| std::panic::resume_unwind(p));
        let j = lock(&journal);
        let edits = j
            .entries
            .iter()
            .filter_map(|e| e.edited.map(|state| (e.path.clone(), state)))
            .collect();
        let clean = j
            .entries
            .iter()
            .filter(|e| e.edited.is_none())
            .map(|e| e.path.clone())
            .collect();
        drop(j);
        PLANNED.with(|p| *p.borrow_mut() = Some((dir.to_path_buf(), clean)));
        (result, edits)
    }

    /// Run `write`; when it fails, put back every file it recorded and
    /// return its error with the put-back note under the error's own first
    /// line. A panic in `write` puts the files back as the guard drops.
    pub fn on_error<T>(mut self, write: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        let result = write();
        let outcome = match &result {
            Ok(_) => None,
            Err(_) => Some(self.put_back()),
        };
        self.finish();
        match (result, outcome) {
            (Err(e), Some(outcome)) => Err(outcome.under(e)),
            (result, _) => result,
        }
    }

    /// Put back every recorded file and its index entry.
    pub fn put_back(&self) -> PutBack {
        put_back_journal(&self.journal)
    }

    fn finish(&mut self) {
        self.finished = true;
        CURRENT.with(|c| c.borrow_mut().retain(|j| !Arc::ptr_eq(j, &self.journal)));
        lock(&OPEN).retain(|w| w.upgrade().is_some_and(|j| !Arc::ptr_eq(&j, &self.journal)));
    }
}

impl Drop for TreeGuard {
    fn drop(&mut self) {
        if !self.finished {
            let outcome = self.put_back();
            self.finish();
            if let Some(note) = outcome.note() {
                eprintln!("{}", crate::log::render_note(&note));
            }
        }
    }
}

/// The error a write gets once the guard was put back.
fn ended() -> std::io::Error {
    std::io::Error::other(
        "the run is ending and has put back the files it wrote; nothing more is written",
    )
}

/// Record the file at `path` in the writeback guard of this thread, if one
/// is taken, before the writeback (or a tool it runs) writes it: its bytes
/// (or that it does not exist), its index entry and whether it differs from
/// `HEAD`. A path already recorded keeps its first record. Fails once the
/// guard was put back, so nothing is written after the put-back.
///
/// A write made in process goes through [`write_recorded`] or
/// [`write_recorded_with`], which hold the guard across the write.
pub fn record_before_write(path: &Path) -> std::io::Result<()> {
    let Some(journal) = CURRENT.with(|c| c.borrow().last().cloned()) else {
        return Ok(());
    };
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = {
        let j = lock(&journal);
        if j.closed {
            return Err(ended());
        }
        if j.entries.iter().any(|e| e.path == path) {
            return Ok(());
        }
        j.checkout.is_none().then(|| j.dir.clone())
    };
    // The git reads run outside the lock: the exit path takes it to put the
    // files back while this thread may be waiting for a spawn it will never
    // be given.
    let read = dir.map(|dir| read_checkout(&dir));
    let top = match &read {
        Some(checkout) => checkout.as_ref().map(|c| c.top.clone()),
        None => lock(&journal)
            .checkout
            .as_ref()
            .and_then(|c| c.as_ref().map(|c| c.top.clone())),
    };
    let edited = top.as_deref().and_then(|top| path_edit_state(top, &path));
    let index_before = top
        .as_deref()
        .and_then(|top| Some(read_path_index(top, &rel_in(top, &path)?)));
    let before = match std::fs::read(&path) {
        Ok(bytes) => Before::Bytes(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Before::Absent,
        Err(e) => Before::Unreadable(e.to_string()),
    };
    let mut j = lock(&journal);
    if j.closed {
        return Err(ended());
    }
    if j.checkout.is_none() {
        j.checkout = read;
    }
    if !j.entries.iter().any(|e| e.path == path) {
        j.entries.push(Entry {
            path,
            before,
            edited,
            written: None,
            index_before,
        });
    }
    Ok(())
}

/// [`record_before_write`], then write `contents` to `path`.
pub fn write_recorded(path: &Path, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    write_recorded_with(path, |p| std::fs::write(p, contents))
}

/// [`record_before_write`], then run `write` on `path` (an atomic replace,
/// say) while holding the guard, so the exit path's put-back runs either
/// before the write, which is then not made, or after it. `write` must not
/// start a child: the exit path waits for the guard, and no child is
/// started once it began. In a plan pass ([`TreeGuard::plan`]) `write` is
/// not run and `T::default()` is returned.
pub fn write_recorded_with<T: Default>(
    path: &Path,
    write: impl FnOnce(&Path) -> std::io::Result<T>,
) -> std::io::Result<T> {
    record_before_write(path)?;
    let Some(journal) = CURRENT.with(|c| c.borrow().last().cloned()) else {
        return write(path);
    };
    let mut j = lock(&journal);
    if j.closed {
        return Err(ended());
    }
    if j.planning {
        return Ok(T::default());
    }
    let result = write(path);
    if result.is_ok() {
        note_written(&mut j, path);
    }
    drop(j);
    result
}

/// Keep the bytes a tool the writeback ran (`cargo update`) left in
/// `path`, a file recorded through [`record_before_write`] before the tool
/// ran, so a change made after it is told from the tool's own.
pub fn record_written(path: &Path) {
    let Some(journal) = CURRENT.with(|c| c.borrow().last().cloned()) else {
        return;
    };
    let mut j = lock(&journal);
    if !j.closed && !j.planning {
        note_written(&mut j, path);
    }
}

fn note_written(j: &mut Journal, path: &Path) {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let bytes = std::fs::read(&path).ok();
    if let Some(entry) = j.entries.iter_mut().find(|e| e.path == path) {
        entry.written = bytes;
    }
}

/// Whether this thread runs a plan pass ([`TreeGuard::plan`]): a step that
/// writes a file through a tool (`cargo update`, `git commit`) records the
/// file and does not run the tool.
pub fn planning() -> bool {
    CURRENT
        .with(|c| c.borrow().last().cloned())
        .is_some_and(|j| lock(&j).planning)
}

/// The refusal of a version writeback that would write over the
/// operator's uncommitted changes, naming each file and how it differs
/// from `HEAD`; `None` when `edits` is empty.
///
/// ```
/// use anodizer_core::git::{EditState, uncommitted_edits_refusal};
/// let edits = [(std::path::PathBuf::from("/nowhere/Cargo.toml"), EditState::Unstaged)];
/// assert!(uncommitted_edits_refusal(&edits).unwrap().contains("Cargo.toml (unstaged)"));
/// ```
pub fn uncommitted_edits_refusal(edits: &[(PathBuf, EditState)]) -> Option<String> {
    if edits.is_empty() {
        return None;
    }
    let named: Vec<String> = edits
        .iter()
        .map(|(p, state)| format!("{} ({state})", crate::path_util::display_resolved(p)))
        .collect();
    Some(format!(
        "the version writeback would write over uncommitted changes, so nothing was written: {}; commit or stash them, then run again",
        named.join(", ")
    ))
}

/// The files among `paths` a commit would carry with edits the run did
/// not make, each with how: recorded by the writeback guard of this thread
/// while it differed from `HEAD`, staged or not, before the run (or after
/// the plan pass found it clean, during the run), changed since the
/// writeback last wrote it, or staged since it was recorded (a change
/// staged while the worktree was left alone included).
pub fn edits_the_run_did_not_make(paths: &[PathBuf]) -> Vec<(PathBuf, ForeignEdit)> {
    let Some(journal) = CURRENT.with(|c| c.borrow().last().cloned()) else {
        return Vec::new();
    };
    struct Seen {
        path: PathBuf,
        before_the_run: Option<ForeignEdit>,
        written: Option<Vec<u8>>,
        index_before: Option<Vec<IndexEntry>>,
    }
    // The git read runs outside the lock, as in `record_before_write`.
    let (top, seen) = {
        let j = lock(&journal);
        let top = j
            .checkout
            .as_ref()
            .and_then(|c| c.as_ref().map(|c| c.top.clone()));
        let seen: Vec<Seen> = paths
            .iter()
            .filter_map(|p| {
                let p = std::path::absolute(p).unwrap_or_else(|_| p.clone());
                let entry = j.entries.iter().find(|e| e.path == p)?;
                let before_the_run = entry.edited.map(|_| {
                    if j.planned_clean.contains(&p) {
                        ForeignEdit::DuringTheRun
                    } else {
                        ForeignEdit::BeforeTheWriteback
                    }
                });
                Some(Seen {
                    path: p,
                    before_the_run,
                    written: entry.written.clone(),
                    index_before: entry.index_before.clone().and_then(Result::ok),
                })
            })
            .collect();
        (top, seen)
    };
    let index_now = top.as_deref().and_then(|top| read_index(top).ok());
    seen.into_iter()
        .filter_map(|s| {
            if let Some(how) = s.before_the_run {
                return Some((s.path, how));
            }
            let worktree_changed = s
                .written
                .as_ref()
                .is_some_and(|w| std::fs::read(&s.path).ok().as_ref() != Some(w));
            let staged_since = match (&s.index_before, &index_now, top.as_deref()) {
                (Some(was), Some(now), Some(top)) => rel_in(top, &s.path)
                    .is_some_and(|rel| now.get(&rel).map_or(&[][..], Vec::as_slice) != was),
                _ => false,
            };
            (worktree_changed || staged_since).then_some((s.path, ForeignEdit::DuringTheRun))
        })
        .collect()
}

/// Put back every writeback guard still open, as the run ends on a signal.
/// Called on the exit path once every child has been ended; a writeback
/// thread still running finds its guard closed and writes nothing more.
pub fn put_back_open_writebacks() {
    let open: Vec<Arc<Mutex<Journal>>> = lock(&OPEN).iter().filter_map(Weak::upgrade).collect();
    for journal in open {
        if let Some(note) = put_back_journal(&journal).note() {
            eprintln!("{}", crate::log::render_note(&note));
        }
    }
}

/// What a put-back did: every file put back, every one changed after the
/// run wrote it whose rewrite was undid around that change, and every one
/// left as it is, with the reason. A file is named in one list only.
#[derive(Debug, Default)]
pub struct PutBack {
    pub restored: Vec<PathBuf>,
    /// Changed after the run wrote it: the run's own edit is taken out and
    /// the later change kept (`git merge-file` of the current bytes, the
    /// run's and the bytes before the run).
    pub merged: Vec<PathBuf>,
    pub left: Vec<(PathBuf, String)>,
}

impl PutBack {
    /// The line naming what was put back and what was not, `None` when the
    /// writeback had written nothing.
    pub fn note(&self) -> Option<String> {
        let shown = |p: &Path| crate::path_util::display_resolved(p);
        let mut restored: Vec<String> = self.restored.iter().map(|p| shown(p)).collect();
        restored.sort();
        let mut left: Vec<String> = self
            .left
            .iter()
            .map(|(p, why)| format!("{} ({why})", shown(p)))
            .collect();
        left.sort();
        let mut merged: Vec<String> = self.merged.iter().map(|p| shown(p)).collect();
        merged.sort();
        if merged.is_empty() && left.is_empty() {
            return (!restored.is_empty()).then(|| {
                format!(
                    "the run put back each file it wrote as it found it: {}",
                    restored.join(", ")
                )
            });
        }
        let mut clauses = Vec::new();
        if !restored.is_empty() {
            clauses.push(format!("put back {}", restored.join(", ")));
        }
        if !merged.is_empty() {
            clauses.push(format!(
                "undid its rewrite of {} and kept the change made after it",
                merged.join(", ")
            ));
        }
        if !left.is_empty() {
            clauses.push(format!("could not put back {}", left.join(", ")));
        }
        Some(format!("the run {}; see `git status`", clauses.join("; ")))
    }

    /// `error` with this note under its first line.
    fn under(self, error: anyhow::Error) -> anyhow::Error {
        let Some(note) = self.note() else {
            return error;
        };
        let deterministic = crate::error_class::is_deterministic(&error);
        let wrapped = anyhow::Error::new(WithPutBack {
            headline: error.to_string(),
            note: NoteLink { note, error },
        });
        if deterministic {
            crate::error_class::deterministic(wrapped)
        } else {
            wrapped
        }
    }
}

/// An error whose first line is the writeback's own failure, followed by
/// the put-back note and then the failure's causes.
#[derive(Debug)]
struct WithPutBack {
    headline: String,
    note: NoteLink,
}

#[derive(Debug)]
struct NoteLink {
    note: String,
    error: anyhow::Error,
}

impl std::fmt::Display for WithPutBack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.headline)
    }
}

impl std::error::Error for WithPutBack {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.note)
    }
}

impl std::fmt::Display for NoteLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.note)
    }
}

impl std::error::Error for NoteLink {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.source()
    }
}

/// How a put-back ended for one recorded file.
enum Fate {
    /// The file already held its bytes from before the run.
    Unchanged,
    Restored,
    /// Changed after the run wrote it; the run's own edit was taken out.
    Merged,
    Left(String),
}

/// Why a put-back left a file changed after the run wrote it as it is,
/// when there is no checkout to merge in.
const KEPT: &str = "changed after the run wrote it, so the change is kept";

fn put_back_journal(journal: &Mutex<Journal>) -> PutBack {
    // Taking the lock waits out a write [`write_recorded_with`] is making,
    // and `closed` refuses every later one, so the files are put back over
    // the writeback's last write. The lock is let go before the git calls:
    // a put-back on the writeback's own thread may wait there for a spawn
    // the exit path will never give it.
    let (entries, checkout) = {
        let mut j = lock(journal);
        j.closed = true;
        (std::mem::take(&mut j.entries), j.checkout.take().flatten())
    };
    let top = checkout.as_ref().map(|c| c.top.as_path());
    let mut outcome = PutBack::default();
    let mut index_paths: Vec<IndexWork> = Vec::new();
    // Latest first, so a file recorded under two spellings ends with the
    // bytes its first record read.
    for entry in entries.iter().rev() {
        let current = std::fs::read(&entry.path).ok();
        let changed_after = entry.written.is_some() && current != entry.written;
        let fate = match &entry.before {
            Before::Unreadable(why) => Fate::Left(format!("unreadable before the run: {why}")),
            Before::Absent if current.is_none() => Fate::Unchanged,
            Before::Bytes(bytes) if current.as_ref() == Some(bytes) => Fate::Unchanged,
            // Something changed the file after the writeback wrote it: the
            // change is the operator's (or a hook's) and is kept.
            _ if changed_after => keep_the_later_change(entry, current.as_deref(), top),
            Before::Absent => match std::fs::remove_file(&entry.path) {
                Ok(()) => Fate::Restored,
                Err(e) => Fate::Left(e.to_string()),
            },
            Before::Bytes(bytes) => match std::fs::write(&entry.path, bytes) {
                Ok(()) => Fate::Restored,
                Err(e) => Fate::Left(e.to_string()),
            },
        };
        let rel = checkout.as_ref().and_then(|c| rel_in(&c.top, &entry.path));
        if let (Some(rel), Some(Ok(was))) = (rel, &entry.index_before)
            && !matches!(entry.before, Before::Unreadable(_))
        {
            index_paths.push(IndexWork {
                path: entry.path.clone(),
                rel,
                written: entry.written.clone(),
                before: match &entry.before {
                    Before::Bytes(bytes) => Some(bytes.clone()),
                    _ => None,
                },
                was: was.clone(),
            });
        }
        match fate {
            Fate::Unchanged => {}
            Fate::Restored => outcome.restored.push(entry.path.clone()),
            Fate::Merged => outcome.merged.push(entry.path.clone()),
            Fate::Left(why) => outcome.left.push((entry.path.clone(), why)),
        }
        if let Some(Err(why)) = &entry.index_before {
            index_failed(
                &mut outcome,
                &entry.path,
                &format!("could not read it when the run recorded it ({why})"),
            );
        }
    }
    if let Some(checkout) = checkout {
        restore_index(&checkout, &index_paths, &mut outcome);
    }
    outcome.restored.sort();
    outcome.restored.dedup();
    outcome
}

/// A file changed after the run wrote it: take the run's own edit out and
/// keep the later change (`git merge-file`, the current bytes against the
/// run's with the bytes from before the run as the other side). When the
/// later change sits on the run's lines or on a line next to them, which
/// git counts as a conflict, the file is left as it is and the note says
/// what it holds.
fn keep_the_later_change(entry: &Entry, current: Option<&[u8]>, top: Option<&Path>) -> Fate {
    let (Before::Bytes(before), Some(written)) = (&entry.before, entry.written.as_deref()) else {
        return Fate::Left("created by the run and changed after it, so it is kept".to_string());
    };
    let Some(current) = current else {
        return Fate::Left("removed after the run wrote it, so it stays removed".to_string());
    };
    let holds = what_it_holds(before, written, current);
    let Some(top) = top else {
        return Fate::Left(format!("{KEPT}{holds}"));
    };
    let merged = match merge_out_the_run(top, current, written, before) {
        Ok(Some(merged)) => merged,
        Ok(None) => {
            return Fate::Left(format!(
                "changed after the run wrote it on or next to the run's own edit, so it is kept as it is{holds}"
            ));
        }
        Err(why) => {
            return Fate::Left(format!(
                "{KEPT}; undoing the run's edit failed: {why}{holds}"
            ));
        }
    };
    match std::fs::write(&entry.path, merged) {
        Ok(()) => Fate::Merged,
        Err(e) => Fate::Left(format!("{KEPT}; undoing the run's edit failed: {e}{holds}")),
    }
}

/// What a file left as it is holds of the line the run rewrote, read from
/// its `current` bytes: the run's line, the line from before the run, or
/// neither.
fn what_it_holds(before: &[u8], written: &[u8], current: &[u8]) -> String {
    let Some((old, new)) = first_rewritten_line(before, written) else {
        return String::new();
    };
    let current = String::from_utf8_lossy(current);
    let holds = |line: &str| current.lines().any(|l| l.trim() == line);
    if holds(&new) {
        format!(", still holding the run's `{new}`")
    } else if !old.is_empty() && holds(&old) {
        format!(", holding `{old}` as before the run")
    } else {
        format!("; the version line is gone from it (the run wrote `{new}`)")
    }
}

/// `current` with the change from `written` back to `before` applied:
/// `None` when that change and the one made after the run wrote the file
/// conflict (they touch the same lines or lines next to each other). An
/// error carries git's own reason (`Cannot merge binary files`).
fn merge_out_the_run(
    top: &Path,
    current: &[u8],
    written: &[u8],
    before: &[u8],
) -> Result<Option<Vec<u8>>, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let mut files = Vec::new();
    for (name, bytes) in [
        ("the-file-now", current),
        ("the-runs-write", written),
        ("before-the-run", before),
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
        files.push(path.to_string_lossy().into_owned());
    }
    let mut args = vec!["merge-file", "-p"];
    args.extend(files.iter().map(String::as_str));
    let out = git_output(top, &args, None)?;
    match out.status.code() {
        Some(0) => Ok(Some(out.stdout)),
        // A positive status counts the conflicts; git reports an error
        // with a negative one, read as 255 or above.
        Some(n) if (1..=127).contains(&n) => Ok(None),
        _ => {
            let shown = super::shown_git_text(String::from_utf8_lossy(&out.stderr).trim(), &args);
            // The temporary directory means nothing to the operator.
            let prefix = format!("{}{}", dir.path().display(), std::path::MAIN_SEPARATOR);
            Err(shown.replace(&prefix, ""))
        }
    }
}

/// The first line the run's write changed: as it was before the run (empty
/// when the run added it) and as the run wrote it.
fn first_rewritten_line(before: &[u8], written: &[u8]) -> Option<(String, String)> {
    let before = String::from_utf8_lossy(before);
    let written = String::from_utf8_lossy(written);
    let mut old = before.lines();
    written
        .lines()
        .find_map(|line| {
            let was = old.next();
            (was != Some(line)).then(|| {
                (
                    was.unwrap_or("").trim().to_string(),
                    line.trim().to_string(),
                )
            })
        })
        .filter(|(_, line)| !line.is_empty())
}

/// A path's stage-0 entry, an intent-to-add one aside.
fn staged(entries: Option<&Vec<IndexEntry>>) -> Option<&IndexEntry> {
    entries.and_then(|n| n.iter().find(|e| e.stage == "0" && !e.intent_to_add))
}

/// A recorded path whose index entries the put-back looks at.
struct IndexWork {
    path: PathBuf,
    rel: String,
    /// What the run last wrote to the file, when it wrote it.
    written: Option<Vec<u8>>,
    /// The file's bytes before the run, when it existed.
    before: Option<Vec<u8>>,
    /// Its index entries when the run recorded it.
    was: Vec<IndexEntry>,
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
    let staged_bytes = git(
        top,
        &[
            "cat-file",
            "--filters",
            &format!("--path={}", work.rel),
            &now.oid,
        ],
    )?;
    match merge_out_the_run(top, &staged_bytes, written, before) {
        Ok(Some(merged)) => Ok(IndexStep::Stage {
            mode: now.mode.clone(),
            oid: hash_object(top, &work.rel, &merged, true)?,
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

/// Give each path its recorded index entries back, or keep what was staged
/// during the run as [`index_step`] decides.
fn restore_index(checkout: &Checkout, paths: &[IndexWork], outcome: &mut PutBack) {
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
fn index_failed(outcome: &mut PutBack, path: &Path, why: &str) {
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
/// read by [`super::shown_git_text`] as a literal pathspec the run made.
fn drop_index_entry(top: &Path, rel: &str) -> Result<(), String> {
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
        return Err(super::shown_git_text(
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

/// Run git in `dir`, `input` on its stdin, and return what it printed,
/// whatever its exit. On the exit path the thread holding the spawn gate
/// starts it directly.
fn git_output(
    dir: &Path,
    args: &[&str],
    input: Option<&[u8]>,
) -> Result<std::process::Output, String> {
    let mut cmd = super::git_command();
    cmd.arg("-C").arg(dir).args(args);
    match input {
        Some(input) => crate::run::ending_tool_output_with_input(&mut cmd, input),
        None => crate::run::ending_tool_output(&mut cmd),
    }
    .map_err(|e| e.to_string())
}

/// Run git in `dir` and return its stdout, its stderr as the error.
fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = git_output(dir, args, None)?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(super::shown_git_text(
            String::from_utf8_lossy(&out.stderr).trim(),
            args,
        ))
    }
}

#[cfg(test)]
mod tests;
