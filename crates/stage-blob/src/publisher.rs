//! [`anodizer_core::Publisher`] wrapper around [`BlobStage`]'s `run`.
//!
//! Lives in `stage-blob` (not `stage-publish`) so the cloud-storage upload
//! path can implement the trait without a `stage-publish` → `stage-blob`
//! upload-time coupling. The upload itself runs via [`BlobStage`] and is NOT
//! registered in `stage-publish`'s `configured_publishers` (that would fire
//! the object-store upload twice). `stage-publish` DOES depend on
//! `anodizer-stage-blob` so `registry::rollback_publishers` can construct a
//! `BlobPublisher` for the rollback paths alone — resolving the seeded `blob`
//! report row to delete its mirrored objects on a teardown.
//!
//! Group: [`anodizer_core::PublisherGroup::Assets`] (uploadable bytes,
//! server-side deletable). `required = false`.
//!
//! Rollback shape: each provider's [`object_store::ObjectStore`] exposes a
//! `delete` API. The publisher captures
//! structured `BlobTarget` tuples (provider, bucket, key, region,
//! endpoint) at upload time and persists them to
//! [`anodizer_core::PublishEvidence`]`.extra.blob_targets`; the rollback
//! path decodes those, reconstructs the store via
//! `crate::store::build_store`, and issues `store.delete(&path).await`
//! per object. `object_store::Error::NotFound` is treated as success
//! (the object was already gone — common when an operator pre-deletes
//! via the cloud console or a prior partial rollback already ran).
//!
//! Legacy evidence (written before the structured-target capture
//! published) carries only `artifact_paths` with no `blob_targets` payload;
//! the rollback path falls back to a per-object warn-only manual-cleanup
//! checklist for those runs (see `blob_manual_cleanup_msg`). The
//! warn-only fallback is also reached when `decode_blob_targets`
//! returns an empty list, which keeps the trait forward-compatible
//! with any future evidence-shape change.

use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;

use crate::run::BlobStage;

/// One blob upload target as recorded in evidence.
///
/// The five fields are the minimum needed to reconstruct a
/// [`crate::store::build_store`] handle plus the [`object_store::path::Path`]
/// to DELETE. Upload-side concerns (KMS, ACL, cache-control,
/// content-disposition) are intentionally omitted — they shape the
/// upload metadata, not the delete operation.
///
/// - `provider` — dispatches `build_store` to the correct backend
///   (`"s3"` / `"gs"` / `"azblob"`, matching
///   [`crate::Provider::display_name`]).
/// - `bucket` — post-template bucket / container name.
/// - `key` — post-template object key WITHIN the bucket (already
///   includes the rendered directory prefix; matches
///   [`object_store::path::Path::from`] input).
/// - `region` — required for S3 (Optional for forward-compat with non-S3
///   providers); `None` for GCS / Azure.
/// - `endpoint` — required for S3-compatible storage (MinIO, R2, DO
///   Spaces, Backblaze B2); `None` for plain AWS / GCS / Azure.
///
/// Aliased to the core-owned snapshot so the evidence schema lives in
/// [`anodizer_core::publish_evidence`].
pub(crate) type BlobTarget = anodizer_core::publish_evidence::BlobTargetSnapshot;

/// Render the operator-readable `<provider>://<bucket>/<key>` URL for a
/// [`BlobTarget`]. Used by the publisher to populate
/// [`anodizer_core::PublishEvidence`]`.artifact_paths` so the text
/// `anodizer tag rollback` summary keeps rendering the same shape that
/// shipped before the structured-target capture existed.
///
/// Free function rather than an inherent impl because [`BlobTarget`]
/// is a type alias for a core-owned struct — Rust does not allow
/// inherent impls on type aliases.
pub(crate) fn blob_target_url(t: &BlobTarget) -> String {
    format!("{}://{}/{}", t.provider, t.bucket, t.key)
}

/// Encode the per-target tuples into the typed
/// [`anodizer_core::PublishEvidenceExtra::Blob`] variant. Mirrors the cloudsmith
/// pattern (typed `Cloudsmith` variant).
pub(crate) fn encode_blob_targets(targets: &[BlobTarget]) -> anodizer_core::PublishEvidenceExtra {
    anodizer_core::PublishEvidenceExtra::Blob(anodizer_core::publish_evidence::BlobExtra {
        blob_targets: targets.to_vec(),
    })
}

/// Decode the typed Blob variant. Returns an empty vec when the
/// variant doesn't match — rollback then falls back to the warn-only
/// manual-cleanup path instead of crashing.
pub(crate) fn decode_blob_targets(extra: &anodizer_core::PublishEvidenceExtra) -> Vec<BlobTarget> {
    match extra {
        anodizer_core::PublishEvidenceExtra::Blob(b) => b.blob_targets.clone(),
        _ => Vec::new(),
    }
}

/// [`anodizer_core::Publisher`] adapter over [`BlobStage`]'s `run`.
///
/// Evidence records ONLY files that actually ended up in the store (via
/// `BlobStage::run_report`). The prior pre-upload capture would
/// have given an operator running `anodizer tag rollback` a checklist of paths
/// that never existed when a mid-stream upload failed; the post-upload
/// snapshot is the safer end state — fewer rollback items, no phantom
/// targets.
pub struct BlobPublisher {
    /// Config-level override for `retain_on_rollback()`. `None` means
    /// the publisher participates in rollback (the default); `Some(true)`
    /// opts this publisher out of rollback so its successful uploads are
    /// left in place even when the pipeline rolls back.
    retain_on_rollback_override: Option<bool>,
}

impl BlobPublisher {
    pub fn new() -> Self {
        Self {
            retain_on_rollback_override: None,
        }
    }

    /// Construct with a config-supplied `retain_on_rollback` override.
    pub fn with_retain_on_rollback(retain_on_rollback_override: Option<bool>) -> Self {
        Self {
            retain_on_rollback_override,
        }
    }
}

impl Default for BlobPublisher {
    fn default() -> Self {
        Self::new()
    }
}

