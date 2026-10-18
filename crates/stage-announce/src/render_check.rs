//! Pre-publish announce template dry-render.
//!
//! Announcers render `{{ ReleaseURL }}`-class templates only after the release
//! and every publisher have run, so a broken announce template (an undefined
//! variable, a malformed Tera expression) historically showed up AFTER an
//! irreversible publisher (chocolatey/winget moderation, AUR push) had already
//! fired. [`validate_announce_templates`] closes that window: it renders every
//! enabled announcer's templates against the real context — with the real /
//! derived `ReleaseURL` already in scope — sending nothing and reading no
//! credentials, and fails loud listing every announcer whose templates break.

use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anyhow::{Result, bail};

use crate::announcers::render_all_announcers;
use crate::run::announce_should_run;

/// Dry-render every enabled announcer's templates, failing loud if any break.
///
/// No-op in snapshot / nightly (where no announcer dispatches) and when no
/// `announce:` config is present. Mirrors the real announce path's gating
/// (`announce_should_run` for `skip`/`if`/`gate_on`) so it never flags an
/// announcer the live run would skip. Renders the SAME template fields each
/// announcer's `send` renders, reading zero credentials/env, so it runs on a CI
/// box without announce secrets. On any render failure it `bail!`s once,
/// naming every broken announcer.
pub fn validate_announce_templates(ctx: &mut Context, log: &StageLogger) -> Result<()> {
    if ctx.is_snapshot() || ctx.is_nightly() {
        return Ok(());
    }

    let announce = match ctx.config.announce.clone() {
        Some(a) => a,
        None => return Ok(()),
    };

    // Match the live path: announce templates can iterate `Artifacts`, so the
    // var must be populated before rendering or a `{{ Artifacts }}` reference
    // renders against a stale set.
    ctx.refresh_artifacts_var();

    let mut errors: Vec<String> = vec![];
    // Separately tagged crates each announce under their own tag, so each
    // released crate's templates are rendered in its own scope, and a run
    // whose tagged crates all skip their release announces nothing. With no
    // crate tag resolved yet the root render still runs, so a config-shape
    // error (a zero `category_id`, an empty SMTP username) fails the guard.
    let separately = anodizer_core::crate_scope::crates_tagged_separately(ctx);
    let mut workspace_skips: Vec<String> = vec![];
    let released: Vec<String> = if separately {
        crate::run::crates_released_in_this_run(ctx)
            .into_iter()
            .filter(|name| !release_skip_configured(ctx, name))
            .filter(|name| match ctx.workspace_skip_reason(name, "announce") {
                Some(reason) => {
                    workspace_skips.push(reason);
                    false
                }
                None => true,
            })
            .collect()
    } else {
        vec![]
    };
    if separately && released.is_empty() && any_crate_tag_known(ctx) {
        if workspace_skips.is_empty() {
            log.status(crate::run::NOTHING_RELEASED);
        }
        for reason in &workspace_skips {
            log.status(reason);
        }
        return Ok(());
    }
    if !released.is_empty() {
        for crate_name in released {
            let mut scope = anodizer_core::crate_scope::own_crate_scope(ctx, &crate_name)?;
            let ctx: &mut Context = &mut scope;
            if !announce_should_run(ctx, &announce)? {
                continue;
            }
            let mut crate_errors = vec![];
            render_all_announcers(ctx, &announce, &mut crate_errors)?;
            errors.extend(
                crate_errors
                    .into_iter()
                    .map(|e| with_crate_on_first_line(&e, &crate_name)),
            );
        }
    } else {
        if !announce_should_run(ctx, &announce)? {
            log.verbose("announce gated/skipped — no templates to dry-render");
            return Ok(());
        }
        render_all_announcers(ctx, &announce, &mut errors)?;
    }

    if !errors.is_empty() {
        bail!("announce template render failed:\n{}", errors.join("\n"));
    }
    Ok(())
}

