use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use anodizer_core::log::StageLogger;
use anodizer_core::path_util::display_under_root;

/// Synchronize the `[package].version` field in a crate's Cargo.toml to the
/// given version string.  Skips writing if the version already matches, and
/// leaves a manifest that inherits `version.workspace = true` as written.
/// In dry-run mode, logs what would happen without modifying the file.
///
/// `crate_path` is the crate directory as the config spells it (repo-root
/// relative; `.` for the root crate) and `root` is the repo it is resolved
/// against — the manifest IO uses the joined path, every message prints the
/// repo-relative one, so a bump run from a subdirectory or a CI scratch
/// checkout reports the same paths the user's config carries.
pub fn sync_version(
    root: &Path,
    crate_path: &str,
    version: &str,
    dry_run: bool,
    log: &StageLogger,
) -> Result<()> {
    let cargo_toml_path = root.join(crate_path).join("Cargo.toml");
    let shown = display_under_root(root, &cargo_toml_path);
    let content = std::fs::read_to_string(&cargo_toml_path)
        .with_context(|| format!("failed to read {shown}"))?;

    let mut doc = content
        .parse::<toml_edit::DocumentMut>()
        .with_context(|| format!("failed to parse {shown}"))?;

    // `version.workspace = true` takes the workspace's version: writing a
    // literal here would end the inheritance, and writing the workspace's
    // field would move every other member that inherits it.
    if doc
        .get("package")
        .and_then(|p| p.get("version"))
        .and_then(|v| v.get("workspace"))
        .is_some()
    {
        if let Some(inherited) =
            anodizer_core::config::inherited_package_version(&root.join(crate_path))
            && inherited != version
        {
            anyhow::bail!(
                "cannot set the version to {version}: {}",
                anodizer_core::config::inherited_version_conflict(&shown, &inherited)
            );
        }
        log.verbose(&format!(
            "{shown} inherits its version from the workspace; left as written"
        ));
        return Ok(());
    }

    let current_version = doc
        .get("package")
        .and_then(|p| p.get("version"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    if current_version == version {
        log.verbose(&format!(
            "{} already at version {}",
            display_under_root(root, &root.join(crate_path)),
            version
        ));
        return Ok(());
    }

    if dry_run {
        log.status(&format!(
            "(dry-run) would sync version in {} from {} to {}",
            shown, current_version, version
        ));
        return Ok(());
    }

    // Update the version
    doc["package"]["version"] = toml_edit::value(version);

    std::fs::write(&cargo_toml_path, doc.to_string())
        .with_context(|| format!("failed to write {shown}"))?;

    log.status(&format!(
        "updated {} from {} to {}",
        shown, current_version, version
    ));

    Ok(())
}

/// Read the current `[package].version` from a crate's Cargo.toml, falling back
/// to `"0.0.0"` when the manifest has no literal `[package].version` (e.g. a
/// virtual or workspace-inheriting manifest).
///
/// `root` is the repo the crate directory is resolved against; every error this
/// raises names the manifest relative to it, because these errors appear
/// verbatim in `check version-files` findings a human reads.
pub fn read_cargo_version(root: &Path, crate_path: &str) -> Result<String> {
    Ok(read_cargo_version_opt(root, crate_path)?.unwrap_or_else(|| "0.0.0".to_string()))
}

/// Read a crate's `[package].version` from its Cargo.toml, returning `None`
/// when the manifest declares no version on either its own table or (for
/// `version.workspace = true`) the workspace root's.
///
/// Unlike [`read_cargo_version`] this does NOT substitute a `"0.0.0"` sentinel:
/// callers that must distinguish "no version declared here" from a real version
/// (e.g. a coherence check comparing sibling versions) need the absence
/// preserved so a versionless member is skipped rather than compared as
/// `0.0.0`.
pub fn read_cargo_version_opt(root: &Path, crate_path: &str) -> Result<Option<String>> {
    let crate_dir = root.join(crate_path);
    let cargo_toml_path = crate_dir.join("Cargo.toml");
    let shown = display_under_root(root, &cargo_toml_path);
    // Read and parse here only to report a missing or malformed manifest BY
    // PATH — `check version-files` prints these strings to a human, and the
    // shared reader answers `None` for both cases instead. The version itself
    // comes from that reader so workspace inheritance resolves identically
    // everywhere.
    let content = std::fs::read_to_string(&cargo_toml_path)
        .with_context(|| format!("failed to read {shown}"))?;
    content
        .parse::<toml_edit::DocumentMut>()
        .with_context(|| format!("failed to parse {shown}"))?;
    Ok(anodizer_core::config::package_version(&crate_dir))
}

/// Recursively find all Cargo.toml files, excluding root and target dirs.
///
/// A nested directory containing a `Cargo.toml` with a `[workspace]` table is
/// treated as an INDEPENDENT Cargo workspace root and its subtree is NOT
/// descended into: path-dep version pins only resolve within a single Cargo
/// workspace, so a bump in this workspace must never rewrite a pin owned by a
/// sibling workspace on its own release cadence. The starting `root` itself is
/// always descended (its own `[workspace]` is the boundary being scoped to).
fn find_cargo_tomls(
    repo_root: &Path,
    dir: &Path,
    root_toml: &Path,
    out: &mut Vec<std::path::PathBuf>,
    log: &StageLogger,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            // An unreadable subtree may hold a member whose stale path-dep pin
            // this scan exists to rewrite; pruning it silently is the exact
            // drift the function prevents (a stale pin breaks cargo publish /
            // lockstep). Report it like the manifest-read path below.
            log.warn(&format!(
                "version sync: skipping unreadable directory {}: {e}",
                display_under_root(repo_root, dir)
            ));
            return;
        }
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().unwrap_or_default();
            if name == "target" || name == ".git" || name == "dist" {
                continue;
            }
            // A subdirectory that is itself a Cargo workspace root delimits a
            // separate release group; do not cross the boundary.
            if dir_is_workspace_root(&path) {
                continue;
            }
            find_cargo_tomls(repo_root, &path, root_toml, out, log);
        } else if path.file_name().map(|n| n == "Cargo.toml").unwrap_or(false) && path != root_toml
        {
            out.push(path);
        }
    }
}

