//! Preserved-dist support for `anodizer check determinism --preserve-dist=<path>`.
//!
//! When the harness passes, this module:
//!
//! 1. Copies `<worktree>/dist/**` from run-0 to the operator-supplied
//!    destination ([`preserve_dist_tree`]).
//! 2. After all runs finish without drift, writes
//!    `<dest>/context.json` describing the preserved artifact set
//!    ([`write_preserved_dist_context`]).
//!
//! The publish-only pipeline consumes the resulting tree directly,
//! eliminating the need to recompile every target after the harness
//! has already verified byte-stable output.
//!
//! ## Why a separate module
//!
//! `artifacts.rs` owns per-run *discovery / hashing / dump-prune* — work
//! that runs inside the harness loop. Preserve-dist is end-of-loop work
//! with a different lifecycle (one-shot, runs only on the
//! passing-run-with-flag-set path). Keeping the two concerns split keeps
//! `artifacts.rs` focused and makes the preserve-dist code easier to
//! reason about as an integration boundary with the publish-only path.

use anodizer_core::log::StageLogger;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::Path;

mod context;
mod entries;

pub(crate) use context::write_prepared_dist_context;
pub(super) use context::{ContextInputs, write_preserved_dist_context};

/// One artifact entry in [`PreservedDistContext::artifacts`].
///
/// Schema is a hybrid of the needed fields from
/// `crate::commands::release::split::SplitArtifact` (`name`, `path`)
/// and two harness-specific fields (`sha256`, `size`) the publish-only
/// path uses to verify preserved bytes against the determinism check's
/// recorded hashes before re-signing fires.
///
/// **Cross-format deserialization**: `SplitArtifact` carries
/// `#[serde(default)] sha256: Option<String>` and `#[serde(default)]
/// size: Option<u64>` so a reader that already speaks `SplitContext`
/// can deserialize a `PreservedDistContext` cleanly (extra fields
/// ignored, missing fields default to `None`). The reverse direction
/// works too: deserializing a `SplitArtifact`-shaped entry as a
/// `PreservedArtifact` requires `sha256` / `size` to be present, which
/// they are when written by this module.
///
/// `SplitArtifact` is deliberately NOT reused: the harness
/// runs as a subprocess of `anodizer release` and never instantiates the
/// in-process `Context::artifacts` registry, so it has no `ArtifactKind`
/// / `crate_name` / `metadata` to populate. Replicating just the fields
/// the harness can populate keeps `context.json` honest about what it
/// observed.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PreservedArtifact {
    /// Artifact filename (basename). Field name matches
    /// `SplitArtifact::name`.
    pub name: String,
    /// Path relative to the preserved-dist root (e.g.
    /// `anodizer_0.3.0_linux_amd64.tar.gz` or
    /// `checksums/SHA256SUMS`). Field name matches
    /// `SplitArtifact::path` modulo the relative-vs-absolute axis:
    /// split stores absolute worktree paths, the preserved manifest
    /// stores paths under the preserved-dist root so a downstream
    /// consumer can join against `<dest>/`.
    pub path: String,
    /// SHA256 of the artifact bytes, prefixed `sha256:` (matches the
    /// `DeterminismReport.artifacts[].hash` format so a publish-only
    /// consumer can verify preserved bytes against the determinism
    /// report's recorded hashes without re-deriving the digest).
    pub sha256: String,
    /// File size in bytes.
    pub size: u64,
    /// For a deb, rpm, apk or source rpm the artifacts manifest lists:
    /// `sha256:<hex>` of the package without its embedded signature
    /// (`anodizer_core::package_signature::unsigned_sha256`). A publish run
    /// that signs the package again changes `sha256` and leaves this value,
    /// so a later run over the same dist checks the package against it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsigned_sha256: Option<String>,
}

