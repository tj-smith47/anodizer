//! `McpPublisher` — Manager-group `Publisher` impl wrapping the
//! top-level `publish_to_mcp` entrypoint.
//!
//! MCP is structurally different from krew: krew opens a PR against a
//! GitHub repo (`krew-index`) and the natural rollback is `gh pr close`.
//! MCP POSTs a server JSON document to a **registry API** (POST
//! `{registry}/v0/publish`); rollback PATCHes the published server-version
//! status to `"deleted"` via `PATCH {registry}/v0/servers/{name}/versions/{version}/status`.
//!
//! A 404 (server/version not found) is read against the registry's public
//! read of the version: absent or marked deleted there, the rollback
//! converges; any other answer cannot tell, and the row says so. A 501 (status mutation not supported) leaves the version in
//! place by design: no run of this registry can undo it. A 403 (insufficient
//! permissions) and every other error leave the version in place as a
//! failure, which a retry with a credential that may mark it deleted undoes.
//!
//! CREDENTIAL HANDLING: `McpTarget` stores no auth material. The
//! registry token is re-rendered from `ctx.config.mcp.auth.token` at
//! rollback time via the same template engine the publish path uses. The
//! `auth_method` field captures which provider to use (enum, no secret);
//! the actual credential lives only in the process environment.

use crate::publisher_helpers::count_noun;
use std::time::Duration;

use anodizer_core::context::Context;
use anodizer_core::http::RenderedUrl;
use anodizer_core::log::StageLogger;
use anodizer_core::retry::{
    RetryLog, SuccessClass, http_status, retry_http_blocking_best_effort_deadline,
};
use anodizer_core::url::percent_encode_unreserved;
use anyhow::Context as _;

use super::McpTarget;
use super::auth::{build_client, provider_for};

simple_publisher!(
    McpPublisher,
    "mcp",
    anodizer_core::PublisherGroup::Manager,
    false,
    // The PATCH /v0/servers/.../status endpoint uses the same registry JWT
    // that the publish path obtains via the configured auth method.
    // `MCP_GITHUB_TOKEN` is the env var the `github` auth method falls back to;
    // operators need it (or OIDC permissions) for status-mutation rollback.
    Some("MCP_GITHUB_TOKEN status-mutation"),
);

/// Outcome of a single-target rollback attempt.
enum RollbackOutcome {
    /// PATCH returned 2xx; the registry has marked the version deleted.
    Restored,
    /// Registry returned 404, and a read of the version shows it gone or
    /// marked deleted.
    AlreadyAbsent,
    /// Registry returned 404, and the read of the version could not show
    /// it gone; the reason.
    Unproven(String),
    /// Registry returned 501: it cannot mark a version deleted.
    Unsupported,
}

/// Decode the `mcp_targets` array from
/// [`anodizer_core::PublishEvidence::extra`].
fn decode_mcp_targets(extra: &anodizer_core::PublishEvidenceExtra) -> Vec<McpTarget> {
    match extra {
        anodizer_core::PublishEvidenceExtra::Mcp(m) => m.mcp_targets.clone(),
        _ => Vec::new(),
    }
}

/// PATCH the registry to mark one published server-version as `"deleted"`.
///
/// Re-resolves the auth token at call time by rendering
/// `ctx.config.mcp.auth.token` — so token rotation between publish and
/// rollback shows up as a per-target warn.
///
/// Returns `Ok(RollbackOutcome::AlreadyAbsent)` when the PATCH answers 404
/// and [`version_absence`] shows the version gone,
/// `Ok(RollbackOutcome::Unsupported)` when the registry cannot mutate a
/// status (501). Every other error, a 403 included, propagates as `Err`.
fn rollback_one_target(
    ctx: &Context,
    target: &McpTarget,
    log: &StageLogger,
) -> anyhow::Result<RollbackOutcome> {
    // Re-render the token at rollback time; the value is never stored in evidence.
    let rendered_token =
        crate::util::render_secret(ctx, "mcp.auth.token", &ctx.config.mcp.auth.token)?;

    let policy = ctx.retry_policy();
    // One wall-clock budget for this target's auth exchange plus its PATCH, so
    // a wedged registry cannot stall the rollback sweep past the run's ceiling.
    let deadline = ctx.retry_deadline();
    let registry = target.registry(ctx.template_vars())?;
    let shown = registry.display();
    let provider = provider_for(
        target.auth_method,
        &registry,
        &rendered_token,
        &policy,
        deadline,
    );
    provider.login().context("mcp: rollback login")?;
    let token = provider
        .get_token(log)
        .context("mcp: rollback get registry token")?;

    // `percent_encode_unreserved` encodes `/` (it's in the UNRESERVED encode
    // set — RFC 3986 path segments must encode slash), so
    // `io.github.user/weather` → `io.github.user%2Fweather` and
    // `1.0.0+sha.abc` → `1.0.0%2Bsha.abc`, both safe as URL path segments.
    let enc_name = percent_encode_unreserved(&target.server_name);
    let enc_version = percent_encode_unreserved(&target.version);
    let patch_url = registry.with_path(&format!(
        "/v0/servers/{enc_name}/versions/{enc_version}/status"
    ));

    let body = serde_json::json!({
        "status": "deleted",
        "statusMessage": format!("anodizer auto-rollback for {}", target.version),
    })
    .to_string();

    let client =
        build_client(Duration::from_secs(60)).context("mcp: build rollback HTTP client")?;

    let result = retry_http_blocking_best_effort_deadline(
        RetryLog::new("mcp: PATCH status", log),
        &policy,
        deadline,
        SuccessClass::Strict,
        |_| {
            client
                .patch(patch_url.as_str())
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {}", token))
                .body(body.clone())
                .send()
        },
        |status, body| {
            format!(
                "mcp: PATCH {} returned HTTP {}: {}",
                patch_url.display(),
                status,
                anodizer_core::redact::redact_bearer_tokens(body)
            )
        },
    );

    match result {
        Ok(_) => {
            log.status(&format!(
                "marked mcp '{}@{}' as deleted on {}",
                target.server_name, target.version, shown,
            ));
            Ok(RollbackOutcome::Restored)
        }
        Err(err) => match http_status(&err) {
            404 => version_absence(&client, &registry, target, &policy, deadline, log),
            501 => Ok(RollbackOutcome::Unsupported),
            403 => Err(err.context(format!(
                "insufficient permissions to mark '{}@{}' as deleted on {} (HTTP 403)",
                target.server_name, target.version, shown
            ))),
            _ => Err(err),
        },
    }
}

