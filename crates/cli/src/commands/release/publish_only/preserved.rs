use super::*;
use anodizer_core::log::StageLogger;
use anodizer_core::package_signature::PackageFormat;
use anyhow::Result;
use std::path::{Path, PathBuf};

/// Minimal `PreservedDistContext` deserializer. The shape is re-declared
/// here rather than depending on `determinism_harness::preserve`
/// to keep this module decoupled from harness internals — the
/// schema (artifacts + targets + version + commit) is the
/// contract that matters, not the producer module.
///
/// `#[serde(default)]` on every field so a partially-written
/// `context.json` from a buggy producer doesn't kill the load — the
/// downstream artifact-load step is the real gate. Missing fields
/// degrade gracefully (empty targets / version / commit).
#[derive(serde::Deserialize, Debug, Default, Clone)]
pub(super) struct PreservedDistContext {
    #[serde(default)]
    pub(super) artifacts: Vec<PreservedArtifact>,
    #[serde(default)]
    pub(super) targets: Vec<String>,
    #[serde(default)]
    pub(super) version: String,
    #[serde(default)]
    pub(super) commit: String,
    #[serde(default)]
    pub(super) selection: Vec<String>,
}

/// Per-artifact entry in `context.json`: the file's name, its path under
/// the dist root, its SHA256 (`sha256:<hex>`) and byte size as the
/// determinism check recorded them, and for a deb, rpm, apk or source rpm
/// the SHA256 of the package without its embedded signature. A dist
/// preserved by a release before the last field existed carries none.
#[derive(serde::Deserialize, Debug, Default, Clone)]
pub(super) struct PreservedArtifact {
    #[serde(default)]
    pub(super) name: String,
    #[serde(default)]
    pub(super) path: String,
    #[serde(default)]
    pub(super) sha256: String,
    #[serde(default)]
    pub(super) size: u64,
    #[serde(default)]
    pub(super) unsigned_sha256: Option<String>,
}

