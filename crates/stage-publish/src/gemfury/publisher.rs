//! `GemFuryPublisher` — Manager-group `Publisher` impl wrapping
//! [`publish_to_gemfury`](super::publish_to_gemfury).
//!
//! Classification:
//! * **Group**: Manager — Fury repositories are mutable state in a
//!   third-party system but are programmatically reversible via the
//!   per-version delete API.
//! * **Required default**: `true` — a failed Fury push matters
//!   for users who install via `apt-get` / `dnf` / `apk` against the
//!   Fury repo; the operator should know the release is half-shipped.
//! * **Rollback scope**: `FURY_API_TOKEN delete` — the env var the
//!   rollback path consults to re-authenticate against the API.
//!
//! Evidence: one [`GemFuryTargetSnapshot`](anodizer_core::publish_evidence::GemFuryTargetSnapshot)
//! per artifact actually pushed
//! (skip / dry-run / `if` falsy / idempotent paths produce no entry).

use crate::publisher_helpers::count_noun;
use std::time::Duration;

use anodizer_core::context::Context;

use super::publish::{
    GemFuryTarget, api_base_from, api_token_env_var, delete_version, publish_crate_to_gemfury,
    resolve_api_token, resolve_push_token,
};

simple_publisher!(
    GemFuryPublisher,
    "gemfury",
    anodizer_core::PublisherGroup::Manager,
    true,
    Some("FURY_API_TOKEN delete"),
);

/// Aliased to the core-owned snapshot so the evidence schema lives in
/// [`anodizer_core::publish_evidence`] and credential-shaped fields
/// have no slot to fill.
pub(crate) type GemFurySnapshot = anodizer_core::publish_evidence::GemFuryTargetSnapshot;

/// Decode the `gemfury_targets` array from
/// [`anodizer_core::PublishEvidence::extra`]. Rollback treats an empty
/// decode the same as no-evidence and emits the canonical empty-evidence
/// warn.
fn decode_gemfury_targets(extra: &anodizer_core::PublishEvidenceExtra) -> Vec<GemFurySnapshot> {
    match extra {
        anodizer_core::PublishEvidenceExtra::GemFury(g) => g.gemfury_targets.clone(),
        _ => Vec::new(),
    }
}

/// Encode the per-target structs into the typed
/// [`PublishEvidenceExtra::GemFury`](anodizer_core::PublishEvidenceExtra::GemFury) variant.
fn encode_gemfury_targets(targets: &[GemFuryTarget]) -> anodizer_core::PublishEvidenceExtra {
    let snapshots: Vec<GemFurySnapshot> = targets
        .iter()
        .map(|t| GemFurySnapshot {
            target: format!("{}/{}", t.account, t.package),
            account: t.account.clone(),
            package: t.package.clone(),
            version: t.version.clone(),
            format: t.format.clone(),
            push_token_env_var: t.push_token_env_var.clone(),
            api_token_env_var: t.api_token_env_var.clone(),
            package_named: t.package_named,
        })
        .collect();
    anodizer_core::PublishEvidenceExtra::GemFury(anodizer_core::publish_evidence::GemFuryExtra {
        gemfury_targets: snapshots,
    })
}

