//! The files a version writeback wrote, each recorded before its first
//! write, put back when the writeback stops before its commit.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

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
}

/// The checkout holding the guard's directory and its index, read at the
/// first recorded write.
struct Checkout {
    top: PathBuf,
    /// `git ls-files -s` of the whole index: path → (mode, object id).
    index: BTreeMap<String, (String, String)>,
}

struct Journal {
    dir: PathBuf,
    checkout: Option<Option<Checkout>>,
    entries: Vec<Entry>,
}

thread_local! {
    /// The guards taken on this thread, innermost last.
    static CURRENT: std::cell::RefCell<Vec<Arc<Mutex<Journal>>>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Every guard not yet finished, on any thread, for the exit path.
static OPEN: Mutex<Vec<Weak<Mutex<Journal>>>> = Mutex::new(Vec::new());

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl TreeGuard {
    /// Start recording the writes of a writeback rooted at `dir`.
    pub fn take(dir: &Path) -> Self {
        let journal = Arc::new(Mutex::new(Journal {
            dir: dir.to_path_buf(),
            checkout: None,
            entries: Vec::new(),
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

/// Record the file at `path` in the writeback guard of this thread, if one
/// is taken, before the writeback writes it: its bytes (or that it does not
/// exist) and its index entry. A path already recorded keeps its first
/// record.
pub fn record_before_write(path: &Path) {
    let Some(journal) = CURRENT.with(|c| c.borrow().last().cloned()) else {
        return;
    };
    let mut journal = lock(&journal);
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if journal.entries.iter().any(|e| e.path == path) {
        return;
    }
    if journal.checkout.is_none() {
        journal.checkout = Some(read_checkout(&journal.dir));
    }
    let before = match std::fs::read(&path) {
        Ok(bytes) => Before::Bytes(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Before::Absent,
        Err(e) => Before::Unreadable(e.to_string()),
    };
    journal.entries.push(Entry { path, before });
}

/// [`record_before_write`], then write `contents` to `path`.
pub fn write_recorded(path: &Path, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    record_before_write(path);
    std::fs::write(path, contents)
}

/// Put back every writeback guard still open, as the run ends on a signal.
/// Called on the exit path once every child has been ended, so no tool
/// writes after it.
pub fn put_back_open_writebacks() {
    let open: Vec<Arc<Mutex<Journal>>> = lock(&OPEN).iter().filter_map(Weak::upgrade).collect();
    for journal in open {
        if let Some(note) = put_back_journal(&journal).note() {
            eprintln!("{}", crate::log::render_note(&note));
        }
    }
}

/// What a put-back did: every file put back and every one left as it is,
/// with the reason.
#[derive(Debug, Default)]
pub struct PutBack {
    pub restored: Vec<PathBuf>,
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
        match (restored.is_empty(), left.is_empty()) {
            (true, true) => None,
            (false, true) => Some(format!(
                "the run put back each file it wrote as it found it: {}",
                restored.join(", ")
            )),
            (true, false) => Some(format!(
                "the run could not put back the files it wrote: {}; see `git status`",
                left.join(", ")
            )),
            (false, false) => Some(format!(
                "the run put back {} and could not put back {}; see `git status`",
                restored.join(", "),
                left.join(", ")
            )),
        }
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

fn put_back_journal(journal: &Mutex<Journal>) -> PutBack {
    let (entries, checkout) = {
        let mut j = lock(journal);
        (std::mem::take(&mut j.entries), j.checkout.take().flatten())
    };
    let mut outcome = PutBack::default();
    let mut index_paths: Vec<(PathBuf, String)> = Vec::new();
    // Latest first, so a file recorded under two spellings ends with the
    // bytes its first record read.
    for entry in entries.iter().rev() {
        let current = std::fs::read(&entry.path).ok();
        let result = match &entry.before {
            Before::Unreadable(why) => Err(format!("unreadable before the run: {why}")),
            Before::Absent if current.is_none() => Ok(false),
            Before::Absent => std::fs::remove_file(&entry.path)
                .map(|()| true)
                .map_err(|e| e.to_string()),
            Before::Bytes(bytes) if current.as_ref() == Some(bytes) => Ok(false),
            Before::Bytes(bytes) => std::fs::write(&entry.path, bytes)
                .map(|()| true)
                .map_err(|e| e.to_string()),
        };
        match result {
            Ok(changed) => {
                if changed {
                    outcome.restored.push(entry.path.clone());
                }
                if let Some(rel) = checkout.as_ref().and_then(|c| rel_in(&c.top, &entry.path)) {
                    index_paths.push((entry.path.clone(), rel));
                }
            }
            Err(why) => outcome.left.push((entry.path.clone(), why)),
        }
    }
    if let Some(checkout) = checkout {
        restore_index(&checkout, &index_paths, &mut outcome);
    }
    outcome.restored.sort();
    outcome.restored.dedup();
    outcome
}

/// Give each path its recorded index entry back.
fn restore_index(checkout: &Checkout, paths: &[(PathBuf, String)], outcome: &mut PutBack) {
    if paths.is_empty() {
        return;
    }
    let now = match read_index(&checkout.top) {
        Ok(now) => now,
        Err(why) => {
            for (path, _) in paths {
                outcome
                    .left
                    .push((path.clone(), format!("index entry: {why}")));
            }
            return;
        }
    };
    for (path, rel) in paths {
        let was = checkout.index.get(rel);
        if now.get(rel) == was {
            continue;
        }
        let result = match was {
            Some((mode, oid)) => git(
                &checkout.top,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("{mode},{oid},{rel}"),
                ],
            ),
            None => git(
                &checkout.top,
                &["update-index", "--force-remove", "--", rel],
            ),
        };
        match result {
            Ok(_) => {
                if !outcome.restored.contains(path) {
                    outcome.restored.push(path.clone());
                }
            }
            Err(why) => outcome
                .left
                .push((path.clone(), format!("index entry: {why}"))),
        }
    }
}

fn read_checkout(dir: &Path) -> Option<Checkout> {
    let top = git(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    let top = PathBuf::from(String::from_utf8_lossy(&top).trim());
    let index = read_index(&top).ok()?;
    Some(Checkout { top, index })
}

/// `git ls-files -s -z`: every index entry at stage 0, path → (mode, id).
fn read_index(top: &Path) -> Result<BTreeMap<String, (String, String)>, String> {
    let out = git(top, &["ls-files", "-s", "-z"])?;
    let text = String::from_utf8_lossy(&out);
    let mut index = BTreeMap::new();
    for record in text.split('\0').filter(|r| !r.is_empty()) {
        let Some((meta, rel)) = record.split_once('\t') else {
            continue;
        };
        let mut fields = meta.split(' ');
        if let (Some(mode), Some(oid), Some("0")) = (fields.next(), fields.next(), fields.next()) {
            index.insert(rel.to_string(), (mode.to_string(), oid.to_string()));
        }
    }
    Ok(index)
}

/// `path` relative to the checkout `top`, in git's `/` spelling.
fn rel_in(top: &Path, path: &Path) -> Option<String> {
    let real = |p: &Path| crate::path_util::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let top = real(top);
    let parent = real(path.parent()?);
    let rel = parent.join(path.file_name()?);
    let rel = rel.strip_prefix(&top).ok()?;
    Some(crate::path_util::slash_display(rel))
}

/// Run git in `dir` and return its stdout. On the exit path the thread
/// holding the spawn gate starts it directly.
fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = super::git_command();
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_LITERAL_PATHSPECS", "1");
    let out = crate::run::ending_tool_output(&mut cmd).map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

#[cfg(test)]
mod tests;