/// Find every `<base>` and `<stem>-*.json` entry at the dist root
/// (non-recursive), where `base` is the canonical `<stem>.json` basename
/// (an `anodizer_core::dist` const, e.g. [`anodizer_core::dist::CONTEXT_JSON`]).
/// `*.tmp` siblings are skipped — those are leftover atomic-write scratch
/// files from the harness's rename-into-place writer and never represent a
/// committed manifest. Returns the matching paths sorted by filename for
/// reproducible output.
///
/// Single source of truth for the two sharded-manifest families
/// (`context.json` / `context-<shard>.json` and `artifacts.json` /
/// `artifacts-<shard>.json`).
pub(super) fn discover_sharded_manifests(dist: &Path, base: &str) -> Result<Vec<PathBuf>> {
    let entries = std::fs::read_dir(dist).with_context(|| {
        format!(
            "publish-only: reading dist directory {} to discover {} manifests",
            anodizer_core::path_util::display_path(dist),
            base,
        )
    })?;
    // `base` is the canonical `<name>.json` basename; sharded variants
    // swap the extension for `-<shard>.json`.
    let stem = base.strip_suffix(".json").unwrap_or(base);
    let exact = base;
    let prefix = format!("{stem}-");
    let mut found: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| {
            format!(
                "publish-only: reading directory entry under {}",
                anodizer_core::path_util::display_path(dist)
            )
        })?;
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name();
        let name = match name.to_str() {
            Some(n) => n,
            None => continue,
        };
        // Skip the .tmp file the harness's atomic-rename writer may
        // have left behind on a crash mid-write — never represents a
        // committed manifest. Applies uniformly to both manifest
        // families.
        if name.ends_with(".tmp") {
            continue;
        }
        if name == exact || (name.starts_with(&prefix) && name.ends_with(".json")) {
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

/// Scan `dist/` for every `context.json` and `context-*.json` entry at
/// the dist root (non-recursive). Returns the parsed contexts paired
/// with their source paths, sorted by filename for reproducible output.
/// Empty result is an error — `publish-only` cannot proceed without at
/// least one manifest recording the preserved commit.
pub(super) fn discover_preserved_contexts(
    dist: &Path,
) -> Result<Vec<(PathBuf, PreservedDistContext)>> {
    let found = discover_sharded_manifests(dist, anodizer_core::dist::CONTEXT_JSON)?;
    if found.is_empty() {
        anyhow::bail!(
            "publish-only: no context.json (or context-<shard>.json) found at {}. \
             Run `anodizer check determinism --preserve-dist=<dist-dir>` on a \
             determinism check that passed first.",
            anodizer_core::path_util::display_path(dist)
        );
    }
    let mut out: Vec<(PathBuf, PreservedDistContext)> = Vec::with_capacity(found.len());
    for path in found {
        let parsed = load_preserved_context(&path)?;
        out.push((path, parsed));
    }
    Ok(out)
}

/// Scan `dist/` for every `artifacts.json` and `artifacts-*.json` entry
/// at the dist root (non-recursive). Returns paths sorted by filename
/// for reproducible output. May return an empty vec when neither the
/// legacy nor any sharded manifest is present — callers decide whether
/// that's fatal.
pub(super) fn discover_artifacts_manifests(dist: &Path) -> Result<Vec<PathBuf>> {
    discover_sharded_manifests(dist, anodizer_core::dist::ARTIFACTS_JSON)
}

/// Detect the upload-artifact merge-collision symptom: both
/// `<base>.json` AND any `<base>-*.json` exist side-by-side at dist
/// root. That shouldn't happen under either layout — the legacy
/// single-shard mode emits ONLY `<base>.json`, the sharded mode
/// renames into `<base>-<shard>.json` so `merge-multiple: true`
/// won't collide. Both present means an upstream workflow change
/// (or a hand-edited dist) merged shards' un-suffixed manifests
/// over each other and one shard "won" — the surviving file is
/// silently a single shard's view, not the union.
pub(super) fn check_no_unsuffixed_suffixed_collision(dist: &Path, base: &str) -> Result<()> {
    let unsuffixed = dist.join(format!("{base}.json"));
    if !unsuffixed.is_file() {
        return Ok(());
    }
    let entries = std::fs::read_dir(dist).with_context(|| {
        format!(
            "publish-only: scanning {} for sharded {} manifests",
            anodizer_core::path_util::display_path(dist),
            base,
        )
    })?;
    let prefix = format!("{base}-");
    let mut sharded: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name();
        let name = match name.to_str() {
            Some(n) => n,
            None => continue,
        };
        if name.ends_with(".tmp") {
            continue;
        }
        if name.starts_with(&prefix) && name.ends_with(".json") {
            sharded.push(entry.path());
        }
    }
    if !sharded.is_empty() {
        sharded.sort();
        let sharded_display = sharded
            .iter()
            .map(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("<?>")
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!(
            "publish-only: both {base}.json AND sharded {base}-*.json ({sharded_display}) \
             exist at {dist}. This indicates upload-artifact merged shards' \
             un-suffixed {base}.json files over each other before they were \
             properly suffixed — the surviving {base}.json is only one shard's view. \
             Either delete the un-suffixed {base}.json (if the sharded files are \
             authoritative) or delete the sharded files (legacy single-shard mode).",
            base = base,
            sharded_display = sharded_display,
            dist = anodizer_core::path_util::display_path(dist),
        );
    }
    Ok(())
}

/// Fold N per-shard `PreservedDistContext` entries into a single view.
/// Semantics:
/// - `artifacts` — concatenated in shard-name (path) order; duplicates
///   are preserved (a duplicate path across shards is a workflow bug
///   worth reporting downstream).
/// - `targets` — deduped + sorted; the union across all shards.
/// - `version` / `commit` — taken from the first non-empty entry; ALL
///   non-empty values across shards must agree, else this fails closed.
///   An empty `commit` on the merged view is also fatal — without it
///   nothing can prove the preserved bytes match the current release.
///
/// Cross-checks live inside this fold so the merge contract has one
/// home: any caller of `merge_preserved_contexts` receives a view that
/// has already been validated end-to-end. Splitting "merge" and
/// "validate" across two call sites is the bug magnet this prevents.
pub(super) fn merge_preserved_contexts(
    contexts: &[(PathBuf, PreservedDistContext)],
) -> Result<PreservedDistContext> {
    use std::collections::BTreeSet;
    let mut merged = PreservedDistContext::default();
    let mut targets: BTreeSet<String> = BTreeSet::new();
    for (_, c) in contexts {
        if merged.version.is_empty() && !c.version.is_empty() {
            merged.version = c.version.clone();
        }
        if merged.commit.is_empty() && !c.commit.is_empty() {
            merged.commit = c.commit.clone();
        }
        for t in &c.targets {
            targets.insert(t.clone());
        }
        for name in &c.selection {
            if !merged.selection.contains(name) {
                merged.selection.push(name.clone());
            }
        }
        for a in &c.artifacts {
            merged.artifacts.push(PreservedArtifact {
                name: a.name.clone(),
                path: a.path.clone(),
                sha256: a.sha256.clone(),
                size: a.size,
                unsigned_sha256: a.unsigned_sha256.clone(),
            });
        }
    }
    merged.targets = targets.into_iter().collect();

    // Cross-checks (fail closed)
    // Empty merged `commit` means NO shard recorded one. Re-signing
    // without a commit anchor breaks the determinism guarantee: nothing
    // can prove the preserved bytes match the current release.
    if merged.commit.is_empty() {
        anyhow::bail!(
            "publish-only: no context manifest carried a `commit` field. Cannot verify the \
             preserved bytes match the current release; re-run \
             `anodizer check determinism --preserve-dist=...` with a producer that \
             records the commit SHA."
        );
    }
    // Every shard's `commit` MUST agree with the merged value. A
    // mismatch means two shards were preserved from two different
    // release attempts — re-signing across that mix would publish
    // bytes whose determinism guarantee is split across commits.
    for (path, ctx_entry) in contexts {
        if !ctx_entry.commit.is_empty() && ctx_entry.commit != merged.commit {
            anyhow::bail!(
                "publish-only: shard manifest {} records commit {} but the merged set is \
                 anchored at {}. A multi-shard preserved dist must come from a single \
                 release attempt; mixing bytes from different commits would publish \
                 signatures whose determinism-verified state is split.",
                anodizer_core::path_util::display_path(path),
                short_commit_str(&ctx_entry.commit),
                short_commit_str(&merged.commit),
            );
        }
    }
    // Same gate for `version`: a shard mismatch means two different
    // release attempts' contexts were folded together.
    for (path, ctx_entry) in contexts {
        if !ctx_entry.version.is_empty() && ctx_entry.version != merged.version {
            anyhow::bail!(
                "publish-only: shard manifest {} records version {} but the merged set is \
                 anchored at {}. A multi-shard preserved dist must come from a single \
                 release attempt; mixing bytes across versions would publish \
                 signatures whose determinism-verified state is split.",
                anodizer_core::path_util::display_path(path),
                ctx_entry.version,
                merged.version,
            );
        }
    }

    Ok(merged)
}

pub(super) fn load_preserved_context(path: &Path) -> Result<PreservedDistContext> {
    if !path.exists() {
        // The recovery hint uses a literal `<dist-dir>` placeholder
        // rather than interpolating `path.parent()` because the parent
        // for a relative `dist/context.json` would be `.` (or empty),
        // producing the misleading "--preserve-dist=." in the error.
        // A literal placeholder is unambiguous.
        anyhow::bail!(
            "publish-only: missing {}. Run `anodizer check determinism \
             --preserve-dist=<dist-dir>` on a determinism check that passed first.",
            anodizer_core::path_util::display_path(path),
        );
    }
    let bytes = std::fs::read(path).with_context(|| {
        format!(
            "publish-only: read {}",
            anodizer_core::path_util::display_path(path)
        )
    })?;
    let ctx: PreservedDistContext = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "publish-only: parse {} as PreservedDistContext",
            anodizer_core::path_util::display_path(path)
        )
    })?;
    Ok(ctx)
}