/// The warn message [`BlobPublisher`]'s [`anodizer_core::Publisher::rollback`]
/// emits for one recorded object key when structured `blob_targets` evidence
/// is absent
/// (`anodizer tag rollback` against a run written before the structured-target
/// capture existed). Exposed as a helper so tests can check the wording
/// without intercepting stderr.
///
/// The PRIMARY rollback path issues a real
/// `ObjectStore::delete` against each captured
/// [`BlobTarget`]; this helper is reached only when `extra.blob_targets`
/// is absent or empty.
pub(crate) fn blob_manual_cleanup_msg(target: &str) -> String {
    format!(
        "cannot auto-delete blob {} — legacy evidence without structured targets; delete manually via the cloud provider's console or `aws s3 rm` / `gsutil rm` / `az storage blob delete`",
        target
    )
}

/// The evidence for the objects `uploaded` names. The `artifact_paths` slot
/// keeps the operator-readable `<provider>://<bucket>/<key>` form for the
/// text-only `anodizer tag rollback` summary; the structured copy in
/// `extra.blob_targets` is the authoritative source for the DELETE call.
pub(crate) fn blob_evidence(uploaded: &[BlobTarget]) -> anodizer_core::PublishEvidence {
    let mut evidence = anodizer_core::PublishEvidence::new("blob");
    if let Some(first) = uploaded.first() {
        evidence.primary_ref = Some(blob_target_url(first));
    }
    evidence.artifact_paths = uploaded
        .iter()
        .map(|t| std::path::PathBuf::from(blob_target_url(t)))
        .collect();
    evidence.extra = encode_blob_targets(uploaded);
    evidence
}

impl anodizer_core::Publisher for BlobPublisher {
    fn name(&self) -> &str {
        "blob"
    }

    fn group(&self) -> anodizer_core::PublisherGroup {
        anodizer_core::PublisherGroup::Assets
    }

    /// Forward-compat trait method only. The effective
    /// `required` flag for the blob stage's outcome is derived
    /// per-run from `BlobConfig.required` in
    /// `crate::run::record_blob_result` (called by
    /// [`crate::run::BlobStage`]), not by this trait method. The
    /// trait impl has no access to the active `Context`, so it
    /// returns `false` and the actual policy is enforced inside the
    /// stage. Kept as `false` so a future refactor that drops the
    /// trait-vs-stage split doesn't silently start failing pipelines
    /// that don't opt into `required:`.
    fn required(&self) -> bool {
        false
    }

    fn run(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::PublishEvidence> {
        // Only objects that actually uploaded are recorded. On a failure
        // the ones written before it ride to the `Failed` row, so a rollback
        // can delete them.
        let report = BlobStage::new().run_report(ctx)?;
        if let Some(Err(err)) = report.exec {
            if !report.targets.is_empty() {
                ctx.record_pending_evidence(blob_evidence(&report.targets));
            }
            return Err(err);
        }
        Ok(blob_evidence(&report.targets))
    }

    fn rollback(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> anyhow::Result<()> {
        let log = ctx.logger("publish");

        // Primary path: structured targets → real `ObjectStore::delete`.
        let targets = decode_blob_targets(&evidence.extra);
        if !targets.is_empty() {
            return rollback_via_object_store(ctx, &log, &targets);
        }

        // Fallback path: legacy evidence with only `artifact_paths` and
        // no structured `blob_targets` — emit the per-object manual
        // cleanup checklist. Reached for runs written before the
        // structured-target capture existed, and for any future evidence
        // shape that doesn't carry the targets list.
        if evidence.artifact_paths.is_empty() && evidence.primary_ref.is_none() {
            log.warn(&anodizer_core::rollback_empty_warning_msg(
                ctx,
                "blob",
                "upload targets",
            ));
            return Ok(());
        }
        let mut outcome = anodizer_core::RollbackOutcome::new("blob");
        for path in &evidence.artifact_paths {
            let shown = path.display().to_string();
            log.warn(&blob_manual_cleanup_msg(&shown));
            outcome.left_by_design(shown);
        }
        log.status(&format!(
            "blob rollback emitted manual-cleanup checklist for {} (legacy evidence)",
            anodizer_core::text::count_noun(evidence.artifact_paths.len(), "object", "objects")
        ));
        outcome.into_result()
    }

    /// Live object-store probe, run before any tag is cut: construct the same
    /// store the publish uses and perform a PUT → HEAD → DELETE canary
    /// round-trip against every deduplicated destination. A failure to a
    /// `required` destination Blocks the release (blob is an irreversible
    /// upload that gates the one-way-door publishers); a failure to an
    /// optional one Warns. Pass when blob is deselected or no destination is
    /// configured. See `crate::preflight` for the round-trip details.
    fn preflight(&self, ctx: &Context) -> anyhow::Result<anodizer_core::PreflightCheck> {
        crate::preflight::run_preflight(ctx)
    }

    fn rollback_scope_needed(&self) -> Option<&'static str> {
        // No single env-var gate: blob credentials are provider-specific
        // (S3 `AWS_*`, GCS `GOOGLE_APPLICATION_CREDENTIALS`, Azure
        // `AZURE_STORAGE_*`), and `rollback_scope_needed` is a static `&str`
        // with no access to the active provider. A scope label here would be
        // matched against its first whitespace token as an env-var name (see
        // `rollback_scope_label_available`), so any human-readable phrase
        // would gate to a var that is never set and silently skip every blob
        // rollback. `rollback_via_object_store` already reports a
        // missing/invalid credential (per-target `build_store` / `delete`
        // failure → warn, the object left in place and the row failed), so
        // the right scope answer is None.
        None
    }

    fn skips_on_nightly(&self) -> bool {
        // Object-store blobs upload to the configured `directory:` path
        // (which can template in the version), so a nightly re-upload writes
        // to its own path rather than clobbering a long-lived registry entry.
        // There is therefore no reason to opt out of nightly runs.
        // (`keep_single_release` is a GitHub-release retention knob and does
        // NOT govern the blob layer.)
        false
    }

    fn retain_on_rollback(&self) -> bool {
        self.retain_on_rollback_override.unwrap_or(false)
    }
}

/// What the rollback says after the URL of an object the run overwrote, which
/// it leaves in place.
pub(crate) const OVERWRITE_WARNING: &str =
    " overwrote an object that existed before this release; left in place";

/// Group structured `BlobTarget`s by their `(provider, bucket, region,
/// endpoint)` key, construct one `ObjectStore` per group, then issue a
/// `delete` per object. Every object is attempted: a per-object failure
/// (other than `NotFound`) is warned about and left in place, and
/// `NotFound` is treated as success because the object was already gone.
///
/// Returns an error naming each object left in place
/// ([`anodizer_core::RollbackOutcome`]); the rollback engine records it as
/// this row's `RollbackFailed` and still runs every sibling publisher's
/// rollback.
fn rollback_via_object_store(
    ctx: &mut Context,
    log: &StageLogger,
    targets: &[BlobTarget],
) -> anyhow::Result<()> {
    use crate::provider::Provider;
    use crate::store::build_store;
    use anodizer_core::config::BlobConfig;
    use object_store::ObjectStoreExt as _;

    // Group by (provider, bucket, region, endpoint) so one
    // `ObjectStore` handle across every key in the same bucket / region
    // / endpoint scope. The grouping key is deliberately lossless: two
    // targets that differ in `endpoint` (e.g. one cross-account R2
    // upload alongside an AWS bucket) get their own store handle.
    /// `(provider, bucket, region, endpoint)` — the addressing tuple
    /// `build_store` needs to construct a unique `ObjectStore` handle.
    type StoreGroupKey = (String, String, Option<String>, Option<String>);
    let mut groups: std::collections::BTreeMap<StoreGroupKey, Vec<&BlobTarget>> =
        std::collections::BTreeMap::new();
    for t in targets {
        groups
            .entry((
                t.provider.clone(),
                t.bucket.clone(),
                t.region.clone(),
                t.endpoint.clone(),
            ))
            .or_default()
            .push(t);
    }

    // One tokio runtime for the whole rollback call. `block_on` here is
    // safe because `Publisher::rollback` is invoked synchronously from
    // `stage_publish::rollback::execute_rollback_step` (which itself runs
    // on the synchronous CLI thread — no enclosing tokio runtime).
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("blob: failed to construct tokio runtime: {}", e))?;

