//! Writing `<dest>/context.json`: the description of a preserved or prepared
//! dist the publish-only path reads.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use anodizer_core::DeterminismReport;
use anodizer_core::log::StageLogger;
use anyhow::{Context, Result};

use super::entries::{collect_preserved_entries, package_formats};
use super::{PreservedArtifact, PreservedDistContext};

/// Inputs to [`write_preserved_dist_context`]. Bundles the values the
/// harness owns (target list, version hint) so the function signature
/// doesn't grow per added field. The struct is internal to this module
/// plus the harness loop — public visibility kept to `pub(super)` since
/// the harness builds it inline.
pub(in crate::determinism_harness) struct ContextInputs<'a> {
    pub report: &'a DeterminismReport,
    /// Harness's `--targets=<csv>` value — used as a fallback when
    /// `<dest>/artifacts.json` exists but no artifact carries a
    /// `target` field. Pass `None` when the harness ran with no
    /// filter (every configured target).
    pub harness_targets: Option<&'a [String]>,
    /// Fallback version string when `<dest>/metadata.json` is missing
    /// or malformed. Harness pulls this from its own resolved
    /// template vars; passing the empty string is acceptable for
    /// fixture/local runs that don't care about the manifest's
    /// `version` field.
    pub version_hint: &'a str,
    /// The crates the run selected by `--crate` (see
    /// [`PreservedDistContext::selection`]); empty for every crate.
    pub selection: &'a [String],
}

/// Write `<dest>/context.json` describing the preserved artifact set.
///
/// Pulls per-artifact `sha256` + `size_bytes` from the determinism
/// report's `artifacts` array (the harness already hashed every file;
/// re-hashing here would be wasteful). Pulls `targets` from
/// `<dest>/artifacts.json` when present and `version` from
/// `<dest>/metadata.json` (the release pipeline writes both files via
/// `run_post_pipeline` even when the `release` stage is skipped, so
/// they ARE available after a successful harness run). Both reads
/// tolerate missing files and malformed JSON (warn + fall back to
/// harness-supplied defaults) so a corrupted sibling can't kill the
/// manifest write.
///
/// Write is atomic via stage-to-`.tmp` + rename so a mid-write SIGKILL
/// never leaves a truncated `context.json` for a downstream reader to
/// silently mis-deserialize.
pub(in crate::determinism_harness) fn write_preserved_dist_context(
    dest: &Path,
    inputs: ContextInputs<'_>,
    log: &StageLogger,
) -> Result<()> {
    write_dist_context(
        dest,
        Build::Determinism {
            rows: &inputs.report.artifacts,
            targets: inputs.harness_targets,
        },
        &inputs.report.commit,
        inputs.version_hint,
        inputs.selection,
        log,
    )
}

/// Write `<dest>/context.json` for a dist `release --prepare` built, so a
/// later `release --publish-only` reads it as it reads a preserved one.
/// Every file is hashed as it lies on disk; `version` stands in when
/// `<dest>/metadata.json` names none.
pub(crate) fn write_prepared_dist_context(
    dest: &Path,
    commit: &str,
    version: &str,
    selection: &[String],
    log: &StageLogger,
) -> Result<()> {
    write_dist_context(dest, Build::Prepared, commit, version, selection, log)
}

/// What built the dist a context is written for.
#[derive(Clone, Copy)]
pub(in crate::determinism_harness) enum Build<'a> {
    /// `anodizer check determinism --preserve-dist`: `rows` are the hashes
    /// the check already took, by dist-relative path, and `targets` its
    /// `--targets` list.
    Determinism {
        rows: &'a [anodizer_core::ArtifactRow],
        targets: Option<&'a [String]>,
    },
    /// `anodizer release --prepare`.
    Prepared,
}