/// Filename suffixes whose bytes the publish-only path will replace
/// via `strip_ephemeral_signatures` + the pipeline's `SignStage`.
/// hash-verifying them across shards is meaningless: cosign's ECDSA
/// nonce makes per-shard signatures of identical content diverge by
/// design, and the bytes are discarded before the production keys
/// re-sign anyway. Verifying them would block multi-shard releases on
/// signatures whose mismatch is an architectural feature, not a
/// corruption signal.
///
/// Stays narrow on purpose: `.sig` (cosign / gpg detached signatures),
/// `.asc` (gpg armored signatures), `.pem` (cosign signing certs).
/// Any future ephemeral-output kind should be added here AND the
/// `strip_ephemeral_signatures` filter that consumes it.
pub(super) const EPHEMERAL_SIGNATURE_SUFFIXES: &[&str] = &[".sig", ".asc", ".pem"];

pub(super) fn is_ephemeral_signature_path(path: &str) -> bool {
    EPHEMERAL_SIGNATURE_SUFFIXES
        .iter()
        .any(|suffix| path.ends_with(suffix))
}

/// Cross-check that every artifact recorded in the preserved
/// `context.json` matches the on-disk bytes under `dist_root`: the bytes
/// shipped are the bytes the determinism check compared, whatever happened
/// to the tree between the two jobs.
///
/// Not compared byte for byte:
///
/// | File | Why | Checked instead |
/// |---|---|---|
/// | `.sig`, `.asc`, `.pem` | every signer run writes other bytes, and the publish run removes them and signs again | nothing |
/// | a run record under `run-<id>/` | each publish run rewrites it | nothing |
/// | a deb, rpm, apk or source rpm of `packages` that `embedded-signatures.json` lists | an earlier publish run over this dist replaced or removed the signature inside it | the digest of the package without its signature is the one `context.json` holds for it (the record's own value for a dist preserved before `context.json` carried one), and the recorded preserved digest is one `context.json` holds |
/// | a path of `regenerated`, once `embedded-signatures.json` lists a package | the earlier run wrote it from the packages' new digests, and this run writes it again | nothing |
/// | a path of `attestations`, present or missing | the attest stage of this run writes it from the registry's digests or removes it | nothing |
/// | an attestation output at the dist root that `attestation-outputs.json` lists and this run's attest stage leaves alone | an earlier publish run over this dist wrote it again or removed it | the file has the recorded digest, or is absent when the record says the run removed it; a file with the digest `context.json` holds also passes |
///
/// `regenerated` holds the dist-relative paths of the files the stages of
/// this run write again (the checksum files, the attestation outputs). On
/// a dist no publish run has written to, the checksum files are compared
/// like any file. `attestations` holds the attestation outputs among them
/// and those an earlier run removed
/// ([`rewritten_attestation_paths`](super::per_crate::rewritten_attestation_paths)).
/// Any other preserved file that is missing is an error, a recorded output
/// removed by hand included.
///
/// `packages` holds the format of every deb, rpm, apk and source rpm of the
/// artifact registry by its dist-relative path ([`package_formats`]); the
/// record exempts no other file, and names no format of its own.
pub(super) fn hash_verify_preserved_dist(
    ctx: &PreservedDistContext,
    dist_root: &Path,
    regenerated: &std::collections::BTreeSet<String>,
    attestations: &std::collections::BTreeSet<String>,
    packages: &std::collections::BTreeMap<String, PackageFormat>,
) -> Result<()> {
    use std::collections::BTreeMap;

    let record = anodizer_stage_nfpm::EmbeddedSignatureRecord::read(dist_root)?
        .filter(|record| !record.packages.is_empty());
    let outputs = anodizer_stage_attest::AttestationOutputRecord::read(dist_root)?;

    // Group recorded hashes by relative path. The merged context carries
    // one entry per (shard, path) pair, so a cross-shard duplicate like
    // `anodizer-<ver>-source.tar.gz` (produced independently on every
    // shard) shows up once per shard with potentially differing recorded
    // bytes — git/tar/locale variance across OS runners is real and
    // shows up here. After `actions/download-artifact merge-multiple`,
    // exactly ONE shard's bytes survive on disk for any given path, so
    // the disk file must match SOME shard's claim, not all of them
    // simultaneously.
    let mut unsigned_by_path: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut by_path: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for artifact in &ctx.artifacts {
        // A dist preserved before run records were left out of the hash set
        // still lists them; each publish run rewrites them.
        if is_ephemeral_signature_path(&artifact.path)
            || anodizer_core::dist::is_run_record(&artifact.path)
            || artifact.path == anodizer_core::dist::ATTESTATION_OUTPUTS_JSON
        {
            continue;
        }
        by_path
            .entry(artifact.path.as_str())
            .or_default()
            .push(artifact.sha256.as_str());
        if let Some(unsigned) = &artifact.unsigned_sha256 {
            unsigned_by_path
                .entry(artifact.path.as_str())
                .or_default()
                .push(sha256_prefixed(unsigned));
        }
    }

    for (path_str, expected_hashes) in &by_path {
        if attestations.contains(*path_str) {
            continue;
        }
        let path = dist_root.join(path_str);
        // The stage writes its outputs at the dist root under its own
        // names, so the record vouches for no other file.
        let recorded = outputs
            .as_ref()
            .and_then(|outputs| outputs.output(path_str))
            .filter(|_| {
                !path_str.contains('/') && anodizer_stage_attest::output_owner(path_str).is_some()
            });
        if let Some(recorded) = recorded
            && !path.exists()
        {
            if recorded.sha256.is_none() {
                continue;
            }
            anyhow::bail!(
                "publish-only hash-verify: {} is missing, and {} records it as written by an \
                 earlier publish run over this dist — refusing to ship. Run a leg that selects \
                 its crate, so the attest stage writes the file again.",
                anodizer_core::path_util::display_path(&path),
                anodizer_core::dist::ATTESTATION_OUTPUTS_JSON,
            );
        }
        let actual_hex = anodizer_core::hashing::sha256_file(&path).with_context(|| {
            format!(
                "publish-only hash-verify: hashing preserved artifact {}",
                anodizer_core::path_util::display_path(&path),
            )
        })?;
        let actual = format!("sha256:{actual_hex}");

        // Tolerate bare hex OR `sha256:<hex>` on the recorded side.
        // The harness writes the prefixed form today; accepting both
        // keeps the contract loose for future producers.
        let expected_normalized: Vec<String> =
            expected_hashes.iter().map(|h| sha256_prefixed(h)).collect();
        if expected_normalized.iter().any(|e| e == &actual) {
            continue;
        }
        if let Some(recorded) = recorded {
            if recorded.sha256.as_deref() == Some(actual.as_str()) {
                continue;
            }
            anyhow::bail!(
                "publish-only hash-verify: {} is neither the file the build wrote nor the state \
                 {} records for it ({}, on disk: {actual}). The file was changed after the \
                 earlier publish run over this dist — refusing to ship.",
                anodizer_core::path_util::display_path(&path),
                anodizer_core::dist::ATTESTATION_OUTPUTS_JSON,
                match &recorded.sha256 {
                    Some(sha256) => format!("recorded: {sha256}"),
                    None => "recorded as removed".to_string(),
                },
            );
        }
        if let Some(record) = &record {
            if let Some(recorded) = record.package(path_str) {
                verify_rewritten_package(
                    recorded,
                    packages.get(*path_str).copied(),
                    &path,
                    &expected_normalized,
                    unsigned_by_path
                        .get(path_str)
                        .map(Vec::as_slice)
                        .unwrap_or_default(),
                )?;
                continue;
            }
            if regenerated.contains(*path_str) {
                continue;
            }
        }

        // Distinct expected values, deduped + sorted for a stable
        // error message that shows the operator every shard's
        // recorded view of this path.
        let mut distinct: Vec<&String> = expected_normalized.iter().collect();
        distinct.sort();
        distinct.dedup();
        let expected_list = distinct
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!(
            "publish-only hash-verify: bytes on disk diverge from every shard's recorded \
             determinism state for {} (recorded across {}: [{}], on disk: {}). \
             The dist tree was modified between determinism check and publish, OR no \
             shard's preserved bytes survived `download-artifact merge-multiple` — \
             refusing to ship.",
            anodizer_core::path_util::display_path(&path),
            anodizer_core::text::count_noun(expected_normalized.len(), "shard", "shards"),
            expected_list,
            actual,
        );
    }
    Ok(())
}