/// Delete a set of published GemFury targets via the per-version API.
///
/// Shared by `GemFuryPublisher`'s
/// [`Publisher::rollback`](anodizer_core::Publisher::rollback) (post-publish rollback from
/// recorded evidence) and the in-run partial-push cleanup, so a failure
/// after some artifacts published undoes exactly what this run placed. Every
/// target is attempted: a delete that fails (or a missing token) is warned
/// about, and the targets still on the Fury repo are returned so the caller
/// records them for a later `tag rollback`, each with whether it is only a
/// 404 the token could not show to be an absence.
fn delete_recorded_targets(
    ctx: &mut Context,
    targets: &[GemFuryTarget],
) -> Vec<(GemFuryTarget, bool)> {
    let log = ctx.logger("publish");
    let mut left: Vec<GemFuryTarget> = Vec::new();
    let mut unproven: Vec<GemFuryTarget> = Vec::new();
    let client = match anodizer_core::http::blocking_client(Duration::from_secs(30)) {
        Ok(c) => c,
        Err(e) => {
            log.warn(&format!(
                "gemfury rollback could not build HTTP client ({:#}); \
                 manual cleanup required via the GemFury dashboard",
                e
            ));
            left.extend(targets.iter().cloned());
            return left.into_iter().map(|t| (t, false)).collect();
        }
    };
    let policy = ctx.retry_policy();
    let deadline = ctx.retry_deadline();
    // Snapshot the injected env source once so the API-base resolution in
    // `delete_version` reads the same source as the rest of the stage without
    // re-borrowing `ctx` inside the loop (which also mutably borrows it via
    // `resolve_api_token`).
    let env = ctx.env_source_arc();

    // Find the per-entry API-token override (if any) for each target. The
    // target carries only the env-var NAME — re-read the config to honor a
    // `cfg.api_token` override that wasn't present in the env at rollback
    // time. When the config no longer declares the entry (config was edited
    // between runs), fall back to the env-var only path.
    let cfg_entries = ctx.config.gemfury.clone().unwrap_or_default();

    let mut deleted = 0usize;
    let mut absent = 0usize;
    for t in targets {
        let token = match rollback_api_token(ctx, &cfg_entries, &t.api_token_env_var) {
            Ok(token) => token.unwrap_or_default(),
            Err(e) => {
                log.warn(&format!(
                    "gemfury rollback of '{}/{}@{}' failed — {e:#}",
                    t.account, t.package, t.version
                ));
                left.push(t.clone());
                continue;
            }
        };
        if token.is_empty() {
            log.warn(&format!(
                "gemfury rollback of '{}/{}@{}' skipped — ${} not set and no \
                 `api_token` configured; manually delete via the GemFury dashboard",
                t.account, t.package, t.version, t.api_token_env_var
            ));
            left.push(t.clone());
            continue;
        }
        match delete_version(
            &client,
            &t.account,
            &t.package,
            t.package_named,
            &t.version,
            &token,
            &policy,
            deadline,
            &log,
            env.as_ref(),
        ) {
            Ok(true) => {
                log.status(&format!(
                    "deleted gemfury package '{}/{}@{}'",
                    t.account, t.package, t.version
                ));
                deleted += 1;
            }
            Ok(false) => {
                log.status(&format!(
                    "gemfury package '{}/{}@{}' already absent",
                    t.account, t.package, t.version
                ));
                absent += 1;
            }
            Err(e)
                if e.downcast_ref::<anodizer_core::CannotShowAbsent>()
                    .is_some() =>
            {
                log.warn(&format!(
                    "could not show gemfury package '{}/{}@{}' absent ({:#}); check it by hand",
                    t.account, t.package, t.version, e
                ));
                unproven.push(t.clone());
            }
            Err(e) => {
                log.warn(&format!(
                    "failed to delete gemfury package '{}/{}@{}' ({:#}); manual cleanup required",
                    t.account, t.package, t.version, e
                ));
                left.push(t.clone());
            }
        }
    }
    log.status(&format!(
        "gemfury rollback complete — {} deleted, {} already absent, {}",
        count_noun(deleted, "version", "versions"),
        count_noun(absent, "version", "versions"),
        anodizer_core::failure_tally(left.len(), unproven.len())
    ));
    left.into_iter()
        .map(|t| (t, false))
        .chain(unproven.into_iter().map(|t| (t, true)))
        .collect()
}

/// The evidence naming the packages in `pushed`.
fn gemfury_evidence(pushed: &[GemFuryTarget]) -> anodizer_core::PublishEvidence {
    let mut evidence = anodizer_core::PublishEvidence::new("gemfury");
    if let Some(first) = pushed.first() {
        evidence.primary_ref = Some(format!(
            "{}/{}@{}",
            first.account, first.package, first.version
        ));
    }
    if !pushed.is_empty() {
        evidence.extra = encode_gemfury_targets(pushed);
    }
    evidence
}

