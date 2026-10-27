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
    /// How the file differed from `HEAD` when it was recorded, so a commit
    /// of it would carry edits the writeback did not make.
    edited: Option<EditState>,
    /// The bytes the writeback's last write left in the file, so a change
    /// made after it (a hook, a tool, the operator) is told from its own.
    written: Option<Vec<u8>>,
}

/// An edit a bump commit would carry that the run did not make.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignEdit {
    /// The file differed from `HEAD` when the writeback first recorded it.
    BeforeTheWriteback,
    /// The file changed after the writeback wrote it.
    AfterTheWrite,
}

impl std::fmt::Display for ForeignEdit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::BeforeTheWriteback => "held uncommitted changes before the version writeback",
            Self::AfterTheWrite => "changed after the run wrote it",
        })
    }
}

/// How a file differs from `HEAD` before the writeback writes it, read
/// from its two-letter `git status --porcelain` code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditState {
    /// The index differs from `HEAD`; the working tree matches the index.
    Staged,
    /// The working tree differs from the index; the index matches `HEAD`.
    Unstaged,
    /// Both differ.
    StagedAndUnstaged,
    /// `HEAD` does not hold the path and the index marks it to be added
    /// (`git add -N`); its content is the operator's.
    IntentToAdd,
    /// `HEAD` does not hold the path and the index does (`git add`).
    NewlyStaged,
    /// A merge left the path with conflict stages.
    Unmerged,
}

impl EditState {
    /// The state a porcelain code names, `None` for a path that holds no
    /// operator change git knows of: untracked (`??`), ignored (`!!`) or
    /// unchanged. A path added in the index (`A` first, `AM` and `AD`
    /// included) is [`EditState::NewlyStaged`], an intent-to-add one (` A`)
    /// [`EditState::IntentToAdd`], and every unmerged pair (`DD`, `AU`,
    /// `UD`, `UA`, `DU`, `AA`, `UU`) [`EditState::Unmerged`].
    ///
    /// ```
    /// use anodizer_core::git::EditState;
    /// assert_eq!(EditState::from_porcelain(" M"), Some(EditState::Unstaged));
    /// assert_eq!(EditState::from_porcelain("AA"), Some(EditState::Unmerged));
    /// assert_eq!(EditState::from_porcelain("A "), Some(EditState::NewlyStaged));
    /// assert_eq!(EditState::from_porcelain(" A"), Some(EditState::IntentToAdd));
    /// assert_eq!(EditState::from_porcelain("??"), None);
    /// ```
    pub fn from_porcelain(code: &str) -> Option<Self> {
        let mut chars = code.chars();
        let (x, y) = (chars.next()?, chars.next()?);
        match (x, y) {
            ('D', 'D') | ('A', 'U') | ('U', _) | ('D', 'U') | ('A', 'A') => Some(Self::Unmerged),
            ('?', '?') | ('!', '!') | (' ', ' ') => None,
            ('A', _) => Some(Self::NewlyStaged),
            (' ', 'A') => Some(Self::IntentToAdd),
            (' ', _) => Some(Self::Unstaged),
            (_, ' ') => Some(Self::Staged),
            _ => Some(Self::StagedAndUnstaged),
        }
    }
}

impl std::fmt::Display for EditState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Staged => "staged",
            Self::Unstaged => "unstaged",
            Self::StagedAndUnstaged => "staged and unstaged",
            Self::IntentToAdd => "intent-to-add",
            Self::NewlyStaged => "newly staged",
            Self::Unmerged => "unmerged: a merge conflict",
        })
    }
}

/// One index entry of a path: an unmerged path has one per stage, and an
/// intent-to-add entry (`git add -N`) is restored with `git add -N`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IndexEntry {
    mode: String,
    oid: String,
    stage: String,
    intent_to_add: bool,
}