/// `hash` in the `sha256:<hex>` form `context.json` and the record write.
fn sha256_prefixed(hash: &str) -> String {
    if hash.starts_with("sha256:") {
        hash.to_string()
    } else {
        format!("sha256:{hash}")
    }
}

/// The format of every deb, rpm, apk and source rpm in the registry of
/// `ctx`, by its path under `dist` with `/` separators: the files whose
/// embedded signature a publish run may write again.
pub(super) fn package_formats(
    ctx: &Context,
    dist: &Path,
) -> std::collections::BTreeMap<String, PackageFormat> {
    ctx.artifacts
        .all()
        .iter()
        .filter_map(|artifact| {
            let format = PackageFormat::of_artifact(artifact)?;
            Some((
                anodizer_core::dist::dist_relative(&artifact.path, dist),
                format,
            ))
        })
        .collect()
}

/// Check a package an earlier publish run over this dist wrote again: the
/// registry lists it as a package of `format`, the digest it had when
/// preserved is one `context.json` recorded, and the package without its
/// embedded signature still has the digest `context.json` holds for it
/// (`preserved_unsigned`), so only the signature differs from the preserved
/// bytes.
///
/// A dist preserved by a release that wrote no signature-free digest has an
/// empty `preserved_unsigned`; the package is then compared with the
/// record's own value, which holds only as long as nobody rewrote the
/// record together with the package.
fn verify_rewritten_package(
    recorded: &anodizer_stage_nfpm::RecordedPackage,
    format: Option<PackageFormat>,
    path: &Path,
    preserved_hashes: &[String],
    preserved_unsigned: &[String],
) -> Result<()> {
    use anodizer_core::dist::EMBEDDED_SIGNATURES_JSON;
    use anodizer_core::package_signature::unsigned_sha256;

    let shown = anodizer_core::path_util::display_path(path);
    let Some(format) = format else {
        anyhow::bail!(
            "publish-only hash-verify: {EMBEDDED_SIGNATURES_JSON} lists {shown}, which the \
             artifacts manifest does not name as a deb, rpm, apk or source rpm, so no publish \
             run wrote a signature into it — refusing to ship."
        );
    };
    if PackageFormat::from_packager(&recorded.format) != Some(format) {
        anyhow::bail!(
            "publish-only hash-verify: {EMBEDDED_SIGNATURES_JSON} names {shown} with the format \
             '{}', and the artifacts manifest names it as {format} — refusing to ship.",
            recorded.format
        );
    }
    if !preserved_hashes.contains(&recorded.preserved_sha256) {
        anyhow::bail!(
            "publish-only hash-verify: {EMBEDDED_SIGNATURES_JSON} records {shown} as preserved \
             with {}, which no context manifest holds (recorded: [{}]) — refusing to ship.",
            recorded.preserved_sha256,
            preserved_hashes.join(", "),
        );
    }
    let bytes =
        std::fs::read(path).with_context(|| format!("publish-only hash-verify: read {shown}"))?;
    let unsigned = unsigned_sha256(format, &bytes)
        .with_context(|| format!("publish-only hash-verify: read the package {shown}"))?;
    let unsigned = format!("sha256:{unsigned}");
    if !preserved_unsigned.is_empty() {
        if !preserved_unsigned.contains(&unsigned) {
            anyhow::bail!(
                "publish-only hash-verify: {shown} was signed again by an earlier publish run, \
                 and its content apart from the embedded signature is no longer the preserved \
                 package's (without its signature: {unsigned}, context manifest: [{}]). The \
                 dist tree was modified after the determinism check — refusing to ship.",
                preserved_unsigned.join(", "),
            );
        }
        return Ok(());
    }
    if unsigned != recorded.unsigned_sha256 {
        anyhow::bail!(
            "publish-only hash-verify: {shown} was signed again by an earlier publish run, and \
             its content apart from the embedded signature is no longer the preserved \
             package's (without its signature: {unsigned}, recorded: {}). The dist tree was \
             modified after that run — refusing to ship.",
            recorded.unsigned_sha256,
        );
    }
    Ok(())
}