/// The API token a rollback deletes a version recorded under
/// `recorded_var` with: the `api_token` of the entry that names the same
/// variable, rendered, else the variable itself. An entry that declares one
/// lets a rollback succeed when the operator's shell no longer exports the
/// variable but the config still resolves it.
fn rollback_api_token(
    ctx: &Context,
    entries: &[anodizer_core::config::GemFuryConfig],
    recorded_var: &str,
) -> anyhow::Result<Option<String>> {
    for c in entries {
        if api_token_env_var(ctx, c)? == recorded_var {
            return resolve_api_token(ctx, c).map(|t| Some(t).filter(|t| !t.is_empty()));
        }
    }
    Ok(ctx
        .env_var(recorded_var)
        .as_deref()
        .and_then(anodizer_core::git::non_blank_token))
}

/// Top-level `gemfury:` entries whose `skip:`/`if:` evaluates active right
/// now. Shared by [`anodizer_core::Publisher::requirements`] and
/// [`anodizer_core::Publisher::config_fully_inactive`] so the two cannot
/// diverge.
fn active_gemfury_configs(ctx: &Context) -> Vec<&anodizer_core::config::GemFuryConfig> {
    ctx.config
        .gemfury
        .iter()
        .flatten()
        .filter(|entry| {
            !crate::publisher_helpers::top_level_entry_inactive(
                ctx,
                entry.ids.as_deref(),
                entry.skip.as_ref(),
                None,
                entry.if_condition.as_deref(),
            )
        })
        .collect()
}

