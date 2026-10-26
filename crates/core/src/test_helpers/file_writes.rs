//! What a production body writes to disk, for the structural tests that
//! hold every file write to a rule: a dry run writes nothing into dist
//! (`.claude/rules/dry-run-writes-no-dist.md`), and a version writeback
//! records every file before it writes it
//! (`.claude/rules/test-git-hermetic.md`).

use super::test_sources::cached_regex;

/// A file write spelled in place: `fs::write`, `File::create`,
/// `File::create_new`, `create_dir`, `create_dir_all`, `fs::copy`,
/// `fs::rename`, `fs::hard_link`, a `symlink`, a `DirBuilder`, a tempfile
/// `.persist(` / `.persist_noclobber(` onto its final path, or an
/// `OpenOptions` / `File::options` chain opened for writing.
pub const FILE_WRITE: &str = r"\b(?:fs::write|File::create(?:_new)?|create_dir(?:_all)?|fs::copy|fs::rename|fs::hard_link|symlink(?:_file|_dir)?|DirBuilder::new)\s*\(|\.persist(?:_noclobber)?\s*\(|\b(?:OpenOptions::new|File::options)\s*\(\s*\)[^;]*?\.(?:write|append|create|create_new|truncate)\s*\(\s*true";

/// Where each file write in `text` (comments and literals emptied) sits, at
/// or after `start`: every [`FILE_WRITE`] match, and an `OpenOptions`
/// builder bound to a name and set for writing in a statement of its own
/// (`let o = OpenOptions::new(); o.write(true);`).
pub fn file_write_offsets(text: &str, start: usize) -> Vec<usize> {
    let bound_open_options = cached_regex(
        r"\blet\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*(?::[^=]*)?=\s*(?:[A-Za-z_][A-Za-z0-9_]*::)*(?:OpenOptions::new|File::options)\s*\(\s*\)",
    );
    let code = &text[start..];
    let mut at: Vec<usize> = cached_regex(FILE_WRITE)
        .find_iter(code)
        .map(|m| start + m.start())
        .collect();
    for b in bound_open_options.captures_iter(code) {
        let name = &b[1];
        at.extend(
            cached_regex(format!(
                r"\b{name}\s*\.\s*(?:write|append|create|create_new|truncate)\s*\(\s*true"
            ))
            .find_iter(code)
            .map(|m| start + m.start()),
        );
    }
    at.sort_unstable();
    at.dedup();
    at
}

/// The reason for an archive format primitive.
const ARCHIVE_PRIMITIVE: &str = "an archive format writer: it writes the path its caller names, and the archive stage calls it only on a real run";

/// Functions that write the path their caller names, each as (path
/// suffix, impl owner, function, reason). A call of one is a write of the
/// body that makes it, so each caller is held to the gate instead.
pub const WRITE_PRIMITIVES: &[(&str, &str, &str, &str)] = &[
    (
        "core/src/git/tree_guard.rs",
        "",
        "write_recorded",
        "records the path in the writeback guard, then writes the path its caller names; each caller decides whether the run writes",
    ),
    (
        "core/src/fs_atomic.rs",
        "",
        "atomic_write",
        "writes the path its caller names; each caller decides whether the run writes",
    ),
    (
        "core/src/fs_atomic.rs",
        "",
        "atomic_write_str",
        "writes the path its caller names; each caller decides whether the run writes",
    ),
    (
        "core/src/util.rs",
        "",
        "copy_dir_tree",
        "copies into the directory its caller names; each caller decides whether the run writes",
    ),
    (
        "stage-archive/src/formats.rs",
        "",
        "write_tar_archive",
        ARCHIVE_PRIMITIVE,
    ),
    (
        "stage-archive/src/formats.rs",
        "",
        "write_zip_archive",
        ARCHIVE_PRIMITIVE,
    ),
    (
        "stage-archive/src/formats.rs",
        "",
        "create_tar_gz",
        ARCHIVE_PRIMITIVE,
    ),
    (
        "stage-archive/src/formats.rs",
        "",
        "create_tar_xz",
        ARCHIVE_PRIMITIVE,
    ),
    (
        "stage-archive/src/formats.rs",
        "",
        "create_tar_zst",
        ARCHIVE_PRIMITIVE,
    ),
    (
        "stage-archive/src/formats.rs",
        "",
        "create_tar",
        ARCHIVE_PRIMITIVE,
    ),
    (
        "stage-archive/src/formats.rs",
        "",
        "create_zip",
        ARCHIVE_PRIMITIVE,
    ),
];