/// Delete sharded `artifacts-<shard>.json` manifests at dist root after
/// the canonical un-suffixed `artifacts.json` has been re-written by
/// `run_post_pipeline`.
///
/// Scope is limited to the `artifacts` family on purpose:
/// `run_post_pipeline` re-writes the un-suffixed `artifacts.json` from
/// the merged in-memory context, which makes the per-shard
/// `artifacts-<shard>.json` files stale the instant that write happens.
/// The `context` family has no equivalent un-suffixed re-writer — only
/// the harness emits `write_preserved_dist_context`, and that only
/// produces shard-suffixed files. Cleaning `context-<shard>.json` here
/// would leave a subsequent retry with no manifest at all and trip
/// `discover_preserved_contexts`'s bail.
///
/// Best-effort: logs a warn on each remove failure but does not fail
/// the publish — by the time this is called the release has already
/// completed successfully, and a stale shard manifest only matters on
/// the next retry (where it would trip
/// `check_no_unsuffixed_suffixed_collision`).
///
/// Manual recovery: if `run_post_pipeline` succeeded and the process
/// was SIGKILL'd before this cleanup ran, `dist/` will hold both the
/// canonical `dist/artifacts.json` AND the per-shard
/// `dist/artifacts-<shard>.json` siblings. A retry would bail in
/// `check_no_unsuffixed_suffixed_collision`. Clear the shard files
/// before retry: `rm dist/artifacts-*.json`.
pub(super) fn cleanup_shard_manifests(dist: &Path, log: &StageLogger) {
    let base = "artifacts";
    let entries = match std::fs::read_dir(dist) {
        Ok(e) => e,
        Err(e) => {
            log.warn(&format!(
                "failed to read {} for shard-manifest cleanup: {} \
                 (a retry may trip the unsuffixed-vs-suffixed collision check)",
                anodizer_core::path_util::display_path(dist),
                e,
            ));
            return;
        }
    };
    let prefix = format!("{base}-");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = match name.to_str() {
            Some(s) => s,
            None => continue,
        };
        if name_str.starts_with(&prefix) && name_str.ends_with(".json") {
            let path = entry.path();
            if let Err(e) = std::fs::remove_file(&path) {
                log.warn(&format!(
                    "failed to remove shard manifest {}: {} \
                     (a retry may trip the unsuffixed-vs-suffixed collision check)",
                    anodizer_core::path_util::display_path(&path),
                    e
                ));
            }
        }
    }
}