    let mut deleted = 0usize;
    let mut already_absent = 0usize;
    let mut outcome = anodizer_core::RollbackOutcome::new("blob");
    let left_group = |outcome: &mut anodizer_core::RollbackOutcome, group: &[&BlobTarget]| {
        for t in group {
            outcome.left_in_place(blob_target_url(t));
        }
    };

    for ((provider_str, bucket, region, _), group_targets) in &groups {
        // A recorded template whose variable is unset in this run would
        // render to another URL, so the group is refused before any store
        // is built and nothing is sent.
        let endpoint_url = match group_targets[0].endpoint_url(ctx.template_vars()) {
            None => None,
            Some(Ok(url)) => Some(url),
            Some(Err(e)) => {
                log.warn(&format!(
                    "blob rollback skipped {provider_str}://{bucket}: {e:#} (manual cleanup may be required)"
                ));
                left_group(&mut outcome, group_targets);
                continue;
            }
        };
        // object_store names the request URL in its errors, which starts
        // with the endpoint as rendered.
        let redact = |text: String| match &endpoint_url {
            Some(e) => anodizer_core::http::redact_rendered(&text, e),
            None => text,
        };
        // Synthesize a minimal `BlobConfig` sufficient for
        // `build_store`'s DELETE path. KMS / ACL / cache-control / etc.
        // are upload-side concerns and intentionally omitted — the delete
        // operation only needs auth + addressing. `disable_ssl` is dropped
        // here too, but that's not an upload-side concern: an http://
        // endpoint still yields the right `allow_http` on its own, since
        // `build_s3_store` derives it from the endpoint scheme as well as
        // the explicit flag.
        let cfg = BlobConfig {
            provider: provider_str.clone(),
            bucket: bucket.clone(),
            region: region.clone(),
            ..Default::default()
        };

        let provider = match Provider::parse(provider_str) {
            Ok(p) => p,
            Err(e) => {
                log.warn(&format!(
                    "blob rollback skipped {}://{} — unknown provider in evidence: {:#}",
                    provider_str, bucket, e
                ));
                left_group(&mut outcome, group_targets);
                continue;
            }
        };

        let store = match build_store(provider, &cfg, bucket, endpoint_url.as_ref(), ctx) {
            Ok(s) => s,
            Err(e) => {
                log.warn(&redact(format!(
                    "blob rollback skipped {provider_str}://{bucket} — build_store failed: {e:#}"
                )));
                left_group(&mut outcome, group_targets);
                continue;
            }
        };

        for t in group_targets {
            let path = object_store::path::Path::from(t.key.as_str());
            let url = blob_target_url(t);
            // The run replaced an object that was there before it. Deleting
            // the key would not bring the previous version back, so the
            // object this run wrote stays and the operator is told.
            if t.overwrote {
                // not-a-credential: provider://bucket/key of the uploaded object
                log.warn(&format!(
                    "{url}{OVERWRITE_WARNING} (restore the previous version from the bucket's own versioning or a backup)"
                ));
                outcome.left_by_design(url);
                continue;
            }
            match rt.block_on(store.delete(&path)) {
                Ok(()) => {
                    // not-a-credential: provider://bucket/key of the uploaded object
                    log.status(&format!("deleted {}", url));
                    deleted += 1;
                }
                Err(object_store::Error::NotFound { .. }) => {
                    // Object already gone — operator pre-deleted via the
                    // cloud console, or a prior partial rollback already
                    // ran. Idempotent: treat as success.
                    // not-a-credential: provider://bucket/key of the uploaded object
                    log.status(&format!("{} already absent (treating as success)", url));
                    already_absent += 1;
                }
                Err(e) => {
                    log.warn(&redact(format!(
                        "DELETE {url} failed: {e} (manual cleanup may be required)"
                    )));
                    outcome.left_in_place(url);
                }
            }
        }
    }

