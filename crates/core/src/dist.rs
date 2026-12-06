//! Canonical basenames for the sidecar manifests anodizer writes into the
//! `dist/` tree (and the per-`run-<id>/` subdir).
//!
//! Every writer, reader, GitHub-release uploader, split/merge loader, and the
//! determinism-harness preserve allow-list reference these constants instead of
//! repeating the literal. A sidecar rename is then a single-line edit that the
//! compiler propagates everywhere — the writer can never drift from the preserve
//! allow-list that decides which sidecars survive the shard merge (a silent,
//! one-way-release-fatal failure mode when the two disagree).
//!
//! Mirrors the single-source pattern of
//! `crate::config::attestation::AttestationConfig::SUBJECTS_MANIFEST_NAME`.

use std::path::{Path, PathBuf};

/// `dist/metadata.json` — project metadata (name, tag, version, commit, …).
pub const METADATA_JSON: &str = "metadata.json";

/// `dist/artifacts.json` — the per-artifact manifest array.
pub const ARTIFACTS_JSON: &str = "artifacts.json";

/// `dist/context.json` — the preserved-dist context the publish-only path reads.
pub const CONTEXT_JSON: &str = "context.json";

/// `dist/embedded-signatures.json` — the packages a publish-only run signed
/// again or stripped, each with the digest it had in the preserved dist.
pub const EMBEDDED_SIGNATURES_JSON: &str = "embedded-signatures.json";

/// `dist/attestation-outputs.json` — the attestation outputs a publish-only
/// run wrote or removed, each with the digest of the file it left on disk.
pub const ATTESTATION_OUTPUTS_JSON: &str = "attestation-outputs.json";

/// The artifact metadata keys the attest stage sets on its own outputs: the
/// subjects manifest and the in-toto statement.
pub const ATTESTATION_OUTPUT_META: [&str; 2] = ["attestation_subjects", "attestation_statement"];

/// The artifact metadata key the attest stage sets on the in-toto statement.
pub const ATTESTATION_STATEMENT_META: &str = ATTESTATION_OUTPUT_META[1];

/// The artifact metadata key a per-artifact checksum file names its
/// subject's path under.
pub const CHECKSUM_OF_META: &str = "ChecksumOf";

/// `./dist/run-<id>/report.json` — the publish run's replay report.
pub const REPORT_JSON: &str = "report.json";

/// `./dist/run-<id>/rollback.json` — the rollback replay's updated state.
pub const ROLLBACK_JSON: &str = "rollback.json";

/// `./dist/run-<id>/summary.json` — the per-run publish summary.
pub const SUMMARY_JSON: &str = "summary.json";

/// `dist/config.yaml` — the effective config every run writes before any stage
/// produces an artifact.
pub const CONFIG_YAML: &str = "config.yaml";

/// `dist/release-notes.md` — the rendered `--release-notes-tmpl`.
pub const RELEASE_NOTES_MD: &str = "release-notes.md";

/// `dist/matrix.json` — the worker matrix `release --split` writes and
/// `--merge` reconciles each shard against.
pub const MATRIX_JSON: &str = "matrix.json";

/// Directory-name prefix of the per-run `./dist/run-<id>/` subdir. Shared by
/// the writer (`run_dir` in the publish stage) and the run-summary scanner
/// so a prefix rename cannot make the scanner silently return empty — which
/// would strip `tag rollback`'s published-state guard and every run-summary
/// display of all on-disk publish evidence.
pub const RUN_DIR_PREFIX: &str = "run-";

/// Whether `rel`, a path relative to a dist root, is one of a publish run's
/// own records: `run-<id>/report.json`, `rollback.json` or `summary.json`
/// (a `.tmp` sibling included). Every publish run rewrites them, so they
/// describe a run and are no artifact of the preserved dist.
pub fn is_run_record(rel: &str) -> bool {
    let rel = rel.replace('\\', "/");
    let mut parts = rel.rsplit('/');
    let (Some(base), Some(parent)) = (parts.next(), parts.next()) else {
        return false;
    };
    let base = base.strip_suffix(".tmp").unwrap_or(base);
    parent.starts_with(RUN_DIR_PREFIX) && matches!(base, REPORT_JSON | ROLLBACK_JSON | SUMMARY_JSON)
}