/// Returns true when `dir/Cargo.toml` declares a `[workspace]` table, marking
/// `dir` as an independent Cargo workspace root.
fn dir_is_workspace_root(dir: &Path) -> bool {
    let manifest = dir.join("Cargo.toml");
    std::fs::read_to_string(&manifest)
        .ok()
        .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
        .map(|doc| doc.get("workspace").is_some())
        .unwrap_or(false)
}

/// Resolve the Cargo workspace root that owns `crate_dir`: the nearest ancestor
/// (including `crate_dir` itself) whose `Cargo.toml` declares a `[workspace]`
/// table, bounded above by `repo_root`. Falls back to `repo_root` when no such
/// ancestor exists (e.g. a flat single-crate repo whose root manifest is a
/// plain `[package]`).
///
/// This is the scoping unit for intra-workspace dependency-pin propagation:
/// path-dep `version` pins are Cargo-workspace-local, so a crate bump may only
/// rewrite pins inside its own workspace, never a sibling group on a different
/// cadence.
pub fn cargo_workspace_root_for(repo_root: &Path, crate_dir: &Path) -> PathBuf {
    let repo_root_canon =
        std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let mut cur = std::fs::canonicalize(crate_dir).unwrap_or_else(|_| crate_dir.to_path_buf());

    loop {
        if dir_is_workspace_root(&cur) {
            return cur;
        }
        if cur == repo_root_canon {
            break;
        }
        match cur.parent() {
            Some(parent) if parent.starts_with(&repo_root_canon) || parent == repo_root_canon => {
                cur = parent.to_path_buf();
            }
            _ => break,
        }
    }
    repo_root_canon
}

