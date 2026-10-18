use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};

use anodizer_core::context::Context;
use anodizer_core::crate_scope::WorkspaceNarrowing;
use anodizer_core::stage::Stage;
use anodizer_core::{PublishReport, PublisherGroup, PublisherOutcome, PublisherResult, SkipReason};

use object_store::{ObjectStore, PutOptions};

use crate::kms::{KmsProvider, parse_kms_provider, preflight_kms_cli, validate_kms_provider_match};
use crate::provider::Provider;
use crate::publisher::{BlobTarget, blob_target_url};
use crate::store::build_store;
use crate::upload::{
    build_put_options, collect_artifacts, format_remote_path, resolve_extra_files,
    upload_files_owned,
};

// validate_only — config-validation entry point, no I/O dispatched

/// Render the provider template, parse it through [`Provider::parse`], and
/// build the corresponding `ObjectStore` so any provider-keyed validators
/// (S3 canned-ACL gate, GCS predefined-ACL gate, KMS provider/scheme match,
/// …) execute. The store itself is discarded — no network is dispatched.
///
/// Used by regression tests to check the contract that a templated
/// `provider:` field flows through the same dispatch as a literal one. The
/// function is `pub(crate)` (test-only consumption); production callers
/// should use [`BlobStage::run`].
#[cfg(test)]
pub(crate) fn validate_only(
    blob_cfg: &anodizer_core::config::BlobConfig,
    ctx: &Context,
) -> Result<()> {
    if blob_cfg.provider.is_empty() {
        anyhow::bail!("blobs: provider is required");
    }
    if blob_cfg.bucket.is_empty() {
        anyhow::bail!("blobs: bucket is required");
    }

    let provider_str = ctx
        .render_template(&blob_cfg.provider)
        .with_context(|| format!("blobs: render provider template '{}'", blob_cfg.provider))?;
    let provider = Provider::parse(&provider_str)?;

    let rendered_bucket = ctx
        .render_template(&blob_cfg.bucket)
        .with_context(|| format!("blobs: render bucket template '{}'", blob_cfg.bucket))?;

    // build_store fans out to build_s3_store / build_gcs_store / ... — the
    // provider-keyed validator chain (canned ACLs, KMS scheme match, …)
    // runs here. Only the side-effect of validation matters; the store is
    // dropped immediately.
    let endpoint = blob_cfg
        .endpoint
        .as_deref()
        .map(|e| ctx.render_url(e))
        .transpose()?;
    let _store = build_store(provider, blob_cfg, &rendered_bucket, endpoint.as_ref(), ctx)?;
    Ok(())
}

// BlobStage

pub struct BlobStage;

impl BlobStage {
    pub fn new() -> Self {
        Self
    }
}

impl Default for BlobStage {
    fn default() -> Self {
        Self::new()
    }
}

/// A fully-prepared blob upload job. The serial phase (`&mut ctx`) renders
/// templates, builds the ObjectStore, and pre-renders per-item put options;
/// the parallel phase runs the per-config upload via `upload_files_owned`.
/// Workers never touch `ctx`.
struct BlobJob {
    provider_display: &'static str,
    /// What a warning about a leftover upload names for cleanup.
    destination: crate::upload::UploadDestination,
    rendered_bucket: String,
    rendered_directory: String,
    /// Rendered (post-template) S3 region, threaded through so the
    /// publisher can capture it into [`crate::publisher::BlobTarget`] for
    /// the DELETE-on-rollback path.
    rendered_region: Option<String>,
    /// Rendered (post-template) S3-compatible endpoint URL, with whether a
    /// secret was rendered into it.
    rendered_endpoint: Option<anodizer_core::http::RenderedUrl>,
    upload_items: Vec<(PathBuf, String)>,
    store: Arc<dyn ObjectStore>,
    put_opts_per_item: Vec<PutOptions>,
    parallelism_inner: usize,
    client_kms: Option<(String, KmsProvider)>,
}

/// Outcome of [`BlobStage::run_report`]: the rollback targets, the upload
/// execution result, and how many objects were skipped because an identical
/// copy already existed (drives the idempotent-skip outcome).
pub(crate) struct BlobRunReport {
    pub(crate) targets: Vec<BlobTarget>,
    pub(crate) exec: Option<Result<()>>,
    skipped_identical: usize,
}

impl BlobRunReport {
    /// No upload work was attempted (snapshot-skip / no configured crates /
    /// every job disabled). `Stage::run` records no `PublisherResult`.
    fn no_work() -> Self {
        Self {
            targets: Vec::new(),
            exec: None,
            skipped_identical: 0,
        }
    }
}

impl Stage for BlobStage {
    fn name(&self) -> &str {
        "blob"
    }

    fn run(&self, ctx: &mut Context) -> Result<()> {
        anodizer_core::crate_scope::for_each_publish_pass(ctx, |ctx| run_blob_pass(self, ctx))
    }
}

/// One publish pass of the stage ([`anodizer_core::crate_scope::for_each_publish_pass`]).
fn run_blob_pass(stage: &BlobStage, ctx: &mut Context) -> Result<()> {
    // Operator-selection gate. BlobStage performs an external,
    // irreversible object-store upload but runs as a pipeline stage
    // OUTSIDE the trait-based dispatch chokepoint, so the uniform
    // `--skip` / `--publishers` filter that governs every dispatched
    // publisher does not reach it. Consult `publisher_deselected("blob")`
    // here — BEFORE the version guard or any upload — so an operator who
    // ran `--publishers cargo` (or `--skip=blob`) does NOT push blobs to
    // the store. Recorded as `Skipped(Deselected)` so the run summary
    // counts it; never silent.
    if ctx.publisher_deselected("blob") {
        ctx.report_deselected(&ctx.logger("blob"), "blob");
        let reason = ctx.deselected_skip_reason("blob");
        let crate_name = ctx.deselected_crate("blob");
        record_blob_deselected(ctx, reason, crate_name);
        return Ok(());
    }

    // The crates whose workspace lists `blob` in `skip:` are left out of
    // the upload; the selection is put back when the pass ends.
    let run_selection = ctx.options.selected_crates.clone();
    match anodizer_core::crate_scope::narrow_selection_for(ctx, "blob") {
        WorkspaceNarrowing::Unchanged => {}
        WorkspaceNarrowing::Narrowed(reasons) => {
            for reason in reasons {
                ctx.logger("blob").status(&reason);
            }
        }
        WorkspaceNarrowing::AllSkipped(reasons) => {
            for reason in reasons {
                ctx.logger("blob").status(&reason);
            }
            let crate_name = anodizer_core::crate_scope::publish_pass_crate(ctx);
            record_blob_deselected(ctx, SkipReason::WorkspaceSkipped, crate_name);
            return Ok(());
        }
    }
    let result = run_blob_selection(stage, ctx);
    ctx.options.selected_crates = run_selection;
    result
}