/// Manifest the `--preserve-dist=<path>` flag emits to
/// `<dest>/context.json` once the harness passes.
///
/// Schema mirrors the needed subset of
/// `crate::commands::release::split::SplitContext`: `artifacts`,
/// `targets`, `version`, `commit`. The publish-only pipeline reads
/// this file to rehydrate `ctx.artifacts` + the per-target matrix
/// before running the sign + publish stages.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PreservedDistContext {
    /// Artifact set the harness preserved. Sorted by `name` so the
    /// JSON output is reproducible across runs.
    pub artifacts: Vec<PreservedArtifact>,
    /// Target triples the harness exercised. Pulled from
    /// `<dest>/artifacts.json:target` (union over all artifacts that
    /// declared one). When that file is missing or empty of targets
    /// (e.g. fixture builds whose stages haven't tagged artifacts
    /// with a `target`), falls back to the `--targets=<csv>` value
    /// passed to the harness so `context.json` always ships with a
    /// non-empty list for the production case.
    pub targets: Vec<String>,
    /// Release version string. Read from `<dest>/metadata.json:version`
    /// (the snapshot/release pipeline writes that file via
    /// `run_post_pipeline`). Falls back to a caller-supplied default
    /// (`Harness::version_hint`) when the JSON is missing /
    /// malformed.
    pub version: String,
    /// Full commit SHA the harness rebuilt — populated by the harness
    /// from its `Harness::commit` field so the manifest is
    /// self-contained (no need to re-resolve from git).
    pub commit: String,
    /// The crates an explicit `--crate` / `--workspace` run selected when it
    /// built this dist, empty for a run over every crate. A publish run of
    /// such a dist carries only part of a shared tag, so it leaves the root
    /// `after:` lane to the run that carries the tag's owner.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selection: Vec<String>,
    /// Set when `anodizer check determinism --preserve-dist` wrote this
    /// file, absent when `anodizer release --prepare` did. The packages of
    /// such a dist carry the check's throwaway signature, so `anodizer
    /// publish` and `anodizer continue` refuse it until `anodizer release
    /// --publish-only` has signed them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub determinism_build: bool,
}

/// Bail before wiping a `dest` that looks like real user data rather
/// than a preserve target.
///
/// Safe-to-wipe cases (return `Ok`):
/// - `dest` does not exist (first run).
/// - `dest` is an empty directory.
/// - `dest` already carries a preserved-dist manifest
///   (`context.json` / `artifacts.json`) — a re-preserve into the same
///   target is intended and idempotent.
///
/// Everything else (a non-empty directory with no manifest, or a path
/// that exists but isn't a directory) is treated as data the operator
/// did not mean to destroy.
fn guard_preserve_dest(dest: &Path) -> Result<()> {
    let meta = match std::fs::symlink_metadata(dest) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "inspecting preserve-dist dest {}",
                    anodizer_core::path_util::display_as_typed(dest)
                )
            });
        }
    };
    if !meta.is_dir() {
        anyhow::bail!(
            "refusing to overwrite --preserve-dist target {}: it exists and is not a directory. \
             Point --preserve-dist at an empty or non-existent directory.",
            anodizer_core::path_util::display_as_typed(dest)
        );
    }
    let mut entries = std::fs::read_dir(dest)
        .with_context(|| {
            format!(
                "reading preserve-dist dest {}",
                anodizer_core::path_util::display_as_typed(dest)
            )
        })?
        .peekable();
    if entries.peek().is_none() {
        return Ok(()); // empty dir — safe
    }
    // Non-empty: only proceed if it's plainly a prior preserve target.
    if dest.join(anodizer_core::dist::CONTEXT_JSON).exists()
        || dest.join(anodizer_core::dist::ARTIFACTS_JSON).exists()
    {
        return Ok(());
    }
    anyhow::bail!(
        "refusing to wipe --preserve-dist target {}: directory is non-empty and does not look like \
         a preserved-dist tree (no context.json / artifacts.json). Point --preserve-dist at an empty \
         or non-existent directory to avoid accidental data loss.",
        anodizer_core::path_util::display_as_typed(dest)
    )
}