    log.status(&format!(
        "blob rollback complete — {} deleted, {} already absent, {} overwritten (left in place by design), {}",
        anodizer_core::text::count_noun(deleted, "object", "objects"),
        anodizer_core::text::count_noun(already_absent, "object", "objects"),
        anodizer_core::text::count_noun(outcome.by_design_count(), "object", "objects"),
        outcome.failure_tally()
    ));
    outcome.into_result()
}

/// Whether the object a [`BlobTargetSnapshot`] points at exists in its
/// bucket, via a `HEAD` through the SAME `ObjectStore` backend (and ambient
/// credential chain) the upload used — the strongest honest post-publish
/// presence probe for buckets with no public read URL.
///
/// Returns `Ok(true)` when the object exists, `Ok(false)` on a definitive
/// not-found, and `Err(_)` when the store could not be built or the HEAD
/// failed for any other reason (auth, network) — the caller must report
/// that as "could not verify", never as "absent".
///
/// [`BlobTargetSnapshot`]: anodizer_core::publish_evidence::BlobTargetSnapshot
pub fn blob_object_exists(
    ctx: &Context,
    target: &anodizer_core::publish_evidence::BlobTargetSnapshot,
) -> anyhow::Result<bool> {
    use crate::provider::Provider;
    use crate::store::build_store;
    use anodizer_core::config::BlobConfig;
    use object_store::ObjectStoreExt as _;

    let provider = Provider::parse(&target.provider)?;
    // Addressing-only config, mirroring the rollback path: HEAD needs auth +
    // addressing, none of the upload-side KMS/ACL/cache concerns.
    let cfg = BlobConfig {
        provider: target.provider.clone(),
        bucket: target.bucket.clone(),
        region: target.region.clone(),
        ..Default::default()
    };
    // A recorded template that does not render in this run is an error
    // before any store is built, so the HEAD is never sent to another URL.
    let endpoint_url = target.endpoint_url(ctx.template_vars()).transpose()?;
    let redact = |text: String| match &endpoint_url {
        Some(e) => anodizer_core::http::redact_rendered(&text, e),
        None => text,
    };
    let store = build_store(provider, &cfg, &target.bucket, endpoint_url.as_ref(), ctx)
        .map_err(|e| anyhow::anyhow!(redact(format!("{e:#}"))))?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("blob: failed to construct tokio runtime: {}", e))?;
    let path = object_store::path::Path::from(target.key.as_str());
    match rt.block_on(store.head(&path)) {
        Ok(_) => Ok(true),
        Err(object_store::Error::NotFound { .. }) => Ok(false),
        Err(e) => Err(anyhow::anyhow!(redact(format!(
            "HEAD {} failed: {e}",
            blob_target_url(target)
        )))),
    }
}

/// True when at least one selected crate has a `blobs:` block. Mirrors the
/// dispatch predicate `BlobStage::run` evaluates internally; used by the
/// stage-publish registry to decide whether to push a `BlobPublisher`.
pub fn is_configured(ctx: &Context) -> bool {
    let selected = &ctx.options.selected_crates;
    ctx.config
        .selected_crates(selected)
        .into_iter()
        .any(|c| c.blobs.as_ref().is_some_and(|v| !v.is_empty()))
}

