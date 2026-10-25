use crate::pipeline;
use anodizer_core::artifact;
use anodizer_core::config::Config;
use anodizer_core::context::Context;
use anyhow::{Context as _, Result};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// Rich artifact format for split/merge serialization.
/// Artifact JSON with OS/arch metadata.
///
/// **Cross-format compatibility with `PreservedDistContext`**: the
/// `sha256` + `size` fields are `Option`, default to `None`, and are
/// skipped when `None` on serialization. The split/merge path
/// historically didn't populate them, but the determinism harness's
/// `--preserve-dist` flag emits a sibling
/// `crate::determinism_harness::preserve::PreservedArtifact` with
/// the same field names + types. Adding `Option`-typed fields here
/// means a publish-only consumer that reads `context.json` can
/// deserialize either shape via this single type — without requiring
/// a separate parser per producer.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
pub struct SplitArtifact {
    /// Artifact filename (basename).
    pub name: String,
    /// Full path to the artifact file.
    pub path: String,
    /// OS component (e.g., "linux", "darwin", "windows").
    pub os: Option<String>,
    /// Arch component (e.g., "amd64", "arm64").
    pub arch: Option<String>,
    /// Full target triple (e.g., "x86_64-unknown-linux-gnu").
    pub target: Option<String>,
    /// Artifact kind for internal routing.
    #[serde(rename = "internal_type")]
    pub kind: String,
    /// Human-readable type string.
    #[serde(rename = "type")]
    pub type_s: String,
    /// Crate that produced this artifact.
    pub crate_name: String,
    /// Rich metadata. Stored as a [`BTreeMap`] so re-serialization is
    /// byte-stable across `release --split` re-runs (see the
    /// [`SplitContext`] doc for the broader idempotency contract).
    pub extra: BTreeMap<String, serde_json::Value>,
    /// SHA256 of the artifact bytes, prefixed `sha256:`. Populated by
    /// the determinism harness's `--preserve-dist` writer; left
    /// `None` by the split/merge writer (which doesn't have hash info
    /// at split time). Phase-2 publish-only consumers MAY rely on
    /// this to verify preserved bytes against the determinism
    /// report's recorded hashes before re-signing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// File size in bytes. Same nullability semantics as
    /// [`Self::sha256`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// Full context serialized during split for merge recovery.
/// Includes config, git info, template vars, and artifacts.
///
/// `--merge` reconciles a shard against `matrix.json` by the union of two
/// identities folded through the same matrix-key function that wrote the
/// matrix: the `target` of each artifact it built, and `partial_target`
/// itself — so a shard that built nothing (`--skip=build`) still counts as
/// the worker it was dispatched as.
///
/// `template_vars`, `env_vars`, and each artifact's `extra` field use
/// [`BTreeMap`] rather than [`HashMap`] so two `release --split` runs
/// against the same inputs serialize byte-identically — a hard
/// requirement for the idempotency contract called out at
/// the partial-build flow ("this step
/// will not run anything that the previous step already did"). With
/// `HashMap`, key iteration order is randomized per-process and the
/// resulting `context.json` would drift across re-runs even when the
/// shard inputs (git HEAD, env, timestamps) are fixed.
#[derive(serde::Serialize, serde::Deserialize, Debug)]
pub struct SplitContext {
    /// The `dist/` subdirectory this shard wrote (its resolved partial
    /// target's [`PartialTarget::dist_subdir`](anodizer_core::partial::PartialTarget::dist_subdir)),
    /// and the shard's own worker identity for the `matrix.json` check.
    pub partial_target: String,
    /// Template variables (all resolved values at split time).
    pub template_vars: BTreeMap<String, String>,
    /// Environment variables accessible as {{ Env.VAR }} in templates.
    #[serde(default)]
    pub env_vars: BTreeMap<String, String>,
    /// Git info snapshot.
    pub git_tag: Option<String>,
    pub git_commit: Option<String>,
    pub git_branch: Option<String>,
    /// Artifacts produced by this split job.
    pub artifacts: Vec<SplitArtifact>,
}

/// GitHub Actions matrix with runner suggestions.
#[derive(serde::Serialize, serde::Deserialize, Debug)]
pub struct SplitMatrix {
    /// How the build was split.
    pub split_by: String,
    /// Matrix entries with target and suggested runner.
    pub include: Vec<MatrixEntry>,
}

#[derive(serde::Serialize, serde::Deserialize, Debug)]
pub struct MatrixEntry {
    /// OS name (os mode) or full target triple (target mode).
    pub target: String,
    /// Suggested GitHub Actions runner.
    pub runner: String,
}

/// Redact env vars that look like credentials, by the same rule the log
/// redactor applies. Replaces the value with `"[redacted]"` rather than
/// dropping the entry so the merge side still sees the key existed (helps
/// diagnose "why is my template `.Env.X` empty?" cases).
fn redact_secret_env_vars(env: &HashMap<String, String>) -> HashMap<String, String> {
    env.iter()
        .map(|(k, v)| {
            let value = if anodizer_core::redact::is_secret_env(k, v) {
                "[redacted]".to_string()
            } else {
                v.clone()
            };
            (k.clone(), value)
        })
        .collect()
}

/// Convert Artifact to SplitArtifact for serialization.
fn artifact_to_split(a: &artifact::Artifact) -> SplitArtifact {
    SplitArtifact {
        name: a.name().to_string(),
        path: a.path.to_string_lossy().into_owned(),
        os: a.goos(),
        arch: a.goarch(),
        target: a.target.clone(),
        kind: a.kind.as_str().to_string(),
        type_s: format!("{:?}", a.kind),
        crate_name: a.crate_name.clone(),
        extra: a
            .metadata
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect::<BTreeMap<_, _>>(),
        // split/merge path doesn't track per-artifact hashes — those
        // are populated by the determinism harness's preserve-dist
        // writer (which IS hash-aware). `None` here keeps the JSON
        // output unchanged (`skip_serializing_if = "Option::is_none"`).
        sha256: None,
        size: a.size,
    }
}

/// Run in --split mode: resolve partial target, build filtered targets,
/// serialize context to dist subdirectory, generate matrix.
pub(super) fn run_split(
    ctx: &mut Context,
    config: &Config,
    log: &anodizer_core::log::StageLogger,
) -> Result<()> {
    // Resolve partial target from env vars / host detection
    let partial_target =
        anodizer_core::partial::resolve_partial_target_with_env(&config.partial, ctx.env_source())?;
    let subdir = partial_target.dist_subdir();

    log.status(&format!(
        "building for {} in split mode (dist/{})",
        match &partial_target {
            anodizer_core::partial::PartialTarget::Exact(t) => t.clone(),
            anodizer_core::partial::PartialTarget::OsArch { os, arch } => {
                if let Some(a) = arch {
                    format!("{}/{}", os, a)
                } else {
                    os.clone()
                }
            }
            anodizer_core::partial::PartialTarget::Targets(list) => list.join(","),
        },
        subdir
    ));

    // Validate that the partial target matches at least one configured build target
    let all_targets = collect_build_targets(config, ctx);
    let matching = partial_target.filter_targets(&all_targets);
    if matching.is_empty() && !all_targets.is_empty() {
        anyhow::bail!(
            "split: no build targets match {}. Available targets: [{}]",
            match &partial_target {
                anodizer_core::partial::PartialTarget::Exact(t) => format!("TARGET={}", t),
                anodizer_core::partial::PartialTarget::OsArch { os, arch } => {
                    if let Some(a) = arch {
                        format!("ANODIZER_OS={}, ANODIZER_ARCH={}", os, a)
                    } else {
                        format!("ANODIZER_OS={}", os)
                    }
                }
                anodizer_core::partial::PartialTarget::Targets(list) =>
                    format!("--targets={}", list.join(",")),
            },
            all_targets.join(", ")
        );
    }

    // Set partial target on context so build stage filters targets
    ctx.options.partial_target = Some(partial_target.clone());

    // Route output to dist subdirectory
    let original_dist = config.dist.clone();
    let split_dist = original_dist.join(&subdir);
    // Modified in place so every stage writes to the subdirectory
    ctx.config.dist = split_dist.clone();

    // A dry run writes nothing into dist: the release refuses a non-empty
    // dist, so a file left here would fail the next real run.
    let dry_run = ctx.is_dry_run();
    if !dry_run {
        std::fs::create_dir_all(&split_dist).with_context(|| {
            format!(
                "create split dist directory: {}",
                anodizer_core::path_util::display_path(&split_dist)
            )
        })?;
    }

    // The split's own lines (the copy, context.json, matrix.json, or the
    // dry-run plan) print before the pipeline's Summary block.
    let p = pipeline::build_split_pipeline();
    p.run_with(ctx, log, |ctx| {
        write_split_outputs(
            ctx,
            config,
            log,
            &subdir,
            &split_dist,
            &original_dist,
            dry_run,
        )
    })
}

/// After the split's build pipeline: copy each binary into the split dist,
/// write `context.json` and `matrix.json`, or, on a dry run, name what a
/// real run would write and write nothing.
fn write_split_outputs(
    ctx: &mut Context,
    config: &Config,
    log: &anodizer_core::log::StageLogger,
    subdir: &str,
    split_dist: &Path,
    original_dist: &Path,
    dry_run: bool,
) -> Result<()> {
    // A dry-run build registers each binary at the path a real build would
    // write, and a binary an earlier `cargo build` left there exists, so the
    // dry run stops before the copy.
    if dry_run {
        log.status(&format!(
            "(dry-run) would write {} + context to {}",
            anodizer_core::text::count_noun(ctx.artifacts.all().len(), "artifact", "artifacts"),
            anodizer_core::path_util::display_path(
                &split_dist.join(anodizer_core::dist::CONTEXT_JSON)
            )
        ));
        return Ok(());
    }

    // Copy binary artifacts into the split dist directory so they survive
    // upload/download between split and merge machines.  Update the artifact
    // paths to point at the copies inside dist/.
    //
    // Each artifact goes into a per-target subdirectory (e.g., dist/linux/
    // x86_64-unknown-linux-gnu/cfgd) to prevent filename collisions when
    // multiple architectures produce the same binary name.  Without this,
    // the aarch64 copy would overwrite the x86_64 copy and merge would
    // see only one artifact per OS context.
    for artifact in ctx.artifacts.all_mut() {
        if !artifact.path.exists() {
            continue; // dry-run or already relocated
        }
        if let Some(file_name) = artifact.path.file_name().map(|n| n.to_os_string()) {
            let target_subdir = artifact.target.as_deref().unwrap_or("default");
            let dest_dir = split_dist.join(target_subdir);
            std::fs::create_dir_all(&dest_dir).with_context(|| {
                format!(
                    "split: create target dir {}",
                    anodizer_core::path_util::display_path(&dest_dir)
                )
            })?;
            let dest = dest_dir.join(&file_name);
            if artifact.path != dest {
                std::fs::copy(&artifact.path, &dest).with_context(|| {
                    format!(
                        "split: copy {} → {}",
                        anodizer_core::path_util::display_path(&artifact.path),
                        anodizer_core::path_util::display_path(&dest)
                    )
                })?;
                artifact.path = dest;
            }
        }
    }

    // Serialize split context (config + git + template vars + artifacts)
    let split_artifacts: Vec<SplitArtifact> =
        ctx.artifacts.all().iter().map(artifact_to_split).collect();

    // Redact env vars whose names look like secrets before serializing to
    // context.json. Users routinely upload dist/ as a CI artifact; leaking
    // project-env-defined tokens would be trivial.
    let env_vars_redacted = redact_secret_env_vars(ctx.template_vars().all_config_env());

    // Funnel template + env maps through `BTreeMap` so the serialized
    // `context.json` is byte-stable across re-runs (HashMap iteration
    // is randomized per-process); see [`SplitContext`].
    let template_vars: BTreeMap<String, String> = ctx
        .template_vars()
        .all()
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let env_vars: BTreeMap<String, String> = env_vars_redacted.into_iter().collect();

    let split_ctx = SplitContext {
        partial_target: subdir.to_string(),
        template_vars,
        env_vars,
        git_tag: ctx.template_vars().get("Tag").map(String::from),
        git_commit: ctx.template_vars().get("FullCommit").map(String::from),
        git_branch: ctx.template_vars().get("Branch").map(String::from),
        artifacts: split_artifacts,
    };

    let ctx_path = split_dist.join(anodizer_core::dist::CONTEXT_JSON);
    let json = serde_json::to_string_pretty(&split_ctx).context("serialize split context")?;
    // Atomic write: stage to `.tmp` then rename so a mid-write runner death
    // never leaves a truncated/partial context.json for the merge step.
    let tmp_path = ctx_path.with_extension("json.tmp");
    std::fs::write(&tmp_path, &json).with_context(|| {
        format!(
            "write split context tmp to {}",
            anodizer_core::path_util::display_path(&tmp_path)
        )
    })?;
    std::fs::rename(&tmp_path, &ctx_path).with_context(|| {
        format!(
            "rename split context {} → {}",
            anodizer_core::path_util::display_path(&tmp_path),
            anodizer_core::path_util::display_path(&ctx_path)
        )
    })?;

    log.status(&format!(
        "wrote {} + context to {}",
        anodizer_core::text::count_noun(split_ctx.artifacts.len(), "artifact", "artifacts"),
        anodizer_core::path_util::display_path(&ctx_path)
    ));

    // Generate matrix.json at the top-level dist directory (not in the subdirectory)
    let all_targets = collect_build_targets(config, ctx);
    if !all_targets.is_empty() {
        let split_by = config
            .partial
            .as_ref()
            .and_then(|p| p.by.as_deref())
            .unwrap_or("os");

        let matrix = build_matrix(&all_targets, split_by);
        let matrix_json = serde_json::to_string_pretty(&matrix).context("serialize matrix")?;
        let matrix_path = original_dist.join(anodizer_core::dist::MATRIX_JSON);
        std::fs::create_dir_all(original_dist)?;
        std::fs::write(&matrix_path, &matrix_json).with_context(|| {
            format!(
                "write matrix to {}",
                anodizer_core::path_util::display_path(&matrix_path)
            )
        })?;
        log.status(&format!(
            "wrote matrix to {} ({}, split by {})",
            anodizer_core::path_util::display_path(&matrix_path),
            anodizer_core::text::count_noun(matrix.include.len(), "entry", "entries"),
            split_by
        ));
    }

    Ok(())
}

/// The matrix key a build target belongs to: its OS under `split_by: os`,
/// the full triple under `split_by: target`.
///
/// This is the ONE worker identity. `release --split` keys `matrix.json` by
/// it, and `--merge` re-derives it from the targets each shard actually
/// built — so a worker whose filter axis differs from the matrix's (a
/// `--single-target` or `TARGET=<triple>` worker under `split_by: os`, an
/// `ANODIZER_OS` worker under `split_by: target`) still reconciles.
fn matrix_key(target: &str, split_by: &str) -> String {
    if split_by == "os" {
        anodizer_core::target::map_target(target).0
    } else {
        target.to_string()
    }
}

/// Build a CI matrix from targets, deduplicating by OS when split_by=os.
fn build_matrix(targets: &[String], split_by: &str) -> SplitMatrix {
    let mut entries = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for t in targets {
        let entry_target = matrix_key(t, split_by);

        if seen.insert(entry_target.clone()) {
            // For target mode, extract OS component for runner suggestion
            let (os, _) = anodizer_core::target::map_target(t);
            let runner = anodizer_core::partial::suggest_runner(&os);
            entries.push(MatrixEntry {
                target: entry_target,
                runner: runner.to_string(),
            });
        }
    }

    SplitMatrix {
        split_by: split_by.to_string(),
        include: entries,
    }
}

/// Cross-check the loaded `dist/<subdir>/context.json` files against the
/// `matrix.json` written by `release --split`. Errors when the set of matrix
/// keys covered by the loaded contexts' artifacts does not match the set of
/// `MatrixEntry.target` strings the split job dispatched.
///
/// `matrix.json` is the source-of-truth for which workers were dispatched;
/// each worker is identified by [`matrix_key`] over the targets it built,
/// never by the name of the subdirectory it wrote (which follows the
/// worker's own filter axis and can differ from the matrix's). The two sets
/// must be equal — a missing key indicates a worker that silently failed
/// (CI runner cancelled, transient build failure, dispatch race), and a
/// surplus key indicates merging artifacts from a stale prior split run
/// that wasn't cleaned. Either case would otherwise sign / checksum /
/// publish an incomplete artifact set.
///
/// Returns `Ok(())` if matrix.json is absent (best-effort: users may merge
/// externally-prepared `dist/` trees that did not originate from
/// `--split`).
fn check_split_worker_completeness(
    dist: &Path,
    context_files: &[PathBuf],
    log: &anodizer_core::log::StageLogger,
) -> Result<()> {
    let matrix_path = dist.join(anodizer_core::dist::MATRIX_JSON);
    if !matrix_path.exists() {
        log.verbose(&format!(
            "skipped worker-completeness check — no matrix.json at {}",
            anodizer_core::path_util::display_path(&matrix_path)
        ));
        return Ok(());
    }

    let matrix_content = std::fs::read_to_string(&matrix_path).with_context(|| {
        format!(
            "read matrix: {}",
            anodizer_core::path_util::display_path(&matrix_path)
        )
    })?;
    let matrix: SplitMatrix = serde_json::from_str(&matrix_content).with_context(|| {
        format!(
            "parse matrix: {}",
            anodizer_core::path_util::display_path(&matrix_path)
        )
    })?;

    let expected: std::collections::BTreeSet<String> =
        matrix.include.iter().map(|e| e.target.clone()).collect();

    let mut got: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for ctx_file in context_files {
        let content = std::fs::read_to_string(ctx_file).with_context(|| {
            format!(
                "read split context: {}",
                anodizer_core::path_util::display_path(ctx_file)
            )
        })?;
        let split_ctx: SplitContext = serde_json::from_str(&content).with_context(|| {
            format!(
                "parse split context: {}",
                anodizer_core::path_util::display_path(ctx_file)
            )
        })?;
        got.extend(
            split_ctx
                .artifacts
                .iter()
                .filter_map(|a| a.target.as_deref())
                .map(|t| matrix_key(t, &matrix.split_by)),
        );
        got.extend(shard_identity_keys(
            &split_ctx.partial_target,
            &matrix.split_by,
            &expected,
        ));
    }

    let missing: Vec<&String> = expected.difference(&got).collect();
    let surplus: Vec<&String> = got.difference(&expected).collect();

    if !missing.is_empty() || !surplus.is_empty() {
        let mut msg = format!(
            "merge: split-worker manifest mismatch (expected {} from {}, got {})",
            anodizer_core::text::count_noun(expected.len(), "worker", "workers"),
            anodizer_core::path_util::display_path(&matrix_path),
            got.len()
        );
        if !missing.is_empty() {
            msg.push_str(&format!(
                ".\n  missing context.json from {}: {}",
                anodizer_core::text::count_noun(missing.len(), "worker", "workers"),
                missing
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            msg.push_str(
                ".\n  Each missing worker corresponds to a split-build job that did \
                 not write `dist/<target>/context.json` — typically a CI runner that \
                 was cancelled, ran out of disk, or hit a transient build failure. \
                 Re-run those workers, or pass `--skip <stage>` to merge a \
                 deliberately-incomplete release.",
            );
        }
        if !surplus.is_empty() {
            msg.push_str(&format!(
                ".\n  unexpected context.json from {} not in matrix: {}",
                anodizer_core::text::count_noun(surplus.len(), "worker", "workers"),
                surplus
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            msg.push_str(
                ".\n  These contexts are likely left over from an earlier split \
                 run; clean `dist/` (or pass --clean on the next `release --split`) \
                 before retrying.",
            );
        }
        anyhow::bail!("{}", msg);
    }

    Ok(())
}

/// The matrix keys a shard covers by its own identity — the `dist/`
/// subdirectory it was dispatched as — independent of what it built.
///
/// A shard that ran `--skip=build` carries no artifact to derive a key from,
/// yet it is the worker the matrix dispatched, so its identity is folded
/// through the same matrix-key function as an artifact target. Under
/// `split_by: os` that reduces any subdir shape (`linux`, `linux_amd64`, a
/// triple, `targets-<triple>`) to its OS. Under `split_by: target` only a
/// subdir that
/// [`PartialTarget::from_dist_subdir`](anodizer_core::partial::PartialTarget::from_dist_subdir)
/// classifies as `OsArch` — an `ANODIZER_OS`/`ANODIZER_ARCH` worker — stands
/// for a set of triples and covers every matrix triple of that OS (and arch,
/// when the subdir names one). Every other shape names exactly one worker and
/// stays itself, so a shard left over from an earlier matrix is still reported
/// as surplus.
fn shard_identity_keys(
    partial_target: &str,
    split_by: &str,
    expected: &std::collections::BTreeSet<String>,
) -> std::collections::BTreeSet<String> {
    use anodizer_core::partial::PartialTarget;

    let own = matrix_key(partial_target, split_by);
    if split_by == "os" || expected.contains(&own) {
        return std::iter::once(own).collect();
    }
    let shard @ PartialTarget::OsArch { .. } = PartialTarget::from_dist_subdir(partial_target)
    else {
        return std::iter::once(own).collect();
    };
    // The one os/arch filter, asked with the words the subdir resolved to. A
    // second derivation straight from the subdir string reads `linux_armv7` as
    // one opaque triple whose arch is the whole word, so an arch-qualified
    // shard outside amd64/arm64 covered nothing.
    let covered: std::collections::BTreeSet<String> = shard
        .filter_targets(&expected.iter().cloned().collect::<Vec<_>>())
        .into_iter()
        .collect();
    if covered.is_empty() {
        std::iter::once(own).collect()
    } else {
        covered
    }
}

/// Load every split-shard `dist/<subdir>/context.json` (or, when no shard
/// context exists, every `dist/[<subdir>/]artifacts.json` manifest a full
/// run writes) into `ctx`. Used by
/// `release --merge`, `continue --merge`, `publish --merge`, and
/// `announce --merge` so all four entry points share one loader.
///
/// Behaviour:
/// - sets `ctx.options.merge = true` so any consumer that branches on
///   merge mode (after-hook skip, metadata writer, etc.) sees the same
///   state regardless of entry point;
/// - restores template vars + env vars from the first shard so
///   downstream stages can render templates without re-running git
///   probes;
/// - cross-checks `matrix.json` (when present) against the loaded
///   shards to report a missing worker as a hard error;
/// - bails loudly on per-path collisions across shards (silent dedup
///   would mask `no_unique_dist_dir` / `split.subdir` config bugs);
/// - cross-checks the loaded paths against the filesystem before
///   returning so a missing upload is reported as a `dist/`-shaped
///   diagnostic instead of bubbling up from later stages
///   (cosign/gpg's less actionable "file not found").
pub fn load_split_contexts_into(
    ctx: &mut Context,
    dist: &Path,
    log: &anodizer_core::log::StageLogger,
) -> Result<()> {
    // Mark the context as merge-mode regardless of which entry point the
    // caller is (release/continue/publish/announce). Stages branching on
    // merge mode (e.g. after-hook gate) must see the flag set BEFORE the
    // pipeline runs.
    ctx.options.merge = true;

    // Find all context.json files in dist/ subdirectories. Without any,
    // resume from the artifacts.json manifest(s) an earlier full run wrote.
    let context_files = find_split_contexts(dist)?;
    if context_files.is_empty() {
        let artifact_files = find_split_artifacts(dist)?;
        if artifact_files.is_empty() {
            anyhow::bail!(
                "merge: no split context (context.json or artifacts.json) in {}; \
                 run `anodizer release --split` first (a dry-run split writes nothing)",
                anodizer_core::path_util::display_path(dist)
            );
        }
        load_artifact_manifests(ctx, log, &artifact_files)?;
        return Ok(());
    }

    // Worker-completeness pre-flight: matrix.json (written by `release --split`)
    // is the source-of-truth for which split workers were dispatched. If a
    // worker silently dropped its `dist/<target>/context.json` (transient
    // CI failure, runner cancellation, etc.), `--merge` would otherwise
    // sign / checksum / publish a strict subset of the intended artifact
    // set without warning. Report the gap as a hard error so an
    // incomplete release is never accepted.
    //
    // The check is best-effort: if matrix.json is absent (e.g. the user is
    // merging an externally-prepared `dist/`), fall through to the
    // context-based load. The artifact-path collision check at the bottom
    // of this loop already detects double-claims; this adds the
    // missing-half of the symmetry.
    check_split_worker_completeness(dist, &context_files, log)?;

    let mut total_loaded = 0;
    // Map path -> first (ctx_file, crate_name, target) that claimed it, so a
    // collision can name the actual pair of conflicting split jobs.
    let mut seen_paths: std::collections::HashMap<String, (PathBuf, String, Option<String>)> =
        std::collections::HashMap::new();
    let mut first_vars: Option<BTreeMap<String, String>> = None;

    for ctx_file in &context_files {
        let content = std::fs::read_to_string(ctx_file).with_context(|| {
            format!(
                "read split context: {}",
                anodizer_core::path_util::display_path(ctx_file)
            )
        })?;
        let split_ctx: SplitContext = serde_json::from_str(&content).with_context(|| {
            format!(
                "parse split context: {}",
                anodizer_core::path_util::display_path(ctx_file)
            )
        })?;

        if first_vars.is_none() {
            for (key, value) in &split_ctx.template_vars {
                ctx.template_vars_mut().set(key, value);
            }
            for (key, value) in &split_ctx.env_vars {
                ctx.template_vars_mut().set_config_env(key, value);
            }
            first_vars = Some(split_ctx.template_vars.clone());
        }

        for sa in &split_ctx.artifacts {
            if let Some((prior_ctx, prior_crate, prior_target)) = seen_paths.get(&sa.path) {
                // Silent dedup historically masked config bugs where two split
                // jobs produced artifacts at the same path. Error loudly so
                // the operator can see which per-target subdir rule broke.
                anyhow::bail!(
                    "merge: artifact path collision: '{}' from split job '{}' (crate {}{}) \
                     also claimed by split job '{}' (crate {}{}). \
                     Expected per-target subdirectory isolation (e.g. dist/<target>/); \
                     check your `no_unique_dist_dir` / `split.subdir` config.",
                    sa.path,
                    anodizer_core::path_util::display_path(prior_ctx),
                    prior_crate,
                    anodizer_core::target::target_clause(prior_target.as_deref()),
                    anodizer_core::path_util::display_path(ctx_file),
                    sa.crate_name,
                    anodizer_core::target::target_clause(sa.target.as_deref()),
                );
            }
            seen_paths.insert(
                sa.path.clone(),
                (ctx_file.clone(), sa.crate_name.clone(), sa.target.clone()),
            );
            let kind = match artifact::ArtifactKind::parse(&sa.kind) {
                Some(k) => k,
                None => {
                    log.warn(&format!(
                        "skipped artifact — unknown kind '{}' in {}",
                        sa.kind,
                        anodizer_core::path_util::display_path(ctx_file)
                    ));
                    continue;
                }
            };
            let metadata: HashMap<String, String> = sa
                .extra
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect();
            ctx.artifacts.add(artifact::Artifact {
                kind,
                name: String::new(),
                path: PathBuf::from(&sa.path),
                target: sa.target.clone(),
                crate_name: sa.crate_name.clone(),
                metadata,
                size: None,
            });
            total_loaded += 1;
        }
    }

    log.status(&format!(
        "loaded {} from {}",
        anodizer_core::text::count_noun(total_loaded, "artifact", "artifacts"),
        anodizer_core::text::count_noun(context_files.len(), "context", "contexts")
    ));

    // Filesystem vs manifest cross-check. Every artifact path the merged
    // contexts reference must exist on disk under `dist/`; missing files
    // mean a split worker uploaded a context.json whose referenced binary
    // didn't make it into the dist tree (transient CI upload failure,
    // partial restore, etc.). Report as a manifest-shaped diagnostic
    // before SignStage / ChecksumStage bails with cosign / gpg's less
    // actionable "file not found".
    //
    // Directory-bundle artifacts (macOS `.app`, `format=appbundle`) are
    // excluded: a `.app` is a DIRECTORY, not a file, so the `is_file()`
    // presence probe would always report it missing. dmg/pkg wrap it into a
    // `.dmg`/`.pkg` and every file subject filters it out via the same
    // `is_directory_bundle_artifact` classifier; the presence check shares it.
    crate::commands::helpers::detect_missing_files(
        ctx.artifacts
            .all()
            .iter()
            .filter(|a| !anodizer_core::artifact::is_directory_bundle_artifact(a))
            .map(|a| a.path.as_path()),
        dist,
    )?;

    Ok(())
}

/// Load every `artifacts.json` manifest into `ctx`. The manifest is the
/// bare array [`ArtifactRegistry::to_artifacts_json`](anodizer_core::artifact::ArtifactRegistry::to_artifacts_json)
/// writes at the end of a full run, so a resumed `--merge` over a dist that
/// carries no shard `context.json` reads anodizer's own output. Split out
/// from [`load_split_contexts_into`] so the context path can fall through
/// here.
fn load_artifact_manifests(
    ctx: &mut Context,
    log: &anodizer_core::log::StageLogger,
    artifact_files: &[PathBuf],
) -> Result<usize> {
    let mut total_loaded = 0;
    let mut seen_paths = std::collections::HashSet::new();

    for artifact_file in artifact_files {
        let content = std::fs::read_to_string(artifact_file).with_context(|| {
            format!(
                "read split artifacts: {}",
                anodizer_core::path_util::display_path(artifact_file)
            )
        })?;
        let manifest =
            artifact::ArtifactRegistry::from_artifacts_json(&content).with_context(|| {
                format!(
                    "parse split artifacts: {}",
                    anodizer_core::path_util::display_path(artifact_file)
                )
            })?;

        for sa in manifest {
            if !seen_paths.insert(sa.path.clone()) {
                continue;
            }
            ctx.artifacts.add(sa);
            total_loaded += 1;
        }
    }

    log.status(&format!(
        "loaded {} from {}",
        anodizer_core::text::count_noun(total_loaded, "artifact", "artifacts"),
        anodizer_core::text::count_noun(
            artifact_files.len(),
            "artifacts.json manifest",
            "artifacts.json manifests"
        )
    ));

    Ok(total_loaded)
}

/// Run in --merge mode: load split contexts, merge artifacts, run post-build stages.
pub fn run_merge(
    ctx: &mut Context,
    config: &Config,
    log: &anodizer_core::log::StageLogger,
    dry_run: bool,
    dist_override: Option<&Path>,
) -> Result<()> {
    log.status("running in merge mode (post-build stages)...");

    let dist = dist_override.unwrap_or(&config.dist);

    load_split_contexts_into(ctx, dist, log)?;

    let p = pipeline::build_merge_pipeline();
    let result = p.run(ctx, log);

    if result.is_ok() {
        super::run_post_pipeline(ctx, config, dry_run, super::RootAfterHooks::Fire, log)?;
    }

    // See `release::gate_required_failures` for rationale: per-publisher
    // failures are intentionally non-fatal inside the pipeline body, but
    // the CLI's final exit code MUST reflect them. `--merge` runs the
    // same post-build / publish stages as a normal release so the same
    // gate applies.
    if result.is_ok() {
        super::gate_required_failures(ctx)?;
    }

    result
}

/// Collect all build targets from config for matrix generation.
///
/// Delegates to the shared `commands::helpers::collect_build_targets` so the
/// `anodizer targets` CLI and the split pipeline agree on target resolution.
fn collect_build_targets(config: &Config, ctx: &Context) -> Vec<String> {
    crate::commands::helpers::collect_build_targets(config, &ctx.options.selected_crates)
}

/// Find all context.json files in dist/ subdirectories (new split format).
///
/// Returns the list sorted by path so two merge runs on the same on-disk
/// layout observe shards in the same order (artifact iteration order
/// would otherwise depend on `readdir`'s undefined ordering).
pub fn find_split_contexts(dist: &Path) -> Result<Vec<PathBuf>> {
    // Every shard is a subdirectory: `dist/context.json` is the MERGED context
    // this function feeds, so the root is not a shard.
    let files: Vec<PathBuf> = anodizer_core::dist::layout_roots(dist)
        .into_iter()
        .filter(|root| root != dist)
        .map(|root| root.join(anodizer_core::dist::CONTEXT_JSON))
        .filter(|p| p.exists())
        .collect();

    Ok(files)
}

/// Find all `artifacts.json` manifests in dist/ (top level and one level deep).
///
/// Returns the list sorted by path for the same reason as
/// [`find_split_contexts`].
fn find_split_artifacts(dist: &Path) -> Result<Vec<PathBuf>> {
    let files: Vec<PathBuf> = anodizer_core::dist::layout_roots(dist)
        .into_iter()
        .map(|root| root.join(anodizer_core::dist::ARTIFACTS_JSON))
        .filter(|p| p.exists())
        .collect();

    Ok(files)
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use anodizer_core::config::CrateConfig;
    use std::collections::BTreeMap;

    fn make_split_artifact(kind: &str, path: &str, target: Option<&str>) -> SplitArtifact {
        SplitArtifact {
            name: std::path::Path::new(path)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
            path: path.to_string(),
            os: target.map(|t| anodizer_core::target::map_target(t).0),
            arch: target.map(|t| anodizer_core::target::map_target(t).1),
            target: target.map(String::from),
            kind: kind.to_string(),
            type_s: kind.to_string(),
            crate_name: "myapp".to_string(),
            extra: BTreeMap::new(),
            sha256: None,
            size: None,
        }
    }

    #[test]
    fn test_split_artifact_serialization_roundtrip() {
        let artifact =
            make_split_artifact("binary", "/tmp/myapp", Some("x86_64-unknown-linux-gnu"));

        let json = serde_json::to_string(&artifact).unwrap();
        let deserialized: SplitArtifact = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.kind, "binary");
        assert_eq!(deserialized.path, "/tmp/myapp");
        assert_eq!(
            deserialized.target.as_deref(),
            Some("x86_64-unknown-linux-gnu")
        );
        assert_eq!(deserialized.os.as_deref(), Some("linux"));
        assert_eq!(deserialized.arch.as_deref(), Some("amd64"));
        assert_eq!(deserialized.crate_name, "myapp");
    }

    #[test]
    fn test_split_context_serialization_roundtrip() {
        let ctx = SplitContext {
            partial_target: "linux".to_string(),
            template_vars: BTreeMap::from([
                ("Tag".to_string(), "v1.0.0".to_string()),
                ("ProjectName".to_string(), "myapp".to_string()),
            ]),
            env_vars: BTreeMap::from([("GITHUB_TOKEN".to_string(), "ghp_secret".to_string())]),
            git_tag: Some("v1.0.0".to_string()),
            git_commit: Some("abc123".to_string()),
            git_branch: Some("main".to_string()),
            artifacts: vec![
                make_split_artifact("binary", "/tmp/myapp", Some("aarch64-apple-darwin")),
                make_split_artifact("archive", "/tmp/myapp.tar.gz", Some("aarch64-apple-darwin")),
            ],
        };

        let json = serde_json::to_string_pretty(&ctx).unwrap();
        let deserialized: SplitContext = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.partial_target, "linux");
        assert_eq!(deserialized.template_vars.get("Tag").unwrap(), "v1.0.0");
        assert_eq!(deserialized.git_tag.as_deref(), Some("v1.0.0"));
        assert_eq!(deserialized.artifacts.len(), 2);
        assert_eq!(deserialized.artifacts[0].kind, "binary");
        assert_eq!(deserialized.artifacts[1].kind, "archive");
    }

    #[test]
    fn test_split_context_empty() {
        let ctx = SplitContext {
            partial_target: "linux".to_string(),
            template_vars: BTreeMap::new(),
            env_vars: BTreeMap::new(),
            git_tag: None,
            git_commit: None,
            git_branch: None,
            artifacts: vec![],
        };
        let json = serde_json::to_string(&ctx).unwrap();
        let deserialized: SplitContext = serde_json::from_str(&json).unwrap();
        assert!(deserialized.artifacts.is_empty());
        assert!(deserialized.git_tag.is_none());
    }

    #[test]
    fn test_find_split_artifacts_top_level() {
        let tmp = tempfile::TempDir::new().unwrap();
        let artifacts_path = tmp.path().join("artifacts.json");
        std::fs::write(&artifacts_path, "{}").unwrap();

        let files = find_split_artifacts(tmp.path()).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0], artifacts_path);
    }

    #[test]
    fn test_find_split_artifacts_subdirectories() {
        let tmp = tempfile::TempDir::new().unwrap();

        // Create subdirectories with artifacts.json
        let linux_dir = tmp.path().join("linux");
        std::fs::create_dir(&linux_dir).unwrap();
        std::fs::write(linux_dir.join("artifacts.json"), "{}").unwrap();

        let darwin_dir = tmp.path().join("darwin");
        std::fs::create_dir(&darwin_dir).unwrap();
        std::fs::write(darwin_dir.join("artifacts.json"), "{}").unwrap();

        let files = find_split_artifacts(tmp.path()).unwrap();
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn test_find_split_artifacts_both_levels() {
        let tmp = tempfile::TempDir::new().unwrap();

        // Top-level
        std::fs::write(tmp.path().join("artifacts.json"), "{}").unwrap();

        // Subdirectory
        let sub = tmp.path().join("linux");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("artifacts.json"), "{}").unwrap();

        let files = find_split_artifacts(tmp.path()).unwrap();
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn test_find_split_artifacts_empty() {
        let tmp = tempfile::TempDir::new().unwrap();
        let files = find_split_artifacts(tmp.path()).unwrap();
        assert!(files.is_empty());
    }

    #[test]
    fn test_find_split_artifacts_nonexistent_dir() {
        let files = find_split_artifacts(std::path::Path::new("/nonexistent/path")).unwrap();
        assert!(files.is_empty());
    }

    #[test]
    fn test_collect_build_targets() {
        use anodizer_core::config::BuildConfig;

        let config = Config {
            project_name: "test".to_string(),
            crates: vec![CrateConfig {
                name: "myapp".to_string(),
                path: ".".to_string(),
                builds: Some(vec![BuildConfig {
                    binary: Some("myapp".to_string()),
                    targets: Some(vec![
                        "x86_64-unknown-linux-gnu".to_string(),
                        "aarch64-apple-darwin".to_string(),
                    ]),
                    ..Default::default()
                }]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let opts = anodizer_core::context::ContextOptions::default();
        let ctx = anodizer_core::context::Context::new(config.clone(), opts);
        let targets = collect_build_targets(&config, &ctx);
        assert_eq!(targets.len(), 2);
        assert!(targets.contains(&"x86_64-unknown-linux-gnu".to_string()));
        assert!(targets.contains(&"aarch64-apple-darwin".to_string()));
    }

    #[test]
    fn test_collect_build_targets_deduplicates() {
        use anodizer_core::config::BuildConfig;

        let config = Config {
            project_name: "test".to_string(),
            crates: vec![
                CrateConfig {
                    name: "a".to_string(),
                    path: ".".to_string(),
                    builds: Some(vec![BuildConfig {
                        binary: Some("a".to_string()),
                        targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
                CrateConfig {
                    name: "b".to_string(),
                    path: ".".to_string(),
                    builds: Some(vec![BuildConfig {
                        binary: Some("b".to_string()),
                        targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let opts = anodizer_core::context::ContextOptions::default();
        let ctx = anodizer_core::context::Context::new(config.clone(), opts);
        let targets = collect_build_targets(&config, &ctx);
        assert_eq!(targets.len(), 1, "should deduplicate targets");
    }

    #[test]
    fn test_collect_build_targets_from_defaults() {
        use anodizer_core::config::{BuildConfig, Defaults};

        let config = Config {
            project_name: "test".to_string(),
            defaults: Some(Defaults {
                targets: Some(vec![
                    "x86_64-unknown-linux-gnu".to_string(),
                    "x86_64-pc-windows-msvc".to_string(),
                ]),
                ..Default::default()
            }),
            crates: vec![CrateConfig {
                name: "myapp".to_string(),
                path: ".".to_string(),
                // A build with no per-build `targets` inherits `defaults.targets`.
                // An explicit `binary` clears the compile/artifact gate so the
                // planner produces this crate (a bare path="." crate declares no
                // `myapp` bin to synthesize one, and a `binary: None` build on it
                // would compile nothing).
                builds: Some(vec![BuildConfig {
                    binary: Some("myapp".to_string()),
                    ..Default::default()
                }]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let opts = anodizer_core::context::ContextOptions::default();
        let ctx = anodizer_core::context::Context::new(config.clone(), opts);
        let targets = collect_build_targets(&config, &ctx);
        assert_eq!(targets.len(), 2);
    }

    #[test]
    fn test_split_matrix_serialization() {
        let matrix = SplitMatrix {
            split_by: "target".to_string(),
            include: vec![
                MatrixEntry {
                    target: "x86_64-unknown-linux-gnu".to_string(),
                    runner: "ubuntu-latest".to_string(),
                },
                MatrixEntry {
                    target: "aarch64-apple-darwin".to_string(),
                    runner: "macos-latest".to_string(),
                },
            ],
        };
        let json = serde_json::to_string_pretty(&matrix).unwrap();
        assert!(json.contains("x86_64-unknown-linux-gnu"));
        assert!(json.contains("ubuntu-latest"));
        assert!(json.contains("macos-latest"));

        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(parsed["include"].is_array());
        assert_eq!(parsed["include"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn test_build_matrix_os_deduplicates() {
        let targets = vec![
            "x86_64-unknown-linux-gnu".to_string(),
            "aarch64-unknown-linux-gnu".to_string(),
            "x86_64-apple-darwin".to_string(),
            "aarch64-apple-darwin".to_string(),
            "x86_64-pc-windows-msvc".to_string(),
        ];
        let matrix = build_matrix(&targets, "os");
        assert_eq!(matrix.include.len(), 3, "should deduplicate by OS");
        assert_eq!(matrix.include[0].target, "linux");
        assert_eq!(matrix.include[0].runner, "ubuntu-latest");
        assert_eq!(matrix.include[1].target, "darwin");
        assert_eq!(matrix.include[1].runner, "macos-latest");
        assert_eq!(matrix.include[2].target, "windows");
        assert_eq!(matrix.include[2].runner, "windows-latest");
    }

    #[test]
    fn test_build_matrix_target_no_dedup() {
        let targets = vec![
            "x86_64-unknown-linux-gnu".to_string(),
            "aarch64-unknown-linux-gnu".to_string(),
        ];
        let matrix = build_matrix(&targets, "target");
        assert_eq!(
            matrix.include.len(),
            2,
            "target mode should not deduplicate"
        );
    }

    #[test]
    fn test_find_split_contexts() {
        let tmp = tempfile::TempDir::new().unwrap();

        // Create subdirectories with context.json
        let linux_dir = tmp.path().join("linux");
        std::fs::create_dir(&linux_dir).unwrap();
        std::fs::write(linux_dir.join("context.json"), "{}").unwrap();

        let darwin_dir = tmp.path().join("darwin");
        std::fs::create_dir(&darwin_dir).unwrap();
        std::fs::write(darwin_dir.join("context.json"), "{}").unwrap();

        let files = find_split_contexts(tmp.path()).unwrap();
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn test_find_split_contexts_empty() {
        let tmp = tempfile::TempDir::new().unwrap();
        let files = find_split_contexts(tmp.path()).unwrap();
        assert!(files.is_empty());
    }

    #[test]
    fn test_split_merge_artifact_kind_roundtrip() {
        use anodizer_core::artifact::ArtifactKind;

        // All artifact kinds should round-trip through as_str/from_str
        let kinds = [
            ArtifactKind::Binary,
            ArtifactKind::Archive,
            ArtifactKind::Checksum,
            ArtifactKind::DockerImage,
            ArtifactKind::LinuxPackage,
            ArtifactKind::Metadata,
            ArtifactKind::Library,
            ArtifactKind::Wasm,
            ArtifactKind::SourceArchive,
            ArtifactKind::Sbom,
            ArtifactKind::Snap,
            ArtifactKind::DiskImage,
            ArtifactKind::Installer,
            ArtifactKind::MacOsPackage,
        ];
        for kind in &kinds {
            let s = kind.as_str();
            let parsed = ArtifactKind::parse(s);
            assert!(
                parsed.is_some(),
                "ArtifactKind::parse({:?}) should succeed",
                s
            );
            assert_eq!(*kind, parsed.unwrap());
        }
    }

    #[test]
    fn test_artifact_kind_from_str_unknown() {
        use anodizer_core::artifact::ArtifactKind;
        assert!(ArtifactKind::parse("unknown_kind").is_none());
        assert!(ArtifactKind::parse("").is_none());
    }

    // check_split_worker_completeness — second-opinion finding Q-merge1

    /// Write a minimal `dist/<subdir>/context.json` carrying one binary
    /// built for `target` — the only thing the completeness check reads
    /// from a context is its artifacts' targets.
    fn write_split_context(dist: &Path, subdir: &str, target: &str) -> PathBuf {
        let dir = dist.join(subdir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("context.json");
        let ctx = SplitContext {
            partial_target: subdir.to_string(),
            template_vars: BTreeMap::new(),
            env_vars: BTreeMap::new(),
            git_tag: None,
            git_commit: None,
            git_branch: None,
            artifacts: vec![make_split_artifact(
                "binary",
                &format!("/dist/{subdir}/app"),
                Some(target),
            )],
        };
        std::fs::write(&path, serde_json::to_string(&ctx).unwrap()).unwrap();
        path
    }

    fn write_matrix(dist: &Path, targets: &[&str]) {
        let matrix = SplitMatrix {
            split_by: "os".to_string(),
            include: targets
                .iter()
                .map(|t| MatrixEntry {
                    target: (*t).to_string(),
                    runner: "ubuntu-latest".to_string(),
                })
                .collect(),
        };
        std::fs::write(
            dist.join("matrix.json"),
            serde_json::to_string(&matrix).unwrap(),
        )
        .unwrap();
    }

    fn null_logger() -> anodizer_core::log::StageLogger {
        anodizer_core::log::StageLogger::new("test", anodizer_core::log::Verbosity::Quiet)
    }

    #[test]
    fn worker_completeness_passes_when_all_workers_contributed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        write_matrix(dist, &["linux", "darwin", "windows"]);
        let ctx_files = vec![
            write_split_context(dist, "linux", "x86_64-unknown-linux-gnu"),
            write_split_context(dist, "darwin", "aarch64-apple-darwin"),
            write_split_context(dist, "windows", "x86_64-pc-windows-msvc"),
        ];

        check_split_worker_completeness(dist, &ctx_files, &null_logger())
            .expect("all expected workers contributed → must succeed");
    }

    /// A `--single-target` (or `TARGET=<triple>`) worker writes
    /// `dist/<triple>/context.json` under a `split_by: os` matrix keyed
    /// `linux`. The worker is identified by the targets it built, through
    /// the same function that keyed the matrix, so the shard reconciles.
    #[test]
    fn worker_completeness_reconciles_a_triple_keyed_shard_under_split_by_os() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        write_matrix(dist, &["linux"]);
        let ctx_files = vec![write_split_context(
            dist,
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu",
        )];

        check_split_worker_completeness(dist, &ctx_files, &null_logger())
            .expect("a triple-named shard covering the linux key must reconcile");
    }

    /// One `ANODIZER_OS=linux` worker under a `split_by: target` matrix
    /// covers every linux key at once; its artifacts say so.
    #[test]
    fn worker_completeness_reconciles_an_os_shard_under_split_by_target() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        let matrix = SplitMatrix {
            split_by: "target".to_string(),
            include: ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]
                .iter()
                .map(|t| MatrixEntry {
                    target: (*t).to_string(),
                    runner: "ubuntu-latest".to_string(),
                })
                .collect(),
        };
        std::fs::write(
            dist.join("matrix.json"),
            serde_json::to_string(&matrix).unwrap(),
        )
        .unwrap();
        let dir = dist.join("linux");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("context.json");
        let ctx = SplitContext {
            partial_target: "linux".to_string(),
            template_vars: BTreeMap::new(),
            env_vars: BTreeMap::new(),
            git_tag: None,
            git_commit: None,
            git_branch: None,
            artifacts: vec![
                make_split_artifact(
                    "binary",
                    "/dist/linux/x86_64-unknown-linux-gnu/app",
                    Some("x86_64-unknown-linux-gnu"),
                ),
                make_split_artifact(
                    "binary",
                    "/dist/linux/aarch64-unknown-linux-gnu/app",
                    Some("aarch64-unknown-linux-gnu"),
                ),
            ],
        };
        std::fs::write(&path, serde_json::to_string(&ctx).unwrap()).unwrap();

        check_split_worker_completeness(dist, &[path], &null_logger())
            .expect("one os shard covering both triple keys must reconcile");
    }

    /// A `--skip=build` shard writes a context with no artifacts. It is still
    /// the worker the matrix dispatched, so it counts by its own identity.
    #[test]
    fn worker_completeness_counts_a_zero_artifact_shard_by_its_own_identity_under_split_by_os() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        write_matrix(dist, &["linux"]);
        let ctx_files = vec![write_split_context_full(dist, "linux", "linux", Vec::new())];

        check_split_worker_completeness(dist, &ctx_files, &null_logger())
            .expect("a shard that built nothing still covers its own matrix key");
    }

    /// The same under `split_by: target`: a triple-named shard is its own
    /// key, and an OS-named (`ANODIZER_OS`) shard covers every triple of
    /// that OS — with no artifact to say so.
    #[test]
    fn worker_completeness_counts_a_zero_artifact_shard_by_its_own_identity_under_split_by_target()
    {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        let write_target_matrix = |targets: &[&str]| {
            let matrix = SplitMatrix {
                split_by: "target".to_string(),
                include: targets
                    .iter()
                    .map(|t| MatrixEntry {
                        target: (*t).to_string(),
                        runner: "ubuntu-latest".to_string(),
                    })
                    .collect(),
            };
            std::fs::write(
                dist.join("matrix.json"),
                serde_json::to_string(&matrix).unwrap(),
            )
            .unwrap();
        };

        write_target_matrix(&["x86_64-unknown-linux-gnu"]);
        let triple_shard = vec![write_split_context_full(
            dist,
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu",
            Vec::new(),
        )];
        check_split_worker_completeness(dist, &triple_shard, &null_logger())
            .expect("a triple-named shard is its own matrix key");

        write_target_matrix(&["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]);
        let os_shard = vec![write_split_context_full(dist, "linux", "linux", Vec::new())];
        check_split_worker_completeness(dist, &os_shard, &null_logger())
            .expect("an OS-named shard covers every matrix triple of that OS");

        let os_arch_shard = vec![write_split_context_full(
            dist,
            "linux_amd64",
            "linux_amd64",
            Vec::new(),
        )];
        let err = check_split_worker_completeness(dist, &os_arch_shard, &null_logger())
            .expect_err("an os_arch shard covers only its arch");
        assert!(
            err.to_string().contains("aarch64-unknown-linux-gnu"),
            "{err}"
        );
    }

    /// Counting a shard by its identity must not launder a stale shard: one
    /// left over from an earlier run under a different key is still surplus.
    #[test]
    fn worker_completeness_still_reports_a_stale_zero_artifact_shard_as_surplus() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        write_matrix(dist, &["linux"]);
        let ctx_files = vec![
            write_split_context(dist, "linux", "x86_64-unknown-linux-gnu"),
            write_split_context_full(dist, "windows", "windows", Vec::new()),
        ];

        let err = check_split_worker_completeness(dist, &ctx_files, &null_logger())
            .expect_err("a stale shard is surplus even when it built nothing");
        let msg = err.to_string();
        assert!(msg.contains("unexpected context.json"), "{msg}");
        assert!(msg.contains("windows"), "{msg}");
    }

    /// Under `split_by: target` only an `OsArch`-shaped subdir stands for a
    /// set of matrix triples. A triple-shaped subdir names one worker, so a
    /// stale one keeps its own key and is reported as surplus instead of
    /// laundering itself into the OS's matrix entries.
    #[test]
    fn shard_identity_keys_keep_a_triple_shaped_subdir_as_its_own_key() {
        let expected: std::collections::BTreeSet<String> =
            ["x86_64-unknown-linux-musl".to_string()]
                .into_iter()
                .collect();

        assert_eq!(
            shard_identity_keys("x86_64-unknown-linux-gnu", "target", &expected),
            ["x86_64-unknown-linux-gnu".to_string()]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>(),
        );
        assert_eq!(
            shard_identity_keys("targets-x86_64-unknown-linux-gnu", "target", &expected),
            ["targets-x86_64-unknown-linux-gnu".to_string()]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>(),
        );
    }

    /// The fan-out an OS-shaped (`linux`) and an os_arch-shaped
    /// (`linux_amd64`) subdir get under `split_by: target` is unchanged.
    #[test]
    fn shard_identity_keys_fan_an_os_shaped_subdir_over_the_matrix() {
        let expected: std::collections::BTreeSet<String> = [
            "x86_64-unknown-linux-gnu".to_string(),
            "aarch64-unknown-linux-gnu".to_string(),
            "x86_64-apple-darwin".to_string(),
        ]
        .into_iter()
        .collect();

        assert_eq!(
            shard_identity_keys("linux", "target", &expected),
            [
                "aarch64-unknown-linux-gnu".to_string(),
                "x86_64-unknown-linux-gnu".to_string(),
            ]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
        );
        assert_eq!(
            shard_identity_keys("linux_amd64", "target", &expected),
            ["x86_64-unknown-linux-gnu".to_string()]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>(),
        );
    }

    /// An arch-qualified shard outside amd64/arm64 fans over its own matrix
    /// entries. Deriving the arch from the subdir STRING reads `linux_armv7`
    /// as one opaque triple whose arch is the whole word, matching nothing.
    #[test]
    fn shard_identity_keys_fan_an_arch_outside_the_two_common_ones() {
        let expected: std::collections::BTreeSet<String> = [
            "armv7-unknown-linux-gnueabihf".to_string(),
            "x86_64-unknown-linux-gnu".to_string(),
        ]
        .into_iter()
        .collect();

        assert_eq!(
            shard_identity_keys("linux_armv7", "target", &expected),
            ["armv7-unknown-linux-gnueabihf".to_string()]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>(),
        );
    }

    #[test]
    fn worker_completeness_errors_when_workers_missing() {
        // Regression guard for
        // Q-merge1: a worker silently dropping its
        // `dist/<target>/context.json` (CI cancellation, transient
        // build failure) must be a hard error, not a silent partial
        // release.
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        write_matrix(dist, &["linux", "darwin", "windows"]);
        // Only 1 of 3 workers wrote its context.
        let ctx_files = vec![write_split_context(
            dist,
            "linux",
            "x86_64-unknown-linux-gnu",
        )];

        let err = check_split_worker_completeness(dist, &ctx_files, &null_logger())
            .expect_err("incomplete worker set must error");
        let msg = err.to_string();
        assert!(
            msg.contains("missing context.json from 2 workers"),
            "expected missing-worker diagnostic, got: {}",
            msg
        );
        assert!(
            msg.contains("darwin") && msg.contains("windows"),
            "diagnostic must enumerate every missing worker, got: {}",
            msg
        );
    }

    #[test]
    fn worker_completeness_errors_when_surplus_workers_present() {
        // Stale `dist/` from a prior split run must be reported as an
        // error rather than silently merging a superset.
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        write_matrix(dist, &["linux"]);
        let ctx_files = vec![
            write_split_context(dist, "linux", "x86_64-unknown-linux-gnu"),
            write_split_context(dist, "darwin", "aarch64-apple-darwin"),
        ];

        let err = check_split_worker_completeness(dist, &ctx_files, &null_logger())
            .expect_err("surplus worker set must error");
        let msg = err.to_string();
        assert!(
            msg.contains("unexpected context.json"),
            "expected surplus-worker diagnostic, got: {}",
            msg
        );
        assert!(
            msg.contains("darwin"),
            "diagnostic must name the surplus worker, got: {}",
            msg
        );
    }

    #[test]
    fn worker_completeness_skips_check_when_matrix_absent() {
        // Best-effort: external dist/ trees that were not produced by
        // `release --split` won't carry matrix.json — the check must be
        // a no-op rather than a hard error.
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        // No matrix.json written.
        let ctx_files = vec![write_split_context(
            dist,
            "linux",
            "x86_64-unknown-linux-gnu",
        )];

        check_split_worker_completeness(dist, &ctx_files, &null_logger())
            .expect("absent matrix.json must skip the check, not error");
    }

    /// `find_split_contexts` must return shards in a stable, sorted order
    /// so the merge step iterates them deterministically. Without this,
    /// `readdir`'s undefined ordering would let the same on-disk layout
    /// produce different artifact-list orderings across runs.
    #[test]
    fn find_split_contexts_returns_sorted_order() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        // Create out-of-alphabetical-order to provoke readdir ordering.
        for sub in ["windows", "linux", "darwin", "freebsd"] {
            let dir = dist.join(sub);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("context.json"), "{}").unwrap();
        }

        let files = find_split_contexts(dist).unwrap();
        let names: Vec<String> = files
            .iter()
            .map(|p| {
                p.parent()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(names, vec!["darwin", "freebsd", "linux", "windows"]);
    }

    /// `find_split_artifacts` must also be sorted so the manifest merge
    /// path agrees with the context path's iteration order.
    #[test]
    fn find_split_artifacts_returns_sorted_order() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        for sub in ["windows", "linux", "darwin"] {
            let dir = dist.join(sub);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("artifacts.json"), "{}").unwrap();
        }
        let files = find_split_artifacts(dist).unwrap();
        let names: Vec<String> = files
            .iter()
            .map(|p| {
                p.parent()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(names, vec!["darwin", "linux", "windows"]);
    }

    /// Writing the same `SplitContext` to disk twice must produce
    /// byte-identical output. The map fields use [`BTreeMap`] so
    /// `serde_json::to_string_pretty` emits keys in sorted order; an
    /// earlier `HashMap`-backed implementation produced drifting bytes
    /// across re-runs (HashMap iteration is randomized per-process),
    /// breaking `release --split`'s idempotency contract. This test
    /// regresses any reintroduction of an unordered map for those
    /// fields.
    #[test]
    fn split_context_serialization_is_byte_stable_across_runs() {
        let make_ctx = || SplitContext {
            partial_target: "linux".to_string(),
            template_vars: BTreeMap::from([
                ("Tag".to_string(), "v1.0.0".to_string()),
                ("ProjectName".to_string(), "myapp".to_string()),
                ("Version".to_string(), "1.0.0".to_string()),
            ]),
            env_vars: BTreeMap::from([("GITHUB_TOKEN".to_string(), "[redacted]".to_string())]),
            git_tag: Some("v1.0.0".to_string()),
            git_commit: Some("abc123".to_string()),
            git_branch: Some("main".to_string()),
            artifacts: vec![make_split_artifact(
                "binary",
                "/tmp/myapp",
                Some("x86_64-unknown-linux-gnu"),
            )],
        };

        // Two from-clean serializations must produce equal bytes. This
        // checks the file that `release --split` re-runs against —
        // `cmp -s dist/<subdir>/context.json{,.prev}` would pass.
        let first = serde_json::to_string_pretty(&make_ctx()).unwrap();
        let second = serde_json::to_string_pretty(&make_ctx()).unwrap();
        assert_eq!(
            first, second,
            "split context serialization must be byte-stable across re-runs"
        );
    }

    /// Helper for building an in-memory `Context` with no git / template
    /// setup — enough for the loader tests below to drive artifact
    /// rehydration without dragging in the full release pipeline.
    fn make_bare_context() -> Context {
        use anodizer_core::config::Config;
        use anodizer_core::context::ContextOptions;
        let config = Config {
            project_name: "test".to_string(),
            crates: vec![CrateConfig {
                name: "test".to_string(),
                path: ".".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        Context::new(config, ContextOptions::default())
    }

    fn write_split_context_full(
        dist: &Path,
        subdir: &str,
        partial_target: &str,
        artifacts: Vec<SplitArtifact>,
    ) -> PathBuf {
        let dir = dist.join(subdir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("context.json");
        let ctx = SplitContext {
            partial_target: partial_target.to_string(),
            template_vars: BTreeMap::new(),
            env_vars: BTreeMap::new(),
            git_tag: None,
            git_commit: None,
            git_branch: None,
            artifacts,
        };
        std::fs::write(&path, serde_json::to_string(&ctx).unwrap()).unwrap();
        path
    }

    /// Loading the same shard set twice into independent contexts must
    /// produce the same artifact order. Catches any reintroduction of
    /// readdir-based shard ordering.
    #[test]
    fn load_split_contexts_into_yields_deterministic_artifact_order() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();

        // Files must exist on disk so the loader's filesystem
        // cross-check (detect_missing_files) passes.
        let mk_artifact = |name: &str, target: &str| {
            let file = dist.join(name);
            std::fs::write(&file, b"x").unwrap();
            SplitArtifact {
                name: name.to_string(),
                path: file.to_string_lossy().into_owned(),
                os: Some(anodizer_core::target::map_target(target).0),
                arch: Some(anodizer_core::target::map_target(target).1),
                target: Some(target.to_string()),
                kind: "binary".to_string(),
                type_s: "binary".to_string(),
                crate_name: "test".to_string(),
                extra: BTreeMap::new(),
                sha256: None,
                size: None,
            }
        };

        write_split_context_full(
            dist,
            "windows",
            "windows",
            vec![mk_artifact("test.exe", "x86_64-pc-windows-msvc")],
        );
        write_split_context_full(
            dist,
            "darwin",
            "darwin",
            vec![mk_artifact("test-mac", "x86_64-apple-darwin")],
        );
        write_split_context_full(
            dist,
            "linux",
            "linux",
            vec![mk_artifact("test-lin", "x86_64-unknown-linux-gnu")],
        );

        let mut ctx_a = make_bare_context();
        load_split_contexts_into(&mut ctx_a, dist, &null_logger()).unwrap();
        let order_a: Vec<String> = ctx_a
            .artifacts
            .all()
            .iter()
            .map(|a| a.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();

        let mut ctx_b = make_bare_context();
        load_split_contexts_into(&mut ctx_b, dist, &null_logger()).unwrap();
        let order_b: Vec<String> = ctx_b
            .artifacts
            .all()
            .iter()
            .map(|a| a.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();

        assert_eq!(
            order_a, order_b,
            "two from-clean loads of the same shard set must yield the same artifact order"
        );
        // And the order must match the sorted shard names (darwin → linux → windows).
        assert_eq!(order_a, vec!["test-mac", "test-lin", "test.exe"]);
    }

    /// The loader sets `ctx.options.merge = true` regardless of which
    /// entry point invoked it. Stages branching on merge mode (e.g. the
    /// after-hook contract documented in the partial-build rule) must
    /// see the flag set BEFORE the pipeline runs.
    #[test]
    fn load_split_contexts_into_marks_context_as_merge_mode() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        write_split_context_full(dist, "linux", "linux", vec![]);

        let mut ctx = make_bare_context();
        assert!(!ctx.options.merge, "precondition: fresh ctx is not merge");
        load_split_contexts_into(&mut ctx, dist, &null_logger()).unwrap();
        assert!(
            ctx.options.merge,
            "loader must mark context as merge-mode so downstream stages see the flag"
        );
    }

    /// A macOS `.app` bundle is registered as `ArtifactKind::Installer`
    /// with `format=appbundle` and its path is a DIRECTORY, not a file.
    /// The loader's filesystem cross-check must skip directory-bundle
    /// artifacts via `is_directory_bundle_artifact` — otherwise the
    /// `is_file()` presence probe reports a legitimately-preserved `.app`
    /// as missing and the merge bails before any publisher runs (the
    /// v0.12.0 "Publish Release" failure this guards against).
    #[test]
    fn load_split_contexts_into_skips_directory_bundle_presence_check() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();

        // The `.app` is a directory tree, never a file — materialize it
        // as one so the `is_file()` probe would (wrongly) report missing.
        let app_dir = dist.join("Foo.app");
        std::fs::create_dir_all(app_dir.join("Contents/MacOS")).unwrap();

        let bundle = SplitArtifact {
            name: "Foo.app".to_string(),
            path: app_dir.to_string_lossy().into_owned(),
            os: Some("darwin".to_string()),
            arch: Some("amd64".to_string()),
            target: Some("x86_64-apple-darwin".to_string()),
            kind: "installer".to_string(),
            type_s: "Installer".to_string(),
            crate_name: "test".to_string(),
            extra: BTreeMap::from([(
                "format".to_string(),
                serde_json::Value::String("appbundle".to_string()),
            )]),
            sha256: None,
            size: None,
        };
        write_split_context_full(dist, "darwin", "darwin", vec![bundle]);

        let mut ctx = make_bare_context();
        load_split_contexts_into(&mut ctx, dist, &null_logger())
            .expect("a directory-bundle .app must not trip the file-presence cross-check");

        // The bundle is skipped from the presence probe, NOT dropped from
        // the merge — it must survive into the registry for dmg/pkg to wrap.
        assert!(
            ctx.artifacts
                .all()
                .iter()
                .any(anodizer_core::artifact::is_directory_bundle_artifact),
            "the .app bundle must survive the merge as a directory-bundle artifact"
        );
    }

    /// Re-running the loader against a dist that already had a shard
    /// loaded must not double-count artifacts. Each shard claims a
    /// distinct artifact path so the collision check is the
    /// idempotency guard: a second loader invocation against the same
    /// dist must fail loudly rather than silently merging duplicates.
    #[test]
    fn load_split_contexts_into_rejects_duplicate_artifact_paths() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();

        let dup = dist.join("dup");
        std::fs::write(&dup, b"x").unwrap();
        let make_dup = || SplitArtifact {
            name: "dup".to_string(),
            path: dup.to_string_lossy().into_owned(),
            os: Some("linux".to_string()),
            arch: Some("amd64".to_string()),
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            kind: "binary".to_string(),
            type_s: "binary".to_string(),
            crate_name: "test".to_string(),
            extra: BTreeMap::new(),
            sha256: None,
            size: None,
        };

        // Two shards claim the same artifact path — emulates a
        // misconfigured `no_unique_dist_dir` per the audit's
        // cross-shard collision concern.
        write_split_context_full(dist, "shard-a", "linux", vec![make_dup()]);
        write_split_context_full(dist, "shard-b", "linux", vec![make_dup()]);

        let mut ctx = make_bare_context();
        let err = load_split_contexts_into(&mut ctx, dist, &null_logger())
            .expect_err("colliding artifact paths must error");
        assert!(
            err.to_string().contains("artifact path collision"),
            "expected collision diagnostic, got: {}",
            err
        );
    }

    // redact_secret_env_vars — pure secret-scrubbing transform

    #[test]
    fn redact_replaces_secret_suffix_values_keeps_keys() {
        let mut env = HashMap::new();
        env.insert("GITHUB_TOKEN".to_string(), "ghp_abc".to_string());
        env.insert("DEPLOY_SECRET".to_string(), "s3cr3t".to_string());
        env.insert("DB_PASSWORD".to_string(), "hunter2".to_string());
        env.insert("SIGNING_KEY".to_string(), "k".to_string());
        env.insert("GPG_PASSPHRASE".to_string(), "p".to_string());
        env.insert("SOME_API_KEY".to_string(), "ak".to_string());

        let out = redact_secret_env_vars(&env);

        // Every secret-suffixed key survives (diagnosability) but its value is masked.
        for key in [
            "GITHUB_TOKEN",
            "DEPLOY_SECRET",
            "DB_PASSWORD",
            "SIGNING_KEY",
            "GPG_PASSPHRASE",
            "SOME_API_KEY",
        ] {
            assert_eq!(
                out.get(key).map(String::as_str),
                Some("[redacted]"),
                "key {key} must be redacted but present"
            );
        }
    }

    #[test]
    fn redact_masks_substring_hints_case_insensitively() {
        let mut env = HashMap::new();
        // lowercase + mixed case must still trip the uppercase-normalized match
        env.insert("aws_credential".to_string(), "v".to_string());
        env.insert("MyApiKeyThing".to_string(), "v".to_string());
        let out = redact_secret_env_vars(&env);
        assert_eq!(out.get("aws_credential").unwrap(), "[redacted]");
        assert_eq!(out.get("MyApiKeyThing").unwrap(), "[redacted]");
    }

    /// The split context and the log redactor share one rule, so a value whose
    /// SHAPE gives it away is masked in the file too — it used to be written
    /// in clear beside a log line that showed it as `$OPENAI_KEY`.
    #[test]
    fn redact_masks_a_secret_shaped_value() {
        let mut env = HashMap::new();
        env.insert("OPENAI_KEY".to_string(), "sk-abc123".to_string());
        env.insert("SOME_VAR".to_string(), "ghp_abc123".to_string());
        let out = redact_secret_env_vars(&env);
        assert_eq!(out.get("OPENAI_KEY").unwrap(), "[redacted]");
        assert_eq!(out.get("SOME_VAR").unwrap(), "[redacted]");
    }

    #[test]
    fn redact_leaves_non_secret_values_intact() {
        let mut env = HashMap::new();
        env.insert("ANODIZER_OS".to_string(), "linux".to_string());
        env.insert("CARGO_TERM_COLOR".to_string(), "always".to_string());
        let out = redact_secret_env_vars(&env);
        assert_eq!(out.get("ANODIZER_OS").unwrap(), "linux");
        assert_eq!(out.get("CARGO_TERM_COLOR").unwrap(), "always");
    }

    #[test]
    fn redact_leaves_empty_secret_values_empty() {
        // An empty secret stays empty (not "[redacted]") so a downstream
        // `.Env.X` template still renders empty — the value carried no secret.
        let mut env = HashMap::new();
        env.insert("GITHUB_TOKEN".to_string(), String::new());
        let out = redact_secret_env_vars(&env);
        assert_eq!(out.get("GITHUB_TOKEN").unwrap(), "");
    }

    // artifact_to_split — Artifact -> SplitArtifact projection

    #[test]
    fn artifact_to_split_projects_all_fields() {
        use anodizer_core::artifact::{Artifact, ArtifactKind};
        let mut metadata = HashMap::new();
        metadata.insert("Format".to_string(), "tar.gz".to_string());
        let art = Artifact {
            kind: ArtifactKind::Archive,
            name: "myapp.tar.gz".to_string(),
            path: PathBuf::from("/dist/linux/myapp.tar.gz"),
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            crate_name: "myapp".to_string(),
            metadata,
            size: Some(4096),
        };

        let split = artifact_to_split(&art);

        assert_eq!(split.name, "myapp.tar.gz");
        assert_eq!(split.path, "/dist/linux/myapp.tar.gz");
        // os/arch derive from the target triple via map_target.
        assert_eq!(split.os.as_deref(), Some("linux"));
        assert_eq!(split.arch.as_deref(), Some("amd64"));
        assert_eq!(split.target.as_deref(), Some("x86_64-unknown-linux-gnu"));
        assert_eq!(split.kind, "archive");
        assert_eq!(split.crate_name, "myapp");
        // metadata flows into `extra` as JSON strings.
        assert_eq!(
            split.extra.get("Format").and_then(|v| v.as_str()),
            Some("tar.gz")
        );
        // split/merge writer never tracks sha256; size flows through.
        assert!(split.sha256.is_none());
        assert_eq!(split.size, Some(4096));
    }

    #[test]
    fn artifact_to_split_no_target_yields_no_os_arch() {
        use anodizer_core::artifact::{Artifact, ArtifactKind};
        let art = Artifact {
            kind: ArtifactKind::Metadata,
            name: "checksums.txt".to_string(),
            path: PathBuf::from("/dist/checksums.txt"),
            target: None,
            crate_name: "myapp".to_string(),
            metadata: HashMap::new(),
            size: None,
        };
        let split = artifact_to_split(&art);
        assert!(split.os.is_none(), "no target → no os");
        assert!(split.arch.is_none(), "no target → no arch");
        assert!(split.target.is_none());
        assert_eq!(split.kind, "metadata");
        assert!(split.extra.is_empty());
    }

    // build_matrix — edge cases beyond the existing os/target dedup tests

    #[test]
    fn build_matrix_empty_targets_yields_empty_include() {
        let matrix = build_matrix(&[], "os");
        assert_eq!(matrix.split_by, "os");
        assert!(matrix.include.is_empty());
    }

    #[test]
    fn build_matrix_single_target_os_mode() {
        let matrix = build_matrix(&["aarch64-apple-darwin".to_string()], "os");
        assert_eq!(matrix.include.len(), 1);
        assert_eq!(matrix.include[0].target, "darwin");
        assert_eq!(matrix.include[0].runner, "macos-latest");
    }

    #[test]
    fn build_matrix_target_mode_preserves_full_triples_and_order() {
        // target mode keeps each distinct triple as-is, in input order.
        let targets = vec![
            "x86_64-pc-windows-msvc".to_string(),
            "x86_64-unknown-linux-gnu".to_string(),
        ];
        let matrix = build_matrix(&targets, "target");
        assert_eq!(matrix.split_by, "target");
        assert_eq!(matrix.include[0].target, "x86_64-pc-windows-msvc");
        assert_eq!(matrix.include[0].runner, "windows-latest");
        assert_eq!(matrix.include[1].target, "x86_64-unknown-linux-gnu");
        assert_eq!(matrix.include[1].runner, "ubuntu-latest");
    }

    #[test]
    fn build_matrix_unknown_os_falls_back_to_ubuntu_runner() {
        // A cross-compile triple whose OS map_target can't classify must
        // still produce an entry, defaulting to the ubuntu cross runner.
        let matrix = build_matrix(&["wasm32-unknown-unknown".to_string()], "os");
        assert_eq!(matrix.include.len(), 1);
        assert_eq!(matrix.include[0].target, "unknown");
        assert_eq!(matrix.include[0].runner, "ubuntu-latest");
    }

    // load_artifact_manifests via the public loader's fallback branch

    fn write_artifacts_manifest(dist: &Path, subdir: Option<&str>, body: &str) {
        let dir = match subdir {
            Some(s) => {
                let d = dist.join(s);
                std::fs::create_dir_all(&d).unwrap();
                d
            }
            None => dist.to_path_buf(),
        };
        std::fs::write(dir.join("artifacts.json"), body).unwrap();
    }

    /// The bare array `ArtifactRegistry::to_artifacts_json` writes at the
    /// end of a full run — produced by that very function, so the shape the
    /// loader accepts is anodizer's own by construction.
    fn own_manifest(entries: &[(&str, &str)]) -> String {
        let mut reg = artifact::ArtifactRegistry::new();
        for (path, target) in entries {
            reg.add(artifact::Artifact {
                kind: artifact::ArtifactKind::Binary,
                name: String::new(),
                path: PathBuf::from(path),
                target: Some((*target).to_string()),
                crate_name: "app".to_string(),
                metadata: HashMap::from([("binary".to_string(), "app".to_string())]),
                size: Some(3),
            });
        }
        serde_json::to_string(&reg.to_artifacts_json().unwrap()).unwrap()
    }

    #[test]
    fn merge_reads_a_bare_artifacts_array() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        write_artifacts_manifest(
            dist,
            Some("linux"),
            &own_manifest(&[("/dist/linux/app", "x86_64-unknown-linux-gnu")]),
        );
        write_artifacts_manifest(
            dist,
            Some("darwin"),
            &own_manifest(&[("/dist/darwin/app", "x86_64-apple-darwin")]),
        );

        let mut ctx = make_bare_context();
        load_split_contexts_into(&mut ctx, dist, &null_logger()).unwrap();
        let paths: Vec<String> = ctx
            .artifacts
            .all()
            .iter()
            .map(|a| a.path.to_string_lossy().into_owned())
            .collect();
        assert!(paths.contains(&"/dist/linux/app".to_string()), "{paths:?}");
        assert!(paths.contains(&"/dist/darwin/app".to_string()), "{paths:?}");
        assert_eq!(paths.len(), 2);
        assert_eq!(
            ctx.artifacts.all()[0]
                .metadata
                .get("binary")
                .map(String::as_str),
            Some("app"),
            "metadata rides along"
        );
    }

    #[test]
    fn manifest_loader_dedups_repeated_paths_across_shards() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        // Same path claimed by two manifests — this path silently dedups
        // (HashSet) rather than erroring like the context path.
        let body = own_manifest(&[("/dist/app", "x86_64-unknown-linux-gnu")]);
        write_artifacts_manifest(dist, Some("a"), &body);
        write_artifacts_manifest(dist, Some("b"), &body);

        let mut ctx = make_bare_context();
        load_split_contexts_into(&mut ctx, dist, &null_logger()).unwrap();
        assert_eq!(
            ctx.artifacts.all().len(),
            1,
            "duplicate manifest path must be deduplicated, not double-counted"
        );
    }

    #[test]
    fn manifest_loader_errors_on_unknown_kind() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        write_artifacts_manifest(
            dist,
            Some("linux"),
            r#"[{"kind":"not_a_kind","path":"/dist/x","target":null,"crate_name":"app"}]"#,
        );
        let mut ctx = make_bare_context();
        let err = load_split_contexts_into(&mut ctx, dist, &null_logger())
            .expect_err("manifest loader must reject an unknown artifact kind");
        // The chain: the loader names the manifest it could not parse, the
        // parser names the kind it did not recognise.
        let msg = format!("{err:#}");
        assert!(msg.contains("unknown artifact kind"), "got: {msg}");
    }

    #[test]
    fn loader_errors_when_dist_has_neither_format() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut ctx = make_bare_context();
        let err = load_split_contexts_into(&mut ctx, tmp.path(), &null_logger())
            .expect_err("empty dist must error directing the user to --split");
        assert_eq!(
            err.to_string(),
            format!(
                "merge: no split context (context.json or artifacts.json) in {}; \
                 run `anodizer release --split` first (a dry-run split writes nothing)",
                tmp.path().display()
            )
        );
    }

    #[test]
    fn modern_loader_skips_unknown_kind_but_loads_the_rest() {
        // The modern (context.json) path WARNS-and-skips an unknown kind
        // rather than erroring (unlike the manifest path), so a forward-compat shard
        // from a newer producer still merges its recognized artifacts.
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        let good = dist.join("good");
        std::fs::write(&good, b"x").unwrap();
        let known = SplitArtifact {
            name: "good".to_string(),
            path: good.to_string_lossy().into_owned(),
            os: Some("linux".to_string()),
            arch: Some("amd64".to_string()),
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            kind: "binary".to_string(),
            type_s: "binary".to_string(),
            crate_name: "app".to_string(),
            extra: BTreeMap::new(),
            sha256: None,
            size: None,
        };
        let mut unknown = known.clone();
        unknown.kind = "future_kind".to_string();
        unknown.path = "/dist/future".to_string(); // never read (skipped before fs check)

        write_split_context_full(dist, "linux", "linux", vec![unknown, known]);

        let mut ctx = make_bare_context();
        load_split_contexts_into(&mut ctx, dist, &null_logger()).unwrap();
        assert_eq!(
            ctx.artifacts.all().len(),
            1,
            "unknown kind skipped, known kind loaded"
        );
        assert_eq!(ctx.artifacts.all()[0].crate_name, "app");
    }

    #[test]
    fn modern_loader_rehydrates_template_and_env_vars_from_first_shard() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dist = tmp.path();
        let dir = dist.join("linux");
        std::fs::create_dir_all(&dir).unwrap();
        let sc = SplitContext {
            partial_target: "linux".to_string(),
            template_vars: BTreeMap::from([("Tag".to_string(), "v2.3.4".to_string())]),
            env_vars: BTreeMap::from([("ANODIZER_OS".to_string(), "linux".to_string())]),
            git_tag: Some("v2.3.4".to_string()),
            git_commit: None,
            git_branch: None,
            artifacts: vec![],
        };
        std::fs::write(
            dir.join("context.json"),
            serde_json::to_string(&sc).unwrap(),
        )
        .unwrap();

        let mut ctx = make_bare_context();
        load_split_contexts_into(&mut ctx, dist, &null_logger()).unwrap();
        assert_eq!(
            ctx.template_vars().get("Tag").map(String::as_str),
            Some("v2.3.4"),
            "loader must restore template vars from the first shard"
        );
    }

    // multi-crate (workspace per-crate) collect_build_targets path

    #[test]
    fn collect_build_targets_unions_distinct_targets_across_crates() {
        use anodizer_core::config::BuildConfig;
        let config = Config {
            project_name: "ws".to_string(),
            crates: vec![
                CrateConfig {
                    name: "a".to_string(),
                    path: "crates/a".to_string(),
                    builds: Some(vec![BuildConfig {
                        binary: Some("a".to_string()),
                        targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
                CrateConfig {
                    name: "b".to_string(),
                    path: "crates/b".to_string(),
                    builds: Some(vec![BuildConfig {
                        binary: Some("b".to_string()),
                        targets: Some(vec!["aarch64-apple-darwin".to_string()]),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let ctx = Context::new(
            config.clone(),
            anodizer_core::context::ContextOptions::default(),
        );
        let targets = collect_build_targets(&config, &ctx);
        assert!(targets.contains(&"x86_64-unknown-linux-gnu".to_string()));
        assert!(targets.contains(&"aarch64-apple-darwin".to_string()));
        assert_eq!(targets.len(), 2, "distinct per-crate targets must union");
    }
}