/// Copy `<worktree>/dist/**` to `dest`, preserving directory structure.
///
/// Best-effort safety: clear `dest` before populating so a leftover
/// from a prior aborted run can't shadow run-0's actual output. If
/// `dest` doesn't exist yet, the clear is a no-op.
///
/// Run before the per-iteration worktree is destroyed so the preserved
/// bytes survive the harness loop's teardown.
pub(super) fn preserve_dist_tree(worktree_path: &Path, dest: &Path) -> Result<()> {
    let src = worktree_path.join("dist");
    // Refuse to wipe a non-empty `dest` that isn't recognizably a prior
    // preserve target. `--preserve-dist=<dir>` feeds straight into the
    // unconditional `remove_dir_all` below, so a fat-fingered path (a
    // source tree, a home dir) would otherwise be silently destroyed.
    // An empty / non-existent dest is the normal case; a dest that
    // already carries a preserved-dist manifest is a re-run, which may
    // overwrite.
    guard_preserve_dest(dest)?;
    // Clear dest first — defends against a prior aborted preservation
    // attempt that left partial bytes behind. Tolerate NotFound
    // (first-run, dest doesn't exist yet) but report every other
    // error so a permissions/IO failure isn't silently masked into a
    // "preserved tree mingles bytes from two runs" footgun.
    match std::fs::remove_dir_all(dest) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "clearing stale preserved-dist at {}",
                    anodizer_core::path_util::display_as_typed(dest)
                )
            });
        }
    }
    std::fs::create_dir_all(dest).with_context(|| {
        format!(
            "creating preserved-dist root at {}",
            anodizer_core::path_util::display_as_typed(dest)
        )
    })?;
    // src may be absent: the harness ran a build that produced
    // nothing under dist/ (e.g. only `target/...` raw binaries). Keep
    // the dest dir so context.json can still be written — caller writes it
    // post-loop regardless.
    match std::fs::read_dir(&src) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.with_context(|| {
                    format!(
                        "reading entry in {}",
                        anodizer_core::path_util::display_path(&src)
                    )
                })?;
                let name = entry.file_name();
                let src_path = entry.path();
                let dst_path = dest.join(&name);
                let ft = entry.file_type().with_context(|| {
                    format!("stat {}", anodizer_core::path_util::display_path(&src_path))
                })?;
                if ft.is_dir() {
                    copy_dir_recursive(&src_path, &dst_path).with_context(|| {
                        format!(
                            "copying {} → {}",
                            anodizer_core::path_util::display_path(&src_path),
                            anodizer_core::path_util::display_path(&dst_path)
                        )
                    })?;
                } else {
                    std::fs::copy(&src_path, &dst_path).with_context(|| {
                        format!(
                            "copying {} → {}",
                            anodizer_core::path_util::display_path(&src_path),
                            anodizer_core::path_util::display_path(&dst_path)
                        )
                    })?;
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "reading source dir {}",
                    anodizer_core::path_util::display_path(&src)
                )
            });
        }
    }
    Ok(())
}

/// Subdirectory under `<dest>/` where raw build outputs are copied after
/// `preserve_raw_binaries` mirrors them out of the worktree's
/// `target/<triple>/release/` tree. Single source of truth so the
/// manifest rewrite, the disk copy, and downstream consumers all agree
/// on the path prefix.
///
/// Underscore-prefixed (non-hidden) so `actions/upload-artifact@v4`
/// includes it without `include-hidden-files: true`, while still being
/// distinctive enough that a user's archive template writing to
/// `dist/bin/**` won't collide.
pub(crate) const PRESERVED_BIN_SUBDIR: &str = "_preserved-bin";