#[cfg(test)]
mod publisher_tests {
    use super::*;
    use anodizer_core::config::{BlobConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;
    use anodizer_core::{PreflightCheck, PublishEvidence, Publisher, PublisherGroup};

    #[test]
    fn blob_object_exists_unknown_provider_is_an_error_not_absent() {
        // A presence probe that cannot even build a store must return Err —
        // mapping it to "absent" would fabricate a missing-object finding.
        let ctx = TestContextBuilder::new().build();
        let target = anodizer_core::publish_evidence::BlobTargetSnapshot {
            provider: "not-a-provider".to_string(),
            bucket: "bkt".to_string(),
            key: "k".to_string(),
            region: None,
            endpoint: None,
            endpoint_carries_secret: false,
            overwrote: false,
        };
        assert!(blob_object_exists(&ctx, &target).is_err());
    }

    #[test]
    fn blob_publisher_classification() {
        let p = BlobPublisher::new();
        assert_eq!(p.name(), "blob");
        assert_eq!(p.group(), PublisherGroup::Assets);
        assert!(!p.required());
        // No static scope gate: blob creds are provider-specific, so rollback
        // is best-effort (see the rollback_scope_needed impl) rather than gated
        // on one env var that would never resolve.
        assert_eq!(p.rollback_scope_needed(), None);
    }

    #[test]
    fn blob_preflight_defaults_to_pass() {
        let ctx = TestContextBuilder::new().build();
        let p = BlobPublisher::new();
        assert!(matches!(
            p.preflight(&ctx).expect("preflight ok"),
            PreflightCheck::Pass
        ));
    }

    #[test]
    fn blob_rollback_warns_when_no_targets_recorded() {
        let capture = anodizer_core::log::LogCapture::new();
        let mut ctx = TestContextBuilder::new().build();
        ctx.with_log_capture(capture.clone());
        let evidence = PublishEvidence::new("blob");
        let p = BlobPublisher::new();
        assert!(p.rollback(&mut ctx, &evidence).is_ok());

        let warns = capture.warn_messages();
        assert!(
            warns.iter().any(|m| m.contains("blob")
                && m.contains("upload targets")
                && m.contains("verify")),
            "expected captured warn naming publisher + target-noun + 'verify'; got: {warns:?}"
        );
    }

    /// Important #3 — evidence carries only files that actually uploaded,
    /// not the planned set. With no real store wired up the run path
    /// returns an empty list rather than fabricating one — the assertion
    /// is structural: the resulting evidence shape is empty, not
    /// pre-populated with planned-but-unsent paths.
    #[test]
    fn blob_publisher_records_only_uploaded_keys() {
        // Empty crates → no upload jobs → empty evidence.
        let mut ctx = TestContextBuilder::new().build();
        let p = BlobPublisher::new();
        let evidence = p
            .run(&mut ctx)
            .expect("run should not error on empty config");
        assert!(
            evidence.artifact_paths.is_empty(),
            "no jobs → no recorded uploads, got {:?}",
            evidence.artifact_paths
        );
        assert!(evidence.primary_ref.is_none());
    }

    /// Per-key warn message shape is fixed by `blob_manual_cleanup_msg`;
    /// tests check the wording here so a future refactor cannot silently
    /// drop the actionable instruction.
    #[test]
    fn blob_manual_cleanup_msg_is_actionable() {
        let msg = blob_manual_cleanup_msg("s3://my-bucket/myapp/v1.0.0/foo.tar.gz");
        assert!(
            msg.contains("s3://my-bucket/myapp/v1.0.0/foo.tar.gz"),
            "{msg}"
        );
        assert!(msg.contains("aws s3 rm"), "{msg}");
        assert!(msg.contains("gsutil rm"), "{msg}");
        assert!(msg.contains("az storage blob delete"), "{msg}");
        assert!(msg.contains("legacy evidence"), "{msg}");
    }

    #[test]
    fn is_configured_false_without_blobs_block() {
        let ctx = TestContextBuilder::new().build();
        assert!(!is_configured(&ctx));
    }

    #[test]
    fn is_configured_true_when_crate_opts_in() {
        let crate_cfg = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            blobs: Some(vec![BlobConfig {
                provider: "s3".to_string(),
                bucket: "my-bucket".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![crate_cfg]).build();
        assert!(is_configured(&ctx));
    }

    /// A pure-workspace config (`blobs:` only under `workspaces[].crates`)
    /// must register as configured: `BlobStage::run` uploads the workspace
    /// crate's blobs, so a `false` here means the rollback path cannot
    /// resolve the `blob` publisher ("publisher not found") for objects
    /// that WERE uploaded — and `--publishers blob` would reject the run.
    #[test]
    fn is_configured_true_for_workspace_only_blobs() {
        let crate_cfg = CrateConfig {
            name: "ws-only".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            blobs: Some(vec![BlobConfig {
                provider: "s3".to_string(),
                bucket: "ws-bucket".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new()
            .workspaces(vec![anodizer_core::config::WorkspaceConfig {
                name: "ws".to_string(),
                crates: vec![crate_cfg],
                ..Default::default()
            }])
            .build();
        assert!(
            ctx.config.crates.is_empty(),
            "fixture must be a pure-workspace config"
        );
        assert!(is_configured(&ctx));
    }

    /// `BlobTarget` is the structured shape persisted to
    /// `PublishEvidence.extra.blob_targets`. A serde roundtrip must
    /// preserve every field — losing `region` / `endpoint` would force
    /// the rollback DELETE through `build_store`'s `from_env()` fallback
    /// (which can pick up the wrong region from the operator's
    /// `AWS_REGION` env at rollback time, deleting the wrong bucket).
    #[test]
    fn blob_target_serde_roundtrip() {
        let t = BlobTarget {
            provider: "s3".to_string(),
            bucket: "my-bucket".to_string(),
            key: "myapp/v1.0.0/foo.tar.gz".to_string(),
            region: Some("us-west-2".to_string()),
            endpoint: Some("https://s3.example.com".to_string()),
            endpoint_carries_secret: false,
            overwrote: false,
        };
        let encoded = encode_blob_targets(std::slice::from_ref(&t));
        let decoded = decode_blob_targets(&encoded);
        assert_eq!(decoded, vec![t.clone()]);

        // Wire-format check: serialize through evidence and inspect the
        // JSON to confirm the array rides under the `blob_targets`
        // key (matches the pre-typed shape, parallel to
        // `cloudsmith_targets`).
        let mut e = PublishEvidence::new("blob");
        e.extra = encoded;
        let s = serde_json::to_string(&e).expect("serialize");
        let v: serde_json::Value = serde_json::from_str(&s).expect("parse");
        let arr = v["extra"]["blob_targets"]
            .as_array()
            .expect("blob_targets array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["provider"], "s3");
        assert_eq!(arr[0]["bucket"], "my-bucket");
        assert_eq!(arr[0]["key"], "myapp/v1.0.0/foo.tar.gz");
        assert_eq!(arr[0]["region"], "us-west-2");
        assert_eq!(arr[0]["endpoint"], "https://s3.example.com");
    }

    /// `region` and `endpoint` are `None` for GCS / Azure / vanilla S3
    /// without a custom endpoint; decode must accept payloads where the
    /// keys are omitted (forward-compat with future evidence written by
    /// a serializer that doesn't emit `null` for `None`).
    #[test]
    fn blob_target_decode_tolerates_missing_optional_fields() {
        // Hand-rolled JSON matching the evidence shape — wrapped in
        // the `PublishEvidence` envelope so deserialization exercises
        // the same untagged-enum path live evidence files take.
        let raw = r#"{
            "schema_version": 1,
            "publisher": "blob",
            "artifact_paths": [],
            "extra": {
                "blob_targets": [
                    {
                        "provider": "gs",
                        "bucket": "gcs-bucket",
                        "key": "myapp/v1.0.0/foo.tar.gz"
                    },
                    {
                        "provider": "azblob",
                        "bucket": "azure-container",
                        "key": "myapp/v1.0.0/bar.tar.gz",
                        "region": null,
                        "endpoint": null
                    }
                ]
            }
        }"#;
        let e: PublishEvidence = serde_json::from_str(raw).expect("deserialize");
        let decoded = decode_blob_targets(&e.extra);
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].provider, "gs");
        assert!(decoded[0].region.is_none());
        assert!(decoded[0].endpoint.is_none());
        assert_eq!(decoded[1].provider, "azblob");
        assert!(decoded[1].region.is_none());
        assert!(decoded[1].endpoint.is_none());
    }

    /// Non-Blob variant decodes to empty so rollback dispatch falls
    /// through to the legacy warn-only path.
    #[test]
    fn blob_target_decode_empty_on_missing_key() {
        assert!(decode_blob_targets(&anodizer_core::PublishEvidenceExtra::Empty).is_empty());
        // Empty Blob variant: array present but vacant.
        let empty =
            anodizer_core::PublishEvidenceExtra::Blob(anodizer_core::publish_evidence::BlobExtra {
                blob_targets: Vec::new(),
            });
        assert!(decode_blob_targets(&empty).is_empty());
        // Wrong variant entirely.
        let wrong = anodizer_core::PublishEvidenceExtra::Homebrew(
            anodizer_core::publish_evidence::HomebrewExtra {
                homebrew_targets: Vec::new(),
            },
        );
        assert!(decode_blob_targets(&wrong).is_empty());
    }

    /// Evidence that pre-dates the structured-target capture (only
    /// `artifact_paths`, no `extra.blob_targets`) must NOT panic at
    /// rollback time; it must emit the warn-only manual-cleanup
    /// checklist instead. This is the "legacy evidence" forward-compat
    /// guarantee.
    #[test]
    fn blob_publisher_rollback_falls_back_to_warn_for_legacy_evidence() {
        let mut ctx = TestContextBuilder::new().build();
        let mut evidence = PublishEvidence::new("blob");
        // Legacy shape: artifact_paths populated, but extra.blob_targets
        // is absent (the field was added by B14).
        evidence.artifact_paths = vec![
            std::path::PathBuf::from("s3://legacy-bucket/myapp/v0.1.0/legacy.tar.gz"),
            std::path::PathBuf::from("s3://legacy-bucket/myapp/v0.1.0/legacy.zip"),
        ];
        evidence.primary_ref = Some("s3://legacy-bucket/myapp/v0.1.0/legacy.tar.gz".to_string());
        let p = BlobPublisher::new();
        // A legacy record names no object a DELETE can address, so each
        // path is left in place by design behind its cleanup warning.
        let err = p.rollback(&mut ctx, &evidence).expect_err("left by design");
        let by_design = err
            .downcast_ref::<anodizer_core::LeftInPlaceByDesign>()
            .expect("the row is left in place by design");
        assert_eq!(by_design.targets.len(), 2, "{by_design:?}");
    }

    /// When `extra.blob_targets` is populated, rollback dispatches into
    /// `rollback_via_object_store` instead of the warn-only path. An
    /// unreachable endpoint fails the delete (connection refused →
    /// `object_store::Error::Generic`), so the rollback returns an error
    /// naming the object it left in place: the row is recorded
    /// `RollbackFailed` and a later `tag rollback` retries it.
    ///
    /// The fixture sets retry attempts to 1 + 1ms backoff (via
    /// `ctx.config.retry`) so the unreachable endpoint fails in
    /// milliseconds instead of running out the default 5-minute retry
    /// budget. Live DELETE behaviour against a real store is covered
    /// by the existing integration matrix (the `object_store` crate
    /// itself is upstream-tested); this is the lightest-weight wiring
    /// check that doesn't require an HTTP mock dep.
    #[test]
    fn blob_publisher_rollback_decodes_structured_targets_and_attempts_delete() {
        use anodizer_core::config::{HumanDuration, RetryConfig};
        let mut ctx = TestContextBuilder::new().build();
        // Fast-fail retry: 1 attempt, 1ms backoff. Without this the
        // `from_env()` S3 builder picks up the default 5-minute retry
        // budget and the test hangs while object_store retries against
        // the unreachable endpoint.
        ctx.config.retry = Some(RetryConfig {
            attempts: 1,
            delay: HumanDuration(std::time::Duration::from_millis(1)),
            max_delay: HumanDuration(std::time::Duration::from_millis(1)),
            max_elapsed: None,
        });
        let mut evidence = PublishEvidence::new("blob");
        let target = BlobTarget {
            provider: "s3".to_string(),
            bucket: "anodizer-rollback-test-unreachable".to_string(),
            key: "myapp/v0.1.0/foo.tar.gz".to_string(),
            // Endpoint pointed at a guaranteed-unreachable address so
            // the DELETE attempt fails fast — best-effort rollback
            // swallows the per-target failure as a warn instead of
            // hitting a real S3 endpoint or hanging on DNS lookup.
            // 127.0.0.1:1 is reserved + nothing listens on port 1.
            region: Some("us-east-1".to_string()),
            endpoint: Some("http://127.0.0.1:1".to_string()),
            endpoint_carries_secret: false,
            overwrote: false,
        };
        evidence.artifact_paths = vec![std::path::PathBuf::from(blob_target_url(&target))];
        evidence.extra = encode_blob_targets(&[target]);
        let p = BlobPublisher::new();
        let err = p
            .rollback(&mut ctx, &evidence)
            .expect_err("an object left in place fails the rollback");
        assert!(
            format!("{err:#}").starts_with(
                "blob rollback left 1 target in place: \
                 s3://anodizer-rollback-test-unreachable/myapp/v0.1.0/foo.tar.gz; "
            ),
            "{err:#}"
        );
    }

    /// A record written before `endpoint_carries_secret` existed is read as
    /// carrying one, so a refused DELETE against its endpoint names the
    /// endpoint by its origin only, and so does the build of its store.
    #[test]
    #[serial_test::serial(aws_env)]
    fn an_old_record_without_the_flag_is_rolled_back_naming_only_the_origin() {
        use anodizer_core::config::{HumanDuration, RetryConfig};
        let _skip_signature =
            anodizer_core::test_helpers::env::EnvGuard::set("AWS_SKIP_SIGNATURE", "true");
        let _endpoint = anodizer_core::test_helpers::env::EnvGuard::remove("AWS_ENDPOINT");
        let _endpoint_url = anodizer_core::test_helpers::env::EnvGuard::remove("AWS_ENDPOINT_URL");
        let capture = anodizer_core::log::LogCapture::new();
        let mut ctx = TestContextBuilder::new().build();
        ctx.with_log_capture(capture.clone());
        ctx.config.retry = Some(RetryConfig {
            attempts: 1,
            delay: HumanDuration(std::time::Duration::from_millis(1)),
            max_delay: HumanDuration(std::time::Duration::from_millis(1)),
            max_elapsed: None,
        });
        let json = serde_json::json!({
            "provider": "s3",
            "bucket": "bk",
            "key": "myapp/v0.1.0/foo.tar.gz",
            "region": "us-east-1",
            "endpoint": "http://127.0.0.1:1/PROBESECRETpath/ep?sig=PROBESECRETsig",
        });
        let target: BlobTarget = serde_json::from_value(json).expect("an old record decodes");
        assert!(target.endpoint_carries_secret);
        assert!(BlobTarget::default().endpoint_carries_secret);
        let shown = format!("{target:?}");
        assert!(!shown.contains("PROBESECRET"), "{shown}");
        let mut evidence = PublishEvidence::new("blob");
        evidence.extra = encode_blob_targets(std::slice::from_ref(&target));
        let err = BlobPublisher::new()
            .rollback(&mut ctx, &evidence)
            .expect_err("a refused DELETE leaves the object in place");
        assert!(!format!("{err:#}").contains("PROBESECRET"), "{err:#}");
        let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        assert!(
            lines.iter().all(|m| !m.contains("PROBESECRET")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(
                |m| m.starts_with("DELETE s3://bk/myapp/v0.1.0/foo.tar.gz failed")
                    && m.contains("http://127.0.0.1:1")
            ),
            "{lines:?}"
        );
        let err = blob_object_exists(&ctx, &target).unwrap_err();
        assert!(!format!("{err:#}").contains("PROBESECRET"), "{err:#}");
    }

    /// An object the run overwrote existed before the release, so deleting
    /// it would not restore anything: the rollback leaves it, says so, and
    /// still deletes the object the run created. The warning is the one the
    /// blob storage page quotes, for the bucket and key the page names; the
    /// page's other warnings are held by
    /// `the_warning_quoted_in_the_blob_docs_is_what_an_unanswered_abort_produces`.
    #[test]
    #[serial_test::serial(aws_env)]
    fn blob_rollback_leaves_an_overwritten_object_in_place() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::config::{HumanDuration, RetryConfig};
        let _skip_signature =
            anodizer_core::test_helpers::env::EnvGuard::set("AWS_SKIP_SIGNATURE", "true");
        let _endpoint = anodizer_core::test_helpers::env::EnvGuard::remove("AWS_ENDPOINT");
        let _endpoint_url = anodizer_core::test_helpers::env::EnvGuard::remove("AWS_ENDPOINT_URL");
        let (addr, requests) =
            anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(|_| {
                let body = "<DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Deleted><Key>releases/v1.0.0/app.tar.gz</Key></Deleted></DeleteResult>";
                vec![format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )]
            });
        let capture = anodizer_core::log::LogCapture::new();
        let mut ctx = TestContextBuilder::new().build();
        ctx.with_log_capture(capture.clone());
        ctx.config.retry = Some(RetryConfig {
            attempts: 1,
            delay: HumanDuration(std::time::Duration::from_millis(1)),
            max_delay: HumanDuration(std::time::Duration::from_millis(1)),
            max_elapsed: None,
        });
        let target = |key: &str, overwrote: bool| BlobTarget {
            provider: "s3".to_string(),
            bucket: "my-release-bucket".to_string(),
            key: key.to_string(),
            region: Some("us-east-1".to_string()),
            endpoint: Some(format!("http://{addr}")),
            endpoint_carries_secret: false,
            overwrote,
        };
        let mut evidence = PublishEvidence::new("blob");
        evidence.extra = encode_blob_targets(&[
            target("releases/v1.0.0/checksums.txt", true),
            target("releases/v1.0.0/app.tar.gz", false),
        ]);
        let err = BlobPublisher::new()
            .rollback(&mut ctx, &evidence)
            .expect_err("the overwritten object is left in place by design");
        let by_design = err
            .downcast_ref::<anodizer_core::LeftInPlaceByDesign>()
            .expect("the row is left in place by design");
        assert_eq!(by_design.targets.len(), 1, "{by_design:?}");
        assert!(
            by_design.targets[0].contains("checksums.txt"),
            "{by_design:?}"
        );

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert!(requests[0].contains("app.tar.gz"), "{}", requests[0]);
        assert!(!requests[0].contains("checksums.txt"), "{}", requests[0]);
        let page =
            anodizer_core::test_helpers::docs_pages::read_docs_page("publish/blob-storage.md");
        // The page's overwrite warnings are this rollback's; every other
        // warning it quotes is held by the upload test named above.
        let quoted: Vec<String> = page
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix("Warning "))
            .filter(|line| line.contains(OVERWRITE_WARNING))
            .map(str::to_string)
            .collect();
        assert!(!quoted.is_empty(), "the page quotes no overwrite warning");
        assert_eq!(capture.warn_messages(), quoted);
        let statuses: Vec<String> = capture
            .all_messages()
            .into_iter()
            .filter(|(level, _)| *level == anodizer_core::log::LogLevel::Status)
            .map(|(_, m)| m)
            .collect();
        let closing = "blob rollback complete — 1 object deleted, 0 objects already absent, 1 object overwritten (left in place by design), 0 failures";
        assert!(statuses.iter().any(|m| m == closing), "{statuses:?}");
        assert!(
            page.contains(&format!("   • {closing}\n")),
            "the page quotes the closing line"
        );
    }

    /// An endpoint recorded as written is rendered again for the rollback's
    /// DELETE, which reaches the endpoint the run wrote to, and no line names
    /// the value rendered into it.
    #[test]
    #[serial_test::serial(aws_env)]
    fn a_recorded_endpoint_template_is_rendered_again_for_the_delete() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::config::{HumanDuration, RetryConfig};
        const SECRET: &str = "ghp_RECORDEDendpoint0123";
        let _skip_signature =
            anodizer_core::test_helpers::env::EnvGuard::set("AWS_SKIP_SIGNATURE", "true");
        let _endpoint = anodizer_core::test_helpers::env::EnvGuard::remove("AWS_ENDPOINT");
        let _endpoint_url = anodizer_core::test_helpers::env::EnvGuard::remove("AWS_ENDPOINT_URL");
        let (addr, requests) =
            anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(|_| {
                let body = "<DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Deleted><Key>app/v1.0.0/app.tar.gz</Key></Deleted></DeleteResult>";
                vec![format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )]
            });
        let capture = anodizer_core::log::LogCapture::new();
        let mut ctx = TestContextBuilder::new().build();
        ctx.with_log_capture(capture.clone());
        ctx.template_vars_mut().set_env("PROBE_TOKEN", SECRET);
        ctx.config.retry = Some(RetryConfig {
            attempts: 1,
            delay: HumanDuration(std::time::Duration::from_millis(1)),
            max_delay: HumanDuration(std::time::Duration::from_millis(1)),
            max_elapsed: None,
        });
        let mut evidence = PublishEvidence::new("blob");
        evidence.extra = encode_blob_targets(&[BlobTarget {
            provider: "s3".to_string(),
            bucket: "b".to_string(),
            key: "app/v1.0.0/app.tar.gz".to_string(),
            region: Some("us-east-1".to_string()),
            endpoint: Some(format!("http://{addr}/{{{{ .Env.PROBE_TOKEN }}}}")),
            endpoint_carries_secret: true,
            overwrote: false,
        }]);
        assert!(!serde_json::to_string(&evidence).unwrap().contains(SECRET));
        assert!(BlobPublisher::new().rollback(&mut ctx, &evidence).is_ok());
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert!(
            requests[0].starts_with(&format!("POST /{SECRET}/b?delete ")),
            "{}",
            requests[0]
        );
        let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        assert!(lines.iter().all(|m| !m.contains(SECRET)), "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|m| m.starts_with("blob rollback complete — 1 object deleted")),
            "{lines:?}"
        );
    }

    /// A recorded endpoint template whose variable is unset in the rollback's
    /// run is refused: no request reaches any server, the warning names the
    /// template as written, and the object is counted failed. The landing
    /// HEAD refuses it the same way.
    #[test]
    #[serial_test::serial(aws_env)]
    fn a_recorded_endpoint_whose_variable_is_unset_is_refused_and_not_sent() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        const VAR: &str = "ANODIZER_TEST_UNSET_BLOB_ENDPOINT_TOKEN";
        let _skip_signature =
            anodizer_core::test_helpers::env::EnvGuard::set("AWS_SKIP_SIGNATURE", "true");
        let _var = anodizer_core::test_helpers::env::EnvGuard::remove(VAR);
        let (addr, requests) =
            anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(|_| {
                vec!["HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_string()]
            });
        let capture = anodizer_core::log::LogCapture::new();
        let mut ctx = TestContextBuilder::new().build();
        ctx.with_log_capture(capture.clone());
        let target = BlobTarget {
            provider: "s3".to_string(),
            bucket: "b".to_string(),
            key: "app/v1.0.0/app.tar.gz".to_string(),
            region: Some("us-east-1".to_string()),
            endpoint: Some(format!(
                "http://{addr}/{{{{ .Env.{VAR} }}}}/ep?sig={{{{ .Env.{VAR} }}}}"
            )),
            endpoint_carries_secret: true,
            overwrote: false,
        };
        let mut evidence = PublishEvidence::new("blob");
        evidence.extra = encode_blob_targets(std::slice::from_ref(&target));
        let rollback = BlobPublisher::new()
            .rollback(&mut ctx, &evidence)
            .expect_err("an object whose endpoint does not render is left in place");
        assert_eq!(
            format!("{rollback:#}"),
            "blob rollback left 1 target in place: s3://b/app/v1.0.0/app.tar.gz; remove the \
             cause each warning names and run `anodizer tag rollback` again"
        );
        let err = blob_object_exists(&ctx, &target).expect_err("an unrendered endpoint");
        assert!(
            requests.lock().unwrap().is_empty(),
            "{:?}",
            requests.lock().unwrap()
        );
        assert_eq!(
            capture.warn_messages(),
            vec![format!(
                "blob rollback skipped s3://b: render the recorded URL http://{addr}/{{{{ .Env.{VAR} }}}}/ep?sig=<redacted>: {VAR} not set in this run (manual cleanup may be required)"
            )]
        );
        assert_eq!(
            format!("{err:#}"),
            format!(
                "render the recorded URL http://{addr}/{{{{ .Env.{VAR} }}}}/ep?sig=<redacted>: {VAR} not set in this run"
            )
        );
        let statuses: Vec<String> = capture
            .all_messages()
            .into_iter()
            .filter(|(level, _)| *level == anodizer_core::log::LogLevel::Status)
            .map(|(_, m)| m)
            .collect();
        assert!(
            statuses.iter().any(|m| m
                == "blob rollback complete — 0 objects deleted, 0 objects already absent, 0 objects overwritten (left in place by design), 1 failure"),
            "{statuses:?}"
        );
    }

    /// Evidence credential-contract regression: serialised `BlobTarget`
    /// JSON must carry no credential bytes. The five `BlobTarget`
    /// fields are addressing-only by design; this test checks that
    /// invariant so a future field addition that smuggles a token /
    /// access_key / secret in via `extra.blob_targets` trips here.
    #[test]
    fn blob_target_extra_carries_no_secret_material() {
        // Structural check: build typed evidence and assert (a) no
        // credential-shaped keys appear AND (b) the operator-public
        // addressing fields serialize.
        let t = BlobTarget {
            provider: "s3".to_string(),
            bucket: "my-bucket".to_string(),
            key: "myapp/v1.0.0/foo.tar.gz".to_string(),
            region: Some("us-west-2".to_string()),
            endpoint: Some("https://s3.example.com".to_string()),
            endpoint_carries_secret: false,
            overwrote: false,
        };
        let mut e = anodizer_core::PublishEvidence::new("blob");
        e.extra = encode_blob_targets(&[t]);
        let s = serde_json::to_string(&e).expect("serialize");
        for forbidden in [
            "\"token\"",
            "\"password\"",
            "\"pat\"",
            "\"private_key\"",
            "\"access_key\"",
            "\"secret_key\"",
            "\"session_token\"",
            "\"api_key\"",
        ] {
            assert!(
                !s.contains(forbidden),
                "encoded blob_targets must not carry {} (got {})",
                forbidden,
                s
            );
        }
        // Positive shape: addressing coordinates present.
        assert!(s.contains("\"provider\":\"s3\""), "{s}");
        assert!(s.contains("\"bucket\":\"my-bucket\""), "{s}");
        assert!(s.contains("\"key\":\"myapp/v1.0.0/foo.tar.gz\""), "{s}");
        assert!(s.contains("\"region\":\"us-west-2\""), "{s}");
        assert!(s.contains("\"endpoint\":\"https://s3.example.com\""), "{s}");
    }
}
