//! The combined checksums file: written by the stage ([`write_combined_file`])
//! and refreshed by `stage-release` after signing
//! ([`refresh_combined_checksums`]), so a subject rewritten or registered
//! after the stage is reflected in the final sums.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use anodizer_core::artifact::{Artifact, ArtifactKind, matches_id_filter};
use anodizer_core::config::ChecksumConfig;
use anodizer_core::context::Context;

use super::hashing::{format_checksum_line, hash_file};
use super::run::ResolvedChecksumConfig;
use super::run::resolve_checksum_display_name;

/// Materialize the combined checksums file (non-split mode), set the
/// `Checksums` template variable for release-body templates, and return the
/// registered artifact.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_combined_file(
    ctx: &mut Context,
    resolved: &ResolvedChecksumConfig,
    dist: &Path,
    crate_name: &str,
    combined_lines: Vec<String>,
    source_artifacts: &[Artifact],
    combined_files: &mut BTreeMap<PathBuf, SharedCombinedFile>,
) -> Result<Artifact> {
    // Default routed through `ChecksumConfig::DEFAULT_NAME_TEMPLATE` so the
    // Canonical fallback lives next to its sibling resolved_*() accessors
    // instead of in a stage-local literal.
    let tmpl_str: &str = resolved
        .name_template
        .as_deref()
        .unwrap_or(ChecksumConfig::DEFAULT_NAME_TEMPLATE);
    let combined_filename = ctx
        .render_template(tmpl_str)
        .with_context(|| format!("checksum: render name_template for {crate_name}"))?;

    let combined_path = dist.join(&combined_filename);

    // Crates sharing one version (lockstep) render the same default name;
    // their entries go into one file rather than the later crate's
    // overwriting the earlier one's.
    let shared = combined_files.entry(combined_path.clone()).or_default();
    for line in combined_lines {
        if !shared.lines.contains(&line) {
            shared.lines.push(line);
        }
    }
    if !shared.crates.iter().any(|c| c == crate_name) {
        shared.crates.push(crate_name.to_string());
    }
    if let Some(ids) = &resolved.ids_filter {
        shared.ids.insert(crate_name.to_string(), ids.clone());
    }
    for artifact in source_artifacts
        .iter()
        .filter(|a| a.metadata.contains_key("extra_file"))
    {
        let filename = artifact
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| artifact.path.display().to_string());
        let name = resolve_checksum_display_name(
            ctx,
            artifact,
            &filename,
            &artifact.ext(),
            &resolved.algorithm,
        )?;
        let subject = ExtraSubject {
            name,
            path: artifact.path.clone(),
        };
        if !shared.extras.contains(&subject) {
            shared.extras.push(subject);
        }
    }
    sort_checksum_lines(&mut shared.lines);

    // Set the Checksums template variable so release body templates can
    // reference {{ .Checksums }}. The file itself is written once the stage
    // has hashed every crate sharing it.
    ctx.template_vars_mut().set("Checksums", &shared.content());

    let combined_name = combined_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| combined_path.display().to_string());
    let mut metadata = HashMap::from([
        ("algorithm".to_string(), resolved.algorithm.clone()),
        (
            anodizer_core::artifact::COMBINED_CHECKSUM_META.to_string(),
            anodizer_core::artifact::COMBINED_CHECKSUM_VALUE.to_string(),
        ),
    ]);
    if shared.crates.len() > 1 {
        metadata.insert(
            COMBINED_CHECKSUM_CRATES.to_string(),
            shared.crates.join(","),
        );
    }
    if !shared.ids.is_empty() {
        metadata.insert(
            COMBINED_CHECKSUM_IDS.to_string(),
            serde_json::to_string(&shared.ids).context("checksum: record the ids filters")?,
        );
    }
    if !shared.extras.is_empty() {
        metadata.insert(
            COMBINED_CHECKSUM_EXTRAS.to_string(),
            serde_json::to_string(&shared.extras).context("checksum: record the extra files")?,
        );
    }
    Ok(Artifact {
        kind: ArtifactKind::Checksum,
        name: combined_name,
        path: combined_path,
        target: None,
        crate_name: crate_name.to_string(),
        metadata,
        size: None,
    })
}

/// Sort checksum lines (`<hash>  <name>`) by the file name they name, so a
/// checksum file is the same bytes whatever order its artifacts were hashed in.
///
/// The name is the text after the first two-space run, the hash's separator,
/// so a name holding two spaces of its own sorts whole, and a line with no
/// separator sorts by the whole line.
pub(crate) fn sort_checksum_lines(lines: &mut [String]) {
    lines.sort_by(|a, b| checksum_line_name(a).cmp(checksum_line_name(b)));
}