/// The writer behind [`write_preserved_dist_context`] and
/// [`write_prepared_dist_context`]. A file no row of `build` names is hashed
/// here.
pub(in crate::determinism_harness) fn write_dist_context(
    dest: &Path,
    build: Build<'_>,
    commit: &str,
    version_hint: &str,
    selection: &[String],
    log: &StageLogger,
) -> Result<()> {
    let (rows, harness_targets, determinism_build): (&[anodizer_core::ArtifactRow], _, _) =
        match build {
            Build::Determinism { rows, targets } => (rows, targets, true),
            Build::Prepared => (&[], None, false),
        };
    // dist/artifacts.json: rich per-artifact metadata
    // Optional + tolerant of corruption — fall back to defaults so a
    // malformed sibling JSON can't kill the manifest write.
    let artifacts_json: Option<serde_json::Value> =
        read_optional_json(&dest.join(anodizer_core::dist::ARTIFACTS_JSON), log);
    let mut targets: Vec<String> = artifacts_json
        .as_ref()
        .and_then(|v| v.as_array())
        .map(|arr| {
            let mut seen: BTreeSet<String> = BTreeSet::new();
            for entry in arr {
                if let Some(t) = entry.get("target").and_then(|t| t.as_str())
                    && !t.is_empty()
                {
                    seen.insert(t.to_string());
                }
            }
            seen.into_iter().collect()
        })
        .unwrap_or_default();
    // Fall back to the harness's `--targets=<csv>` list when the
    // production scan produced nothing. Catches the case where the
    // child pipeline produced artifacts.json but no stage tagged
    // artifacts with a target (e.g. archive-only fixture runs).
    if targets.is_empty()
        && let Some(harness_targets) = harness_targets
    {
        let mut sorted: BTreeSet<String> = BTreeSet::new();
        for t in harness_targets {
            if !t.is_empty() {
                sorted.insert(t.clone());
            }
        }
        targets = sorted.into_iter().collect();
    }

    // dist/metadata.json: { project_name, tag, version, commit }
    let version: String =
        match read_optional_json(&dest.join(anodizer_core::dist::METADATA_JSON), log) {
            Some(v) => v
                .get("version")
                .and_then(|s| s.as_str())
                .map(str::to_string)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| version_hint.to_string()),
            None => version_hint.to_string(),
        };

    // Each file under <dest>/**
    // Use the report's recorded hashes when available (the harness
    // already hashed every artifact it discovered; re-hashing here
    // would waste cycles). Index by `ArtifactRow::name`, which is the
    // dist-root-relative path (forward-slash normalized, `dist/` prefix
    // stripped). `collect_preserved_entries` computes the same relative
    // path from `dest` and uses it as the lookup key so multi-arch
    // same-basename files are distinguished.
    let report_by_rel_path: HashMap<String, &anodizer_core::ArtifactRow> =
        rows.iter().map(|a| (a.name.clone(), a)).collect();

    let packages = package_formats(dest, log);
    let mut entries: Vec<PreservedArtifact> = Vec::new();
    collect_preserved_entries(dest, dest, &report_by_rel_path, &packages, &mut entries)?;
    entries.sort_by(|a, b| a.name.cmp(&b.name));

    let ctx = PreservedDistContext {
        artifacts: entries,
        targets,
        version,
        commit: commit.to_string(),
        selection: selection.to_vec(),
        determinism_build,
    };
    let json =
        serde_json::to_string_pretty(&ctx).context("serializing PreservedDistContext to JSON")?;

    // Atomic write: stage to `.tmp` then rename so a mid-write death
    // (OOM, SIGKILL, runner timeout) never leaves a truncated
    // context.json that a publish-only reader would silently
    // mis-deserialize into `Default::default()`-shaped values.
    let ctx_path = dest.join(anodizer_core::dist::CONTEXT_JSON);
    let tmp_path = ctx_path.with_extension("json.tmp");
    std::fs::write(&tmp_path, &json).with_context(|| {
        format!(
            "writing context.json tmp to {}",
            anodizer_core::path_util::display_path(&tmp_path)
        )
    })?;
    std::fs::rename(&tmp_path, &ctx_path).with_context(|| {
        format!(
            "atomically renaming {} → {}",
            anodizer_core::path_util::display_path(&tmp_path),
            anodizer_core::path_util::display_path(&ctx_path)
        )
    })?;
    Ok(())
}

/// Read an optional JSON sibling file. Returns:
/// - `Some(v)` when the file exists and parses cleanly.
/// - `None` when the file is missing OR present but malformed (warn
///   on the latter so the regression is loud, but don't kill the
///   manifest write).
///
/// Drops `Path::exists()` in favor of match-on-`NotFound` to avoid the
/// TOCTOU race where another process deletes the file between the
/// `exists()` check and the `read`.
pub(in crate::determinism_harness) fn read_optional_json(
    path: &Path,
    log: &StageLogger,
) -> Option<serde_json::Value> {
    match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(v) => Some(v),
            Err(e) => {
                log.warn(&format!(
                    "preserved-dist {} present but malformed ({}); \
                     proceeding with harness-supplied defaults",
                    anodizer_core::path_util::display_path(path),
                    e
                ));
                None
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            log.warn(&format!(
                "preserved-dist {} unreadable ({}); proceeding with \
                 harness-supplied defaults",
                anodizer_core::path_util::display_path(path),
                e
            ));
            None
        }
    }
}