/// The blob upload over the run's crate selection, once the operator and
/// workspace selections have been applied.
fn run_blob_selection(stage: &BlobStage, ctx: &mut Context) -> Result<()> {
    // Refuse to upload a non-release version (snapshot / dirty /
    // 0.0.0-sentinel) to an object store. A `--skip=publish` run reaches
    // BlobStage without the publish guard ever firing, so the same shared
    // guard runs here too — BEFORE any byte is uploaded. No-op in
    // dry-run/snapshot; `--allow-snapshot-publish` downgrades to a warning.
    {
        let log = ctx.logger("blob");
        let targets = blob_destinations(ctx);
        anodizer_core::version::guard_release_version(ctx, &log, "blob", &targets)?;
    }

    // BlobStage is Assets-group and writes its own outcome into
    // `ctx.publish_report`. It runs BEFORE PublishStage (and the
    // SnapcraftPublishStage submitter) so a required-blob failure is
    // already recorded when the Submitter loop and snapcraft consult
    // `submitter_gate_closed()` (via `any_failed(Assets,
    // required_only=true)`) and gate the one-way doors. Because blob is
    // first, `ctx.publish_report` is normally `None` at entry; the
    // `record_blob_*` helpers create it on demand. The dispatcher then
    // SEEDS its report from this blob outcome rather than starting empty.
    //
    // Per-target failure becomes `PublisherOutcome::Failed(_)` + Ok(()).
    // Catastrophic errors (missing required config, malformed
    // provider, IO impossible at the stage boundary) still bubble up
    // via the `?` operator in `run_report` -> `prepare_jobs`.

    // Gate check: defends against any required failure already recorded in
    // `ctx.publish_report` before blob runs (none in the standard pipeline,
    // where blob is first; non-`None` only if a future earlier Assets stage
    // records one). Skip the upload when the authoritative gate predicate
    // has closed — pushing more bytes to an already-broken release just
    // leaves orphaned assets pointing at a release that will not complete.
    // Uses the same `submitter_gate_closed` predicate as every other gate
    // site so the rule has a single source of truth.
    let gate_submitter = ctx.options.gate_submitter.unwrap_or(true);
    if gate_submitter
        && let Some(report) = ctx.publish_report()
        && report.submitter_gate_closed()
    {
        let log = ctx.logger("blob");
        log.status("blob skipped via submitter-gate");
        record_blob_gated(ctx);
        return Ok(());
    }

    let report = stage.run_report(ctx)?;
    if let Some(exec_result) = report.exec {
        // Report the real cause at default visibility: a failed upload
        // otherwise recorded only `blob  Assets  required  failed` with no
        // reason in the log (the cause lived solely in report.json). A
        // failure banner stays at `status` per the log register.
        if let Err(err) = &exec_result {
            ctx.logger("blob")
                .status(&format!("blob upload failed: {err:#}")); // status-ok: failure banner
        }
        // Aggregated `required` across every blob config on every
        // selected crate: when ANY blob config opts in
        // (`required: true`), the recorded outcome carries
        // `required = true` so a failed upload trips the submitter
        // gate (`any_failed(Assets, required_only=true)`) and the
        // CLI's required-failures exit-code gate. See
        // `BlobConfig.required` rustdoc for the semantics.
        let derived_required = derive_blob_required(ctx);
        // Every object was already present byte-identical and nothing new
        // was uploaded: an idempotent re-run, recorded as a SKIP.
        let fully_idempotent_skip =
            exec_result.is_ok() && report.targets.is_empty() && report.skipped_identical > 0;
        record_blob_result(
            ctx,
            &report.targets,
            &exec_result,
            derived_required,
            fully_idempotent_skip,
        );
    }
    // Per-target upload errors are reported via PublisherResult;
    // they must NOT bail the pipeline because the same gate that
    // protects irreversible Submitter publishers depends on
    // post-blob stages still running (e.g. announce-gating).
    Ok(())
}

/// Append a `PublisherResult` for the blob stage to `ctx.publish_report`.
/// Initializes the report when `None` (covers `--publish` runs where
/// `PublishStage` was skipped). The `required` flag is derived from
/// `BlobConfig.required` — when any blob config is required, the
/// recorded outcome carries `required = true` so the submitter gate
/// and the CLI's required-failures exit-code gate fire on a failed
/// blob upload.
///
/// `uploaded` is the structured per-object capture (provider, bucket,
/// key, region, endpoint) — both the operator-readable
/// `provider://bucket/key` URL list (rendered into
/// `evidence.artifact_paths`) and the structured form (encoded into
/// `evidence.extra.blob_targets` via [`crate::publisher::encode_blob_targets`])
/// are derived from it so the rollback path can issue real
/// `ObjectStore::delete` calls.
pub(crate) fn record_blob_result(
    ctx: &mut Context,
    uploaded: &[BlobTarget],
    exec_result: &Result<()>,
    required: bool,
    fully_idempotent_skip: bool,
) {
    let outcome = match exec_result {
        Ok(()) if fully_idempotent_skip => PublisherOutcome::Skipped(SkipReason::AlreadyPublished),
        Ok(()) => PublisherOutcome::Succeeded,
        Err(e) => PublisherOutcome::Failed(format!("{e:#}")),
    };
    // A failed run keeps what it wrote before failing: those objects exist,
    // and the evidence is the only record a rollback has of them.
    let evidence = (!uploaded.is_empty()).then(|| crate::publisher::blob_evidence(uploaded));
    let crate_name = anodizer_core::crate_scope::publish_pass_crate(ctx);
    if ctx.publish_report.is_none() {
        ctx.publish_report = Some(PublishReport::default());
    }
    let report = ctx
        .publish_report
        .as_mut()
        .expect("publish_report initialized above");
    report.results.push(PublisherResult {
        name: "blob".to_string(),
        group: PublisherGroup::Assets,
        required,
        outcome,
        evidence,
        entry_skips: Vec::new(),
        entry_owners: Default::default(),
        crate_name,
    });
}

/// Record a `Skipped(SubmitterGated)` row for the blob stage when an
/// upstream required publisher failed and the gate closed before BlobStage
/// could upload. Mirrors `record_blob_result`'s report-init discipline.
///
/// The recorded `required` flag carries `derive_blob_required(ctx)` so the
/// row reflects the operator's configured intent even though no upload was
/// attempted — a gated skip is not a failure, so it never trips the
/// required-failures exit gate, but the flag keeps the report row honest.
pub(crate) fn record_blob_gated(ctx: &mut Context) {
    let required = derive_blob_required(ctx);
    let crate_name = anodizer_core::crate_scope::publish_pass_crate(ctx);
    if ctx.publish_report.is_none() {
        ctx.publish_report = Some(PublishReport::default());
    }
    let report = ctx
        .publish_report
        .as_mut()
        .expect("publish_report initialized above");
    report.results.push(PublisherResult {
        name: "blob".to_string(),
        group: PublisherGroup::Assets,
        required,
        outcome: PublisherOutcome::Skipped(SkipReason::SubmitterGated),
        evidence: None,
        entry_skips: Vec::new(),
        entry_owners: Default::default(),
        crate_name,
    });
}