/// The checkout holding the guard's directory and its index, read at the
/// first recorded write.
struct Checkout {
    top: PathBuf,
    /// The whole index: path → its entries, every stage.
    index: BTreeMap<String, Vec<IndexEntry>>,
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
            planning: false,
            closed: false,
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
        }));
        CURRENT.with(|c| c.borrow_mut().push(journal.clone()));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(write));
        CURRENT.with(|c| c.borrow_mut().retain(|j| !Arc::ptr_eq(j, &journal)));
        let result = result.unwrap_or_else(|p| std::panic::resume_unwind(p));
        let edits = lock(&journal)
            .entries
            .iter()
            .filter_map(|e| e.edited.map(|state| (e.path.clone(), state)))
            .collect();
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
/// while it differed from `HEAD`, staged or not, or changed since the
/// writeback last wrote it.
pub fn edits_the_run_did_not_make(paths: &[PathBuf]) -> Vec<(PathBuf, ForeignEdit)> {
    let Some(journal) = CURRENT.with(|c| c.borrow().last().cloned()) else {
        return Vec::new();
    };
    let j = lock(&journal);
    paths
        .iter()
        .filter_map(|p| {
            let p = std::path::absolute(p).unwrap_or_else(|_| p.clone());
            let entry = j.entries.iter().find(|e| e.path == p)?;
            if entry.edited.is_some() {
                return Some((p, ForeignEdit::BeforeTheWriteback));
            }
            let written = entry.written.as_ref()?;
            (std::fs::read(&p).ok().as_ref() != Some(written))
                .then_some((p, ForeignEdit::AfterTheWrite))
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

/// Why a put-back left a file the writeback wrote as it is.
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
    let mut outcome = PutBack::default();
    let mut index_paths: Vec<(PathBuf, String)> = Vec::new();
    // Latest first, so a file recorded under two spellings ends with the
    // bytes its first record read.
    for entry in entries.iter().rev() {
        let current = std::fs::read(&entry.path).ok();
        let result = match &entry.before {
            Before::Unreadable(why) => Err(format!("unreadable before the run: {why}")),
            Before::Absent if current.is_none() => Ok(false),
            Before::Bytes(bytes) if current.as_ref() == Some(bytes) => Ok(false),
            // Something changed the file after the writeback wrote it: its
            // bytes are no longer the run's to put back.
            _ if entry.written.is_some() && current != entry.written => Err(KEPT.to_string()),
            Before::Absent => std::fs::remove_file(&entry.path)
                .map(|()| true)
                .map_err(|e| e.to_string()),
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
            Err(why) => {
                if why == KEPT
                    && let Some(rel) = checkout.as_ref().and_then(|c| rel_in(&c.top, &entry.path))
                {
                    index_paths.push((entry.path.clone(), rel));
                }
                outcome.left.push((entry.path.clone(), why));
            }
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
            Some(entries) => restore_entries(&checkout.top, rel, entries),
            None => git(
                &checkout.top,
                &["update-index", "--force-remove", "--", rel],
            )
            .map(drop),
        };
        match result {
            Ok(()) => {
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
    let mut cmd = super::git_command();
    cmd.arg("-C")
        .arg(top)
        .args(["update-index", "-z", "--index-info"]);
    let out = crate::run::ending_tool_output_with_input(&mut cmd, input.as_bytes())
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(super::shown_git_text(
            String::from_utf8_lossy(&out.stderr).trim(),
            &["update-index", "-z", "--index-info"],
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

fn read_checkout(dir: &Path) -> Option<Checkout> {
    let top = git(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    let top = PathBuf::from(String::from_utf8_lossy(&top).trim());
    let index = read_index(&top).ok()?;
    Some(Checkout { top, index })
}

/// Git's flag for an intent-to-add entry (`CE_INTENT_TO_ADD`, `cache.h`).
const INTENT_TO_ADD: u32 = 1 << 29;

/// The whole index, every stage, through `git ls-files -s -z --debug`: each
/// `<mode> <id> <stage>\t<path>` record ends in a NUL and is followed by
/// its debug lines, the last of them `  size: <n>\tflags: <hex>`.
fn read_index(top: &Path) -> Result<BTreeMap<String, Vec<IndexEntry>>, String> {
    let out = git(top, &["ls-files", "-s", "-z", "--debug"])?;
    Ok(parse_index(&String::from_utf8_lossy(&out)))
}

fn parse_index(text: &str) -> BTreeMap<String, Vec<IndexEntry>> {
    let mut index: BTreeMap<String, Vec<IndexEntry>> = BTreeMap::new();
    let mut pending: Option<(String, IndexEntry)> = None;
    for chunk in text.split('\0') {
        // A chunk is the debug lines of the record before it, then the next
        // record's header (none after the last record).
        // Debug lines are indented and a record starts with its mode, so a
        // path holding `flags: ` is never read as one.
        let debug_at = chunk
            .starts_with("  ")
            .then(|| chunk.find("flags: "))
            .flatten();
        let header = match debug_at {
            Some(at) => {
                let rest = &chunk[at + "flags: ".len()..];
                let (flags, header) = rest.split_once('\n').unwrap_or((rest, ""));
                if let Some((rel, mut entry)) = pending.take() {
                    entry.intent_to_add =
                        u32::from_str_radix(flags.trim(), 16).is_ok_and(|f| f & INTENT_TO_ADD != 0);
                    index.entry(rel).or_default().push(entry);
                }
                header
            }
            None => chunk,
        };
        let Some((meta, rel)) = header.split_once('\t') else {
            continue;
        };
        let mut fields = meta.split(' ');
        if let (Some(mode), Some(oid), Some(stage)) = (fields.next(), fields.next(), fields.next())
        {
            pending = Some((
                rel.to_string(),
                IndexEntry {
                    mode: mode.to_string(),
                    oid: oid.to_string(),
                    stage: stage.to_string(),
                    intent_to_add: false,
                },
            ));
        }
    }
    if let Some((rel, entry)) = pending {
        index.entry(rel).or_default().push(entry);
    }
    index
}

/// How `path` differs from `HEAD` in the index or the working tree, `None`
/// when it does not or when `HEAD` does not hold it (added, intent-to-add,
/// untracked): see [`EditState::from_porcelain`].
fn path_edit_state(top: &Path, path: &Path) -> Option<EditState> {
    let rel = rel_in(top, path)?;
    let out = git(
        top,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=no",
            "--",
            &crate::git::literal_pathspec(&rel),
        ],
    )
    .ok()?;
    let status = String::from_utf8_lossy(&out);
    EditState::from_porcelain(status.get(..2)?)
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
    cmd.arg("-C").arg(dir).args(args);
    let out = crate::run::ending_tool_output(&mut cmd).map_err(|e| e.to_string())?;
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