/// The combined checksums text a release holds after this run: every line of
/// `live` (the copy the release already holds, written by an earlier run or
/// another crate sharing the release) whose file name `local` does not list,
/// with every line of `local`, sorted by file name. A file name both list
/// takes this run's line, since this run uploads that file.
pub fn merge_checksum_text(local: &str, live: &str) -> String {
    let mut lines: Vec<String> = local
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect();
    let named: std::collections::HashSet<String> = lines
        .iter()
        .map(|l| checksum_line_name(l).to_string())
        .collect();
    for line in live.lines().filter(|l| !l.trim().is_empty()) {
        if !named.contains(checksum_line_name(line)) && !lines.iter().any(|l| l == line) {
            lines.push(line.to_string());
        }
    }
    sort_checksum_lines(&mut lines);
    lines.iter().map(|l| format!("{l}\n")).collect()
}

/// The file name a checksum line names (`<hash>  <name>`), its sort key.
fn checksum_line_name(line: &str) -> &str {
    line.split_once("  ").map(|(_, n)| n).unwrap_or(line)
}

/// Metadata key on a combined checksum file that several crates share (they
/// rendered the same name): the crates whose entries it holds, joined by
/// `,`. A file holding one crate's entries has no such key.
pub const COMBINED_CHECKSUM_CRATES: &str = "crates";

/// Metadata key on a combined checksum file: the `ids:` filter each crate
/// in it applied, as a JSON object from crate name to its ids. A crate with
/// no filter is not in it, and a file where no crate filters has no key.
pub const COMBINED_CHECKSUM_IDS: &str = "subject_ids";

/// Metadata key on a combined checksum file: the `extra_files` and
/// `templated_extra_files` it lists, as a JSON array of `{name, path}`,
/// since those files are not in the artifact registry.
pub const COMBINED_CHECKSUM_EXTRAS: &str = "extra_subjects";

/// An extra file a combined checksum file lists: the name its line carries
/// and the file hashed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ExtraSubject {
    name: String,
    path: PathBuf,
}

/// The subject selection a combined checksum file was written with, read
/// back from its metadata.
struct RecordedSelection {
    ids: BTreeMap<String, Vec<String>>,
    extras: Vec<ExtraSubject>,
}

impl RecordedSelection {
    fn of(artifact: &Artifact) -> Result<Self> {
        let read = |key: &str| artifact.metadata.get(key).map(String::as_str);
        Ok(Self {
            ids: match read(COMBINED_CHECKSUM_IDS) {
                Some(text) => serde_json::from_str(text).with_context(|| {
                    format!(
                        "refresh checksum: read the ids filters of {}",
                        artifact.name
                    )
                })?,
                None => BTreeMap::new(),
            },
            extras: match read(COMBINED_CHECKSUM_EXTRAS) {
                Some(text) => serde_json::from_str(text).with_context(|| {
                    format!(
                        "refresh checksum: read the extra files of {}",
                        artifact.name
                    )
                })?,
                None => Vec::new(),
            },
        })
    }
}

/// The entries and crates of one combined checksum file in this run, with
/// the selection that made it: each crate's `ids:` filter and the extra
/// files it lists, so the refresh lists the same subjects.
#[derive(Default)]
pub(crate) struct SharedCombinedFile {
    lines: Vec<String>,
    crates: Vec<String>,
    ids: BTreeMap<String, Vec<String>>,
    extras: Vec<ExtraSubject>,
}

impl SharedCombinedFile {
    /// The file's text: each line ends in `\n`, joined with no separator.
    pub(crate) fn content(&self) -> String {
        self.lines.iter().map(|l| format!("{l}\n")).collect()
    }
}

/// Write the per-source computed hash back into the source artifact's
/// metadata under TWO keys:
///   `Checksum = <algo>:<hash>`  (legacy, kept for back-compat)
///   `<algo>   = <hash>`         (lowercase — what every publisher
///                                (winget, krew, homebrew, scoop,
///                                chocolatey) reads when building manifests).
pub(crate) fn propagate_checksum_metadata(
    ctx: &mut Context,
    artifact_checksums: &[(PathBuf, String, String)],
) {
    let checksum_map: std::collections::HashMap<&PathBuf, (&String, &String)> = artifact_checksums
        .iter()
        .map(|(p, a, h)| (p, (a, h)))
        .collect();
    for art in ctx.artifacts.all_mut() {
        if let Some((algo, hash)) = checksum_map.get(&art.path) {
            art.metadata
                .entry("Checksum".to_string())
                .or_insert_with(|| format!("{}:{}", algo, hash));
            art.metadata
                .entry((*algo).clone())
                .or_insert_with(|| (*hash).clone());
        }
    }
}