/// Record a skipped row for the blob stage when the operator excluded it
/// via `--skip=blob` or omitted it from a `--publishers` allowlist
/// (`Deselected`), or the workspace of every crate in scope lists it in
/// `skip:` (`WorkspaceSkipped`). Mirrors [`record_blob_gated`]'s report-init discipline.
///
/// The recorded `required` flag carries [`derive_blob_required`] so the row
/// reflects the operator's configured intent even though no upload was
/// attempted — a deselected skip is not a failure, so it never trips the
/// required-failures exit gate, but the flag keeps the report row honest.
pub(crate) fn record_blob_deselected(
    ctx: &mut Context,
    reason: SkipReason,
    crate_name: Option<String>,
) {
    let required = derive_blob_required(ctx);
    if ctx.publish_report.is_none() {
        ctx.publish_report = Some(PublishReport::default());
    }
    let report = ctx
        .publish_report
        .as_mut()
        .expect("publish_report initialized above");
    report.results.push(PublisherResult {
        name: "blob".to_string(),
        group: PublisherGroup::Assets,
        required,
        outcome: PublisherOutcome::Skipped(reason),
        evidence: None,
        entry_skips: Vec::new(),
        entry_owners: Default::default(),
        crate_name,
    });
}

/// Derive the aggregated `required` flag for the blob stage's
/// `PublisherResult`: `true` iff any selected crate's blob config sets
/// `required: true`. Keeps semantics simple — one aggregated outcome
/// per stage, one bit per stage — so the submitter gate just consults
/// `any_failed(Assets, required_only=true)` without per-config
/// bookkeeping.
pub(crate) fn derive_blob_required(ctx: &Context) -> bool {
    let selected = &ctx.options.selected_crates;
    ctx.config
        .selected_crates(selected)
        .into_iter()
        .filter_map(|c| c.blobs.as_ref())
        .flat_map(|configs| configs.iter())
        .any(|cfg| cfg.required.unwrap_or(false))
}

/// The `provider://bucket` destinations the blob stage was about to upload to
/// across every selected crate's `blobs:` config. Names the targets in the
/// non-release guard's error so the operator sees exactly which buckets a
/// snapshot version was about to reach. Best-effort orientation only — the raw
/// configured `provider`/`bucket` strings (templates unrendered) are enough to
/// identify the destination without building object stores.
///
/// Visits the same `crate_universe` (top-level `crates` + every
/// `workspaces[].crates`) the guard predicate uses, so a pure-workspace config
/// whose `blobs:` lives only under a workspace crate still names its bucket
/// rather than reporting `(none configured)`.
fn blob_destinations(ctx: &Context) -> Vec<String> {
    let selected = &ctx.options.selected_crates;
    ctx.config
        .selected_crates(selected)
        .into_iter()
        .filter_map(|c| c.blobs.as_ref())
        .flat_map(|configs| configs.iter())
        .map(|cfg| format!("{}://{}", cfg.provider, cfg.bucket))
        .collect()
}