/// Mirror raw cargo build outputs into the preserved tree so the
/// publish-only `SignStage` can re-sign them under production keys.
///
/// `preserve_dist_tree` copies `<worktree>/dist/**`, which excludes raw
/// build outputs living at `<worktree>/.det-tmp/target/<triple>/release/<file>`
/// (the harness's CARGO_TARGET_DIR override). Those files are what
/// `binary_signs:` operates on, so without preservation publish-only's
/// `SignStage` would either skip them silently or crash on missing files.
///
/// This helper reads the harness child's `dist/artifacts.json` (already
/// copied verbatim into `<dest>/artifacts.json` by `preserve_dist_tree`),
/// reads every Binary-shaped or staticlib/cdylib/cdylib-style entry
/// (`Binary`, `UploadableBinary`, `Library`, `Header`, `CArchive`,
/// `CShared`, `Wasm`), copies `<worktree>/<orig_path>` to
/// `<dest>/_preserved-bin/<triple>/<basename>`, and rewrites the manifest
/// entry's `path` to `dist/_preserved-bin/<triple>/<basename>` so the
/// publish-only loader (`load_artifacts_from_manifest`) re-anchors it
/// onto the preserved tree via its existing `dist/`-prefix strip.
///
/// `UniversalBinary` is deliberately excluded from the kind list:
/// `stage-build`'s universal step writes the lipo'd output into
/// `dist/<crate>_darwin_all/<binname>` (already under `dist/`), so
/// `preserve_dist_tree` already preserves it. Re-rewriting its manifest
/// path here would orphan the original under `dist/<crate>_darwin_all/`
/// and double-preserve the bytes.
///
/// Collision guard: two artifacts sharing `(triple, basename)` would
/// silently overwrite each other under
/// `<dest>/_preserved-bin/<triple>/<basename>`, and the manifest
/// rewrite would point both entries at the same path. It bails with an
/// explanatory error instead, suggesting the user disambiguate via
/// `builds[].binary` in their config.
///
/// Idempotent / tolerant on inputs (missing artifacts.json, missing
/// `target` field, or absent source file degrade to a no-op rather
/// than aborting the preserve) — the publish-only path validates
/// rehydrated artifacts and reports a more actionable error if a
/// gap was tolerated here. The collision guard is the one hard error
/// because there is no actionable downstream check for it.
///
/// Atomic-rename caveat: the staged `.json.tmp` -> `artifacts.json`
/// rename assumes the harness owns the dist tree exclusively during
/// the preserve phase. Concurrent readers would Windows-fail the
/// rename with a sharing violation; in production the harness loop
/// runs single-threaded against `dest` before the publish-only path
/// touches it, so this is safe.
pub(super) fn preserve_raw_binaries(
    worktree_path: &Path,
    dest: &Path,
    log: &StageLogger,
) -> Result<()> {
    let manifest_path = dest.join(anodizer_core::dist::ARTIFACTS_JSON);
    let bytes = match std::fs::read(&manifest_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "reading {} for raw-binary preservation",
                    anodizer_core::path_util::display_path(&manifest_path)
                )
            });
        }
    };
    let mut manifest: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            log.warn(&format!(
                "skipped raw-binary preservation — preserved-dist {} present but malformed ({})",
                anodizer_core::path_util::display_path(&manifest_path),
                e
            ));
            return Ok(());
        }
    };
    let Some(entries) = manifest.as_array_mut() else {
        return Ok(());
    };

    // Track `(triple, basename) -> source_path` so a second entry with
    // the same key bails loudly instead of silently overwriting the
    // first copy.
    let mut copied: HashMap<(String, String), String> = HashMap::new();
    let mut rewrote_any = false;
    for entry in entries.iter_mut() {
        let Some(obj) = entry.as_object_mut() else {
            continue;
        };
        if !is_preservable_raw_kind(obj.get("kind").and_then(|k| k.as_str())) {
            continue;
        }
        let Some(orig_path) = obj.get("path").and_then(|p| p.as_str()).map(str::to_string) else {
            continue;
        };
        let triple = match obj.get("target").and_then(|t| t.as_str()) {
            Some(t) if !t.is_empty() => t.to_string(),
            _ => continue,
        };
        let basename = match std::path::Path::new(&orig_path).file_name() {
            Some(n) => n.to_string_lossy().into_owned(),
            None => continue,
        };
        let src = worktree_path.join(&orig_path);
        if !src.is_file() {
            continue;
        }
        let dst_rel = std::path::PathBuf::from(PRESERVED_BIN_SUBDIR)
            .join(&triple)
            .join(&basename);
        let dst_abs = dest.join(&dst_rel);
        let key = (triple.clone(), basename.clone());
        if let Some(prior_src) = copied.get(&key) {
            anyhow::bail!(
                "preserve_raw_binaries: two artifacts share (target={}, basename={}); \
                 the second copy would silently overwrite the first under {}. \
                 First source: {}; second source: {}. \
                 Disambiguate via the `builds[].binary` name in your config.",
                triple,
                basename,
                anodizer_core::path_util::display_path(&dst_abs),
                prior_src,
                anodizer_core::path_util::display_path(&src)
            );
        }
        if let Some(parent) = dst_abs.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "creating preserved bin dir {}",
                    anodizer_core::path_util::display_path(parent)
                )
            })?;
        }
        std::fs::copy(&src, &dst_abs).with_context(|| {
            format!(
                "copying raw binary {} → {}",
                anodizer_core::path_util::display_path(&src),
                anodizer_core::path_util::display_path(&dst_abs)
            )
        })?;
        copied.insert(key, src.display().to_string());
        // Rewrite the manifest path so publish-only's loader resolves it
        // under the preserved tree. The `dist/` prefix lets
        // `load_artifacts_from_manifest`'s existing strip-and-rejoin
        // logic re-anchor onto whatever dist root publish-only is
        // consuming (flat or per-crate).
        let rewritten = format!("dist/{}", dst_rel.to_string_lossy().replace('\\', "/"));
        obj.insert("path".to_string(), serde_json::Value::String(rewritten));
        rewrote_any = true;
    }

    if !rewrote_any {
        return Ok(());
    }

    let json = serde_json::to_string_pretty(&manifest)
        .context("re-serializing artifacts.json after raw-binary path rewrite")?;
    let tmp_path = manifest_path.with_extension("json.tmp");
    std::fs::write(&tmp_path, &json).with_context(|| {
        format!(
            "writing rewritten manifest tmp to {}",
            anodizer_core::path_util::display_path(&tmp_path)
        )
    })?;
    std::fs::rename(&tmp_path, &manifest_path).with_context(|| {
        format!(
            "atomically renaming {} → {}",
            anodizer_core::path_util::display_path(&tmp_path),
            anodizer_core::path_util::display_path(&manifest_path)
        )
    })?;
    Ok(())
}