/// Whether `crate_name`'s `release.skip` renders truthy in its own scope.
/// The guard runs before the release stage, so the stage's record of the
/// crates it skipped is still empty; once that stage ran, the record is read
/// instead.
fn release_skip_configured(ctx: &Context, crate_name: &str) -> bool {
    if ctx.stage_outputs.release_stage_ran {
        return false;
    }
    let Some(skip) = ctx
        .config
        .find_crate(crate_name)
        .and_then(|c| c.release.as_ref())
        .and_then(|r| r.skip.as_ref())
    else {
        return false;
    };
    // An unrenderable skip keeps the crate, so the guard renders its
    // templates and reports what the stage would hit.
    let Ok(vars) = anodizer_core::crate_scope::crate_scoped_vars(ctx, crate_name) else {
        return false;
    };
    skip.try_evaluates_to_true(|t| anodizer_core::template::render(t, &vars))
        .unwrap_or(false)
}

/// Whether the run knows the tag of any selected crate, so an empty
/// released list means every tagged crate skipped its release.
fn any_crate_tag_known(ctx: &Context) -> bool {
    ctx.config
        .selected_crates(&ctx.options.selected_crates)
        .into_iter()
        .any(|c| anodizer_core::release_tag::known_tag_for_crate(ctx, c).is_some())
}

