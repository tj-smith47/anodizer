//! How a path stands in git before a version writeback writes it: its
//! edit state against `HEAD` and the checkout's index entries.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::git;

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
    /// The index holds the path as the new name of a rename (`git mv`).
    Renamed,
    /// Neither `HEAD` nor the index holds the path, and git does not
    /// ignore it: every byte of it is the operator's.
    Untracked,
}

impl EditState {
    /// The state a porcelain code names, `None` for a path that holds no
    /// operator change git knows of: ignored (`!!`) or unchanged. An
    /// untracked path (`??`) is [`EditState::Untracked`], a path added in
    /// the index (`A` first, `AM` and `AD` included) or copied (`C` first)
    /// [`EditState::NewlyStaged`], a renamed one (`R` first)
    /// [`EditState::Renamed`], an intent-to-add one (` A`)
    /// [`EditState::IntentToAdd`], and every unmerged pair (`DD`, `AU`,
    /// `UD`, `UA`, `DU`, `AA`, `UU`) [`EditState::Unmerged`].
    ///
    /// ```
    /// use anodizer_core::git::EditState;
    /// assert_eq!(EditState::from_porcelain(" M"), Some(EditState::Unstaged));
    /// assert_eq!(EditState::from_porcelain("AA"), Some(EditState::Unmerged));
    /// assert_eq!(EditState::from_porcelain("A "), Some(EditState::NewlyStaged));
    /// assert_eq!(EditState::from_porcelain(" A"), Some(EditState::IntentToAdd));
    /// assert_eq!(EditState::from_porcelain("R "), Some(EditState::Renamed));
    /// assert_eq!(EditState::from_porcelain("??"), Some(EditState::Untracked));
    /// assert_eq!(EditState::from_porcelain("!!"), None);
    /// ```
    pub fn from_porcelain(code: &str) -> Option<Self> {
        let mut chars = code.chars();
        let (x, y) = (chars.next()?, chars.next()?);
        match (x, y) {
            ('D', 'D') | ('A', 'U') | ('U', _) | ('D', 'U') | ('A', 'A') => Some(Self::Unmerged),
            ('!', '!') | (' ', ' ') => None,
            ('?', '?') => Some(Self::Untracked),
            ('A', _) | ('C', _) => Some(Self::NewlyStaged),
            ('R', _) => Some(Self::Renamed),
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
            Self::Renamed => "renamed",
            Self::Untracked => "untracked",
        })
    }
}

/// One index entry of a path: an unmerged path has one per stage, and an
/// intent-to-add entry (`git add -N`) is restored with `git add -N`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct IndexEntry {
    pub(super) mode: String,
    pub(super) oid: String,
    pub(super) stage: String,
    pub(super) intent_to_add: bool,
}

/// The checkout holding the guard's directory, read at the first recorded
/// write.
pub(super) struct Checkout {
    pub(super) top: PathBuf,
}

pub(super) fn read_checkout(dir: &Path) -> Option<Checkout> {
    let top = git(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    let top = PathBuf::from(String::from_utf8_lossy(&top).trim());
    Some(Checkout { top })
}

/// The index entries of `rel` alone, every stage, as [`read_index`] reads
/// them; empty when the index does not hold it.
pub(super) fn read_path_index(top: &Path, rel: &str) -> Result<Vec<IndexEntry>, String> {
    let out = git(
        top,
        &[
            "ls-files",
            "-s",
            "-z",
            "--debug",
            "--",
            &crate::git::literal_pathspec(rel),
        ],
    )?;
    Ok(parse_index(&String::from_utf8_lossy(&out))
        .remove(rel)
        .unwrap_or_default())
}

/// Git's flag for an intent-to-add entry (`CE_INTENT_TO_ADD`, `cache.h`).
const INTENT_TO_ADD: u32 = 1 << 29;

/// The whole index, every stage, through `git ls-files -s -z --debug`: each
/// `<mode> <id> <stage>\t<path>` record ends in a NUL and is followed by
/// its debug lines, the last of them `  size: <n>\tflags: <hex>`.
pub(super) fn read_index(top: &Path) -> Result<BTreeMap<String, Vec<IndexEntry>>, String> {
    let out = git(top, &["ls-files", "-s", "-z", "--debug"])?;
    Ok(parse_index(&String::from_utf8_lossy(&out)))
}

pub(super) fn parse_index(text: &str) -> BTreeMap<String, Vec<IndexEntry>> {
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
/// when it does not: see [`EditState::from_porcelain`]. An untracked
/// `Cargo.lock` is `None`, since the bump commit leaves it out
/// ([`crate::git::commits::COMMITTED_ONLY_WHEN_TRACKED`]).
pub(super) fn path_edit_state(top: &Path, path: &Path) -> Option<EditState> {
    let rel = rel_in(top, path)?;
    let out = git(
        top,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=all",
            "--",
            &crate::git::literal_pathspec(&rel),
        ],
    )
    .ok()?;
    let status = String::from_utf8_lossy(&out);
    let code = status.get(..2)?;
    match EditState::from_porcelain(code)? {
        EditState::Untracked
            if Path::new(&rel).file_name()
                == Some(std::ffi::OsStr::new(
                    crate::git::commits::COMMITTED_ONLY_WHEN_TRACKED,
                )) =>
        {
            None
        }
        // Limited to one path, status cannot pair a rename's two sides and
        // shows its new name as added; the whole tree's status shows it as
        // renamed.
        EditState::NewlyStaged if renamed_to(top, &rel) => Some(EditState::Renamed),
        state => Some(state),
    }
}

/// Whether the index holds `rel` as the new name of a rename.
fn renamed_to(top: &Path, rel: &str) -> bool {
    let Ok(out) = git(
        top,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=no",
            "--renames",
        ],
    ) else {
        return false;
    };
    let text = String::from_utf8_lossy(&out);
    let mut records = text.split('\0');
    while let Some(record) = records.next() {
        let (Some(code), Some(path)) = (record.get(..2), record.get(3..)) else {
            continue;
        };
        if code.starts_with('R') || code.starts_with('C') {
            // The record's source name follows as a field of its own.
            records.next();
        }
        if code.starts_with('R') && path == rel {
            return true;
        }
    }
    false
}

/// `path` relative to the checkout `top`, in git's `/` spelling.
pub(super) fn rel_in(top: &Path, path: &Path) -> Option<String> {
    let real = |p: &Path| crate::path_util::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let top = real(top);
    let parent = real(path.parent()?);
    let rel = parent.join(path.file_name()?);
    let rel = rel.strip_prefix(&top).ok()?;
    Some(crate::path_util::slash_display(rel))
}
