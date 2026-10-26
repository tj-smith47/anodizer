//! `IruPublisher`: the Manager-group `Publisher` for the `iru:` block.
//!
//! * **Group**: Manager. A Custom App is mutable state in Iru that the API
//!   can delete or point back at its previous file.
//! * **Required default**: `true`. A failed upload leaves the devices Iru
//!   manages on the previous release.
//! * **Rollback scope**: `IRU_API_TOKEN delete`. A created item is deleted
//!   and an updated one is pointed back at the file it held before.
//!
//! Evidence: one [`IruTargetSnapshot`] per Custom App created, updated or
//! found already holding the file.

use anodizer_core::context::Context;
use anodizer_core::publish_evidence::{IruExtra, IruMode, IruTargetSnapshot};
use anodizer_core::{PublishEvidence, PublishEvidenceExtra, ReconcileState};

use super::api::IruApi;
use super::publish::{
    Remote, TOKEN_ENV, api_url, check_artifacts, existing, gate, jobs, library_item_id,
    probe_remote, publish_to_iru, resolve, resolve_token, select,
};
use crate::publisher_helpers::count_noun;

simple_publisher!(
    IruPublisher,
    "iru",
    anodizer_core::PublisherGroup::Manager,
    true,
    Some("IRU_API_TOKEN delete"),
);

/// The evidence for the Custom Apps in `targets`.
fn evidence(targets: &[IruTargetSnapshot]) -> PublishEvidence {
    let mut evidence = PublishEvidence::new("iru");
    if let Some(first) = targets.first() {
        evidence.primary_ref = Some(first.target.clone());
        evidence.extra = PublishEvidenceExtra::Iru(IruExtra {
            iru_targets: targets.to_vec(),
        });
    }
    evidence
}

/// `true` when the `iru:` block is off: no `url`, a truthy `skip`, or a
/// falsy `if`. Shared by `config_fully_inactive` and `requirements`.
fn iru_config_inactive(ctx: &Context) -> bool {
    let cfg = &ctx.config.iru;
    cfg.url.as_deref().unwrap_or("").trim().is_empty()
        || crate::publisher_helpers::top_level_entry_inactive(
            ctx,
            cfg.ids.as_deref(),
            cfg.skip.as_ref(),
            None,
            cfg.if_condition.as_deref(),
        )
}

/// The config fields an update rollback leaves as the run set them.
fn fields_left_changed(cfg: &anodizer_core::config::IruConfig) -> Vec<&'static str> {
    [
        ("install_type", cfg.install_type.is_some()),
        ("install_enforcement", cfg.install_enforcement.is_some()),
        ("unzip_location", cfg.unzip_location.is_some()),
        ("audit_script", cfg.audit_script.is_some()),
        ("preinstall_script", cfg.preinstall_script.is_some()),
        ("postinstall_script", cfg.postinstall_script.is_some()),
        ("show_in_self_service", cfg.show_in_self_service.is_some()),
        (
            "self_service_category_id",
            cfg.self_service_category_id.is_some(),
        ),
        (
            "self_service_recommended",
            cfg.self_service_recommended.is_some(),
        ),
        ("active", cfg.active.is_some()),
        ("restart", cfg.restart.is_some()),
    ]
    .into_iter()
    .filter_map(|(field, set)| set.then_some(field))
    .collect()
}

impl anodizer_core::Publisher for IruPublisher {
    fn name(&self) -> &str {
        Self::PUBLISHER_NAME
    }

    fn group(&self) -> anodizer_core::PublisherGroup {
        Self::PUBLISHER_GROUP
    }

    fn required(&self) -> bool {
        Self::resolved_required(self)
    }