/// The directories a `dist/` tree can hold one layout's sidecars in: `dist`
/// itself, then every first-level subdirectory in sorted order.
///
/// A single-crate or lockstep run writes its sidecars and `run-<tag>/` dirs
/// straight into `dist/`; a per-crate workspace run re-anchors each crate onto
/// `dist/<crate>/` and writes them there. A reader that wants the whole run's
/// evidence probes both levels, and does it in one order so two runs over the
/// same tree observe the same sequence — `read_dir` order is undefined.
///
/// Subdirectories that hold nothing the caller wants are simply misses; this
/// answers where to LOOK, not what is there.
pub fn layout_roots(dist: &Path) -> Vec<PathBuf> {
    let mut roots = vec![dist.to_path_buf()];
    if let Ok(entries) = std::fs::read_dir(dist) {
        let mut subdirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        subdirs.sort();
        roots.extend(subdirs);
    }
    roots
}

/// `path` relative to `dist`, compared component by component with any
/// leading `./` left out of both, or `None` when `path` is not under it.
///
/// The default dist is written `./dist` while the artifact registry stores
/// `dist/<file>`, so a plain `strip_prefix` finds no artifact under it.
pub fn under_dist<'a>(path: &'a Path, dist: &Path) -> Option<&'a Path> {
    fn without_cur_dir(p: &Path) -> std::path::Components<'_> {
        let mut c = p.components();
        while c.as_path().starts_with(".") {
            c.next();
        }
        c
    }
    without_cur_dir(path)
        .as_path()
        .strip_prefix(without_cur_dir(dist).as_path())
        .ok()
}

/// `path` relative to `dist` as [`under_dist`] gives it, and, for a path the
/// spelling does not place there, as the filesystem does: both resolved
/// through their symlinks, a missing file through its directory.
///
/// A manifest written with absolute paths names a directory as the caller
/// spelled it, while a relative dist resolves through the working directory
/// the system reports; on macOS `/var` and `/tmp` are symlinks into
/// `/private`, so the two spellings of one directory share no prefix.
pub fn under_dist_resolved(path: &Path, dist: &Path) -> Option<PathBuf> {
    use crate::path_util::canonicalize;
    if let Some(rel) = under_dist(path, dist) {
        return Some(rel.to_path_buf());
    }
    if !path.is_absolute() {
        return None;
    }
    let resolved = canonicalize(path)
        .ok()
        .or_else(|| Some(canonicalize(path.parent()?).ok()?.join(path.file_name()?)))?;
    let dist = canonicalize(dist).ok()?;
    resolved.strip_prefix(dist).ok().map(Path::to_path_buf)
}