impl BlobStage {
    /// Execute the blob upload like [`Stage::run`] but return the list of
    /// per-object [`BlobTarget`] tuples that were actually uploaded.
    /// `BlobPublisher::run` calls this so `PublishEvidence` records the
    /// structured (provider, bucket, key, region, endpoint) shape needed
    /// for the rollback DELETE path, plus the operator-readable
    /// `provider://bucket/key` URL list. The prior pre-upload capture
    /// produced a rollback checklist that referenced files which never
    /// existed when a mid-stream upload failed.
    ///
    /// Run every configured upload, keeping the catastrophic pre-flight /
    /// setup errors (returned as the outer `Result::Err`) apart from the
    /// upload-phase outcome.
    ///
    /// Return shape (see [`BlobRunReport`]):
    /// - `Err(_)`: catastrophic — config validation failed, runtime
    ///   construction failed, etc. Bubbled out of `Stage::run` as the
    ///   pipeline-failing error.
    /// - `exec == None`: no work was attempted (snapshot-skip, no
    ///   configured crates, every job was disabled or had no files).
    ///   `Stage::run` does NOT append a `PublisherResult` in this case.
    /// - `exec == Some(Ok(()))`: at least one job ran and every
    ///   upload succeeded (some may have been idempotent skips —
    ///   `skipped_identical` counts those).
    /// - `exec == Some(Err(_))`: at least one job ran and at least
    ///   one upload failed; `targets` carries the partial-success list
    ///   captured up to the failure.
    ///
    /// `Stage::run` consumes `exec` to decide whether to record a
    /// `PublisherOutcome::Succeeded` / `Failed(_)` / `Skipped(AlreadyPublished)`
    /// entry.
    pub(crate) fn run_report(&self, ctx: &mut Context) -> Result<BlobRunReport> {
        let log = ctx.logger("blob");
        if ctx.skip_in_snapshot(&log, "blob") {
            return Ok(BlobRunReport::no_work());
        }

        let selected = ctx.options.selected_crates.clone();
        let dry_run = ctx.options.dry_run;
        let global_parallelism = ctx.options.parallelism.max(1);

        // Collect crates that have blob config
        let crates: Vec<_> = ctx
            .config
            .selected_crates(&selected)
            .into_iter()
            .filter(|c| c.blobs.is_some())
            .cloned()
            .collect();

        if crates.is_empty() {
            return Ok(BlobRunReport::no_work());
        }

        // Pre-flight: when `provider` is a literal (no template syntax),
        // validate it via Provider::parse before any I/O so a typo (e.g.
        // `provider: gss`) fails immediately instead of after build/archive.
        // Template-bearing providers (`{{ ... }}`) are validated inside the
        // per-job loop after rendering. Provider::parse already mentions the
        // bad value and the valid set, so the error needs no extra context.
        for krate in &crates {
            if let Some(blob_configs) = krate.blobs.as_ref() {
                for blob_cfg in blob_configs {
                    if !blob_cfg.provider.is_empty() && !blob_cfg.provider.contains("{{") {
                        Provider::parse(&blob_cfg.provider)?;
                    }
                }
            }
        }

        // Serial: render every config, build stores, collect jobs.
        let mut jobs: Vec<BlobJob> = Vec::new();

        for krate in &crates {
            // SAFETY: `crates` was filtered to only include crates with
            // `blobs.is_some()` above, so this Option is always Some here.
            // `continue` defends against a future refactor that breaks the
            // invariant rather than panicking on the now-impossible None.
            let Some(blob_configs) = krate.blobs.as_ref() else {
                continue;
            };

            // Each crate's bucket, directory, endpoint and file names
            // render under its own tag when the crates tag separately.
            anodizer_core::crate_scope::with_own_crate_scope(ctx, &krate.name, |ctx| {
                for (entry, blob_cfg) in blob_configs.iter().enumerate() {
                    let key = anodizer_core::entry_gate::entry_key("blobs", entry);
                    if let Some(skip) = &blob_cfg.skip
                        && skip
                            .try_evaluates_to_true(|s| ctx.render_template(s))
                            .with_context(|| {
                                format!(
                                    "evaluate skip expression for {key} of crate '{}'",
                                    krate.name
                                )
                            })?
                    {
                        anodizer_core::entry_gate::report_crate_skip(
                            ctx,
                            &log,
                            "blob",
                            &key,
                            &krate.name,
                        );
                        continue;
                    }

                    // `blobs[].if:` conditional gate.
                    let proceed = anodizer_core::config::evaluate_if_condition(
                        blob_cfg.if_condition.as_deref(),
                        &format!("blob config for crate {}", krate.name),
                        |t| ctx.render_template(t),
                    )?;
                    if !proceed {
                        anodizer_core::entry_gate::report_crate_gate(
                            ctx,
                            &log,
                            "blob",
                            &key,
                            &krate.name,
                            anodizer_core::entry_gate::GateVerdict::IfFalsy,
                        );
                        continue;
                    }

                    // Validate required fields
                    if blob_cfg.provider.is_empty() {
                        anyhow::bail!("blobs: provider is required for crate '{}'", krate.name);
                    }
                    if blob_cfg.bucket.is_empty() {
                        anyhow::bail!("blobs: bucket is required for crate '{}'", krate.name);
                    }

                    let provider_str =
                        ctx.render_template(&blob_cfg.provider).with_context(|| {
                            format!(
                                "blobs: render provider template '{}' for crate '{}'",
                                blob_cfg.provider, krate.name
                            )
                        })?;
                    let provider = Provider::parse(&provider_str)?;
                    let config_label = blob_cfg.id.as_deref().unwrap_or(&provider_str);

                    // Render template fields
                    let rendered_bucket =
                        ctx.render_template(&blob_cfg.bucket).with_context(|| {
                            format!(
                                "blobs[{}]: render bucket template for crate {}",
                                config_label, krate.name
                            )
                        })?;

                    // Render region / endpoint here so the publisher can
                    // capture them into BlobTarget for the rollback DELETE
                    // path: the region as rendered, the endpoint as
                    // `RenderedUrl::recorded` keeps it, so a value read from a
                    // variable is rendered again by the rollback and never
                    // written to the record.
                    let rendered_region = blob_cfg
                        .region
                        .as_deref()
                        .map(|r| {
                            ctx.render_template(r).with_context(|| {
                                format!(
                                    "blobs[{}]: render region template for crate {}",
                                    config_label, krate.name
                                )
                            })
                        })
                        .transpose()?;
                    let rendered_endpoint = blob_cfg
                        .endpoint
                        .as_deref()
                        .map(|e| {
                            ctx.render_url(e).with_context(|| {
                                format!(
                                    "blobs[{}]: render endpoint template for crate {}",
                                    config_label, krate.name
                                )
                            })
                        })
                        .transpose()?;

                    // Default `{{ ProjectName }}/{{ Tag }}`,
                    // expressed in Tera syntax (no leading `.`).
                    // Anodizer's renderer accepts both forms, so a YAML lifted from
                    // a config that overrides `directory:` keeps working.
                    let directory_template = blob_cfg
                        .directory
                        .as_deref()
                        .unwrap_or("{{ ProjectName }}/{{ Tag }}");
                    let rendered_directory =
                        ctx.render_template(directory_template).with_context(|| {
                            format!(
                                "blobs[{}]: render directory template for crate {}",
                                config_label, krate.name
                            )
                        })?;

                    log.status(&format!(
                        "uploading to {} {}/{}",
                        provider.display_name(),
                        rendered_bucket,
                        rendered_directory
                    ));

                    // Collect artifacts to upload
                    let mut upload_items: Vec<(PathBuf, String)> = Vec::new();

                    let artifacts = collect_artifacts(ctx, blob_cfg, &krate.name, &log);
                    // The object key is the artifact's registered asset name, the
                    // same name the release upload uses. It is the file's basename
                    // for everything but a `binary_signs:` output, whose on-disk
                    // path repeats across targets. De-duplicated by that key: a
                    // `formats: [binary]` target's binary can be signed both as the
                    // raw binary and as the uploadable asset, and both signatures
                    // cover the same bytes under one name.
                    let mut seen_keys: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    for artifact in &artifacts {
                        let key = anodizer_core::artifact::upload_asset_name(artifact);
                        if !seen_keys.insert(key.clone()) {
                            continue;
                        }
                        upload_items.push((artifact.path.clone(), key));
                    }

                    // Resolve extra files (with template-rendered names)
                    if let Some(ref extra_files) = blob_cfg.extra_files {
                        let resolved = resolve_extra_files(extra_files, ctx, &log)?;
                        upload_items.extend(resolved);
                    }

                    // Process templated_extra_files: render and add to upload list.
                    // NOTE: Rendered files are written to the shared dist directory. If multiple
                    // blob configs use the same dst name, later writes will overwrite earlier
                    // ones. Users should ensure dst names are unique across configs.
                    if let Some(ref tpl_specs) = blob_cfg.templated_extra_files
                        && !tpl_specs.is_empty()
                    {
                        let rendered =
                            anodizer_core::templated_files::process_templated_extra_files(
                                tpl_specs,
                                ctx,
                                &ctx.config.dist,
                                "blobs",
                            )?;
                        upload_items.extend(rendered);
                    }

                    // Note: metadata files are already handled by collect_artifacts()
                    // when include_meta is true — it includes ArtifactKind::Metadata
                    // in its filter. No separate scan needed here.

                    if upload_items.is_empty() {
                        log.warn(&format!(
                            "no files to upload for blob config on crate '{}'",
                            krate.name
                        ));
                        continue;
                    }

                    if dry_run {
                        // Dry-run: log what would happen without constructing the store
                        for (local_path, remote_key) in &upload_items {
                            let remote = format_remote_path(
                                provider,
                                &rendered_bucket,
                                &rendered_directory,
                                remote_key,
                            );
                            log.status(&format!(
                                "(dry-run) would upload {} → {}",
                                local_path.display(),
                                remote,
                            ));
                        }
                        continue;
                    }

                    // Per-file detail belongs behind `-v`: at default verbosity a
                    // release uploading hundreds of objects would otherwise bury
                    // the rest of the run. The single status summary (with real
                    // uploaded/skipped counts) is emitted per job after the upload
                    // loop below. The serial prep order keeps the verbose lines
                    // deterministic even though the actual upload runs in parallel.
                    for (local_path, remote_key) in &upload_items {
                        let remote = format_remote_path(
                            provider,
                            &rendered_bucket,
                            &rendered_directory,
                            remote_key,
                        );
                        log.verbose(&format!("uploading {} → {}", local_path.display(), remote));
                    }

                    let store: Arc<dyn ObjectStore> = Arc::from(
                        build_store(
                            provider,
                            blob_cfg,
                            &rendered_bucket,
                            rendered_endpoint.as_ref(),
                            ctx,
                        )
                        .map_err(|e| match &rendered_endpoint {
                            Some(endpoint) => anyhow::anyhow!(
                                anodizer_core::http::redact_rendered(&format!("{e:#}"), endpoint)
                            ),
                            None => e,
                        })?,
                    );

                    // Pre-render put options per item while &ctx is still held.
                    let put_opts_per_item: Vec<PutOptions> = upload_items
                        .iter()
                        .map(|(_, key)| build_put_options(blob_cfg, key, ctx))
                        .collect::<Result<_>>()?;

                    // Determine if client-side KMS encryption is needed.
                    // Validate KMS scheme matches the bucket provider so a misconfig
                    // is reported here, before the upload phase. Preflight
                    // the CLI tool too — a missing `aws`/`gcloud`/`az` binary on
                    // PATH used to fail per-artifact during fan-out, producing N
                    // identical errors. One check, one error.
                    let client_kms = if let Some(key) = blob_cfg.kms_key.as_deref() {
                        let kms_provider = parse_kms_provider(key);
                        validate_kms_provider_match(provider, kms_provider, key)?;
                        preflight_kms_cli(kms_provider)?;
                        match kms_provider {
                            KmsProvider::ServerSide => None,
                            _ => {
                                validate_kms_item_sizes(key, &upload_items)?;
                                Some((key.to_string(), kms_provider))
                            }
                        }
                    } else {
                        None
                    };

                    let parallelism_inner = blob_cfg
                        .parallelism
                        .unwrap_or(ctx.options.parallelism)
                        .max(1);

                    jobs.push(BlobJob {
                        provider_display: provider.display_name(),
                        destination: crate::upload::UploadDestination {
                            provider,
                            bucket: rendered_bucket.clone(),
                            endpoint: rendered_endpoint.clone(),
                        },
                        rendered_bucket,
                        rendered_directory,
                        rendered_region,
                        rendered_endpoint,
                        upload_items,
                        store,
                        put_opts_per_item,
                        parallelism_inner,
                        client_kms,
                    });
                }
                Ok(())
            })?;
        }

        if jobs.is_empty() {
            return Ok(BlobRunReport::no_work());
        }

        // Parallel across configs: each worker runs its own upload loop
        // (which itself has intra-config per-file concurrency via tokio).
        // Bounded by the global parallelism so the fan-out is not
        // unbounded across both axes simultaneously.
        //
        // One tokio runtime is shared across every job — N parallel jobs
        // would otherwise allocate N independent thread pools.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("anodizer-blob")
            .build()
            .context("blob: failed to construct tokio runtime")?;
        let runtime_ref = &runtime;
        // Shared accumulator of uploaded [`BlobTarget`]s across every
        // job; `run_blob_job` appends each job's written keys, including
        // those of a job that then failed on a later file.
        let uploaded_targets: std::sync::Arc<std::sync::Mutex<Vec<BlobTarget>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        // Count of objects skipped because an identical copy already existed.
        // Drives the idempotent-skip outcome when nothing new was uploaded.
        let skipped_identical: std::sync::Arc<std::sync::atomic::AtomicUsize> =
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let job_log = log.clone();
        let run_job = |job: &BlobJob| -> Result<()> {
            run_blob_job(
                job,
                runtime_ref,
                &uploaded_targets,
                &skipped_identical,
                &job_log,
            )
        };

        let result = anodizer_core::parallel::run_parallel_chunks(
            &jobs,
            global_parallelism,
            "blob",
            ("object", "objects"),
            &log,
            run_job,
        );
        // Snapshot the uploaded list whether the run succeeded or failed
        // so callers can record partial success in PublishEvidence.
        // Sort by URL so the resulting evidence is deterministic across
        // runs of the same job graph.
        let mut targets =
            anodizer_core::parallel::lock_recover(&uploaded_targets, &log, "blob targets").clone();
        targets.sort_by_key(blob_target_url);

        // Collapse `Vec<()>` -> `()` so the inner Result has the same
        // shape as `Stage::run`'s return — the per-job successes have
        // already been folded into the shared `uploaded_targets`
        // accumulator above.
        let exec = result.map(|_| ());
        Ok(BlobRunReport {
            targets,
            exec: Some(exec),
            skipped_identical: skipped_identical.load(std::sync::atomic::Ordering::SeqCst),
        })
    }
}