    fn rollback_scope_needed(&self) -> Option<&'static str> {
        Self::ROLLBACK_SCOPE
    }

    fn missing_rollback_scope(&self, ctx: &Context) -> Option<&'static str> {
        if iru_config_inactive(ctx) {
            return None;
        }
        crate::scope::missing_unless_every_resolves(self, [rollback_token(ctx)])
    }

    fn missing_rollback_scope_for(
        &self,
        ctx: &mut Context,
        evidence: &PublishEvidence,
    ) -> Option<&'static str> {
        let recorded = match &evidence.extra {
            PublishEvidenceExtra::Iru(x) => x.iru_targets.len(),
            _ => 0,
        };
        crate::scope::missing_unless_any_resolves(self, (recorded > 0).then(|| rollback_token(ctx)))
    }

    fn skips_on_nightly(&self) -> bool {
        false
    }

    fn retain_on_rollback(&self) -> bool {
        Self::resolved_retain_on_rollback(self)
    }

    fn config_fully_inactive(&self, ctx: &Context) -> bool {
        iru_config_inactive(ctx)
    }

    fn inactive_entry_lines(&self, ctx: &Context) -> Vec<String> {
        let cfg = &ctx.config.iru;
        match super::publish::entry_gate(ctx, cfg) {
            Ok(gate) => gate.skip_lines(ctx, "iru", cfg.ids.as_deref()),
            Err(_) => Vec::new(),
        }
    }

    /// An `iru:` block with a `library_item_id` updates one Custom App, so in
    /// a repository whose crates tag separately only the pass of the crate
    /// whose downloads it uploads runs it. Without one, each run creates an
    /// item of its own and every pass may.
    fn repository_level_owners(&self, ctx: &Context) -> Option<Vec<String>> {
        let cfg = &ctx.config.iru;
        (!cfg.creates()).then(|| vec![super::publish::entry_owner(ctx, cfg)])
    }

    fn requirements(&self, ctx: &Context) -> Vec<anodizer_core::EnvRequirement> {
        if iru_config_inactive(ctx) {
            return Vec::new();
        }
        let cfg = &ctx.config.iru;
        let mut out: Vec<anodizer_core::EnvRequirement> =
            crate::publisher_helpers::secret_requirement(cfg.api_token.as_deref(), &[TOKEN_ENV])
                .into_iter()
                .collect();
        let url_refs =
            anodizer_core::env_preflight::template_env_refs(cfg.url.as_deref().unwrap_or_default());
        if !url_refs.is_empty() {
            out.push(anodizer_core::EnvRequirement::EnvAllOf { vars: url_refs });
        }
        out
    }

    fn run(&self, ctx: &mut Context) -> anyhow::Result<PublishEvidence> {
        let log = ctx.logger("publish");
        let mut done = Vec::new();
        let result = publish_to_iru(ctx, &log, &mut done);
        crate::publisher_helpers::keep_committed_on_failure(ctx, result, |_| {
            done.iter()
                .any(|t| t.mode != IruMode::Existing)
                .then(|| evidence(&done))
        })?;
        Ok(evidence(&done))
    }

    /// Whether Iru already holds this release's files, compared by sha256.
    /// Update mode reads the library item; create mode reads the library's
    /// Custom Apps of the rendered names. A file Iru reports no sha256 for
    /// cannot be compared, so the answer is `Unknown`. Never `Diverged`: a
    /// Custom App is mutable, and different content is an update.
    fn reconcile(&self, ctx: &mut Context) -> anyhow::Result<ReconcileState> {
        let unknown = |reason: String| Ok(ReconcileState::Unknown { reason });
        let cfg = ctx.config.iru.clone();
        match gate(ctx, &cfg) {
            Ok(None) => {}
            Ok(Some(_)) => return Ok(ReconcileState::Absent),
            Err(e) => return unknown(format!("{e:#}")),
        }
        let resolved = match resolve(ctx, &cfg) {
            Ok(r) if !r.token.is_empty() => r,
            Ok(_) => return unknown("no API token".to_string()),
            Err(e) => return unknown(format!("{e:#}")),
        };
        let Ok(artifacts) = select(ctx, &cfg) else {
            return Ok(ReconcileState::Absent);
        };
        let jobs = match check_artifacts(&cfg, &resolved, &artifacts)
            .and_then(|types| jobs(ctx, &cfg, &artifacts, &types))
        {
            Ok(jobs) => jobs,
            Err(e) => return unknown(format!("{e:#}")),
        };
        let mut hashes = Vec::with_capacity(jobs.len());
        for job in &jobs {
            match anodizer_core::hashing::sha256_file(&job.path) {
                Ok(sha) => hashes.push(sha),
                Err(e) => return unknown(format!("{e:#}")),
            }
        }
        let log = ctx.logger("publish");
        let api = match IruApi::new(
            &resolved.url,
            &resolved.token,
            anodizer_core::retry::RetryPolicy::PREFLIGHT,
            ctx.retry_deadline(),
            &log,
        ) {
            Ok(api) => api,
            Err(e) => return unknown(format!("{e:#}")),
        };
        let names: Vec<&str> = jobs.iter().map(|j| j.name.as_str()).collect();
        let remote = probe_remote(&api, &resolved, &names);
        let candidates: Vec<&super::api::CustomApp> = match &remote {
            Remote::Unknown(reason) => {
                log.warn(&format!(
                    "could not read what Iru {} holds: {reason}; a re-run cannot tell whether these files are already there",
                    resolved.url.display()
                ));
                return unknown(reason.clone());
            }
            Remote::Item(None) => return Ok(ReconcileState::Absent),
            Remote::Item(Some(app)) => vec![app],
            Remote::Listed(apps) => apps
                .iter()
                .filter(|a| names.contains(&a.name.as_str()))
                .collect(),
        };
        let found: Vec<_> = jobs
            .iter()
            .zip(&hashes)
            .filter_map(|(job, sha)| existing(&remote, job, sha).map(|app| (job, app)))
            .collect();
        if found.len() == jobs.len() {
            let held: Vec<String> = found
                .iter()
                .map(|(job, app)| format!("{} ({})", job.name, app.id))
                .collect();
            return Ok(ReconcileState::Complete {
                note: format!("Iru already holds {}", held.join(", ")),
            });
        }
        if found.is_empty()
            && !candidates.is_empty()
            && candidates.iter().all(|a| a.sha256.is_none())
        {
            return unknown(
                "Iru reports no sha256 for the Custom Apps of these names, so their files cannot be compared"
                    .to_string(),
            );
        }
        Ok(ReconcileState::Absent)
    }

    fn rollback(&self, ctx: &mut Context, evidence: &PublishEvidence) -> anyhow::Result<()> {
        let log = ctx.logger("publish");
        let targets = match &evidence.extra {
            PublishEvidenceExtra::Iru(x) => x.iru_targets.clone(),
            _ => Vec::new(),
        };
        if targets.is_empty() {
            log.warn(&crate::publisher_helpers::rollback_empty_warning_msg(
                ctx,
                "iru",
                "Custom Apps",
            ));
            return Ok(());
        }
        let cfg = ctx.config.iru.clone();
        let token = match resolve_token(ctx, &cfg) {
            Ok(Some((token, _))) => token,
            Ok(None) => anyhow::bail!(
                "iru rollback left {} in place: set iru.api_token or ${TOKEN_ENV} and run \
                 `anodizer tag rollback` again",
                count_noun(targets.len(), "Custom App", "Custom Apps")
            ),
            Err(e) => {
                return Err(e.context(format!(
                    "iru rollback left {} in place: the API token did not resolve",
                    count_noun(targets.len(), "Custom App", "Custom Apps")
                )));
            }
        };
        let policy = ctx.retry_policy();
        let deadline = ctx.retry_deadline();
        let mut undone = 0usize;
        let mut outcome = anodizer_core::RollbackOutcome::new("iru");
        for t in &targets {
            let item = format!("Custom App {} ({})", t.name, t.library_item_id);
            let url = match t.api_url(ctx.template_vars()) {
                Ok(url) => url,
                Err(e) => {
                    log.warn(&format!("could not roll back {item}: {e:#}"));
                    outcome.left_in_place(item.clone());
                    continue;
                }
            };
            let shown = url.display();
            let api = match IruApi::new(&url, &token, policy, deadline, &log) {
                Ok(api) => api,
                Err(e) => {
                    log.warn(&format!("could not roll back {item}: {e:#}"));
                    outcome.left_in_place(item.clone());
                    continue;
                }
            };
            match t.mode {
                IruMode::Existing => {
                    log.verbose(&format!("{item} was already on Iru; nothing to undo"));
                }
                IruMode::Created => match api.delete(&t.library_item_id) {
                    Ok(true) => {
                        log.status(&format!("deleted {item} from Iru {shown}"));
                        undone += 1;
                    }
                    // A token that cannot read the library item answers 404
                    // as well, so the 404 counts only when the same token
                    // lists the library and the item is not in it.
                    Ok(false) => match api.list() {
                        Ok(apps) if apps.iter().any(|a| a.id == t.library_item_id) => {
                            log.warn(&format!(
                                "could not delete {item} from Iru {shown}: the delete answered \
                                 404, yet the library still lists it; delete it by hand"
                            ));
                            outcome.left_in_place(item.clone());
                        }
                        Ok(_) => {
                            log.status(&format!(
                                "{item} is already gone from Iru {shown}: the library no longer \
                                 lists it"
                            ));
                            undone += 1;
                        }
                        Err(e) => {
                            log.warn(&format!(
                                "{}; check it by hand",
                                anodizer_core::CannotShowAbsent::new(
                                    format!("the delete of {item} from Iru {shown} answered 404"),
                                    format!("listing the library failed ({e:#})"),
                                )
                            ));
                            outcome.absence_unproven(item.clone());
                        }
                    },
                    Err(e) => {
                        log.warn(&format!(
                            "could not delete {item} from Iru {shown}: {e:#}; delete it by hand"
                        ));
                        outcome.left_in_place(item.clone());
                    }
                },
                IruMode::Updated => {
                    let Some(previous) = t.previous_file_key.as_deref() else {
                        log.warn(&format!(
                            "could not restore {item}: the file it held before was not recorded; point it back by hand in Iru"
                        ));
                        outcome.left_by_design(item.clone());
                        continue;
                    };
                    let mut form = vec![("file_key".to_string(), previous.to_string())];
                    if let Some(name) = &t.previous_name {
                        form.push(("name".to_string(), name.clone()));
                    }
                    match api.patch(&t.library_item_id, &form) {
                        Ok(_) => {
                            log.status(&format!(
                                "restored {item} on Iru {shown} to file key {previous}"
                            ));
                            undone += 1;
                        }
                        Err(e) => {
                            let left = fields_left_changed(&cfg);
                            let left = if left.is_empty() {
                                String::new()
                            } else {
                                format!(
                                    "; these fields also stay as the release set them: {}",
                                    left.join(", ")
                                )
                            };
                            log.warn(&format!(
                                "could not restore {item} to file key {previous}: {e:#}; it still holds the release's file{left}"
                            ));
                            outcome.left_in_place(item.clone());
                        }
                    }
                }
            }
        }
        log.status(&format!(
            "iru rollback complete: {} undone, {} left in place by design, {}",
            count_noun(undone, "Custom App", "Custom Apps"),
            count_noun(outcome.by_design_count(), "Custom App", "Custom Apps"),
            outcome.failure_tally()
        ));
        outcome.into_result()
    }

    /// Authenticated read of the library before anything is uploaded:
    /// `GET .../custom-apps?limit=1` when creating, the library item when
    /// updating. A rejected token is a Blocker for a required publisher and
    /// a Warning otherwise; a missing library item is a Blocker when
    /// required; an unreachable host is a Warning.
    fn preflight(&self, ctx: &Context) -> anyhow::Result<anodizer_core::PreflightCheck> {
        use crate::publisher_preflight::{
            EndpointStatus, FailSeverity, ProbeAuth, ProbeMethod, classify_http_endpoint,
            default_probe_client, reachability_outcome,
        };
        use anodizer_core::PreflightCheck;

        if iru_config_inactive(ctx) {
            return Ok(PreflightCheck::Pass);
        }
        let cfg = &ctx.config.iru;
        let label = "preflight: iru";
        let token = match resolve_token(ctx, cfg) {
            Ok(Some((token, _))) => token,
            // A missing token is reported by `requirements()`.
            Ok(None) => return Ok(PreflightCheck::Pass),
            Err(e) => return Ok(PreflightCheck::Blocker(format!("{label}: {e:#}"))),
        };
        let (url, id) =
            match api_url(ctx, cfg).and_then(|url| library_item_id(ctx, cfg).map(|id| (url, id))) {
                Ok(rendered) => rendered,
                Err(e) => return Ok(PreflightCheck::Blocker(format!("{label}: {e:#}"))),
            };
        let probe = match &id {
            Some(id) => url.with_path(&format!(
                "{}/{}",
                super::api::CUSTOM_APPS,
                anodizer_core::url::percent_encode_path_segment(id)
            )),
            None => url.with_path(&format!("{}?limit=1", super::api::CUSTOM_APPS)),
        };
        let client = match default_probe_client() {
            Ok(c) => c,
            Err(e) => {
                return Ok(PreflightCheck::Warning(format!(
                    "{label}: could not build HTTP client for preflight ({e:#})"
                )));
            }
        };
        let fail = FailSeverity::for_required(Self::resolved_required(self));
        let status = classify_http_endpoint(
            &client,
            ProbeMethod::Get,
            probe.as_str(),
            &ProbeAuth::Bearer(token),
            label,
            &anodizer_core::retry::RetryPolicy::PREFLIGHT,
            ctx.retry_deadline(),
            &ctx.logger("preflight"),
        );
        Ok(match (status, &id) {
            (EndpointStatus::NotFound, Some(id)) => fail.apply(format!(
                "{label}: library item {id} not found at {}",
                url.display()
            )),
            // not-a-credential: the transport error keeps only the origin, and the URL prints through display
            (EndpointStatus::Unreachable(e), _) => PreflightCheck::Warning(format!(
                "{label}: endpoint {} unreachable ({e}); the publish would fail to connect",
                probe.display()
            )),
            (status, _) => reachability_outcome(
                status,
                &probe.display(),
                label,
                fail,
                ctx.preflight_is_strict(),
            ),
        })
    }
}

/// The API token the rollback deletes the recorded Custom Apps with.
fn rollback_token(ctx: &Context) -> anyhow::Result<Option<String>> {
    resolve_token(ctx, &ctx.config.iru).map(|t| t.map(|(token, _)| token))
}