/// Update intra-workspace dependency version specs for a given crate name.
///
/// The scan is confined to the Cargo workspace that owns `crate_dir` — the
/// nearest ancestor (bounded by `repo_root`) whose `Cargo.toml` declares a
/// `[workspace]` table. Within that scope, every `[dependencies]`,
/// `[dev-dependencies]`, and `[build-dependencies]` entry that references
/// `crate_name` with a `path` key (a workspace-local dep) has its `version`
/// field updated to match the new version.
///
/// Scoping to the owning Cargo workspace is what keeps a bump in one release
/// group from rewriting a path-dep pin in an independent group on a separate
/// cadence: path-dep `version` pins only resolve within a single Cargo
/// workspace, so a sibling workspace's pins are never in this crate's scope.
///
/// Returns a list of modified file paths (for staging).
pub fn sync_workspace_deps(
    repo_root: &Path,
    crate_dir: &Path,
    crate_name: &str,
    version: &str,
    dry_run: bool,
    log: &StageLogger,
) -> Result<Vec<String>> {
    let mut modified = Vec::new();
    let scope_root = cargo_workspace_root_for(repo_root, crate_dir);

    // Find all Cargo.toml files under the owning workspace root, stopping at
    // any nested independent workspace boundary.
    let mut cargo_tomls = Vec::new();
    find_cargo_tomls(
        repo_root,
        &scope_root,
        &scope_root.join("Cargo.toml"),
        &mut cargo_tomls,
        log,
    );

    for path in &cargo_tomls {
        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) => {
                // An unreadable manifest may hold a path-dep pin to the bumped
                // crate; skipping it silently would ship a stale version pin.
                log.warn(&format!(
                    "version sync: skipping unreadable manifest {}: {e}",
                    display_under_root(repo_root, path)
                ));
                continue;
            }
        };
        let mut doc = match content.parse::<toml_edit::DocumentMut>() {
            Ok(d) => d,
            Err(e) => {
                log.warn(&format!(
                    "version sync: skipping unparseable manifest {}: {e}",
                    display_under_root(repo_root, path)
                ));
                continue;
            }
        };

        let mut changed = false;
        for section in &["dependencies", "dev-dependencies", "build-dependencies"] {
            let needs_update = doc
                .get(section)
                .and_then(|d| d.as_table())
                .and_then(|deps| deps.get(crate_name))
                .map(|dep| {
                    let has_path = dep.get("path").is_some();
                    let cur_ver = dep.get("version").and_then(|v| v.as_str());
                    has_path && cur_ver.is_some_and(|v| v != version)
                })
                .unwrap_or(false);

            if needs_update {
                let dep = &mut doc[section][crate_name];
                if let Some(tbl) = dep.as_inline_table_mut() {
                    tbl.insert("version", version.into());
                } else if let Some(tbl) = dep.as_table_mut() {
                    tbl.insert("version", toml_edit::Item::Value(version.into()));
                }
                changed = true;
            }
        }

        if changed {
            let path_str = path.to_string_lossy().to_string();
            if dry_run {
                log.status(&format!(
                    "(dry-run) would sync {} dep version in {}",
                    crate_name,
                    display_under_root(repo_root, path)
                ));
            } else {
                std::fs::write(path, doc.to_string()).with_context(|| {
                    format!("failed to write {}", display_under_root(repo_root, path))
                })?;
                log.status(&format!(
                    "updated {} dep in {}",
                    crate_name,
                    display_under_root(repo_root, path)
                ));
            }
            modified.push(path_str);
        }
    }

    Ok(modified)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anodizer_core::log::Verbosity;

    fn test_logger() -> StageLogger {
        StageLogger::new("build", Verbosity::Normal)
    }

    /// A member declaring `version.workspace = true` HAS the workspace's
    /// version; reading it as "no version" reported a versionless crate and
    /// made the caller substitute a `0.0.0` sentinel.
    #[test]
    fn an_inheriting_member_reads_the_workspace_version() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/core\"]\n\n[workspace.package]\nversion = \"2.4.6\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(tmp.path().join("crates/core")).unwrap();
        std::fs::write(
            tmp.path().join("crates/core/Cargo.toml"),
            "[package]\nname = \"core\"\nversion.workspace = true\n",
        )
        .unwrap();

        assert_eq!(
            read_cargo_version_opt(tmp.path(), "crates/core").unwrap(),
            Some("2.4.6".to_string())
        );
        assert_eq!(
            read_cargo_version(tmp.path(), "crates/core").unwrap(),
            "2.4.6"
        );
        assert_eq!(
            anodizer_core::config::package_version(&tmp.path().join("crates/core")),
            Some("2.4.6".to_string())
        );
    }

    /// A member inheriting the workspace version keeps `version.workspace =
    /// true`, on a real run and a dry run alike.
    #[test]
    fn an_inheriting_member_is_left_as_written() {
        for form in ["version.workspace = true", "version = { workspace = true }"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            std::fs::write(
                root.join("Cargo.toml"),
                "[workspace]\nmembers = [\"crates/core\"]\n[workspace.package]\nversion = \"1.3.0\"\n",
            )
            .unwrap();
            std::fs::create_dir_all(root.join("crates/core")).unwrap();
            let manifest = format!("[package]\nname = \"core\"\n{form}\n");
            std::fs::write(root.join("crates/core/Cargo.toml"), &manifest).unwrap();
            for dry_run in [false, true] {
                sync_version(root, "crates/core", "1.3.0", dry_run, &test_logger()).unwrap();
                assert_eq!(
                    std::fs::read_to_string(root.join("crates/core/Cargo.toml")).unwrap(),
                    manifest,
                    "{form}, dry_run={dry_run}"
                );
            }
        }
    }

    /// A bump of an inheriting member to a version the workspace does not
    /// hold is refused in both modes: a literal would end the inheritance,
    /// and leaving the manifest alone would build the old version under the
    /// new tag.
    #[test]
    fn an_inheriting_member_bumped_past_the_workspace_version_is_refused() {
        for form in ["version.workspace = true", "version = { workspace = true }"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let workspace =
                "[workspace]\nmembers = [\"core\"]\n[workspace.package]\nversion = \"0.1.0\"\n";
            std::fs::write(root.join("Cargo.toml"), workspace).unwrap();
            std::fs::create_dir_all(root.join("core")).unwrap();
            let manifest = format!("[package]\nname = \"core\"\n{form}\n");
            std::fs::write(root.join("core/Cargo.toml"), &manifest).unwrap();
            for dry_run in [false, true] {
                let err = sync_version(root, "core", "0.1.1", dry_run, &test_logger()).unwrap_err();
                assert_eq!(
                    format!("{err:#}"),
                    "cannot set the version to 0.1.1: core/Cargo.toml takes its version from \
                     [workspace.package].version (0.1.0) through `version.workspace = true`, so \
                     a bump of this crate alone cannot change the version cargo builds; write \
                     the crate's own `version = \"0.1.0\"` in core/Cargo.toml",
                    "{form}, dry_run={dry_run}"
                );
                assert_eq!(
                    std::fs::read_to_string(root.join("core/Cargo.toml")).unwrap(),
                    manifest
                );
                assert_eq!(
                    std::fs::read_to_string(root.join("Cargo.toml")).unwrap(),
                    workspace
                );
            }
        }
    }

    #[test]
    fn test_sync_version_updates_cargo_toml() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_toml = tmp.path().join("Cargo.toml");
        std::fs::write(
            &cargo_toml,
            r#"[package]
name = "my-crate"
version = "0.1.0"
edition = "2024"
"#,
        )
        .unwrap();

        sync_version(tmp.path(), ".", "1.2.3", false, &test_logger()).unwrap();

        let updated = std::fs::read_to_string(&cargo_toml).unwrap();
        let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(doc["package"]["version"].as_str().unwrap(), "1.2.3");
    }

    #[test]
    fn test_sync_version_skips_when_already_correct() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_toml = tmp.path().join("Cargo.toml");
        let original = r#"[package]