/// Run one prepared job and fold what it wrote into the shared accumulators.
///
/// The keys a job wrote are recorded whether or not the job then failed: an
/// object committed before a later file's failure exists in the bucket, and
/// the rollback removes exactly the objects recorded here.
fn run_blob_job(
    job: &BlobJob,
    runtime: &tokio::runtime::Runtime,
    uploaded_targets: &std::sync::Mutex<Vec<BlobTarget>>,
    skipped_identical: &std::sync::atomic::AtomicUsize,
    log: &anodizer_core::log::StageLogger,
) -> Result<()> {
    let (report, result) = upload_files_owned(
        runtime,
        Arc::clone(&job.store),
        job.upload_items.clone(),
        job.rendered_directory.clone(),
        job.put_opts_per_item.clone(),
        job.parallelism_inner,
        job.client_kms.clone(),
        job.destination.clone(),
        log,
    );
    // One line per job at default verbosity; the per-file lines are
    // verbose-only. Per-crate mode reports one summary per published
    // crate's job with that crate's own counts. A failed job prints it too:
    // the objects written before the failure are in the bucket.
    let destination = crate::upload::format_remote_prefix(
        job.provider_display,
        &job.rendered_bucket,
        &job.rendered_directory,
    );
    log.status(&crate::upload::blob_upload_summary(
        report.uploaded.len(),
        report.skipped_identical.len(),
        &destination,
    ));
    skipped_identical.fetch_add(
        report.skipped_identical.len(),
        std::sync::atomic::Ordering::SeqCst,
    );
    // Only freshly-uploaded (or overwritten) keys become rollback targets;
    // skipped-identical objects predate this run and must not be deleted on
    // rollback.
    anodizer_core::parallel::lock_recover(uploaded_targets, log, "blob targets").extend(
        report.uploaded.into_iter().map(|key| BlobTarget {
            provider: job.provider_display.to_string(),
            bucket: job.rendered_bucket.clone(),
            overwrote: report.overwrote.contains(&key),
            key,
            region: job.rendered_region.clone(),
            endpoint: job.rendered_endpoint.as_ref().map(|e| e.recorded()),
            endpoint_carries_secret: job
                .rendered_endpoint
                .as_ref()
                .is_some_and(|e| e.carries_secret()),
        }),
    );
    result
}