/// Read a status PATCH's 404 against the registry's public read of the
/// version (`GET /v0/servers/{name}/versions/{version}`), which answers the
/// same to any caller: a 404 there, or the version marked `deleted`, shows
/// it gone. A version the read still serves under another status is an
/// error, and a read that answers anything else cannot tell.
fn version_absence(
    client: &reqwest::blocking::Client,
    registry: &RenderedUrl,
    target: &McpTarget,
    policy: &anodizer_core::retry::RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> anyhow::Result<RollbackOutcome> {
    let shown = registry.display();
    let version_url = registry.with_path(&format!(
        "/v0/servers/{}/versions/{}",
        percent_encode_unreserved(&target.server_name),
        percent_encode_unreserved(&target.version)
    ));
    let read = anodizer_core::retry::retry_http_blocking_deadline(
        RetryLog::new("mcp: GET version", log),
        policy,
        deadline,
        SuccessClass::Strict,
        |_| client.get(version_url.as_str()).send(),
        |status, body| {
            format!(
                "mcp: GET {} returned HTTP {}: {}",
                version_url.display(),
                status,
                anodizer_core::redact::redact_bearer_tokens(body)
            )
        },
    );
    let status = match read {
        Ok((_, body)) => serde_json::from_str::<super::ServerResponse>(&body)
            .ok()
            .and_then(|r| r.meta.official.map(|o| o.status)),
        Err(e) if http_status(&e) == 404 => {
            log.status(&format!(
                "mcp '{}@{}' already absent on {shown} (the registry does not list it)",
                target.server_name, target.version
            ));
            return Ok(RollbackOutcome::AlreadyAbsent);
        }
        Err(e) => {
            return Ok(RollbackOutcome::Unproven(format!(
                "reading the version from the registry failed ({e:#})"
            )));
        }
    };
    match status.as_deref() {
        Some("deleted") => {
            log.status(&format!(
                "mcp '{}@{}' already absent on {shown} (the registry lists it as deleted)",
                target.server_name, target.version
            ));
            Ok(RollbackOutcome::AlreadyAbsent)
        }
        Some(other) => anyhow::bail!(
            "the status PATCH answered 404, yet {shown} still serves '{}@{}' as {other}",
            target.server_name,
            target.version
        ),
        None => Ok(RollbackOutcome::Unproven(
            "the registry's read of the version names no status".to_string(),
        )),
    }
}

/// `true` when the single top-level `mcp:` block is unnamed or
/// skip-inactive. Shared by [`anodizer_core::Publisher::requirements`] and
/// [`anodizer_core::Publisher::config_fully_inactive`] so the two cannot
/// diverge.
fn mcp_config_inactive(ctx: &Context) -> bool {
    let cfg = &ctx.config.mcp;
    cfg.name.as_deref().unwrap_or("").is_empty()
        || crate::publisher_helpers::owned_entry_inactive(
            ctx,
            &super::mcp_scope_crate(ctx),
            cfg.skip.as_ref(),
            None,
            cfg.if_condition.as_deref(),
        )
}

impl anodizer_core::Publisher for McpPublisher {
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

    fn config_fully_inactive(&self, ctx: &Context) -> bool {
        mcp_config_inactive(ctx)
    }

    fn repository_level_owners(&self, ctx: &Context) -> Option<Vec<String>> {
        Some(vec![super::mcp_scope_crate(ctx)])
    }

    fn requirements(&self, ctx: &Context) -> Vec<anodizer_core::EnvRequirement> {
        use anodizer_core::config::McpAuthMethod;
        let cfg = &ctx.config.mcp;
        if mcp_config_inactive(ctx) {
            return Vec::new();
        }
        match cfg.auth.method {
            // Anonymous publish needs no credential; a templated static-JWT
            // override still declares its env refs so a half-set CI secret
            // fails preflight instead of silently degrading to anonymous.
            McpAuthMethod::None => {
                let refs = anodizer_core::env_preflight::template_env_refs(&cfg.auth.token);
                if refs.is_empty() {
                    Vec::new()
                } else {
                    vec![anodizer_core::EnvRequirement::EnvAllOf { vars: refs }]
                }
            }
            // PAT exchange: rendered `auth.token` with an MCP_GITHUB_TOKEN
            // env fallback when it renders empty — a sole `{{ .Env.X }}`
            // therefore forms an any-of ladder with the fallback.
            McpAuthMethod::Github => {
                if let Some(var) = anodizer_core::env_preflight::sole_env_ref(&cfg.auth.token) {
                    vec![anodizer_core::EnvRequirement::EnvAnyOf {
                        vars: vec![var, "MCP_GITHUB_TOKEN".to_string()],
                    }]
                } else {
                    crate::publisher_helpers::secret_requirement(
                        Some(cfg.auth.token.as_str()),
                        &["MCP_GITHUB_TOKEN"],
                    )
                    .into_iter()
                    .collect()
                }
            }
            // The OIDC id-token is fetched from the Actions runtime; both
            // request vars are injected by GitHub only when the workflow
            // has `id-token: write`.
            McpAuthMethod::GithubOidc => vec![anodizer_core::EnvRequirement::EnvAllOf {
                vars: vec![
                    "ACTIONS_ID_TOKEN_REQUEST_URL".to_string(),
                    "ACTIONS_ID_TOKEN_REQUEST_TOKEN".to_string(),
                ],
            }],
        }
    }

    fn run(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::PublishEvidence> {
        let log = ctx.logger("publish");
        // The publish path returns Some(McpTarget) only on the success
        // path of the POST; dry-run, skip-true, and missing-name all
        // return None so no phantom target ever ends up in evidence. A
        // mid-publish failure on the POST returns Err and aborts
        // before evidence assembly — the rollback contract is therefore
        // "if there's a target in evidence, the version exists on the
        // registry," which is what `anodizer tag rollback` relies on.
        let target = super::publish_to_mcp(ctx, &log)?;
        let mut evidence = anodizer_core::PublishEvidence::new("mcp");
        if let Some(t) = target {
            evidence.extra = anodizer_core::PublishEvidenceExtra::Mcp(
                anodizer_core::publish_evidence::McpExtra {
                    mcp_targets: vec![t],
                },
            );
        }
        Ok(evidence)
    }

    fn rollback(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> anyhow::Result<()> {
        let log = ctx.logger("publish");
        let targets = decode_mcp_targets(&evidence.extra);
        if targets.is_empty() {
            log.warn(&crate::publisher_helpers::rollback_empty_warning_msg(
                ctx,
                "mcp",
                "registry publishes",
            ));
            return Ok(());
        }
        let mut deleted = 0usize;
        let mut absent = 0usize;
        let mut outcome = anodizer_core::RollbackOutcome::new("mcp");
        for t in &targets {
            match rollback_one_target(ctx, t, &log) {
                Ok(RollbackOutcome::Restored) => deleted += 1,
                Ok(RollbackOutcome::AlreadyAbsent) => absent += 1,
                Ok(RollbackOutcome::Unproven(why)) => {
                    outcome.absence_unproven(format!("{}@{}", t.server_name, t.version));
                    log.warn(&format!(
                        "{}; check it by hand",
                        anodizer_core::CannotShowAbsent::new(
                            format!(
                                "the status PATCH of mcp '{}@{}' on {} answered 404",
                                t.server_name,
                                t.version,
                                t.shown_registry()
                            ),
                            why,
                        )
                    ));
                }
                Ok(RollbackOutcome::Unsupported) => {
                    outcome.left_by_design(format!("{}@{}", t.server_name, t.version));
                    log.warn(&format!(
                        "mcp rollback left '{}@{}' in place: the registry at {} does not \
                         support status mutation (HTTP 501); mark it deleted via the \
                         registry admin UI",
                        t.server_name,
                        t.version,
                        t.shown_registry()
                    ));
                }
                Err(e) => {
                    outcome.left_in_place(format!("{}@{}", t.server_name, t.version));
                    log.warn(&format!(
                        "failed to mark mcp '{}@{}' as deleted on {}: {:#}; \
                         verify and restore manually via the registry admin UI",
                        t.server_name,
                        t.version,
                        t.shown_registry(),
                        e
                    ));
                }
            }
        }
        log.status(&format!(
            "mcp rollback marked {} as deleted, {} already absent, {} left in place by design, {}",
            count_noun(deleted, "version", "versions"),
            count_noun(absent, "version", "versions"),
            count_noun(outcome.by_design_count(), "version", "versions"),
            outcome.failure_tally()
        ));
        outcome.into_result()
    }

    /// Validate the registry credential before any irreversible publisher runs
    /// by performing the same auth round-trip the publish path does
    /// (`provider.login()` + `get_token()`). A definitive registry rejection
    /// (401/403) blocks; an indeterminate outcome (missing OIDC context off a
    /// runner, transport error) warns rather than false-blocking a config that
    /// is valid in its real environment.
    fn preflight(&self, ctx: &Context) -> anyhow::Result<anodizer_core::PreflightCheck> {
        use anodizer_core::PreflightCheck;
        let mcp_rendered = match super::render_mcp_config(ctx)? {
            super::McpRenderOutcome::Rendered(cfg) => *cfg,
            super::McpRenderOutcome::Skipped(_) => return Ok(PreflightCheck::Pass),
        };
        // Best-effort pre-publish gate uses the shallow probe policy.
        let policy = anodizer_core::retry::RetryPolicy::PREFLIGHT;
        let registry = ctx
            .render_url(super::resolve_registry_url(&mcp_rendered))
            .unwrap_or_else(|_| {
                RenderedUrl::new(
                    super::resolve_registry_url(&mcp_rendered).to_string(),
                    false,
                )
            });
        let provider = provider_for(
            mcp_rendered.auth.method,
            &registry,
            &mcp_rendered.auth.token,
            &policy,
            ctx.retry_deadline(),
        );
        let probe = provider
            .login()
            .and_then(|()| provider.get_token(&ctx.logger("preflight")));
        Ok(match probe {
            Ok(_) => PreflightCheck::Pass,
            Err(err) => {
                let status = http_status(&err);
                match status {
                    401 | 403 => PreflightCheck::Blocker(format!(
                        "mcp registry rejected the credential (HTTP {status})"
                    )),
                    _ => {
                        PreflightCheck::Warning(format!("could not verify mcp credential: {err:#}"))
                    }
                }
            }
        })
    }

    fn skips_on_nightly(&self) -> bool {
        // MCP registries accept version overwrites; nightly publishes are allowed.
        false
    }

    fn retain_on_rollback(&self) -> bool {
        Self::resolved_retain_on_rollback(self)
    }

    /// The status-mutation rollback obtains its registry JWT the same way
    /// the publish did: `auth.token`, then `MCP_GITHUB_TOKEN`, back the `github`
    /// method.
    /// An anonymous publish has nothing to authenticate, and `github-oidc`
    /// exchanges the Actions id-token, so neither names a stored secret.
    fn missing_rollback_scope(&self, ctx: &Context) -> Option<&'static str> {
        use anodizer_core::config::McpAuthMethod;
        if self.retain_on_rollback() {
            return None;
        }
        match ctx.config.mcp.auth.method {
            McpAuthMethod::None => None,
            McpAuthMethod::GithubOidc
                if crate::actions_oidc::context_available(|k| ctx.env_var(k)) =>
            {
                None
            }
            McpAuthMethod::Github | McpAuthMethod::GithubOidc => {
                let token =
                    crate::util::render_secret(ctx, "mcp.auth.token", &ctx.config.mcp.auth.token)
                        .map(|t| {
                            Some(t).filter(|t| !t.is_empty()).or_else(|| {
                                ctx.env_var("MCP_GITHUB_TOKEN")
                                    .as_deref()
                                    .and_then(anodizer_core::git::non_blank_token)
                            })
                        });
                crate::scope::missing_unless_every_resolves(self, [token])
            }
        }
    }
}

#[cfg(test)]
mod publisher_tests {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use super::*;
    use anodizer_core::config::{
        Config, HumanDuration, McpAuth, McpAuthMethod, McpConfig, McpPackage, McpRegistryType,
        McpTransport, McpTransportType, RetryConfig,
    };
    use anodizer_core::context::ContextOptions;
    use anodizer_core::test_helpers::TestContextBuilder;
    use anodizer_core::test_helpers::responder::{
        spawn_oneshot_http_responder, spawn_request_capturing_responder,
    };
    use anodizer_core::{PreflightCheck, PublishEvidence, Publisher, PublisherGroup};

    use super::super::{publish_with_registry, warn_once_lock};

    /// Build a context suitable for rollback tests: named server, tight retry
    /// policy, a non-empty pre-issued JWT (so NoneAuthProvider short-circuits),
    /// and the version template variable set.
    fn rollback_ctx(server_name: &str, registry_url: &str) -> Context {
        let mut ctx = TestContextBuilder::new().build();
        ctx.config.retry = Some(RetryConfig {
            attempts: 3,
            delay: HumanDuration(Duration::from_millis(1)),
            max_delay: HumanDuration(Duration::from_millis(5)),
            max_elapsed: None,
        });
        ctx.config.mcp = McpConfig {
            name: Some(server_name.to_string()),
            auth: McpAuth {
                method: McpAuthMethod::None,
                token: "preissued-jwt".to_string(),
            },
            registry: Some(registry_url.to_string()),
            ..Default::default()
        };
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx
    }

    /// Build a fully-populated context suitable for end-to-end `Publisher::run`
    /// invocations (one OCI package configured, so `build_server_json` produces
    /// a valid payload). `dry_run` controls whether the publish path
    /// short-circuits before any network I/O.
    fn run_ctx(server_name: &str, registry_url: &str, dry_run: bool) -> Context {
        let config = Config {
            project_name: "anodizer".to_string(),
            retry: Some(RetryConfig {
                attempts: 3,
                delay: HumanDuration(Duration::from_millis(1)),
                max_delay: HumanDuration(Duration::from_millis(5)),
                max_elapsed: None,
            }),
            mcp: McpConfig {
                name: Some(server_name.to_string()),
                description: Some("Test server".to_string()),
                packages: vec![McpPackage {
                    registry_type: McpRegistryType::Oci,
                    identifier: "ghcr.io/test/server:v1".to_string(),
                    transport: McpTransport {
                        kind: McpTransportType::Stdio,
                        ..McpTransport::default()
                    },
                }],
                auth: McpAuth {
                    method: McpAuthMethod::None,
                    token: "preissued-jwt".to_string(),
                },
                registry: Some(registry_url.to_string()),
                ..Default::default()
            },
            ..Config::default()
        };
        let opts = ContextOptions {
            dry_run,
            ..ContextOptions::default()
        };
        let mut ctx = Context::new(config, opts);
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx
    }

    /// Build a `PublishEvidence` with one `McpTarget` pointing at the given
    /// registry. Used by rollback tests to bypass the publish path entirely.
    fn evidence_for(server_name: &str, version: &str, registry_url: &str) -> PublishEvidence {
        let target = McpTarget {
            target: server_name.to_string(),
            server_name: server_name.to_string(),
            registry_url: registry_url.to_string(),
            registry_carries_secret: false,
            version: version.to_string(),
            auth_method: McpAuthMethod::None,
        };
        let mut evidence = PublishEvidence::new("mcp");
        evidence.extra =
            anodizer_core::PublishEvidenceExtra::Mcp(anodizer_core::publish_evidence::McpExtra {
                mcp_targets: vec![target],
            });
        evidence
    }

    #[test]
    fn mcp_publisher_classification() {
        let p = McpPublisher::new();
        assert_eq!(p.name(), "mcp");
        assert_eq!(p.group(), PublisherGroup::Manager);
        assert!(!p.required());
        assert_eq!(
            p.rollback_scope_needed(),
            Some("MCP_GITHUB_TOKEN status-mutation")
        );
    }

    #[test]
    fn mcp_preflight_defaults_to_pass() {
        // live-host-ok: no mcp block is configured, so there is no registry field to point at a loopback; the probe runs only for a configured block
        let ctx = TestContextBuilder::new().build();
        let p = McpPublisher::new();
        assert!(matches!(
            p.preflight(&ctx).expect("preflight ok"),
            PreflightCheck::Pass
        ));
    }

    #[test]
    fn mcp_rollback_warns_when_no_targets_recorded() {
        let capture = anodizer_core::log::LogCapture::new();
        let mut ctx = TestContextBuilder::new().build();
        ctx.with_log_capture(capture.clone());
        let evidence = PublishEvidence::new("mcp");
        let p = McpPublisher::new();
        assert!(p.rollback(&mut ctx, &evidence).is_ok());

        let warns = capture.warn_messages();
        assert!(
            warns.iter().any(|m| m.contains("mcp")
                && m.contains("registry publishes")
                && m.contains("verify")),
            "expected captured warn naming publisher + target-noun + 'verify'; got: {warns:?}"
        );
    }

    #[test]
    fn mcp_target_extra_roundtrips() {
        let original = vec![McpTarget {
            target: "io.github.user/weather".into(),
            server_name: "io.github.user/weather".into(),
            registry_url: "https://registry.modelcontextprotocol.io".into(),
            registry_carries_secret: false,
            version: "1.2.3".into(),
            auth_method: McpAuthMethod::Github,
        }];
        let extra =
            anodizer_core::PublishEvidenceExtra::Mcp(anodizer_core::publish_evidence::McpExtra {
                mcp_targets: original.clone(),
            });
        let decoded = decode_mcp_targets(&extra);
        assert_eq!(decoded, original);
    }

    #[test]
    fn mcp_target_extra_carries_no_secret_material() {
        // Structural check: build typed evidence with a populated
        // variant and assert (a) no credential-shaped keys appear AND
        // (b) the operator-public registry coordinates are preserved.
        let mut e = PublishEvidence::new("mcp");
        e.extra =
            anodizer_core::PublishEvidenceExtra::Mcp(anodizer_core::publish_evidence::McpExtra {
                mcp_targets: vec![McpTarget {
                    target: "io.github.user/weather".into(),
                    server_name: "io.github.user/weather".into(),
                    registry_url: "https://registry.modelcontextprotocol.io".into(),
                    registry_carries_secret: false,
                    version: "1.2.3".into(),
                    auth_method: McpAuthMethod::Github,
                }],
            });
        let s = serde_json::to_string(&e).expect("serialize");
        assert!(!s.contains("\"token\":"), "{s}");
        assert!(!s.contains("\"password\":"), "{s}");
        assert!(!s.contains("\"pat\":"), "{s}");
        assert!(!s.contains("\"auth\":"), "{s}");
        assert!(!s.contains("\"private_key\":"), "{s}");
        assert!(!s.contains("\"secret\":"), "{s}");
        assert!(!s.contains("\"api_key\":"), "{s}");
        // Positive shape: registry coordinates serialize.
        assert!(s.contains("\"version\":\"1.2.3\""), "{s}");
        assert!(s.contains("\"auth_method\":\"github\""), "{s}");
        assert!(
            s.contains("\"server_name\":\"io.github.user/weather\""),
            "{s}"
        );
        assert!(
            s.contains("\"registry_url\":\"https://registry.modelcontextprotocol.io\""),
            "{s}"
        );
    }

    #[test]
    fn mcp_publish_with_registry_returns_none_when_name_unset() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // Missing name short-circuits before the POST; no target produced.
        let _g = warn_once_lock();
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
        ]);
        let registry = format!("http://{addr}");
        let mut ctx = run_ctx("io.github.user/weather", &registry, false);
        ctx.config.mcp.name = None;

        let log = ctx.logger("mcp-test");
        let target =
            publish_with_registry(&mut ctx, &log, &RenderedUrl::new(registry.clone(), false))
                .expect("ok");
        assert!(target.is_none(), "missing name must not produce a target");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn mcp_publish_with_registry_returns_some_on_publish_success() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // The success path produces a populated McpTarget reflecting what
        // the registry stored — used by Publisher::run to assemble evidence.
        let _g = warn_once_lock();
        let (addr, _calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\n{}",
        ]);
        let registry = format!("http://{addr}");
        let mut ctx = run_ctx("io.github.user/weather", &registry, false);

        let log = ctx.logger("mcp-test");
        let target =
            publish_with_registry(&mut ctx, &log, &RenderedUrl::new(registry.clone(), false))
                .expect("ok")
                .expect("target present on success");
        assert_eq!(target.server_name, "io.github.user/weather");
        assert_eq!(target.registry_url, registry);
        assert_eq!(target.version, "1.0.0");
        assert_eq!(target.auth_method, McpAuthMethod::None);
    }

    #[test]
    fn mcp_run_writes_no_extra_under_dry_run() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // Regression guard for the v0 phantom-evidence bug: under --dry-run
        // the publish path short-circuits without POSTing, so Publisher::run
        // must produce evidence with no `mcp_targets` key (otherwise a later
        // anodizer tag rollback would PATCH a version that was never published).
        let _g = warn_once_lock();
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
        ]);
        let registry = format!("http://{addr}");
        let mut ctx = run_ctx("io.github.user/weather", &registry, true);

        let p = McpPublisher::new();
        let evidence = p.run(&mut ctx).expect("dry-run must succeed");
        assert!(
            decode_mcp_targets(&evidence.extra).is_empty(),
            "dry-run must not record any mcp_targets; got {:?}",
            evidence.extra
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "dry-run must not contact the registry"
        );
    }

    #[test]
    fn mcp_run_writes_no_extra_when_skip_evaluates_true() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // Same phantom-evidence guard for the skip-template short-circuit.
        let _g = warn_once_lock();
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
        ]);
        let registry = format!("http://{addr}");
        let mut ctx = run_ctx("io.github.user/weather", &registry, false);
        ctx.config.mcp.skip = Some(anodizer_core::config::StringOrBool::String(
            "{{ true }}".to_string(),
        ));

        let p = McpPublisher::new();
        let evidence = p.run(&mut ctx).expect("skip-true must succeed");
        assert!(
            decode_mcp_targets(&evidence.extra).is_empty(),
            "skip=true must not record any mcp_targets; got {:?}",
            evidence.extra
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn mcp_rollback_warns_per_target_when_auth_token_template_invalid() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // Token re-render at rollback time can fail (e.g. unclosed tera tag).
        // The per-target failure must be caught and reported as a warn so
        // sibling publishers continue rolling back.
        let _g = warn_once_lock();
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
        ]);
        let registry = format!("http://{addr}");
        let mut ctx = rollback_ctx("io.github.user/weather", &registry);
        // Unclosed tera tag — render_template returns Err.
        ctx.config.mcp.auth.token = "{{ invalid template".to_string();
        let evidence = evidence_for("io.github.user/weather", "1.0.0", &registry);

        let p = McpPublisher::new();
        let err = p
            .rollback(&mut ctx, &evidence)
            .expect_err("a version left in the registry fails the row");
        assert!(
            format!("{err:#}")
                .starts_with("mcp rollback left 1 target in place: io.github.user/weather@1.0.0; "),
            "{err:#}"
        );
        // Auth re-render failed before any HTTP call; the responder must not
        // have been contacted.
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "rollback must not contact the registry when auth re-resolution fails"
        );
    }

    // Rollback HTTP tests

    #[test]
    fn mcp_rollback_patches_status_to_deleted_with_responder() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, calls) =
            spawn_oneshot_http_responder(vec!["HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"]);
        let registry = format!("http://{addr}");
        let mut ctx = rollback_ctx("io.github.user/weather", &registry);
        let evidence = evidence_for("io.github.user/weather", "1.0.0", &registry);

        let p = McpPublisher::new();
        assert!(p.rollback(&mut ctx, &evidence).is_ok());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// The rollback PATCH is bounded by the same wall-clock budget as the
    /// publish it undoes: a wedged registry stops the sweep after one attempt
    /// rather than sleeping through the whole ladder per target.
    #[test]
    fn mcp_rollback_stops_on_a_spent_wall_clock_budget() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";
            10
        ]);
        let registry = format!("http://{addr}");
        let mut ctx = rollback_ctx("io.github.user/weather", &registry);
        ctx.config.retry = Some(RetryConfig {
            attempts: 10,
            delay: HumanDuration(Duration::from_secs(1)),
            max_delay: HumanDuration(Duration::from_secs(1)),
            max_elapsed: Some(HumanDuration(Duration::ZERO)),
        });
        let evidence = evidence_for("io.github.user/weather", "1.0.0", &registry);

        let p = McpPublisher::new();
        let start = std::time::Instant::now();
        // A per-target PATCH failure is warned, not propagated (a sibling
        // publisher's rollback must still run), so the attempt count is the
        // observable.
        let _ = p.rollback(&mut ctx, &evidence);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a spent budget must stop the PATCH ladder after the first attempt"
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "the ladder must not have slept its way through the attempts"
        );
    }

    /// The control: an ample budget leaves the PATCH attempt ladder intact.
    #[test]
    fn mcp_rollback_runs_the_full_ladder_under_an_ample_wall_clock_budget() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";
            3
        ]);
        let registry = format!("http://{addr}");
        let mut ctx = rollback_ctx("io.github.user/weather", &registry);
        ctx.config.retry = Some(RetryConfig {
            attempts: 3,
            delay: HumanDuration(Duration::from_millis(1)),
            max_delay: HumanDuration(Duration::from_millis(2)),
            max_elapsed: Some(HumanDuration(Duration::from_secs(600))),
        });
        let evidence = evidence_for("io.github.user/weather", "1.0.0", &registry);

        let p = McpPublisher::new();
        let _ = p.rollback(&mut ctx, &evidence);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "an unspent budget must not shorten the attempt ladder"
        );
    }

    #[test]
    fn mcp_rollback_leaves_a_version_in_place_by_design_on_501() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // retry_http_blocking retries 5xx, so enough 501s are needed to exhaust
        // the 3-attempt budget.
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 501 Not Implemented\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 501 Not Implemented\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 501 Not Implemented\r\nContent-Length: 0\r\n\r\n",
        ]);
        let registry = format!("http://{addr}");
        let mut ctx = rollback_ctx("io.github.user/weather", &registry);
        let evidence = evidence_for("io.github.user/weather", "1.0.0", &registry);

        let p = McpPublisher::new();
        let err = p.rollback(&mut ctx, &evidence).expect_err("left by design");
        let by_design = err
            .downcast_ref::<anodizer_core::LeftInPlaceByDesign>()
            .expect("a registry that cannot mutate a status leaves it by design");
        assert_eq!(by_design.targets, ["io.github.user/weather@1.0.0"]);
        // All 3 attempts were consumed by the retry budget.
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn mcp_rollback_fails_a_version_it_may_not_mark_deleted_on_403() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // 4xx fast-fails after one attempt.
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
        ]);
        let registry = format!("http://{addr}");
        let mut ctx = rollback_ctx("io.github.user/weather", &registry);
        let evidence = evidence_for("io.github.user/weather", "1.0.0", &registry);

        let p = McpPublisher::new();
        let err = p
            .rollback(&mut ctx, &evidence)
            .expect_err("a refused PATCH leaves the version in place");
        assert!(
            err.downcast_ref::<anodizer_core::LeftInPlaceByDesign>()
                .is_none(),
            "a 403 is a failure a retry with another credential undoes: {err:#}"
        );
        assert!(
            format!("{err:#}").contains("io.github.user/weather@1.0.0"),
            "{err:#}"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A record written before `registry_carries_secret` existed is read as
    /// carrying one, so its rollback names the registry by its origin only.
    #[test]
    fn an_old_record_without_the_flag_is_rolled_back_naming_only_the_origin() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
            2
        ]);
        let registry = format!("http://{addr}/reg-S3CRETpath42");
        let mut ctx = rollback_ctx("io.github.user/weather", &registry);
        let capture = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(capture.clone());
        let json = serde_json::json!({
            "target": "io.github.user/weather",
            "server_name": "io.github.user/weather",
            "registry_url": registry,
            "version": "1.0.0",
            "auth_method": "none",
        });
        let target: McpTarget = serde_json::from_value(json).expect("an old record decodes");
        assert!(target.registry_carries_secret);
        assert!(McpTarget::default().registry_carries_secret);
        let mut evidence = PublishEvidence::new("mcp");
        evidence.extra =
            anodizer_core::PublishEvidenceExtra::Mcp(anodizer_core::publish_evidence::McpExtra {
                mcp_targets: vec![target],
            });
        assert!(McpPublisher::new().rollback(&mut ctx, &evidence).is_ok());
        let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        assert!(
            lines.iter().all(|m| !m.contains("S3CRETpath42")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|m| m.contains(&format!("already absent on http://{addr} "))),
            "{lines:?}"
        );
    }

    /// A PATCH 404 converges only when the public read of the version shows
    /// it gone or marked deleted; a version still served is a failure, and a
    /// read that answers nothing useful cannot tell.
    #[test]
    fn mcp_rollback_reads_a_404_as_absent_only_when_the_version_read_shows_it_gone() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        enum Read {
            Absent,
            LeftInPlace,
            Unproven,
        }
        const NOT_FOUND: &str = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        fn served(status: &str) -> String {
            let body = format!(
                r#"{{"_meta":{{"io.modelcontextprotocol.registry/official":{{"status":"{status}"}}}}}}"#
            );
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        }
        let cases: Vec<(&str, String, Read)> = vec![
            ("the read answers 404", NOT_FOUND.to_string(), Read::Absent),
            ("the read lists it deleted", served("deleted"), Read::Absent),
            (
                "the read serves it active",
                served("active"),
                Read::LeftInPlace,
            ),
            (
                "the read names no status",
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_string(),
                Read::Unproven,
            ),
            (
                "the read is refused",
                "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_string(),
                Read::Unproven,
            ),
        ];
        for (name, read, want) in cases {
            let read: &'static str = Box::leak(read.into_boxed_str());
            let (addr, calls) = spawn_oneshot_http_responder(vec![NOT_FOUND, read]);
            let registry = format!("http://{addr}");
            let mut ctx = rollback_ctx("io.github.user/weather", &registry);
            let capture = anodizer_core::log::LogCapture::new();
            ctx.with_log_capture(capture.clone());
            let evidence = evidence_for("io.github.user/weather", "1.0.0", &registry);
            let result = McpPublisher::new().rollback(&mut ctx, &evidence);
            let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
            assert_eq!(
                calls.load(std::sync::atomic::Ordering::SeqCst),
                2,
                "{name}: the PATCH and the read of the version"
            );
            match want {
                Read::Absent => assert!(result.is_ok(), "{name}: {result:?}"),
                Read::LeftInPlace => {
                    let err = result.expect_err(name);
                    assert!(
                        err.downcast_ref::<anodizer_core::AbsenceUnproven>()
                            .is_none()
                            && err
                                .downcast_ref::<anodizer_core::LeftInPlaceByDesign>()
                                .is_none(),
                        "{name}: {err:#}"
                    );
                    assert!(
                        lines.iter().any(|m| m.contains("still serves")
                            && m.contains("'io.github.user/weather@1.0.0' as active")),
                        "{name}: {lines:?}"
                    );
                }
                Read::Unproven => {
                    let err = result.expect_err(name);
                    let unproven = err
                        .downcast_ref::<anodizer_core::AbsenceUnproven>()
                        .unwrap_or_else(|| panic!("{name}: {err:#}"));
                    assert_eq!(unproven.targets, ["io.github.user/weather@1.0.0"], "{name}");
                }
            }
        }
    }

    #[test]
    fn mcp_rollback_url_encodes_server_name_and_version() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // server_name contains `/` (must become %2F) and version contains `+`
        // (must become %2B) — both are outside the RFC 3986 unreserved set
        // and must not appear as literal characters in the URL path segment.
        let (addr, captured) =
            spawn_request_capturing_responder("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
        let registry = format!("http://{addr}");
        let mut ctx = rollback_ctx("io.github.user/weather", &registry);
        ctx.config.retry = Some(RetryConfig {
            attempts: 1,
            delay: HumanDuration(Duration::from_millis(1)),
            max_delay: HumanDuration(Duration::from_millis(5)),
            max_elapsed: None,
        });

        let evidence = evidence_for("io.github.user/weather", "1.0.0+sha.abc", &registry);
        let p = McpPublisher::new();
        assert!(p.rollback(&mut ctx, &evidence).is_ok());

        let raw = captured.lock().unwrap().clone();
        // The request line must contain the percent-encoded forms.
        assert!(
            raw.contains("io.github.user%2Fweather"),
            "server_name '/' must be encoded as %2F; got: {raw}"
        );
        assert!(
            raw.contains("1.0.0%2Bsha.abc"),
            "version '+' must be encoded as %2B; got: {raw}"
        );
        // The literal slash must not appear in the path segment (only the
        // fixed structural slashes between /v0/servers/, /versions/, /status).
        // The URL path structure is /v0/servers/<name>/versions/<version>/status.
        // After /v0/servers/ there must not be an unencoded `/` before /versions/.
        assert!(
            !raw.contains("/io.github.user/weather/"),
            "unencoded slash must not appear in path segment: {raw}"
        );
    }

    /// The `github` method is satisfied by `auth.token` or `MCP_GITHUB_TOKEN`,
    /// the two sources the publish reads; anonymous and `github-oidc` (with
    /// the Actions context) name no missing scope.
    #[test]
    fn only_the_github_method_names_a_missing_rollback_scope() {
        let p = McpPublisher::new();
        let mut ctx = rollback_ctx("io.github.acme/tool", "https://registry.example");
        ctx.set_env_source(anodizer_core::MapEnvSource::new());
        assert_eq!(p.missing_rollback_scope(&ctx), None);

        ctx.config.mcp.auth.method = McpAuthMethod::Github;
        assert_eq!(
            p.missing_rollback_scope(&ctx),
            None,
            "a token written in auth.token is the publish's first source"
        );
        ctx.config.mcp.auth.token = String::new();
        assert_eq!(
            p.missing_rollback_scope(&ctx),
            Some("MCP_GITHUB_TOKEN status-mutation")
        );
        ctx.set_env_source(anodizer_core::MapEnvSource::new().with("MCP_GITHUB_TOKEN", "pat"));
        assert_eq!(p.missing_rollback_scope(&ctx), None);

        ctx.config.mcp.auth.method = McpAuthMethod::GithubOidc;
        ctx.set_env_source(anodizer_core::MapEnvSource::new());
        assert_eq!(
            p.missing_rollback_scope(&ctx),
            Some("MCP_GITHUB_TOKEN status-mutation")
        );
        ctx.set_env_source(
            anodizer_core::MapEnvSource::new()
                .with(
                    crate::actions_oidc::REQUEST_URL_VAR,
                    "https://token.actions/",
                )
                .with(crate::actions_oidc::REQUEST_TOKEN_VAR, "req"),
        );
        assert_eq!(p.missing_rollback_scope(&ctx), None);
    }
}