/// `e` with `(crate '<name>')` at the end of its first line: an engine
/// error spans several lines and ends on a caret line, where a suffix would
/// read as part of the excerpt.
fn with_crate_on_first_line(e: &str, crate_name: &str) -> String {
    let tag = format!(" (crate '{crate_name}')");
    match e.split_once('\n') {
        Some((first, rest)) => format!("{first}{tag}\n{rest}"),
        None => format!("{e}{tag}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anodizer_core::config::{
        AnnounceConfig, Config, CrateConfig, DiscordAnnounce, DiscourseAnnounce, EmailAnnounce,
        StringOrBool, TeamsAnnounce, WebhookConfig, WorkspaceConfig,
    };
    use anodizer_core::context::{Context, ContextOptions};

    fn ctx_with(announce: AnnounceConfig, opts: ContextOptions) -> Context {
        let config = Config {
            project_name: "myapp".to_string(),
            announce: Some(announce),
            ..Default::default()
        };
        let mut ctx = Context::new(config, opts);
        ctx.template_vars_mut().set("Tag", "v1.2.3");
        ctx.template_vars_mut().set("ProjectName", "myapp");
        ctx.set_release_url("https://github.com/acme/myapp/releases/tag/v1.2.3");
        ctx
    }

    /// The release-shape axis every announce change must hold across. Each
    /// variant differs only in how the project's crate topology is declared —
    /// `announce:` is a single resolved block in all three, but exercising the
    /// guard under each shape proves the config-shape validations fire
    /// regardless of single-crate vs workspace dispatch.
    #[derive(Clone, Copy)]
    enum CrateMode {
        Single,
        Lockstep,
        PerCrate,
    }

    /// Build a guard Context carrying `announce`, with a crate topology matching
    /// `mode`. The announce config is identical across modes; only the
    /// surrounding `crates:` / `workspaces:` declaration changes.
    fn ctx_for_mode(announce: AnnounceConfig, mode: CrateMode) -> Context {
        let mut config = Config {
            project_name: "myapp".to_string(),
            announce: Some(announce),
            ..Default::default()
        };
        match mode {
            CrateMode::Single => {}
            CrateMode::Lockstep => {
                config.workspaces = Some(vec![WorkspaceConfig {
                    name: "myapp".to_string(),
                    crates: vec![
                        CrateConfig {
                            name: "core".to_string(),
                            ..Default::default()
                        },
                        CrateConfig {
                            name: "cli".to_string(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }]);
            }
            CrateMode::PerCrate => {
                config.crates = vec![
                    CrateConfig {
                        name: "core".to_string(),
                        ..Default::default()
                    },
                    CrateConfig {
                        name: "cli".to_string(),
                        ..Default::default()
                    },
                ];
            }
        }
        let mut ctx = Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v1.2.3");
        ctx.template_vars_mut().set("ProjectName", "myapp");
        ctx.set_release_url("https://github.com/acme/myapp/releases/tag/v1.2.3");
        ctx
    }

    fn enabled() -> Option<StringOrBool> {
        Some(StringOrBool::Bool(true))
    }

    /// A broken `{{ ReleaseURL }}`-class template (undefined var) in a
    /// message field fails the guard, naming the announcer. The exact
    /// ReleaseURL-bug regression.
    #[test]
    fn broken_message_template_fails_naming_announcer() {
        let announce = AnnounceConfig {
            discord: Some(DiscordAnnounce {
                enabled: enabled(),
                message_template: Some("{{ NoSuchVar }}".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut ctx = ctx_with(announce, ContextOptions::default());
        let log = ctx.logger("prepublish-guard");
        let err = validate_announce_templates(&mut ctx, &log)
            .expect_err("broken template must fail the guard");
        let msg = format!("{err:#}");
        assert!(msg.contains("discord"), "error names the announcer: {msg}");
    }

    /// A template broken ONLY in a non-message field (`title_template`) is
    /// still caught — protects against the render-only-renders-fewer-fields
    /// hole.
    #[test]
    fn broken_non_message_field_is_caught() {
        let announce = AnnounceConfig {
            teams: Some(TeamsAnnounce {
                enabled: enabled(),
                webhook_url: Some("https://example.com/hook".to_string()),
                message_template: Some("ok {{ Tag }}".to_string()),
                title_template: Some("{{ NoSuchVar }}".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut ctx = ctx_with(announce, ContextOptions::default());
        let log = ctx.logger("prepublish-guard");
        let err = validate_announce_templates(&mut ctx, &log)
            .expect_err("broken non-message field must fail the guard");
        assert!(format!("{err:#}").contains("teams"));
    }

    /// Multiple broken announcers are reported in one combined error (no
    /// short-circuit after the first).
    #[test]
    fn all_broken_announcers_are_listed() {
        let announce = AnnounceConfig {
            discord: Some(DiscordAnnounce {
                enabled: enabled(),
                message_template: Some("{{ BadA }}".to_string()),
                ..Default::default()
            }),
            email: Some(EmailAnnounce {
                enabled: enabled(),
                from: Some("rel@acme.example".to_string()),
                to: vec!["dev@acme.example".to_string()],
                subject_template: Some("{{ BadB }}".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut ctx = ctx_with(announce, ContextOptions::default());
        let log = ctx.logger("prepublish-guard");
        let err = validate_announce_templates(&mut ctx, &log).expect_err("both must fail");
        let msg = format!("{err:#}");
        assert!(msg.contains("discord"), "lists discord: {msg}");
        assert!(msg.contains("email"), "lists email: {msg}");
    }

    /// All templates valid → guard returns Ok.
    #[test]
    fn valid_templates_pass() {
        let announce = AnnounceConfig {
            discord: Some(DiscordAnnounce {
                enabled: enabled(),
                message_template: Some("{{ ProjectName }} {{ Tag }} {{ ReleaseURL }}".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut ctx = ctx_with(announce, ContextOptions::default());
        let log = ctx.logger("prepublish-guard");
        validate_announce_templates(&mut ctx, &log).expect("valid templates pass");
    }

    /// A disabled announcer with a broken template is NOT flagged — the guard
    /// mirrors the live dispatch loop's enablement gate.
    #[test]
    fn disabled_announcer_with_broken_template_is_not_flagged() {
        let announce = AnnounceConfig {
            discord: Some(DiscordAnnounce {
                enabled: Some(StringOrBool::Bool(false)),
                message_template: Some("{{ NoSuchVar }}".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut ctx = ctx_with(announce, ContextOptions::default());
        let log = ctx.logger("prepublish-guard");
        validate_announce_templates(&mut ctx, &log)
            .expect("disabled announcer's broken template must not fail the guard");
    }

    /// Snapshot mode short-circuits to Ok even with a broken template, since
    /// no announcer dispatches in snapshot.
    #[test]
    fn snapshot_is_a_noop() {
        let announce = AnnounceConfig {
            discord: Some(DiscordAnnounce {
                enabled: enabled(),
                message_template: Some("{{ NoSuchVar }}".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let opts = ContextOptions {
            snapshot: true,
            ..ContextOptions::default()
        };
        let mut ctx = ctx_with(announce, opts);
        let log = ctx.logger("prepublish-guard");
        validate_announce_templates(&mut ctx, &log).expect("snapshot is a no-op");
    }

    /// A template that RENDERS CLEANLY but produces an invalid VALUE is
    /// caught by the guard — the late-failure the guard exists to prevent.
    /// Discord `color` rendering to a non-numeric string must fail before
    /// any one-way publisher fires, naming the announcer.
    #[test]
    fn invalid_rendered_discord_color_fails_naming_announcer() {
        let announce = AnnounceConfig {
            discord: Some(DiscordAnnounce {
                enabled: enabled(),
                message_template: Some("{{ ProjectName }} {{ Tag }}".to_string()),
                // Valid template syntax; renders to the literal "notacolor",
                // which `send`'s color parse rejects.
                color: Some("notacolor".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut ctx = ctx_with(announce, ContextOptions::default());
        let log = ctx.logger("prepublish-guard");
        let err = validate_announce_templates(&mut ctx, &log)
            .expect_err("invalid rendered color must fail the guard");
        let msg = format!("{err:#}");
        assert!(msg.contains("discord"), "error names the announcer: {msg}");
        assert!(msg.contains("color"), "error names the field: {msg}");
    }

    /// Webhook `endpoint_url` rendering to a non-URL must fail the guard
    /// (mirrors `send`'s URL parse), naming the announcer.
    #[test]
    fn invalid_rendered_webhook_url_fails_naming_announcer() {
        let announce = AnnounceConfig {
            webhook: Some(WebhookConfig {
                enabled: enabled(),
                // Renders cleanly to "not a url" — `send`'s URL parse rejects it.
                endpoint_url: Some("not a url {{ Tag }}".to_string()),
                message_template: Some("{{ ProjectName }}".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut ctx = ctx_with(announce, ContextOptions::default());
        let log = ctx.logger("prepublish-guard");
        let err = validate_announce_templates(&mut ctx, &log)
            .expect_err("invalid rendered endpoint_url must fail the guard");
        let msg = format!("{err:#}");
        assert!(msg.contains("webhook"), "error names the announcer: {msg}");
    }

    /// `announce.skip` true short-circuits the guard.
    #[test]
    fn skip_short_circuits() {
        let announce = AnnounceConfig {
            skip: Some(StringOrBool::Bool(true)),
            discord: Some(DiscordAnnounce {
                enabled: enabled(),
                message_template: Some("{{ NoSuchVar }}".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut ctx = ctx_with(announce, ContextOptions::default());
        let log = ctx.logger("prepublish-guard");
        validate_announce_templates(&mut ctx, &log)
            .expect("announce.skip=true short-circuits the guard");
    }

    // Config-shape errors fail PRE-publish, across every crate mode
    //
    // A pure config-shape typo that needs no secret/network (Discourse
    // `category_id: 0`, Email empty `username:` on the SMTP path) must fail at
    // the prepublish guard, before any irreversible publisher fires, instead of as a
    // post-publish WARN. The send-time hard-bail used to be the only check, so a
    // fat-fingered config silently failed to deliver after the release shipped.

    /// Discourse `category_id: 0` fails the guard in single-crate, lockstep, AND
    /// per-crate modes (the shape check is mode-independent — it must hold under
    /// every dispatch topology).
    #[test]
    fn discourse_zero_category_id_fails_prepublish_guard_all_modes() {
        for mode in [CrateMode::Single, CrateMode::Lockstep, CrateMode::PerCrate] {
            let announce = AnnounceConfig {
                discourse: Some(DiscourseAnnounce {
                    enabled: enabled(),
                    server: Some("https://forum.acme.example".to_string()),
                    // The typo: a configured-but-zero category_id.
                    category_id: Some(0),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let mut ctx = ctx_for_mode(announce, mode);
            let log = ctx.logger("prepublish-guard");
            let err = validate_announce_templates(&mut ctx, &log)
                .expect_err("category_id: 0 must fail the prepublish guard");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("discourse"),
                "error names the announcer: {msg}"
            );
            assert!(msg.contains("category_id"), "error names the field: {msg}");
        }
    }

    /// A valid non-zero `category_id` passes the guard (the shape check does not
    /// over-reject), across every crate mode.
    #[test]
    fn discourse_nonzero_category_id_passes_guard_all_modes() {
        for mode in [CrateMode::Single, CrateMode::Lockstep, CrateMode::PerCrate] {
            let announce = AnnounceConfig {
                discourse: Some(DiscourseAnnounce {
                    enabled: enabled(),
                    server: Some("https://forum.acme.example".to_string()),
                    category_id: Some(7),
                    message_template: Some("{{ ProjectName }} {{ Tag }}".to_string()),
                    title_template: Some("{{ ProjectName }} {{ Tag }}".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let mut ctx = ctx_for_mode(announce, mode);
            let log = ctx.logger("prepublish-guard");
            validate_announce_templates(&mut ctx, &log)
                .expect("a non-zero category_id must pass the guard");
        }
    }

    /// Email with the SMTP path selected (`host:` set) and an explicitly EMPTY
    /// `username: ""` fails the guard in all three crate modes — the
    /// env-independent shape error `send` hard-bails on.
    #[test]
    fn email_empty_smtp_username_fails_prepublish_guard_all_modes() {
        for mode in [CrateMode::Single, CrateMode::Lockstep, CrateMode::PerCrate] {
            let announce = AnnounceConfig {
                email: Some(EmailAnnounce {
                    enabled: enabled(),
                    host: Some("smtp.acme.example".to_string()),
                    // The typo: SMTP host selected but username blanked out.
                    username: Some(String::new()),
                    from: Some("rel@acme.example".to_string()),
                    to: vec!["dev@acme.example".to_string()],
                    ..Default::default()
                }),
                ..Default::default()
            };
            let mut ctx = ctx_for_mode(announce, mode);
            let log = ctx.logger("prepublish-guard");
            let err = validate_announce_templates(&mut ctx, &log)
                .expect_err("empty SMTP username must fail the prepublish guard");
            let msg = format!("{err:#}");
            assert!(msg.contains("email"), "error names the announcer: {msg}");
            assert!(
                msg.contains("username"),
                "error names the failing field: {msg}"
            );
        }
    }

    /// An absent `username: None` is NOT flagged by the guard — `SMTP_USERNAME`
    /// may legitimately supply it at send time, and the guard runs without env.
    /// Rejecting it here would false-positive on a valid env-supplied config.
    #[test]
    fn email_absent_smtp_username_passes_guard_env_supplies_it() {
        for mode in [CrateMode::Single, CrateMode::Lockstep, CrateMode::PerCrate] {
            let announce = AnnounceConfig {
                email: Some(EmailAnnounce {
                    enabled: enabled(),
                    host: Some("smtp.acme.example".to_string()),
                    // None (not Some("")) — env may supply it; guard stays silent.
                    username: None,
                    from: Some("rel@acme.example".to_string()),
                    to: vec!["dev@acme.example".to_string()],
                    ..Default::default()
                }),
                ..Default::default()
            };
            let mut ctx = ctx_for_mode(announce, mode);
            let log = ctx.logger("prepublish-guard");
            validate_announce_templates(&mut ctx, &log)
                .expect("an absent username (env may supply it) must not fail the guard");
        }
    }

    /// A run whose separately tagged crates all skip their release announces
    /// nothing, so the guard renders nothing and passes, where a root render
    /// would fail on the `ReleaseURL` no release set. The guard runs before
    /// the release stage, so it reads each crate's `release.skip` (a literal
    /// and a template on the crate's own version) and also passes once the
    /// stage recorded the skips. One release (single crate, lockstep) is
    /// still announced by the stage, so the guard renders it and fails on the
    /// same undefined variable the stage would.
    #[test]
    fn a_run_that_releases_no_crate_passes_the_guard_in_every_config_mode() {
        use anodizer_core::config::{ReleaseConfig, StringOrBool};
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
        };
        let repo = two_family_repo();
        for (mode, recorded) in SCOPE_MODES.iter().flat_map(|m| [(*m, false), (*m, true)]) {
            let mut config = scope_mode_config(mode, |c| {
                let skip = if c.name == "app" {
                    StringOrBool::String(format!(
                        r#"{{{{ eq .Version "{}" }}}}"#,
                        scope_mode_version(mode, "app")
                    ))
                } else {
                    StringOrBool::Bool(true)
                };
                c.release = Some(ReleaseConfig {
                    skip: Some(skip),
                    ..Default::default()
                });
            });
            config.announce = Some(AnnounceConfig {
                webhook: Some(WebhookConfig {
                    enabled: enabled(),
                    endpoint_url: Some("https://hooks.example.com/x".to_string()),
                    message_template: Some("released {{ .ReleaseURL }}".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            });
            let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
            if recorded {
                ctx.stage_outputs.release_stage_ran = true;
                ctx.stage_outputs.release_skipped_crates =
                    ctx.config.crates.iter().map(|c| c.name.clone()).collect();
            }
            let log = ctx.logger("prepublish-guard");
            let result = validate_announce_templates(&mut ctx, &log);
            if mode == "per-crate" {
                result.unwrap_or_else(|e| panic!("{mode} (recorded: {recorded}): {e:#}"));
            } else {
                let msg = format!("{:#}", result.expect_err(mode));
                assert!(msg.contains("ReleaseURL"), "{mode}: {msg}");
            }
        }
    }

    /// A crate's name sits on the first line of its render error, before the
    /// engine's excerpt and caret line.
    #[test]
    fn the_crate_is_named_on_the_first_line_of_a_multi_line_error() {
        assert_eq!(
            with_crate_on_first_line("webhook: render failed\n  {{ .Nope }}\n     ^", "app"),
            "webhook: render failed (crate 'app')\n  {{ .Nope }}\n     ^"
        );
        assert_eq!(
            with_crate_on_first_line("webhook: bad", "app"),
            "webhook: bad (crate 'app')"
        );
    }

    /// The pre-publish render renders each separately tagged crate's
    /// templates under that crate's own tag, so a template that breaks only
    /// for the second crate fails the guard before anything is published.
    #[test]
    fn each_released_crates_templates_are_rendered_under_its_own_tag_in_every_config_mode() {
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
        };
        let repo = two_family_repo();
        for mode in SCOPE_MODES {
            let mut config = scope_mode_config(mode, |c| c.release = Some(Default::default()));
            config.announce = Some(AnnounceConfig {
                webhook: Some(WebhookConfig {
                    enabled: enabled(),
                    endpoint_url: Some("https://hooks.example.com/x".to_string()),
                    message_template: Some(
                        "{{ if Tag == \"app-v2.0.0\" }}{{ .Nope }}{{ end }}{{ .Tag }}".to_string(),
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            });
            let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
            let log = ctx.logger("prepublish-guard");
            let result = validate_announce_templates(&mut ctx, &log);
            if mode == "per-crate" {
                let msg = format!("{:#}", result.expect_err(mode));
                let first = msg
                    .lines()
                    .find(|l| l.contains("webhook"))
                    .unwrap_or_default();
                assert!(first.contains("(crate 'app')"), "{msg}");
                assert!(!msg.contains("(crate 'core')"), "{msg}");
            } else {
                result.expect(mode);
            }
            assert_eq!(
                ctx.template_vars().get("Tag").map(String::as_str),
                Some(if mode == "per-crate" {
                    "core-v1.0.0"
                } else {
                    "v1.0.0"
                }),
                "{mode}: the root scope is restored"
            );
        }
    }
    /// A run whose only released crate's workspace skips announce names that
    /// crate and its workspace, and says no crate was released only when
    /// none was.
    #[test]
    fn a_workspace_skipped_announce_is_named_by_the_render_check() {
        use anodizer_core::config::ReleaseConfig;
        use anodizer_core::log::LogLevel;
        use anodizer_core::test_helpers::tag_families::{
            in_workspaces, scope_mode_config, scope_mode_ctx, two_family_repo,
        };
        let repo = two_family_repo();
        for app_released in [false, true] {
            let config = scope_mode_config("per-crate", |c| {
                c.release = Some(ReleaseConfig::default());
            });
            let mut config = in_workspaces(config, "core", &["announce"]);
            config.announce = Some(AnnounceConfig {
                webhook: Some(WebhookConfig {
                    enabled: enabled(),
                    endpoint_url: Some("https://hooks.example.com/x".to_string()),
                    message_template: Some("{{ .Tag }}".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            });
            let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
            ctx.stage_outputs.release_stage_ran = true;
            if !app_released {
                ctx.stage_outputs.release_skipped_crates = vec!["app".to_string()];
            }
            let capture = anodizer_core::log::LogCapture::new();
            ctx.with_log_capture(capture.clone());
            let log = ctx.logger("prepublish-guard");
            validate_announce_templates(&mut ctx, &log).expect("guard");
            let status = capture.printed_messages(LogLevel::Status);
            let named = "skipped announce for crate 'core' — workspace 'core' skips announce";
            if app_released {
                assert!(!status.iter().any(|l| l.contains(named)), "{status:?}");
            } else {
                assert!(status.iter().any(|l| l.contains(named)), "{status:?}");
            }
            assert!(
                !status
                    .iter()
                    .any(|l| l.contains(crate::run::NOTHING_RELEASED)),
                "{status:?}"
            );
        }
    }
}