/// Curated set of `ArtifactKind`s whose payload lives under
/// `target/<triple>/release/<file>` and therefore needs the
/// preserve-raw-binaries mirror to survive worktree teardown.
///
/// Excludes `UniversalBinary` (the lipo step writes its output under
/// `dist/<crate>_darwin_all/` which `preserve_dist_tree` already
/// preserves verbatim — re-rewriting would orphan-and-double-preserve).
/// Excludes packaged / installer / metadata kinds (they live under
/// `dist/` from the start).
fn is_preservable_raw_kind(kind: Option<&str>) -> bool {
    matches!(
        kind,
        Some(
            "binary"
                | "uploadable_binary"
                | "library"
                | "header"
                | "c_archive"
                | "c_shared"
                | "wasm"
        )
    )
}

/// Recursive directory copy with predictable semantics — files via
/// `std::fs::copy`, directories created on demand. Symlinks are
/// dereferenced (harness output should not contain symlinks; this is
/// defensive).
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst).with_context(|| {
        format!(
            "creating destination dir {}",
            anodizer_core::path_util::display_path(dst)
        )
    })?;
    for entry in std::fs::read_dir(src).with_context(|| {
        format!(
            "reading source dir {}",
            anodizer_core::path_util::display_path(src)
        )
    })? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            // is_file() OR symlink dereferenced via fs::copy. fs::copy
            // follows symlinks and copies content, which is what a hermetic
            // preserved artifact set needs.
            std::fs::copy(&src_path, &dst_path).with_context(|| {
                format!(
                    "copying {} → {}",
                    anodizer_core::path_util::display_path(&src_path),
                    anodizer_core::path_util::display_path(&dst_path)
                )
            })?;
        }
    }
    Ok(())
}

/// Remove the preserved-dist tree after drift detection. Best-effort —
/// IO failures are warned rather than propagated so a stale preserved
/// tree never blocks the determinism report from being written. The
/// determinism check's exit code already encodes the drift; an
/// operator who needs to investigate can `rm -rf` the path manually.
pub(super) fn remove_preserved_on_drift(dest: &Path, log: &StageLogger) {
    match std::fs::remove_dir_all(dest) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            log.warn(&format!(
                "failed to remove preserved-dist `{}` after drift detection: {}",
                anodizer_core::path_util::display_as_typed(dest),
                e
            ));
        }
    }
}

#[cfg(test)]
mod tests;
