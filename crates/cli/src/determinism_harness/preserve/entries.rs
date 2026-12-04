//! Collecting the entries of a context: every file under the dist, with its
//! digest, its size and, for a package, its signature-free digest.

use std::collections::HashMap;
use std::path::Path;

use anodizer_core::log::StageLogger;
use anodizer_core::package_signature::PackageFormat;
use anyhow::{Context, Result};

use super::PreservedArtifact;

/// The format of every deb, rpm, apk and source rpm `<dest>/artifacts.json`
/// lists, by its path under `dest` with `/` separators. Empty when the
/// manifest is missing or does not parse, which the caller already warned
/// about; the context then carries no signature-free digest and a publish
/// run checks a package it signed again against its own record.
pub(in crate::determinism_harness) fn package_formats(
    dest: &Path,
    log: &StageLogger,
) -> HashMap<String, PackageFormat> {
    let path = dest.join(anodizer_core::dist::ARTIFACTS_JSON);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return HashMap::new();
    };
    let artifacts = match anodizer_core::artifact::ArtifactRegistry::from_artifacts_json(&text) {
        Ok(artifacts) => artifacts,
        Err(e) => {
            log.warn(&format!(
                "preserved-dist {} lists no readable artifact ({e:#}); recording no \
                 signature-free package digest",
                anodizer_core::path_util::display_path(&path)
            ));
            return HashMap::new();
        }
    };
    artifacts
        .iter()
        .filter_map(|artifact| {
            let format = PackageFormat::of_artifact(artifact)?;
            // The manifest names a file as the build's dist held it
            // (`./dist/<rel>`), or under `dest` once a publish run rewrote it.
            let text = artifact.path.to_string_lossy();
            let rel = match anodizer_core::dist::under_dist(&artifact.path, dest) {
                Some(rel) => rel.to_string_lossy().into_owned(),
                None => text
                    .strip_prefix("./dist/")
                    .or_else(|| text.strip_prefix("dist/"))?
                    .to_string(),
            };
            Some((rel.replace('\\', "/"), format))
        })
        .collect()
}

pub(in crate::determinism_harness) fn collect_preserved_entries(
    root: &Path,
    dir: &Path,
    report_by_rel_path: &HashMap<String, &anodizer_core::ArtifactRow>,
    packages: &HashMap<String, PackageFormat>,
    out: &mut Vec<PreservedArtifact>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| {
        format!(
            "reading preserved-dist dir {}",
            anodizer_core::path_util::display_path(dir)
        )
    })? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            collect_preserved_entries(root, &path, report_by_rel_path, packages, out)?;
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        // Skip context.json itself — this is the write; it shouldn't
        // describe itself (the chicken-and-egg would force a re-hash
        // anyway). The atomic `.tmp` sibling also lives here mid-
        // write; skip that too so a concurrent enumerator doesn't
        // see a half-formed entry.
        //
        // Also skip the sibling harness manifests `artifacts.json` and
        // `metadata.json`: these are pipeline-internal metadata, not
        // shippable artifacts. The action's post-harness rename step
        // labels them per-shard (`artifacts-<shard>.json`) so that
        // `actions/download-artifact merge-multiple: true` does not
        // collide when fanning 4 shards back into one `dist/`. Recording
        // them here under the un-suffixed name makes the rename
        // leaves dangling path references that `hash_verify_preserved_dist`
        // bails on (`hashing preserved artifact ./dist/artifacts.json:
        // No such file or directory`). The publish-only path
        // discovers the renamed manifests directly via
        // `discover_artifacts_manifests` and does not need them in the
        // hash-verify set.
        // Strip the atomic-write `.tmp` sibling suffix so a committed
        // sidecar and its in-flight `.tmp` are both excluded by the same
        // const set the writers emit — the allow-list cannot drift from
        // the basenames in `anodizer_core::dist`.
        //
        // `embedded-signatures.json` and `attestation-outputs.json` are a
        // publish run's records of the packages it signed again and the
        // attestation outputs it wrote or removed; a dist preserved over
        // one that a publish run wrote to must not list them as artifacts.
        use anodizer_core::dist::{
            ARTIFACTS_JSON, ATTESTATION_OUTPUTS_JSON, CONTEXT_JSON, EMBEDDED_SIGNATURES_JSON,
            METADATA_JSON,
        };
        let base = name.as_str().strip_suffix(".tmp").unwrap_or(name.as_str());
        if matches!(
            base,
            CONTEXT_JSON
                | ARTIFACTS_JSON
                | METADATA_JSON
                | EMBEDDED_SIGNATURES_JSON
                | ATTESTATION_OUTPUTS_JSON
        ) {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        // A publish run rewrites its own records under `run-<id>/`, so a
        // recorded hash of one fails every publish run after the first.
        if anodizer_core::dist::is_run_record(&rel) {
            continue;
        }
        // Lookup key matches `hash_artifacts`'s map key: dist-root-relative
        // path (the `rel` already is relative to `root` which is `dest`,
        // mirroring `hash_artifacts` stripping the `dist/` prefix).
        let (sha256, size) = if let Some(row) = report_by_rel_path.get(rel.as_str())
            && let Some(hash) = row.hash.as_ref()
        {
            (hash.clone(), row.size_bytes)
        } else {
            // Fall back to a fresh hash — file is present in the
            // preserved tree but wasn't found by the harness's
            // discover scan (or had drifted/missing hash). Better to
            // ship a complete manifest than skip the entry.
            hash_file_streaming(&path)?
        };
        let unsigned_sha256 = match packages.get(rel.as_str()) {
            Some(format) => {
                let bytes = std::fs::read(&path).with_context(|| {
                    format!(
                        "reading preserved package {}",
                        anodizer_core::path_util::display_path(&path)
                    )
                })?;
                let unsigned = anodizer_core::package_signature::unsigned_sha256(*format, &bytes)
                    .with_context(|| {
                    format!(
                        "reading preserved package {} as the {format} its artifact names",
                        anodizer_core::path_util::display_path(&path)
                    )
                })?;
                Some(format!("sha256:{unsigned}"))
            }
            None => None,
        };
        out.push(PreservedArtifact {
            name,
            path: rel,
            sha256,
            size,
            unsigned_sha256,
        });
    }
    Ok(())
}

/// Stream a file through SHA-256 in 64 KiB chunks. Returns
/// `("sha256:<hex>", byte_count)`. Streams the file once through
/// [`anodizer_core::hashing::hash_file_streaming`], accumulating both
/// the SHA-256 digest and the byte count in the single pass so the
/// preserved-manifest entry's `size` doesn't cost a second
/// `fs::metadata` round-trip.
pub(in crate::determinism_harness) fn hash_file_streaming(path: &Path) -> Result<(String, u64)> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    anodizer_core::hashing::hash_file_streaming(path, "sha256", |chunk| {
        Digest::update(&mut hasher, chunk);
        total += chunk.len() as u64;
    })
    .with_context(|| {
        format!(
            "hashing preserved artifact {}",
            anodizer_core::path_util::display_path(path)
        )
    })?;
    Ok((
        format!(
            "sha256:{}",
            anodizer_core::hashing::hex_lower(&hasher.finalize())
        ),
        total,
    ))
}