// refresh_combined_checksums — recompute and rewrite combined checksum files

/// Compile-time coupling to the determinism harness's aggregate registry: the
/// combined checksums file this module writes is recognized by
/// `anodizer_core::determinism::CombinedChecksums`, whose `id()` is this const.
/// Referencing it here means renaming/removing the id breaks this build, so the
/// producer and the registry entry cannot silently drift apart (mirrors the
/// `MSVC_DETERMINISM_RUSTFLAGS` ↔ `.cargo/config.toml` coupling in core).
const _: &str = anodizer_core::determinism::COMBINED_CHECKSUMS_AGGREGATE_ID;

/// Refresh any combined `checksums.txt` files in place, hashing again the
/// subjects the stage listed: the checksummable primary artifacts of the
/// file's crates under each crate's `ids:` filter, and the extra files the
/// stage recorded on the file. A stage that rewrites an artifact after the
/// checksum stage (signing, notarization) or registers a new subject (an
/// attestation) is then reflected, and a raw build output, a signature or a
/// certificate never is, as the stage would not have listed it.
///
/// Only combined checksum artifacts (metadata key `combined = "true"`) are
/// rewritten — split sidecars are per-artifact and never need refresh.
pub fn refresh_combined_checksums(ctx: &mut Context, dry_run: bool) -> Result<()> {
    if dry_run {
        return Ok(());
    }

    // Collect combined checksum artifacts (per crate). The selection
    // predicate is the shared core definition so the verify-release gate's
    // cross-leg exemption stays welded to exactly the set rewritten here.
    let combined: Vec<(PathBuf, String, Vec<String>, RecordedSelection)> = ctx
        .artifacts
        .by_kind(ArtifactKind::Checksum)
        .into_iter()
        .filter(|a| anodizer_core::artifact::is_combined_checksum_artifact(a))
        .filter_map(|a| {
            let algo = a.metadata.get("algorithm")?.clone();
            let crates: Vec<String> = match a.metadata.get(COMBINED_CHECKSUM_CRATES) {
                Some(list) => list.split(',').map(str::to_string).collect(),
                None => vec![a.crate_name.clone()],
            };
            Some((a.path.clone(), algo, crates, RecordedSelection::of(a)))
        })
        .map(|(path, algo, crates, selection)| selection.map(|s| (path, algo, crates, s)))
        .collect::<Result<_>>()?;

    if combined.is_empty() {
        return Ok(());
    }

    for (checksum_path, algorithm, crates, selection) in combined {
        let mut lines: Vec<String> = Vec::new();
        // The subjects the stage listed: the primary kinds of the file's
        // crates under each crate's own `ids:`, then its extra files. A raw
        // build output (a bare binary) is no subject, as the release does
        // not upload it.
        for artifact in ctx.artifacts.all() {
            if !crates.contains(&artifact.crate_name)
                || !anodizer_core::artifact::checksummable_subject_kinds().contains(&artifact.kind)
                || anodizer_core::artifact::is_directory_bundle_artifact(artifact)
                || !matches_id_filter(
                    artifact,
                    selection.ids.get(&artifact.crate_name).map(Vec::as_slice),
                )
                || !artifact.path.exists()
            {
                continue;
            }
            let hash = hash_file(&artifact.path, &algorithm)?;
            let fname = artifact
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let line = format_checksum_line(&hash, &fname);
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
        for extra in &selection.extras {
            if !extra.path.exists() {
                continue;
            }
            let line = format_checksum_line(&hash_file(&extra.path, &algorithm)?, &extra.name);
            if !lines.contains(&line) {
                lines.push(line);
            }
        }

        sort_checksum_lines(&mut lines);

        let content: String = lines.iter().map(|l| format!("{l}\n")).collect();
        if let Some(parent) = checksum_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "refresh checksum: create parent {}",
                    anodizer_core::path_util::display_path(parent)
                )
            })?;
        }
        let mut f = File::create(&checksum_path).with_context(|| {
            format!(
                "refresh checksum: create {}",
                anodizer_core::path_util::display_path(&checksum_path)
            )
        })?;
        write!(f, "{content}").with_context(|| {
            format!(
                "refresh checksum: write {}",
                anodizer_core::path_util::display_path(&checksum_path)
            )
        })?;
    }

    Ok(())
}