/// Refuse, before any object is written, a file the job's client-side KMS
/// provider cannot encrypt. A file that cannot be read is left for the
/// upload to report.
fn validate_kms_item_sizes(kms_key: &str, items: &[(PathBuf, String)]) -> Result<()> {
    for (path, _) in items {
        if let Ok(meta) = std::fs::metadata(path) {
            let size = usize::try_from(meta.len()).unwrap_or(usize::MAX);
            crate::kms::validate_kms_plaintext_size(kms_key, size)
                .with_context(|| format!("blobs: cannot upload {}", path.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod run_tests {
    use super::*;
    use anodizer_core::artifact::{Artifact, ArtifactKind};
    use anodizer_core::config::{BlobConfig, Config, CrateConfig, StringOrBool};
    use anodizer_core::context::ContextOptions;

    /// One crate carrying one blob config — the single-crate shape.
    fn config_with_blob(crate_name: &str, blob: BlobConfig) -> Config {
        Config {
            project_name: "demo".to_string(),
            crates: vec![CrateConfig {
                name: crate_name.to_string(),
                path: ".".to_string(),
                blobs: Some(vec![blob]),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// A dry-run context over `config` with the template vars the default
    /// `directory:` (`{{ ProjectName }}/{{ Tag }}`) needs.
    fn dry_run_ctx(config: Config) -> Context {
        let opts = ContextOptions {
            dry_run: true,
            ..Default::default()
        };
        let mut ctx = Context::new(config, opts);
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("ProjectName", "demo");
        ctx.template_vars_mut().set("IsSnapshot", "false");
        ctx
    }

    fn add_archive(ctx: &mut Context, crate_name: &str, path: &str) {
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            name: String::new(),
            path: PathBuf::from(path),
            target: None,
            crate_name: crate_name.to_string(),
            metadata: Default::default(),
            size: None,
        });
    }

    // run_blob_job — the keys a job wrote reach the rollback targets
    // whether or not the job then failed.

    /// A job of three files under `bucket`, whose store refuses `c.txt`.
    fn job_refusing_c(dir: &std::path::Path, bucket: &str) -> BlobJob {
        use crate::upload_tests::{Fault, Faults, Probe};

        let upload_items: Vec<(PathBuf, String)> = ["a.txt", "b.txt", "c.txt"]
            .into_iter()
            .map(|name| {
                let path = dir.join(name);
                std::fs::write(&path, name).unwrap();
                (path, name.to_string())
            })
            .collect();
        let (store, _) = Probe::in_memory(Faults {
            put: Some((Fault::PermissionDenied, "c.txt")),
            ..Default::default()
        });
        BlobJob {
            provider_display: "s3",
            destination: crate::upload::UploadDestination {
                provider: Provider::S3,
                bucket: bucket.to_string(),
                endpoint: None,
            },
            rendered_bucket: bucket.to_string(),
            rendered_directory: "demo/v1.0.0".to_string(),
            rendered_region: Some("us-east-1".to_string()),
            rendered_endpoint: None,
            put_opts_per_item: vec![PutOptions::default(); upload_items.len()],
            upload_items,
            store,
            parallelism_inner: 2,
            client_kms: None,
        }
    }

    /// Two jobs — two blob configs, or one config on each of two crates —
    /// each commit two objects before their third file fails. Every
    /// committed object is a rollback target under its own bucket, and
    /// nothing else is.
    #[test]
    fn a_job_that_fails_part_way_records_the_objects_it_committed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let log =
            anodizer_core::log::StageLogger::new("blob-test", anodizer_core::log::Verbosity::Quiet);
        let targets = std::sync::Mutex::new(Vec::new());
        let skipped = std::sync::atomic::AtomicUsize::new(0);

        for bucket in ["first", "second"] {
            let err = run_blob_job(
                &job_refusing_c(tmp.path(), bucket),
                &runtime,
                &targets,
                &skipped,
                &log,
            )
            .unwrap_err();
            assert!(
                err.to_string()
                    .starts_with("blobs: access denied — check permissions."),
                "{err}"
            );
        }

        let mut recorded: Vec<String> = targets
            .lock()
            .unwrap()
            .iter()
            .map(blob_target_url)
            .collect();
        recorded.sort();
        assert_eq!(
            recorded,
            vec![
                "s3://first/demo/v1.0.0/a.txt",
                "s3://first/demo/v1.0.0/b.txt",
                "s3://second/demo/v1.0.0/a.txt",
                "s3://second/demo/v1.0.0/b.txt",
            ]
        );
        assert!(
            targets
                .lock()
                .unwrap()
                .iter()
                .all(|t| t.region.as_deref() == Some("us-east-1"))
        );
    }

    /// A file its KMS provider cannot encrypt is refused by name before any
    /// job exists; a file that cannot be read is left to the upload.
    #[test]
    fn an_oversized_client_side_kms_file_is_refused_before_any_upload() {
        let tmp = tempfile::TempDir::new().unwrap();
        let fits = tmp.path().join("fits.sig");
        std::fs::write(&fits, vec![b'x'; 4096]).unwrap();
        let over = tmp.path().join("over.tar.gz");
        std::fs::write(&over, vec![b'x'; 4097]).unwrap();
        let item = |path: &std::path::Path| (path.to_path_buf(), "k".to_string());

        validate_kms_item_sizes(
            "awskms://alias/release",
            &[item(&fits), item(&tmp.path().join("missing"))],
        )
        .unwrap();
        let err = validate_kms_item_sizes("awskms://alias/release", &[item(&fits), item(&over)])
            .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            format!(
                "blobs: cannot upload {}: failed to encrypt with kms: awskms encryption \
                 supports files up to 4096 bytes, got 4097 bytes",
                over.display()
            )
        );
    }

    // validate_only — config-validation entry point. Empty required fields
    // bail before any store is built.

    #[test]
    fn validate_only_bails_on_empty_provider() {
        let cfg = BlobConfig {
            provider: String::new(),
            bucket: "b".to_string(),
            ..Default::default()
        };
        let ctx = Context::new(Config::default(), ContextOptions::default());
        let err = validate_only(&cfg, &ctx).expect_err("empty provider must bail");
        assert!(
            err.to_string().contains("provider is required"),
            "got: {err}"
        );
    }

    #[test]
    fn validate_only_bails_on_empty_bucket() {
        let cfg = BlobConfig {
            provider: "s3".to_string(),
            bucket: String::new(),
            ..Default::default()
        };
        let ctx = Context::new(Config::default(), ContextOptions::default());
        let err = validate_only(&cfg, &ctx).expect_err("empty bucket must bail");
        assert!(err.to_string().contains("bucket is required"), "got: {err}");
    }

    #[test]
    fn validate_only_rejects_unknown_provider_after_render() {
        // A bogus literal provider must be caught by Provider::parse inside
        // validate_only, naming the bad value and the valid set.
        let cfg = BlobConfig {
            provider: "gss".to_string(),
            bucket: "b".to_string(),
            ..Default::default()
        };
        let ctx = Context::new(Config::default(), ContextOptions::default());
        let err = validate_only(&cfg, &ctx).expect_err("bad provider must bail");
        let msg = err.to_string();
        assert!(
            msg.contains("gss") && msg.contains("s3"),
            "error must name the bad value and the valid set; got: {msg}"
        );
    }

    // run_report pre-flight — a literal (non-templated) provider typo must
    // fail FAST, before any store build or upload, as a catastrophic Err
    // bubbling out of Stage::run.

    #[test]
    fn literal_provider_typo_fails_preflight() {
        let cfg = BlobConfig {
            provider: "azureblob".to_string(), // typo: valid is "azblob"
            bucket: "b".to_string(),
            ..Default::default()
        };
        let mut ctx = dry_run_ctx(config_with_blob("c", cfg));
        add_archive(&mut ctx, "c", "dist/c-v1.0.0.tar.gz");
        let err = BlobStage
            .run(&mut ctx)
            .expect_err("provider typo must bail");
        assert!(
            err.to_string().contains("azureblob"),
            "preflight error must name the offending provider; got: {err}"
        );
    }

    // skip / if gates — a skipped or falsy-`if` blob config produces no
    // jobs and no publish-report entry (no work attempted).

    #[test]
    fn skip_true_produces_no_publish_report_entry() {
        let cfg = BlobConfig {
            provider: "s3".to_string(),
            bucket: "b".to_string(),
            skip: Some(StringOrBool::Bool(true)),
            ..Default::default()
        };
        let mut ctx = dry_run_ctx(config_with_blob("c", cfg));
        add_archive(&mut ctx, "c", "dist/c.tar.gz");
        BlobStage.run(&mut ctx).expect("skipped config is Ok");
        assert!(
            ctx.publish_report.is_none(),
            "a skipped blob config attempts no work → no report entry"
        );
    }

    #[test]
    fn if_condition_falsy_skips_config() {
        // `if: "{{ false }}"` → the config is gated out before any store
        // build; no work, no report entry.
        let cfg = BlobConfig {
            provider: "s3".to_string(),
            bucket: "b".to_string(),
            if_condition: Some("{{ IsSnapshot }}".to_string()),
            ..Default::default()
        };
        let mut ctx = dry_run_ctx(config_with_blob("c", cfg));
        // IsSnapshot=false (set by dry_run_ctx) → condition falsy → skipped.
        add_archive(&mut ctx, "c", "dist/c.tar.gz");
        BlobStage.run(&mut ctx).expect("falsy-if config is Ok");
        assert!(
            ctx.publish_report.is_none(),
            "falsy `if` gates the config out → no work attempted"
        );
    }

    // snapshot skip — `--snapshot` runs short-circuit the whole stage.

    #[test]
    fn snapshot_run_skips_stage_entirely() {
        let cfg = BlobConfig {
            provider: "s3".to_string(),
            bucket: "b".to_string(),
            ..Default::default()
        };
        let opts = ContextOptions {
            snapshot: true,
            ..Default::default()
        };
        let mut ctx = Context::new(config_with_blob("c", cfg), opts);
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("ProjectName", "demo");
        ctx.template_vars_mut().set("IsSnapshot", "true");
        add_archive(&mut ctx, "c", "dist/c.tar.gz");

        BlobStage.run(&mut ctx).expect("snapshot run is Ok");
        assert!(
            ctx.publish_report.is_none(),
            "snapshot short-circuits the blob stage before any job is built"
        );
    }

    // non-release version guard — wiring proof.

    /// Checks that the non-release version guard is WIRED into `BlobStage::run`,
    /// not merely that the shared `guard_release_version` works in isolation.
    /// Drives the real `Stage::run` entrypoint with a configured blob and a
    /// `0.0.0~SNAPSHOT-<sha>` version on a real-release (non-snapshot,
    /// non-dry-run) ctx, asserting it bails BEFORE any upload (`publish_report`
    /// stays `None`) with an error naming the stage, version, the bucket, and
    /// the override flag. Deleting the `guard_release_version` call at the
    /// `BlobStage::run` call site makes this test fail (the run would proceed
    /// past the guard into preflight/upload).
    #[test]
    fn blob_stage_run_bails_on_non_release_version() {
        let cfg = BlobConfig {
            provider: "s3".to_string(),
            bucket: "releases".to_string(),
            ..Default::default()
        };
        // Real release: NOT snapshot, NOT dry-run, so the guard is live.
        let mut ctx = Context::new(config_with_blob("c", cfg), ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        ctx.template_vars_mut().set("ProjectName", "demo");
        ctx.template_vars_mut().set("IsSnapshot", "false");
        ctx.template_vars_mut()
            .set("Version", "0.0.0~SNAPSHOT-d7813f0");
        add_archive(&mut ctx, "c", "dist/c.tar.gz");

        let err = BlobStage
            .run(&mut ctx)
            .expect_err("a non-release version must bail at BlobStage::run");
        let msg = err.to_string();
        assert!(msg.contains("blob"), "error must name the stage: {msg}");
        assert!(
            msg.contains("0.0.0~SNAPSHOT-d7813f0"),
            "error must name the offending version: {msg}",
        );
        assert!(
            msg.contains("s3://releases"),
            "error must name the destination bucket: {msg}",
        );
        assert!(
            msg.contains("--allow-snapshot-publish"),
            "error must tell the operator how to override: {msg}",
        );
        assert!(
            ctx.publish_report.is_none(),
            "guard must abort BEFORE any upload or report entry",
        );
    }

    /// A pure-workspace config (crates live ONLY under `workspaces[].crates`,
    /// not top-level `crates`) must still name the workspace crate's bucket in
    /// the guard error — `blob_destinations` visits the same `crate_universe` the
    /// predicate does, so the operator is never left with `(none configured)`
    /// exactly when a workspace-only blob was about to be hit.
    #[test]
    fn blob_stage_run_names_workspace_bucket_on_non_release_version() {
        let cfg = BlobConfig {
            provider: "s3".to_string(),
            bucket: "ws-releases".to_string(),
            ..Default::default()
        };
        let config = Config {
            project_name: "demo".to_string(),
            workspaces: Some(vec![anodizer_core::config::WorkspaceConfig {
                name: "ws".to_string(),
                crates: vec![CrateConfig {
                    name: "wscrate".to_string(),
                    path: ".".to_string(),
                    blobs: Some(vec![cfg]),
                    ..Default::default()
                }],
                ..Default::default()
            }]),
            ..Default::default()
        };
        // Real release: NOT snapshot, NOT dry-run, so the guard is live.
        let mut ctx = Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        ctx.template_vars_mut().set("ProjectName", "demo");
        ctx.template_vars_mut().set("IsSnapshot", "false");
        ctx.template_vars_mut()
            .set("Version", "0.0.0~SNAPSHOT-d7813f0");

        let err = BlobStage
            .run(&mut ctx)
            .expect_err("a non-release version must bail at BlobStage::run");
        let msg = err.to_string();
        assert!(
            msg.contains("s3://ws-releases"),
            "error must name the WORKSPACE crate's bucket, not '(none configured)': {msg}",
        );
        assert!(
            !msg.contains("(none configured)"),
            "a configured workspace blob must never report '(none configured)': {msg}",
        );
    }

    /// `required: true` on a workspace-only crate's blob config must
    /// escalate the stage's aggregated required bit — the retain collapse
    /// already visits the universe, so a `config.crates`-only required
    /// derivation would silently demote the workspace crate's gate.
    #[test]
    fn derive_blob_required_sees_workspace_only_crate() {
        let config = Config {
            workspaces: Some(vec![anodizer_core::config::WorkspaceConfig {
                name: "ws".to_string(),
                crates: vec![CrateConfig {
                    name: "ws-only".to_string(),
                    path: ".".to_string(),
                    blobs: Some(vec![BlobConfig {
                        provider: "s3".to_string(),
                        bucket: "ws-releases".to_string(),
                        required: Some(true),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }],
                ..Default::default()
            }]),
            ..Default::default()
        };
        let ctx = Context::new(config, ContextOptions::default());
        assert!(
            ctx.config.crates.is_empty(),
            "fixture must be a pure-workspace config"
        );
        assert!(
            derive_blob_required(&ctx),
            "workspace-only `required: true` must escalate the stage gate"
        );
    }

    // selected_crates filtering — only the selected crate's blob config is
    // considered (workspace per-crate selection).

    #[test]
    fn selected_crates_excludes_unselected_blob_configs() {
        // Two crates, each with a blob config — but only `alpha` is selected.
        // `beta` carries a provider TYPO that would bail preflight if it were
        // considered. Selecting `alpha` only must let the run succeed,
        // proving `beta` was filtered out before preflight.
        let config = Config {
            project_name: "demo".to_string(),
            crates: vec![
                CrateConfig {
                    name: "alpha".to_string(),
                    path: ".".to_string(),
                    blobs: Some(vec![BlobConfig {
                        provider: "s3".to_string(),
                        bucket: "a".to_string(),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
                CrateConfig {
                    name: "beta".to_string(),
                    path: ".".to_string(),
                    blobs: Some(vec![BlobConfig {
                        provider: "BOGUS".to_string(),
                        bucket: "b".to_string(),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let opts = ContextOptions {
            dry_run: true,
            selected_crates: vec!["alpha".to_string()],
            ..Default::default()
        };
        let mut ctx = Context::new(config, opts);
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("ProjectName", "demo");
        ctx.template_vars_mut().set("IsSnapshot", "false");
        add_archive(&mut ctx, "alpha", "dist/alpha.tar.gz");

        BlobStage
            .run(&mut ctx)
            .expect("only the selected (valid) crate is considered");
    }

    // KMS scheme mismatch — caught in the serial prep phase before any
    // upload (gcpkms:// against an s3 bucket). This is a per-job
    // catastrophic Err that bubbles out of Stage::run.
    //
    // Uses a NON-dry-run ctx: the KMS validate-match runs in the store-build
    // path, which dry-run skips. No real store/network is reached because
    // validate_kms_provider_match bails first.

    #[test]
    fn kms_scheme_mismatch_bails_before_upload() {
        let cfg = BlobConfig {
            provider: "s3".to_string(),
            bucket: "b".to_string(),
            kms_key: Some("gcpkms://projects/p/locations/l/keyRings/k/cryptKeys/c".to_string()),
            ..Default::default()
        };
        let mut ctx = Context::new(config_with_blob("c", cfg), ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("ProjectName", "demo");
        ctx.template_vars_mut().set("IsSnapshot", "false");
        add_archive(&mut ctx, "c", "dist/c.tar.gz");

        let err = BlobStage
            .run(&mut ctx)
            .expect_err("gcpkms:// on an s3 bucket must bail");
        let msg = err.to_string();
        assert!(
            msg.contains("not compatible") && msg.contains("awskms://"),
            "KMS mismatch must report the scheme gate before upload; got: {msg}"
        );
    }

    // No-files path — a blob config whose crate has no artifacts attempts
    // no upload and records no report entry (warn-and-continue).

    #[test]
    fn no_files_to_upload_records_no_entry() {
        let cfg = BlobConfig {
            provider: "s3".to_string(),
            bucket: "b".to_string(),
            ..Default::default()
        };
        // No artifacts added for crate "c" → upload_items empty → warn + skip.
        let mut ctx = dry_run_ctx(config_with_blob("c", cfg));
        BlobStage.run(&mut ctx).expect("no-files run is Ok");
        assert!(
            ctx.publish_report.is_none(),
            "no files → no job built → no publish-report entry"
        );
    }

    // Dry-run remote-path assembly — the dry-run branch logs the assembled
    // provider://bucket/directory/key for each file WITHOUT building a
    // store. The captured log lines must carry the templated target
    // (region/endpoint/custom directory all rendered).

    #[test]
    fn dry_run_logs_templated_remote_target() {
        let capture = anodizer_core::log::LogCapture::new();
        let cfg = BlobConfig {
            provider: "s3".to_string(),
            bucket: "{{ ProjectName }}-releases".to_string(),
            directory: Some("artifacts/{{ Tag }}".to_string()),
            ..Default::default()
        };
        let mut ctx = dry_run_ctx(config_with_blob("c", cfg));
        ctx.with_log_capture(capture.clone());
        add_archive(&mut ctx, "c", "dist/myapp-v1.0.0.tar.gz");

        BlobStage.run(&mut ctx).expect("dry-run is Ok");

        let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        assert!(
            lines.iter().any(|l| l.contains("(dry-run)")
                && l.contains("demo-releases/artifacts/v1.0.0/myapp-v1.0.0.tar.gz")),
            "dry-run must log the templated bucket+directory+key target; got: {lines:?}"
        );
        assert!(
            ctx.publish_report.is_none(),
            "dry-run uploads nothing → no publish-report entry"
        );
    }

    /// A real upload to an S3 endpoint a secret was rendered into, which
    /// refuses the connection, then the rollback of what the run recorded:
    /// no line, no error, no outcome and no record holds the secret, and the
    /// record carries the flag the rollback reads.
    #[test]
    #[serial_test::serial(aws_env)]
    fn a_failed_upload_and_rollback_on_a_secret_endpoint_print_no_part_of_the_secret() {
        use anodizer_core::Publisher as _;
        use anodizer_core::config::{HumanDuration, RetryConfig};
        const SECRET: &str = "ghp_PROBESECRETvalue0123456789";
        let _skip_signature =
            anodizer_core::test_helpers::env::EnvGuard::set("AWS_SKIP_SIGNATURE", "true");
        let _endpoint = anodizer_core::test_helpers::env::EnvGuard::remove("AWS_ENDPOINT");
        let _endpoint_url = anodizer_core::test_helpers::env::EnvGuard::remove("AWS_ENDPOINT_URL");
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("app.tar.gz");
        std::fs::write(&file, b"payload").unwrap();
        let mut config = config_with_blob(
            "app",
            BlobConfig {
                provider: "s3".to_string(),
                bucket: "b2".to_string(),
                region: Some("us-east-1".to_string()),
                endpoint: Some(
                    "http://127.0.0.1:1/{{ .Env.PROBE_TOKEN }}/ep?sig={{ .Env.PROBE_TOKEN }}"
                        .to_string(),
                ),
                ..Default::default()
            },
        );
        config.retry = Some(RetryConfig {
            attempts: 1,
            delay: HumanDuration(std::time::Duration::from_millis(1)),
            max_delay: HumanDuration(std::time::Duration::from_millis(1)),
            max_elapsed: None,
        });
        let mut ctx = dry_run_ctx(config);
        ctx.options.dry_run = false;
        ctx.template_vars_mut().set_env("PROBE_TOKEN", SECRET);
        let capture = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(capture.clone());
        add_archive(&mut ctx, "app", file.to_str().unwrap());

        let report = BlobStage.run_report(&mut ctx).expect("the jobs are built");
        let err = report.exec.expect("the upload ran").unwrap_err();
        let shown = format!("{err:#}");
        assert!(!shown.contains(SECRET), "{shown}");
        assert!(
            shown.contains("http://127.0.0.1:1/{{ .Env.PROBE_TOKEN }}/ep?sig=<redacted>"),
            "the request URL prints the endpoint as written: {shown}"
        );
        for (_, line) in capture.all_messages() {
            assert!(!line.contains(SECRET), "{line}");
        }

        let target = BlobTarget {
            provider: "s3".to_string(),
            bucket: "b2".to_string(),
            key: "demo/v1.0.0/app.tar.gz".to_string(),
            region: Some("us-east-1".to_string()),
            endpoint: Some(format!("http://127.0.0.1:1/{SECRET}/ep?sig={SECRET}")),
            endpoint_carries_secret: true,
            overwrote: false,
        };
        let evidence = crate::publisher::blob_evidence(std::slice::from_ref(&target));
        let recorded: anodizer_core::publish_evidence::BlobTargetSnapshot =
            serde_json::from_value(serde_json::to_value(&target).expect("the record encodes"))
                .expect("the record decodes");
        assert!(recorded.endpoint_carries_secret);
        let err = crate::BlobPublisher::new()
            .rollback(&mut ctx, &evidence)
            .expect_err("an object left in place fails the row");
        assert!(!format!("{err:#}").contains(SECRET), "{err:#}");
        let warnings = capture.warn_messages();
        assert!(
            warnings
                .iter()
                .any(|w| w.starts_with("DELETE s3://b2/demo/v1.0.0/app.tar.gz failed")),
            "{warnings:?}"
        );
        for (_, line) in capture.all_messages() {
            assert!(!line.contains(SECRET), "{line}");
        }
    }
}