name = "my-crate"
version = "1.2.3"
edition = "2024"
"#;
        std::fs::write(&cargo_toml, original).unwrap();

        sync_version(tmp.path(), ".", "1.2.3", false, &test_logger()).unwrap();

        // File should be unchanged
        let content = std::fs::read_to_string(&cargo_toml).unwrap();
        assert_eq!(content, original);
    }

    #[test]
    fn test_sync_version_dry_run_does_not_modify() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_toml = tmp.path().join("Cargo.toml");
        let original = r#"[package]
name = "my-crate"
version = "0.1.0"
edition = "2024"
"#;
        std::fs::write(&cargo_toml, original).unwrap();

        sync_version(tmp.path(), ".", "2.0.0", true, &test_logger()).unwrap();

        // File should be unchanged in dry-run mode
        let content = std::fs::read_to_string(&cargo_toml).unwrap();
        assert_eq!(content, original);
    }

    /// Every message `sync_version` prints names the manifest the way the config
    /// spells it, whatever absolute tree the run happens to sit in: an absolute
    /// path leaks a CI scratch directory into the line directly above the
    /// repo-relative `version_files` lines.
    #[test]
    fn sync_version_messages_are_repo_relative() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("crates/app")).unwrap();
        std::fs::write(
            root.join("crates/app/Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        let shapes: Vec<(bool, &str, &str)> = vec![
            (
                true,
                "0.2.0",
                "(dry-run) would sync version in crates/app/Cargo.toml from 0.1.0 to 0.2.0",
            ),
            (
                false,
                "0.2.0",
                "updated crates/app/Cargo.toml from 0.1.0 to 0.2.0",
            ),
            (false, "0.2.0", "crates/app already at version 0.2.0"),
        ];
        for (dry_run, version, expected) in shapes {
            let (log, capture) =
                StageLogger::with_capture("build", anodizer_core::log::Verbosity::Verbose);
            sync_version(root, "crates/app", version, dry_run, &log).unwrap();
            let messages: Vec<String> =
                capture.all_messages().into_iter().map(|(_, m)| m).collect();
            assert!(
                messages.iter().any(|m| m == expected),
                "expected {expected:?}, got {messages:?}"
            );
            assert!(
                !messages
                    .iter()
                    .any(|m| m.contains(&root.display().to_string())),
                "an absolute path leaked: {messages:?}"
            );
        }
    }

    /// The dep-propagation half of the family prints repo-relative manifests
    /// too — it already knew the repo root, and printed the absolute path anyway.
    #[test]
    fn sync_workspace_deps_messages_are_repo_relative() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("core")).unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"core\", \"app\"]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("core/Cargo.toml"),
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("app/Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n             [dependencies]\ncore = { path = \"../core\", version = \"0.1.0\" }\n",
        )
        .unwrap();

        for (dry_run, expected) in [
            (
                true,
                "(dry-run) would sync core dep version in app/Cargo.toml",
            ),
            (false, "updated core dep in app/Cargo.toml"),
        ] {
            let (log, capture) =
                StageLogger::with_capture("build", anodizer_core::log::Verbosity::Verbose);
            sync_workspace_deps(root, &root.join("core"), "core", "0.2.0", dry_run, &log).unwrap();
            let messages: Vec<String> =
                capture.all_messages().into_iter().map(|(_, m)| m).collect();
            assert!(
                messages.iter().any(|m| m == expected),
                "expected {expected:?}, got {messages:?}"
            );
            assert!(
                !messages
                    .iter()
                    .any(|m| m.contains(&root.display().to_string())),
                "an absolute path leaked: {messages:?}"
            );
        }
    }

    #[test]
    fn read_cargo_version_opt_distinguishes_present_from_absent() {
        let tmp = tempfile::tempdir().unwrap();

        // Literal version present → Some(version).
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"x\"\nversion = \"0.3.1\"\n",
        )
        .unwrap();
        assert_eq!(
            read_cargo_version_opt(tmp.path(), ".").unwrap().as_deref(),
            Some("0.3.1")
        );

        // Workspace-inheriting / no literal version → None (NOT the 0.0.0
        // sentinel `read_cargo_version` substitutes).
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"x\"\nversion.workspace = true\n",
        )
        .unwrap();
        assert_eq!(read_cargo_version_opt(tmp.path(), ".").unwrap(), None);
        assert_eq!(read_cargo_version(tmp.path(), ".").unwrap(), "0.0.0");
    }

    #[test]
    fn test_sync_version_missing_cargo_toml_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let result = sync_version(tmp.path(), ".", "1.0.0", false, &test_logger());
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("failed to read"),
            "error should mention read failure, got: {err}"
        );
    }

    fn write_toml(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn version_of_dep(manifest: &Path, section: &str, dep: &str) -> Option<String> {
        let doc = std::fs::read_to_string(manifest)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        doc.get(section)
            .and_then(|s| s.get(dep))
            .and_then(|d| d.get("version"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }

    /// Two independent Cargo workspaces under one repo root. Group B
    /// path-depends on group A's crate. Bumping group A's crate must rewrite
    /// the within-group-A dependent's pin but MUST NOT touch group B's pin —
    /// B is on a separate release cadence.
    #[test]
    fn test_sync_workspace_deps_does_not_cross_workspace_boundary() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();

        // Group A: its own Cargo workspace at group-a/.
        write_toml(
            &root.join("group-a/Cargo.toml"),
            "[workspace]\nmembers = [\"core\", \"app\"]\n",
        );
        write_toml(
            &root.join("group-a/core/Cargo.toml"),
            "[package]\nname = \"a-core\"\nversion = \"0.1.0\"\n",
        );
        // Within-group-A dependent: pins a-core via path+version.
        write_toml(
            &root.join("group-a/app/Cargo.toml"),
            "[package]\nname = \"a-app\"\nversion = \"0.1.0\"\n\n\
             [dependencies]\na-core = { path = \"../core\", version = \"0.1.0\" }\n",
        );

        // Group B: a SEPARATE Cargo workspace at group-b/, on its own cadence,
        // that also path-depends on group A's a-core.
        write_toml(
            &root.join("group-b/Cargo.toml"),
            "[workspace]\nmembers = [\"b\"]\n",
        );
        write_toml(
            &root.join("group-b/b/Cargo.toml"),
            "[package]\nname = \"b-crate\"\nversion = \"9.9.9\"\n\n\
             [dependencies]\na-core = { path = \"../../group-a/core\", version = \"0.1.0\" }\n",
        );

        let crate_dir = root.join("group-a/core");
        let modified =
            sync_workspace_deps(root, &crate_dir, "a-core", "0.2.0", false, &test_logger())
                .unwrap();

        // Within-group-A dependent IS updated.
        assert_eq!(
            version_of_dep(
                &root.join("group-a/app/Cargo.toml"),
                "dependencies",
                "a-core"
            )
            .as_deref(),
            Some("0.2.0"),
            "within-group-A dependent's pin must be propagated"
        );

        // Group B's pin is UNTOUCHED — bumping group A never rewrites group B.
        assert_eq!(
            version_of_dep(&root.join("group-b/b/Cargo.toml"), "dependencies", "a-core").as_deref(),
            Some("0.1.0"),
            "independent group B's pin must NOT be rewritten by a group-A bump"
        );

        // The modified list reflects only the in-scope manifest.
        // modified paths use the host separator; compare slash-normalized.
        let fwd = |m: &str| m.replace('\\', "/");
        assert!(
            modified.iter().any(|m| {
                let m = fwd(m);
                m.contains("group-a") && m.ends_with("app/Cargo.toml")
            }),
            "group-a/app should be reported modified, got {modified:?}"
        );
        assert!(
            !modified.iter().any(|m| fwd(m).contains("group-b")),
            "no group-b manifest should be reported modified, got {modified:?}"
        );
    }

    /// Regression guard: a single flat Cargo workspace still propagates pins to
    /// every sibling member (within-group propagation must be preserved).
    #[test]
    fn test_sync_workspace_deps_single_workspace_propagates() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();

        write_toml(
            &root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"core\", \"cli\"]\n",
        );
        write_toml(
            &root.join("core/Cargo.toml"),
            "[package]\nname = \"core\"\nversion = \"1.0.0\"\n",
        );
        write_toml(
            &root.join("cli/Cargo.toml"),
            "[package]\nname = \"cli\"\nversion = \"1.0.0\"\n\n\
             [dependencies]\ncore = { path = \"../core\", version = \"1.0.0\" }\n",
        );

        let crate_dir = root.join("core");
        sync_workspace_deps(root, &crate_dir, "core", "1.1.0", false, &test_logger()).unwrap();

        assert_eq!(
            version_of_dep(&root.join("cli/Cargo.toml"), "dependencies", "core").as_deref(),
            Some("1.1.0"),
            "sibling member's pin must be propagated within a single workspace"
        );
    }

    /// Mutation-effective guard for the `find_cargo_tomls` boundary-stop:
    /// a nested INDEPENDENT workspace under the bumped crate's own workspace
    /// root. Here `cargo_workspace_root_for` resolves to the root workspace, so
    /// the scan reads the whole root tree and DOES encounter `nested/` — only
    /// the boundary-stop (`if dir_is_workspace_root(&path) { continue; }`)
    /// prevents the nested workspace's pin from being rewritten. Without that
    /// line this test fails (the nested pin gets clobbered).
    #[test]
    fn test_sync_workspace_deps_prunes_nested_workspace() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();

        // Root workspace: core + app, plus a nested member glob.
        write_toml(
            &root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"core\", \"app\", \"nested/n\"]\n",
        );
        write_toml(
            &root.join("core/Cargo.toml"),
            "[package]\nname = \"r-core\"\nversion = \"0.1.0\"\n",
        );
        // Same-workspace dependent: pins r-core via path+version.
        write_toml(
            &root.join("app/Cargo.toml"),
            "[package]\nname = \"r-app\"\nversion = \"0.1.0\"\n\n\
             [dependencies]\nr-core = { path = \"../core\", version = \"0.1.0\" }\n",
        );
        // Nested INDEPENDENT workspace under the root, on its own cadence,
        // that also path-depends on the root's r-core.
        write_toml(
            &root.join("nested/Cargo.toml"),
            "[workspace]\nmembers = [\"n\"]\n",
        );
        write_toml(
            &root.join("nested/n/Cargo.toml"),
            "[package]\nname = \"nested-n\"\nversion = \"5.0.0\"\n\n\
             [dependencies]\nr-core = { path = \"../../core\", version = \"0.1.0\" }\n",
        );

        let crate_dir = root.join("core");
        let modified =
            sync_workspace_deps(root, &crate_dir, "r-core", "0.2.0", false, &test_logger())
                .unwrap();

        // Same-workspace dependent IS updated.
        assert_eq!(
            version_of_dep(&root.join("app/Cargo.toml"), "dependencies", "r-core").as_deref(),
            Some("0.2.0"),
            "same-workspace dependent's pin must be propagated"
        );

        // Nested independent workspace's pin is PRUNED by the boundary-stop.
        assert_eq!(
            version_of_dep(&root.join("nested/n/Cargo.toml"), "dependencies", "r-core").as_deref(),
            Some("0.1.0"),
            "nested independent workspace's pin must NOT be rewritten (boundary-stop)"
        );

        // modified paths use the host separator; compare slash-normalized.
        let fwd = |m: &str| m.replace('\\', "/");
        assert!(
            modified.iter().any(|m| {
                let m = fwd(m);
                m.ends_with("app/Cargo.toml") && !m.contains("nested")
            }),
            "root/app should be reported modified, got {modified:?}"
        );
        assert!(
            !modified.iter().any(|m| fwd(m).contains("nested")),
            "no nested manifest should be reported modified, got {modified:?}"
        );
    }
}