impl anodizer_core::Publisher for GemFuryPublisher {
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
        let entries = ctx.config.gemfury.clone().unwrap_or_default();
        crate::scope::missing_unless_every_resolves(
            self,
            active_gemfury_configs(ctx)
                .into_iter()
                .map(|cfg| rollback_api_token(ctx, &entries, &api_token_env_var(ctx, cfg)?)),
        )
    }

    fn missing_rollback_scope_for(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> Option<&'static str> {
        let entries = ctx.config.gemfury.clone().unwrap_or_default();
        crate::scope::missing_unless_any_resolves(
            self,
            decode_gemfury_targets(&evidence.extra)
                .iter()
                .map(|t| rollback_api_token(ctx, &entries, &t.api_token_env_var)),
        )
    }

    fn skips_on_nightly(&self) -> bool {
        true
    }

    fn config_fully_inactive(&self, ctx: &Context) -> bool {
        active_gemfury_configs(ctx).is_empty()
    }

    fn inactive_entry_lines(&self, ctx: &Context) -> Vec<String> {
        ctx.config
            .gemfury
            .iter()
            .flatten()
            .enumerate()
            .flat_map(|(idx, entry)| {
                let label = format!(
                    "gemfury entry '{}'",
                    entry
                        .id
                        .as_deref()
                        .filter(|n| !n.is_empty())
                        .map_or_else(|| format!("gemfury[{idx}]"), str::to_string)
                );
                crate::publisher_helpers::top_level_inactive_lines(
                    ctx,
                    &label,
                    crate::publisher_helpers::TopLevelGates {
                        ids: entry.ids.as_deref(),
                        skip: entry.skip.as_ref(),
                        skip_upload: None,
                        if_condition: entry.if_condition.as_deref(),
                    },
                )
            })
            .collect()
    }

    fn requirements(&self, ctx: &Context) -> Vec<anodizer_core::EnvRequirement> {
        // The publish path reads the push token from `token`, else from each
        // entry's (configurable) env var name; the API token is rollback-only
        // and intentionally not required up front. A `secret_name` that does
        // not render is reported by the publish path; here it falls back to
        // the default name.
        active_gemfury_configs(ctx)
            .into_iter()
            .filter_map(|entry| {
                let env = crate::gemfury::publish::push_token_env_var(ctx, entry)
                    .unwrap_or_else(|_| super::publish::DEFAULT_PUSH_TOKEN_ENV.to_string());
                crate::publisher_helpers::secret_requirement(entry.token.as_deref(), &[&env])
            })
            .collect()
    }

    fn run(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::PublishEvidence> {
        let log = ctx.logger("publish");
        // `pushed` accumulates published artifacts. On a mid-loop failure it
        // holds the partial set — the artifacts that DID upload before the
        // error. Roll the partials back in-place here, before re-raising, so
        // a failed push leaves no half-published packages on the Fury repo;
        // a package the cleanup could not delete rides to the `Failed` row
        // for `tag rollback` to withdraw.
        let mut pushed: Vec<GemFuryTarget> = Vec::new();
        let result = anodizer_core::crate_scope::for_each_artifact_crate(ctx, |ctx, only| {
            publish_crate_to_gemfury(ctx, &log, &mut pushed, only)
        });
        if let Err(err) = result {
            if !pushed.is_empty() {
                log.warn(&format!(
                    "gemfury push failed after {} — rolling back \
                     the partial push before failing the release",
                    count_noun(pushed.len(), "artifact was pushed", "artifacts were pushed")
                ));
                let left: Vec<GemFuryTarget> = delete_recorded_targets(ctx, &pushed)
                    .into_iter()
                    .map(|(t, _)| t)
                    .collect();
                if !left.is_empty() {
                    ctx.record_pending_evidence(gemfury_evidence(&left));
                }
            }
            return Err(err);
        }
        Ok(gemfury_evidence(&pushed))
    }

    fn rollback(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> anyhow::Result<()> {
        let log = ctx.logger("publish");
        let snapshots = decode_gemfury_targets(&evidence.extra);
        if snapshots.is_empty() {
            log.warn(&crate::publisher_helpers::rollback_empty_warning_msg(
                ctx,
                "gemfury",
                "pushed packages",
            ));
            return Ok(());
        }
        // The evidence snapshot and the live `GemFuryTarget` carry the same
        // delete-keying fields; map onto the shared deletion helper so the
        // post-publish rollback and the in-run partial cleanup share one path.
        let targets: Vec<GemFuryTarget> = snapshots
            .iter()
            .map(|s| GemFuryTarget {
                account: s.account.clone(),
                package: s.package.clone(),
                version: s.version.clone(),
                format: s.format.clone(),
                push_token_env_var: s.push_token_env_var.clone(),
                api_token_env_var: s.api_token_env_var.clone(),
                package_named: s.package_named,
            })
            .collect();
        let mut outcome = anodizer_core::RollbackOutcome::new("gemfury");
        for (t, unproven) in delete_recorded_targets(ctx, &targets) {
            let label = format!("{}/{}@{}", t.account, t.package, t.version);
            if unproven {
                outcome.absence_unproven(label);
            } else {
                outcome.left_in_place(label);
            }
        }
        outcome.into_result()
    }

    /// Live pre-publish gate. For every active `gemfury[]` entry whose push
    /// token resolves, issue an authed `GET
    /// {api_base}/{account}/packages/{pkg}/versions/{version}` with HTTP Basic
    /// auth (the push token as username, empty password — Fury's documented
    /// scheme, identical to the publish path). A rejected token (401/403) or an
    /// unreachable host proves the push cannot proceed; a 404 only means the
    /// probed version is absent (the normal pre-publish state) and proves the
    /// host + token are good. Severity follows
    /// [`required()`](anodizer_core::Publisher::required) (Gemfury defaults
    /// required ⇒ Blocker on failure).
    ///
    /// Entries with no resolvable token are left to `requirements()` (which
    /// gates token *presence*); this probe only proves a *present* token works.
    fn preflight(&self, ctx: &Context) -> anyhow::Result<anodizer_core::PreflightCheck> {
        use crate::publisher_preflight::{
            FailSeverity, ProbeAuth, ProbeMethod, classify_http_endpoint, default_probe_client,
            merge, reachability_outcome,
        };
        use anodizer_core::PreflightCheck;

        let policy = anodizer_core::retry::RetryPolicy::PREFLIGHT;
        let fail = FailSeverity::for_required(Self::resolved_required(self));
        let api_base = api_base_from(ctx.env_source());
        // The package/version path component is only an auth + reachability
        // check — a 404 (version absent) is treated as reachable — so the
        // project name + pending version are a fine, harmless sentinel.
        let package = ctx.config.project_name.clone();
        let version = ctx.version();

        let mut acc = PreflightCheck::Pass;
        for cfg in ctx.config.gemfury.iter().flatten() {
            if crate::publisher_helpers::top_level_entry_inactive(
                ctx,
                cfg.ids.as_deref(),
                cfg.skip.as_ref(),
                None,
                cfg.if_condition.as_deref(),
            ) {
                continue;
            }
            // An absent account is config-validation territory the push path
            // already fails loud on; don't manufacture a duplicate blocker.
            let Some(account_raw) = cfg.account.as_deref().filter(|a| !a.trim().is_empty()) else {
                continue;
            };
            let account = ctx
                .render_template(account_raw)
                .unwrap_or_else(|_| account_raw.to_string());
            if account.trim().is_empty() {
                continue;
            }
            let token = match resolve_push_token(ctx, cfg) {
                Ok(token) => token,
                Err(e) => {
                    acc = merge(
                        acc,
                        anodizer_core::PreflightCheck::Blocker(format!("{e:#}")),
                    );
                    continue;
                }
            };
            if token.is_empty() {
                continue;
            }
            let client = match default_probe_client() {
                Ok(c) => c,
                Err(e) => {
                    acc = merge(
                        acc,
                        PreflightCheck::Warning(format!(
                            "gemfury: could not build HTTP client for preflight ({e:#})"
                        )),
                    );
                    continue;
                }
            };
            let url = format!("{api_base}/{account}/packages/{package}/versions/{version}");
            let status = classify_http_endpoint(
                &client,
                ProbeMethod::Get,
                &url,
                &ProbeAuth::Basic {
                    username: token,
                    password: String::new(),
                },
                "preflight: gemfury",
                &policy,
                ctx.retry_deadline(),
                &ctx.logger("preflight"),
            );
            acc = merge(
                acc,
                reachability_outcome(
                    status,
                    &url,
                    "preflight: gemfury",
                    fail,
                    ctx.preflight_is_strict(),
                ),
            );
        }
        Ok(acc)
    }

    fn retain_on_rollback(&self) -> bool {
        Self::resolved_retain_on_rollback(self)
    }
}

#[cfg(test)]
mod preflight_live_tests {
    use super::*;
    use anodizer_core::Publisher;
    use anodizer_core::config::{Config, GemFuryConfig};
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::test_helpers::responder::spawn_oneshot_http_responder;

    fn make_ctx(base: &str, token: Option<&str>, deselect: bool) -> Context {
        let cfg = GemFuryConfig {
            account: Some("acme".into()),
            if_condition: if deselect { Some("false".into()) } else { None },
            ..Default::default()
        };
        let config = Config {
            project_name: "app".into(),
            gemfury: Some(vec![cfg]),
            ..Default::default()
        };
        let mut ctx = Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Version", "1.0.0");
        let mut env =
            anodizer_core::MapEnvSource::new().with("ANODIZE_GEMFURY_API_BASE", base.to_string());
        if let Some(t) = token {
            env = env.with("FURY_PUSH_TOKEN", t.to_string());
        }
        ctx.set_env_source(env);
        ctx
    }

    #[test]
    fn gemfury_preflight_blocks_on_invalid_token() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
        ]);
        let ctx = make_ctx(&format!("http://{addr}"), Some("bad-token"), false);
        match GemFuryPublisher::new()
            .preflight(&ctx)
            .expect("preflight ok")
        {
            anodizer_core::PreflightCheck::Blocker(m) => assert!(m.contains("gemfury"), "{m}"),
            other => panic!("expected Blocker, got {other:?}"),
        }
    }

    #[test]
    fn gemfury_preflight_passes_when_version_absent() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
        ]);
        let ctx = make_ctx(&format!("http://{addr}"), Some("good-token"), false);
        assert!(matches!(
            GemFuryPublisher::new()
                .preflight(&ctx)
                .expect("preflight ok"),
            anodizer_core::PreflightCheck::Pass
        ));
    }

    #[test]
    fn gemfury_preflight_skips_deselected_without_request() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
        ]);
        let ctx = make_ctx(&format!("http://{addr}"), Some("good-token"), true);
        assert!(matches!(
            GemFuryPublisher::new()
                .preflight(&ctx)
                .expect("preflight ok"),
            anodizer_core::PreflightCheck::Pass
        ));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}