/// `path` as a record of `dist` names it: relative to the dist root with
/// `/` separators, or the path as given when it is not under the root.
pub fn dist_relative(path: &Path, dist: &Path) -> String {
    under_dist(path, dist)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_path_spelled_through_a_symlink_is_found_under_the_dist_it_resolves_to() {
        let tmp = tempfile::tempdir().unwrap();
        let real = crate::path_util::canonicalize(tmp.path())
            .unwrap()
            .join("real");
        std::fs::create_dir_all(real.join("dist/linux")).unwrap();
        std::fs::write(real.join("dist/linux/app.deb"), b"deb").unwrap();
        let link = real.parent().unwrap().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let dist = real.join("dist");

        let through_link = link.join("dist/linux/app.deb");
        assert_eq!(under_dist(&through_link, &dist), None);
        assert_eq!(
            under_dist_resolved(&through_link, &dist).as_deref(),
            Some(Path::new("linux/app.deb"))
        );
        // A file an earlier run removed is placed through its directory.
        assert_eq!(
            under_dist_resolved(&link.join("dist/linux/gone.json"), &dist).as_deref(),
            Some(Path::new("linux/gone.json"))
        );
        assert_eq!(
            under_dist_resolved(&real.join("dist/linux/app.deb"), &dist).as_deref(),
            Some(Path::new("linux/app.deb"))
        );
        assert_eq!(under_dist_resolved(&link.join("elsewhere/x"), &dist), None);
        assert_eq!(
            under_dist_resolved(Path::new("target/x"), Path::new("./dist")),
            None
        );
    }

    #[test]
    fn a_run_record_is_told_from_an_artifact() {
        for rel in [
            "run-v0.1.0/summary.json",
            "run-v0.1.0/report.json",
            "run-v0.1.0/rollback.json",
            "run-v0.1.0/summary.json.tmp",
            "app/run-app-v1.0.0/summary.json",
            "app\\run-app-v1.0.0\\report.json",
        ] {
            assert!(is_run_record(rel), "{rel} is a run record");
        }
        for rel in [
            "summary.json",
            "run-v0.1.0/app.tar.gz",
            "release/summary.json",
            "run-v0.1.0/determinism.json",
            "app.tar.gz",
        ] {
            assert!(!is_run_record(rel), "{rel} is no run record");
        }
    }

    /// Test the on-disk basenames. The whole module exists to stop a
    /// writer/reader rename from silently desyncing a sidecar; a typo in a
    /// const here would propagate that typo everywhere, so the literal
    /// values are asserted directly.
    #[test]
    fn sidecar_basenames_are_stable() {
        assert_eq!(METADATA_JSON, "metadata.json");
        assert_eq!(ARTIFACTS_JSON, "artifacts.json");
        assert_eq!(CONTEXT_JSON, "context.json");
        assert_eq!(REPORT_JSON, "report.json");
        assert_eq!(ROLLBACK_JSON, "rollback.json");
        assert_eq!(SUMMARY_JSON, "summary.json");
        assert_eq!(RUN_DIR_PREFIX, "run-");
    }

    /// The two dist layouts are probed in one fixed order — the root first,
    /// then each crate subdirectory sorted — so a reader scanning the tree twice
    /// sees the same sequence and a per-crate run's evidence is never missed.
    #[test]
    fn layout_roots_lists_the_root_then_sorted_subdirs() {
        let tmp = tempfile::tempdir().expect("tempdir for dist layout");
        for name in ["zeta", "alpha", "mid"] {
            std::fs::create_dir(tmp.path().join(name)).expect("create crate subdir");
        }
        std::fs::write(tmp.path().join(ARTIFACTS_JSON), "[]").expect("write a sidecar file");

        assert_eq!(
            layout_roots(tmp.path()),
            vec![
                tmp.path().to_path_buf(),
                tmp.path().join("alpha"),
                tmp.path().join("mid"),
                tmp.path().join("zeta"),
            ]
        );
    }

    /// The default dist is `./dist` and the registry stores `dist/<file>`:
    /// both name the same root.
    #[test]
    fn a_dist_relative_path_reads_past_a_leading_current_directory() {
        for (path, dist) in [
            ("dist/linux/app.deb", "./dist"),
            ("./dist/linux/app.deb", "dist"),
            ("./dist/linux/app.deb", "./dist"),
            ("/abs/dist/linux/app.deb", "/abs/dist"),
        ] {
            assert_eq!(
                dist_relative(Path::new(path), Path::new(dist)),
                "linux/app.deb",
                "{path} under {dist}"
            );
        }
        assert_eq!(
            dist_relative(Path::new("elsewhere/app.deb"), Path::new("./dist")),
            "elsewhere/app.deb"
        );
        assert_eq!(
            dist_relative(Path::new("dist/core/app.deb"), Path::new("./dist/app")),
            "dist/core/app.deb"
        );
    }
}
