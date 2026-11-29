use super::*;

// Plain-message forms of the bump decision.

/// [`decide_bump`]'s kind for messages read without their commits.
fn detect_bump_demoted(
    messages: &[String],
    cfg: &ResolvedConfig,
    prev_tag: Option<&str>,
) -> BumpKind {
    decide_bump(
        &untracked(messages),
        cfg,
        bump_base_major(cfg, prev_tag, None),
    )
    .kind
}

fn untracked(messages: &[String]) -> Vec<git::ReleaseMessage> {
    messages
        .iter()
        .map(|text| git::ReleaseMessage {
            short_sha: String::new(),
            text: text.clone(),
        })
        .collect()
}

/// Whether a major, minor or patch token decides the bump.
fn has_explicit_bump_token(messages: &[String], cfg: &ResolvedConfig) -> bool {
    decide_bump_undemoted(&untracked(messages), BumpTokens::of(cfg)).layer == BumpLayer::Token
}

/// Core bump detection over plain messages, for unit tests that need no
/// config: [`decide_bump_undemoted`]'s kind.
fn detect_bump_from_tokens(
    messages: &[String],
    major_token: &str,
    minor_token: &str,
    patch_token: &str,
    none_token: &str,
    default_bump: &str,
) -> BumpKind {
    decide_bump_undemoted(
        &untracked(messages),
        BumpTokens {
            major: major_token,
            minor: minor_token,
            patch: patch_token,
            none: none_token,
            default_bump,
        },
    )
    .kind
}

/// The strongest conventional bump in plain messages.
fn detect_conventional_bump(messages: &[String]) -> Option<BumpKind> {
    strongest_conventional(&untracked(messages)).map(|(kind, _)| kind)
}

// Push resolution tests

/// Build a `TagOpts` carrying only the two push toggles under test;
/// everything else is left at its inert default.
fn push_opts(push: bool, no_push: bool) -> TagOpts {
    TagOpts {
        dry_run: false,
        custom_tag: None,
        version_override: None,
        default_bump: None,
        crate_name: None,
        push,
        no_push,
        push_tags_only: false,
        sign: false,
        no_sign: false,
        push_remote: None,
        push_dry_run: false,
        changelog: false,
        config_override: None,
        verbose: false,
        debug: false,
        quiet: false,
        strict: false,
    }
}

#[test]
fn resolve_effective_push_matrix() {
    // (push, no_push, config_push) -> expected. Every dispatch shape shares
    // this one resolution: fully local unless a push is explicitly asked for.
    let cases: &[(bool, bool, Option<bool>, bool)] = &[
        // --no-push wins over everything.
        (false, true, Some(true), false),
        (true, true, Some(true), false), // (clap forbids push+no_push, but the resolver must still be safe)
        (false, true, None, false),
        // --push forces a branch push.
        (true, false, None, true),
        // config push=true forces a branch push.
        (false, false, Some(true), true),
        // config push=false is inert; the local default stands.
        (false, false, Some(false), false),
        // No signal: fully local.
        (false, false, None, false),
    ];
    for &(push, no_push, config_push, expected) in cases {
        let opts = push_opts(push, no_push);
        assert_eq!(
            resolve_effective_push(&opts, config_push),
            expected,
            "push={push} no_push={no_push} config_push={config_push:?}"
        );
    }
}

#[test]
fn resolve_effective_sign_matrix() {
    // (sign, no_sign, config_sign) -> expected. Signing is opt-in and
    // workspace-global: --no-sign always wins, then --sign or
    // tag.sign=true selects a signed tag; otherwise the tag is unsigned.
    let cases: &[(bool, bool, Option<bool>, bool)] = &[
        // --no-sign wins over everything.
        (true, true, Some(true), false),
        (false, true, Some(true), false),
        (false, true, None, false),
        // --sign forces a signed tag.
        (true, false, None, true),
        // config sign=true forces a signed tag.
        (false, false, Some(true), true),
        // config sign=false is inert; the unsigned default stands.
        (false, false, Some(false), false),
        // No signal: unsigned.
        (false, false, None, false),
    ];
    for &(sign, no_sign, config_sign, expected) in cases {
        let mut opts = push_opts(false, false);
        opts.sign = sign;
        opts.no_sign = no_sign;
        assert_eq!(
            resolve_effective_sign(&opts, config_sign),
            expected,
            "sign={sign} no_sign={no_sign} config_sign={config_sign:?}"
        );
    }
}

// Bump detection tests

#[test]
fn test_detect_bump_major_takes_precedence() {
    let messages = vec![
        "fix: something #patch".to_string(),
        "feat: big change #major".to_string(),
        "feat: small change #minor".to_string(),
    ];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "minor");
    assert_eq!(result, BumpKind::Major);
}

#[test]
fn test_detect_bump_minor_over_patch() {
    let messages = vec![
        "fix: something #patch".to_string(),
        "feat: new feature #minor".to_string(),
    ];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "patch");
    assert_eq!(result, BumpKind::Minor);
}

#[test]
fn test_detect_bump_patch_only() {
    let messages = vec!["fix: a bug #patch".to_string()];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "minor");
    assert_eq!(result, BumpKind::Patch);
}

#[test]
fn test_detect_bump_none_token_loses_to_explicit_major() {
    // `#none` is a veto over the default_bump fallback, NOT over explicit
    // release signals. If any commit in the range explicitly asks for a
    // bump, that wins regardless of a sibling `#none`.
    let messages = vec![
        "chore: update deps #none".to_string(),
        "feat: something #major".to_string(),
    ];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "minor");
    assert_eq!(result, BumpKind::Major);
}

#[test]
fn test_detect_bump_none_suppresses_default_fallback() {
    // No explicit token, no conventional marker, but `#none` present →
    // range is intentionally non-release-worthy. Skip regardless of
    // default_bump.
    let messages = vec!["chore: prep #none".to_string()];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "minor");
    assert_eq!(result, BumpKind::None);
}

#[test]
fn test_detect_bump_none_vetoes_a_conventional_fix() {
    // `#none` is the operator's way to push a fix without releasing it; the
    // inferred patch from `fix:` is held until a later range without it.
    let messages = vec![
        "fix: deref bug".to_string(),
        "ci: tighten workflow #none".to_string(),
    ];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "none");
    assert_eq!(result, BumpKind::None);
    let messages = vec!["feat!: break #none".to_string()];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "patch");
    assert_eq!(result, BumpKind::None);
}

#[test]
fn test_detect_bump_default_when_no_tokens() {
    // Messages carry no explicit token and no release-worthy conventional
    // marker (docs: doesn't bump), so the default_bump fallback takes effect.
    let messages = vec![
        "unstructured message".to_string(),
        "docs: update readme".to_string(),
    ];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "minor");
    assert_eq!(result, BumpKind::Minor);
}

#[test]
fn test_detect_bump_default_patch() {
    let messages = vec!["chore: deps bump".to_string()];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "patch");
    assert_eq!(result, BumpKind::Patch);
}

#[test]
fn test_detect_bump_default_major() {
    let messages = vec!["chore: deps bump".to_string()];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "major");
    assert_eq!(result, BumpKind::Major);
}

#[test]
fn test_detect_bump_default_none() {
    let messages = vec!["chore: deps bump".to_string()];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "none");
    assert_eq!(result, BumpKind::None);
}

// Conventional-commit layer tests

#[test]
fn test_conventional_fix_triggers_patch() {
    let messages = vec!["fix: null deref in parser".to_string()];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "none");
    assert_eq!(result, BumpKind::Patch);
}

#[test]
fn test_conventional_feat_triggers_minor() {
    let messages = vec!["feat(api): add pagination".to_string()];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "none");
    assert_eq!(result, BumpKind::Minor);
}

#[test]
fn test_conventional_perf_triggers_patch() {
    let messages = vec!["perf: skip redundant clone".to_string()];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "none");
    assert_eq!(result, BumpKind::Patch);
}

#[test]
fn test_conventional_breaking_change_footer_triggers_major() {
    let messages =
        vec!["feat: rename flags\n\nBREAKING CHANGE: --dry replaced with --dry-run".to_string()];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "none");
    assert_eq!(result, BumpKind::Major);
}

#[test]
fn test_conventional_breaking_shorthand_triggers_major() {
    let messages = vec!["feat!: rewrite config layer".to_string()];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "none");
    assert_eq!(result, BumpKind::Major);
}

#[test]
fn test_conventional_scoped_breaking_shorthand_triggers_major() {
    let messages = vec!["fix(config)!: rename layer field".to_string()];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "none");
    assert_eq!(result, BumpKind::Major);
}

#[test]
fn test_conventional_chore_only_range_noops_with_none_default() {
    // This is the cfgd dogfood scenario: a stable lib crate gets a test/chore
    // touch but no release-worthy commit. default_bump=none means autotag
    // should NOT create a new tag — matches the intent.
    let messages = vec![
        "chore: bump dep".to_string(),
        "test: new harness".to_string(),
        "refactor: cleaner helper".to_string(),
    ];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "none");
    assert_eq!(result, BumpKind::None);
}

#[test]
fn test_conventional_ignored_when_explicit_token_present() {
    // `#major` wins over `feat:` — explicit intent overrides the
    // conventional-commit layer.
    let messages = vec!["feat: add thing #major\n\nbody".to_string()];
    let result = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "none");
    assert_eq!(result, BumpKind::Major);
}

#[test]
fn test_detect_bump_empty_messages_uses_default() {
    let result = detect_bump_from_tokens(&[], "#major", "#minor", "#patch", "#none", "patch");
    assert_eq!(result, BumpKind::Patch);
}

#[test]
fn test_detect_bump_custom_tokens() {
    let messages = vec!["BREAKING CHANGE: rewrite".to_string()];
    let result = detect_bump_from_tokens(
        &messages,
        "BREAKING CHANGE",
        "feat:",
        "fix:",
        "skip:",
        "patch",
    );
    assert_eq!(result, BumpKind::Major);
}

// Apply bump tests

#[test]
fn test_apply_bump_major() {
    assert_eq!(apply_bump(1, 2, 3, &BumpKind::Major), (2, 0, 0));
}

#[test]
fn test_apply_bump_minor() {
    assert_eq!(apply_bump(1, 2, 3, &BumpKind::Minor), (1, 3, 0));
}

#[test]
fn test_apply_bump_patch() {
    assert_eq!(apply_bump(1, 2, 3, &BumpKind::Patch), (1, 2, 4));
}

#[test]
fn test_apply_bump_none() {
    assert_eq!(apply_bump(1, 2, 3, &BumpKind::None), (1, 2, 3));
}

#[test]
fn test_apply_bump_from_zero() {
    assert_eq!(apply_bump(0, 0, 0, &BumpKind::Patch), (0, 0, 1));
    assert_eq!(apply_bump(0, 0, 0, &BumpKind::Minor), (0, 1, 0));
    assert_eq!(apply_bump(0, 0, 0, &BumpKind::Major), (1, 0, 0));
}

// pre-major demotion tests

/// `demote_pre_major` only touches an inferred Major/Minor while the
/// governing major is `0`, and the two axes never cascade.
#[test]
fn demote_pre_major_axes() {
    // major == 0: each flag governs its own axis.
    assert_eq!(
        demote_pre_major(BumpKind::Major, 0, true, false),
        BumpKind::Minor
    );
    assert_eq!(
        demote_pre_major(BumpKind::Major, 0, false, false),
        BumpKind::Major
    );
    assert_eq!(
        demote_pre_major(BumpKind::Minor, 0, false, true),
        BumpKind::Patch
    );
    assert_eq!(
        demote_pre_major(BumpKind::Minor, 0, false, false),
        BumpKind::Minor
    );
    // Both flags on: breaking → minor (NOT cascaded to patch), feat → patch.
    assert_eq!(
        demote_pre_major(BumpKind::Major, 0, true, true),
        BumpKind::Minor
    );
    assert_eq!(
        demote_pre_major(BumpKind::Minor, 0, true, true),
        BumpKind::Patch
    );
    // Patch / None are never demoted.
    assert_eq!(
        demote_pre_major(BumpKind::Patch, 0, true, true),
        BumpKind::Patch
    );
    assert_eq!(
        demote_pre_major(BumpKind::None, 0, true, true),
        BumpKind::None
    );
}

/// Once a real tag reaches `1.x`, both toggles are inert.
#[test]
fn demote_pre_major_inert_at_one() {
    assert_eq!(
        demote_pre_major(BumpKind::Major, 1, true, true),
        BumpKind::Major
    );
    assert_eq!(
        demote_pre_major(BumpKind::Minor, 1, true, true),
        BumpKind::Minor
    );
    assert_eq!(
        demote_pre_major(BumpKind::Major, 2, true, false),
        BumpKind::Major
    );
}

fn cfg_with_pre_major(minor_pre_major: bool, patch_for_minor: bool) -> ResolvedConfig {
    let tag_cfg = TagConfig {
        bump_minor_pre_major: Some(minor_pre_major),
        bump_patch_for_minor_pre_major: Some(patch_for_minor),
        ..Default::default()
    };
    ResolvedConfig::from_config(
        &Config {
            tag: Some(tag_cfg),
            ..Default::default()
        },
        &push_opts(false, false),
    )
}

#[test]
fn has_explicit_bump_token_whole_word_only() {
    let cfg = cfg_with_pre_major(true, false);
    assert!(has_explicit_bump_token(
        &["chore: x #minor".to_string()],
        &cfg
    ));
    assert!(has_explicit_bump_token(
        &["release #major".to_string()],
        &cfg
    ));
    // Conventional-only ranges carry no token.
    assert!(!has_explicit_bump_token(
        &["feat!: break".to_string()],
        &cfg
    ));
    // A token embedded in a larger word is not a token.
    assert!(!has_explicit_bump_token(
        &["fix #minorbug".to_string()],
        &cfg
    ));
}

/// End-to-end precedence: an explicit token always wins; an inferred
/// breaking change demotes only while pre-1.0 and only when the flag is on.
#[test]
fn detect_bump_demoted_precedence() {
    // feat! with bump_minor_pre_major on, base 0.x → Minor.
    assert_eq!(
        detect_bump_demoted(
            &["feat!: break".to_string()],
            &cfg_with_pre_major(true, false),
            Some("v0.5.0")
        ),
        BumpKind::Minor
    );
    // Same input, flag off → Major (consensus default).
    assert_eq!(
        detect_bump_demoted(
            &["feat!: break".to_string()],
            &cfg_with_pre_major(false, false),
            Some("v0.5.0")
        ),
        BumpKind::Major
    );
    // Explicit #major token wins over demotion even with the flag on.
    assert_eq!(
        detect_bump_demoted(
            &["feat!: break".to_string(), "stabilize #major".to_string()],
            &cfg_with_pre_major(true, false),
            Some("v0.5.0"),
        ),
        BumpKind::Major
    );
    // Inert once the base tag is 1.x.
    assert_eq!(
        detect_bump_demoted(
            &["feat!: break".to_string()],
            &cfg_with_pre_major(true, false),
            Some("v1.2.0")
        ),
        BumpKind::Major
    );
    // No prior tag is treated as pre-major (base major 0).
    assert_eq!(
        detect_bump_demoted(
            &["feat!: break".to_string()],
            &cfg_with_pre_major(true, false),
            None
        ),
        BumpKind::Minor
    );
    // bump_patch_for_minor_pre_major: a plain feat demotes to patch pre-1.0.
    assert_eq!(
        detect_bump_demoted(
            &["feat: thing".to_string()],
            &cfg_with_pre_major(false, true),
            Some("v0.5.0")
        ),
        BumpKind::Patch
    );
}

/// A `#none` token vetoes the conventional marker beside it, and the `None`
/// it yields passes through pre-major demotion untouched.
#[test]
fn detect_bump_demoted_none_token_vetoes_the_inferred_bump() {
    assert_eq!(
        detect_bump_demoted(
            &["feat!: break #none".to_string()],
            &cfg_with_pre_major(true, false),
            Some("v0.5.0")
        ),
        BumpKind::None
    );
    // A standalone #none (no conventional marker) skips the bump too.
    assert_eq!(
        detect_bump_demoted(
            &["chore: housekeeping #none".to_string()],
            &cfg_with_pre_major(true, false),
            Some("v0.5.0")
        ),
        BumpKind::None
    );
}

/// `has_explicit_bump_token` resolves the SAME configurable tokens as
/// `detect_bump_from_tokens`, so a custom major token still wins over
/// demotion under non-default token config.
#[test]
fn detect_bump_demoted_honors_custom_tokens() {
    let tag_cfg = TagConfig {
        major_string_token: Some("#breaking".to_string()),
        bump_minor_pre_major: Some(true),
        ..Default::default()
    };
    let cfg = ResolvedConfig::from_config(
        &Config {
            tag: Some(tag_cfg),
            ..Default::default()
        },
        &push_opts(false, false),
    );
    // Custom #breaking token drives Major and is not demoted.
    assert_eq!(
        detect_bump_demoted(&["rework #breaking".to_string()], &cfg, Some("v0.5.0")),
        BumpKind::Major
    );
    // A conventional feat!: (no custom token) still demotes.
    assert_eq!(
        detect_bump_demoted(&["feat!: rework".to_string()], &cfg, Some("v0.5.0")),
        BumpKind::Minor
    );
}

// branch_matches tests

#[test]
fn test_branch_matches_exact() {
    assert!(branch_matches("main", &["main".to_string()]));
    assert!(branch_matches("master", &["master".to_string()]));
}

#[test]
fn test_branch_matches_regex() {
    assert!(branch_matches("release/1.0", &["release/.*".to_string()]));
}

#[test]
fn test_branch_no_match() {
    assert!(!branch_matches(
        "feature/foo",
        &["main".to_string(), "master".to_string()]
    ));
}

#[test]
fn test_branch_matches_empty_patterns() {
    assert!(!branch_matches("main", &[]));
}

// Prerelease suffix tests

#[test]
fn test_prerelease_suffix_application() {
    // Simulate the prerelease logic
    let version = "1.2.0";
    let suffix = "beta";
    let result = format!("{}-{}", version, suffix);
    assert_eq!(result, "1.2.0-beta");
}

#[test]
fn test_prerelease_suffix_custom() {
    let version = "2.0.0";
    let suffix = "rc.1";
    let result = format!("{}-{}", version, suffix);
    assert_eq!(result, "2.0.0-rc.1");
}

// Custom tag override tests

#[test]
fn test_custom_tag_with_prefix() {
    // If custom tag already has prefix, don't duplicate
    let custom = "v5.0.0";
    let prefix = "v";
    let tag = if custom.starts_with(prefix) {
        custom.to_string()
    } else {
        format!("{}{}", prefix, custom)
    };
    assert_eq!(tag, "v5.0.0");
}

#[test]
fn test_custom_tag_without_prefix() {
    let custom = "5.0.0";
    let prefix = "v";
    let tag = if custom.starts_with(prefix) {
        custom.to_string()
    } else {
        format!("{}{}", prefix, custom)
    };
    assert_eq!(tag, "v5.0.0");
}

// Config resolution tests

#[test]
fn test_resolved_config_defaults() {
    let cfg = TagConfig::default();
    let opts = TagOpts {
        dry_run: false,
        custom_tag: None,
        version_override: None,
        default_bump: None,
        crate_name: None,
        push: false,
        no_push: false,
        push_tags_only: false,
        sign: false,
        no_sign: false,
        push_remote: None,
        push_dry_run: false,
        changelog: false,
        config_override: None,
        verbose: false,
        debug: false,
        quiet: false,
        strict: false,
    };
    let resolved = ResolvedConfig::from_config(
        &Config {
            tag: Some(cfg),
            ..Default::default()
        },
        &opts,
    );
    assert_eq!(resolved.default_bump, "none");
    assert_eq!(resolved.tag_prefix, "v");
    assert_eq!(resolved.tag_context, "repo");
    assert_eq!(resolved.branch_history, "compare");
    assert_eq!(resolved.initial_version, "0.0.0");
    assert!(!resolved.prerelease);
    assert_eq!(resolved.prerelease_suffix, "beta");
    assert!(!resolved.force_without_changes);
    assert!(!resolved.force_without_changes_pre);
    assert_eq!(resolved.major_string_token, "#major");
    assert_eq!(resolved.minor_string_token, "#minor");
    assert_eq!(resolved.patch_string_token, "#patch");
    assert_eq!(resolved.none_string_token, "#none");
}

#[test]
fn test_resolved_config_cli_overrides() {
    let cfg = TagConfig {
        default_bump: Some("minor".to_string()),
        ..Default::default()
    };
    let opts = TagOpts {
        dry_run: false,
        custom_tag: Some("v9.9.9".to_string()),
        version_override: None,
        default_bump: Some("major".to_string()),
        crate_name: None,
        push: false,
        no_push: false,
        push_tags_only: false,
        sign: false,
        no_sign: false,
        push_remote: None,
        push_dry_run: false,
        changelog: false,
        config_override: None,
        verbose: false,
        debug: false,
        quiet: false,
        strict: false,
    };
    let resolved = ResolvedConfig::from_config(
        &Config {
            tag: Some(cfg),
            ..Default::default()
        },
        &opts,
    );
    assert_eq!(resolved.default_bump, "major");
    assert_eq!(resolved.custom_tag, Some("v9.9.9".to_string()));
}

#[test]
fn test_resolved_config_full_config() {
    let cfg = TagConfig {
        default_bump: Some("patch".to_string()),
        bump_minor_pre_major: None,
        bump_patch_for_minor_pre_major: None,
        tag_prefix: Some("release-v".to_string()),
        release_branches: Some(vec!["main".to_string(), "release/.*".to_string()]),
        custom_tag: None,
        tag_context: Some("branch".to_string()),
        branch_history: Some("last".to_string()),
        initial_version: Some("1.0.0".to_string()),
        prerelease: Some(true),
        prerelease_suffix: Some("alpha".to_string()),
        force_without_changes: Some(true),
        force_without_changes_pre: Some(true),
        major_string_token: Some("BREAKING".to_string()),
        minor_string_token: Some("feat:".to_string()),
        patch_string_token: Some("fix:".to_string()),
        none_string_token: Some("skip".to_string()),
        git_api_tagging: Some(false),
        sign: None,
        push: None,
        skip_ci_on_bump: None,
        verbose: Some(false),
        tag_pre_hooks: None,
        tag_post_hooks: None,
    };
    let opts = TagOpts {
        dry_run: false,
        custom_tag: None,
        version_override: None,
        default_bump: None,
        crate_name: None,
        push: false,
        no_push: false,
        push_tags_only: false,
        sign: false,
        no_sign: false,
        push_remote: None,
        push_dry_run: false,
        changelog: false,
        config_override: None,
        verbose: false,
        debug: false,
        quiet: false,
        strict: false,
    };
    let resolved = ResolvedConfig::from_config(
        &Config {
            tag: Some(cfg),
            ..Default::default()
        },
        &opts,
    );
    assert_eq!(resolved.default_bump, "patch");
    assert_eq!(resolved.tag_prefix, "release-v");
    assert_eq!(resolved.release_branches.len(), 2);
    assert_eq!(resolved.tag_context, "branch");
    assert_eq!(resolved.branch_history, "last");
    assert_eq!(resolved.initial_version, "1.0.0");
    assert!(resolved.prerelease);
    assert_eq!(resolved.prerelease_suffix, "alpha");
    assert!(resolved.force_without_changes);
    assert!(resolved.force_without_changes_pre);
    assert_eq!(resolved.major_string_token, "BREAKING");
    assert_eq!(resolved.minor_string_token, "feat:");
    assert_eq!(resolved.patch_string_token, "fix:");
    assert_eq!(resolved.none_string_token, "skip");
}

// Config parsing from YAML tests

#[test]
fn test_tag_config_from_yaml_full() {
    let yaml = r##"
default_bump: patch
tag_prefix: "v"
release_branches:
  - main
  - "release/.*"
tag_context: branch
branch_history: last
initial_version: "1.0.0"
prerelease: true
prerelease_suffix: rc
force_without_changes: true
force_without_changes_pre: false
major_string_token: "#major"
minor_string_token: "#minor"
patch_string_token: "#patch"
none_string_token: "#none"
git_api_tagging: true
verbose: false
"##;
    let cfg: TagConfig = serde_yaml_ng::from_str(yaml).unwrap();
    assert_eq!(cfg.default_bump, Some("patch".to_string()));
    assert_eq!(cfg.tag_prefix, Some("v".to_string()));
    assert_eq!(
        cfg.release_branches,
        Some(vec!["main".to_string(), "release/.*".to_string()])
    );
    assert_eq!(cfg.tag_context, Some("branch".to_string()));
    assert_eq!(cfg.branch_history, Some("last".to_string()));
    assert_eq!(cfg.initial_version, Some("1.0.0".to_string()));
    assert_eq!(cfg.prerelease, Some(true));
    assert_eq!(cfg.prerelease_suffix, Some("rc".to_string()));
    assert_eq!(cfg.force_without_changes, Some(true));
    assert_eq!(cfg.force_without_changes_pre, Some(false));
    assert_eq!(cfg.git_api_tagging, Some(true));
    assert_eq!(cfg.verbose, Some(false));
}

#[test]
fn test_tag_config_from_yaml_minimal() {
    let yaml = "{}";
    let cfg: TagConfig = serde_yaml_ng::from_str(yaml).unwrap();
    assert_eq!(cfg.default_bump, None);
    assert_eq!(cfg.tag_prefix, None);
    assert_eq!(cfg.release_branches, None);
}

#[test]
fn test_tag_config_from_yaml_defaults() {
    let yaml = "default_bump: major";
    let cfg: TagConfig = serde_yaml_ng::from_str(yaml).unwrap();
    assert_eq!(cfg.default_bump, Some("major".to_string()));
    assert_eq!(cfg.tag_prefix, None); // not set, will use default when resolved
}

#[test]
fn test_top_level_config_with_tag_section() {
    let yaml = r#"
project_name: myproject
crates:
  - name: myproject
    path: "."
    tag_template: "v{{ .Version }}"
tag:
  default_bump: patch
  tag_prefix: "v"
  branch_history: last
"#;
    let config: anodizer_core::config::Config = serde_yaml_ng::from_str(yaml).unwrap();
    let tag = config.tag.unwrap();
    assert_eq!(tag.default_bump, Some("patch".to_string()));
    assert_eq!(tag.branch_history, Some("last".to_string()));
}

#[test]
fn test_tag_pre_post_hooks_yaml_roundtrip() {
    // Both simple-string and structured hook forms must parse; the
    // structured form carries `cmd` / `dir` / `env` so an update-lockfile
    // hook can run inside a workspace subdirectory with its own env.
    let yaml = r#"
tag_pre_hooks:
  - "cargo update --workspace"
  - cmd: "scripts/pre-tag.sh {{ .Tag }}"
    dir: "."
tag_post_hooks:
  - "git push --follow-tags"
"#;
    let cfg: TagConfig = serde_yaml_ng::from_str(yaml).unwrap();
    let pre = cfg.tag_pre_hooks.as_ref().unwrap();
    assert_eq!(pre.len(), 2);
    assert!(matches!(
        pre[0],
        anodizer_core::config::HookEntry::Simple(ref s) if s == "cargo update --workspace"
    ));
    let post = cfg.tag_post_hooks.as_ref().unwrap();
    assert_eq!(post.len(), 1);
    assert!(matches!(
        post[0],
        anodizer_core::config::HookEntry::Simple(ref s) if s == "git push --follow-tags"
    ));
}

#[test]
fn test_tag_hooks_default_none() {
    // Absent in YAML means Option::None — the `create_tag` closure treats
    // this as "no hooks" and skips invocation.
    let cfg: TagConfig = serde_yaml_ng::from_str("default_bump: minor").unwrap();
    assert!(cfg.tag_pre_hooks.is_none());
    assert!(cfg.tag_post_hooks.is_none());
}

// Integration-style bump logic tests

#[test]
fn test_full_bump_flow_major() {
    let messages = vec!["feat: breaking change #major".to_string()];
    let bump = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "patch");
    assert_eq!(bump, BumpKind::Major);
    let (maj, min, pat) = apply_bump(1, 5, 3, &bump);
    assert_eq!((maj, min, pat), (2, 0, 0));
    let new_tag = format!("v{}.{}.{}", maj, min, pat);
    assert_eq!(new_tag, "v2.0.0");
}

#[test]
fn test_full_bump_flow_minor_default() {
    let messages = vec!["docs: update readme".to_string()];
    let bump = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "minor");
    assert_eq!(bump, BumpKind::Minor);
    let (maj, min, pat) = apply_bump(1, 2, 3, &bump);
    assert_eq!((maj, min, pat), (1, 3, 0));
}

#[test]
fn test_full_bump_flow_prerelease() {
    let messages = vec!["feat: new thing #minor".to_string()];
    let bump = detect_bump_from_tokens(&messages, "#major", "#minor", "#patch", "#none", "patch");
    assert_eq!(bump, BumpKind::Minor);
    let (maj, min, pat) = apply_bump(1, 2, 3, &bump);
    let version = format!("{}.{}.{}-beta", maj, min, pat);
    assert_eq!(version, "1.3.0-beta");
}

// detect_repo_shape unit tests

fn crate_cfg(name: &str, path: &str, template: &str) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: path.to_string(),
        tag_template: Some(template.to_string()),
        ..Default::default()
    }
}

/// A workspace root with no `Cargo.toml`, so `load_workspace` returns `Err`
/// and the Cargo lockstep signal stays absent. Setting the root explicitly
/// (instead of `detect_repo_shape` reading the runner's cwd) keeps each
/// shape assertion hermetic — run from the anodizer workspace root it would
/// otherwise flip to `Lockstep` off the real `[workspace.package].version`.
fn empty_root() -> tempfile::TempDir {
    tempfile::tempdir().expect("create temp workspace root")
}

#[test]
fn detect_repo_shape_no_config_no_workspace_returns_single() {
    // Bare repo: no anodizer config, no Cargo workspace info → Single.
    let root = empty_root();
    let shape = detect_repo_shape(root.path(), None, None);
    assert!(matches!(shape, RepoShape::Single));
}

#[test]
fn detect_repo_shape_single_crate_config_returns_single() {
    let config = anodizer_core::config::Config {
        project_name: "app".to_string(),
        crates: vec![crate_cfg("app", ".", "v{{ .Version }}")],
        ..Default::default()
    };
    let root = empty_root();
    let shape = detect_repo_shape(root.path(), Some(&config), None);
    assert!(matches!(shape, RepoShape::Single));
}

#[test]
fn detect_repo_shape_per_crate_templates_beside_a_workspace_version_tag_separately() {
    // The version source decides the shape: crates with a version of their
    // own beside a `[workspace.package].version` tag on their own tracks,
    // since the lockstep bump would rewrite each literal member; crates that
    // all inherit the shared version release in lockstep whatever their
    // templates.
    let ws = WorkspaceInfo {
        root: std::path::PathBuf::new(),
        workspace_package_version: Some("0.1.0".to_string()),
        members: vec![],
    };
    let config = |a: &str, b: &str| anodizer_core::config::Config {
        project_name: "ws".to_string(),
        crates: vec![crate_cfg("a", "crates/a", a), crate_cfg("b", "crates/b", b)],
        ..Default::default()
    };
    let with_manifests = |version: &str| {
        let root = empty_root();
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n[workspace.package]\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        for name in ["a", "b"] {
            let dir = root.path().join("crates").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\n{version}\n"),
            )
            .unwrap();
        }
        root
    };
    let distinct = config("a-v{{ .Version }}", "b-v{{ .Version }}");
    let literal = with_manifests("version = \"0.3.0\"");
    match detect_repo_shape(literal.path(), Some(&distinct), Some(&ws)) {
        RepoShape::PerCrate(groups) => assert_eq!(groups.len(), 2),
        _ => panic!(
            "crates with versions of their own beside a workspace version must tag separately"
        ),
    }
    let inheriting = with_manifests("version.workspace = true");
    assert!(matches!(
        detect_repo_shape(inheriting.path(), Some(&distinct), Some(&ws)),
        RepoShape::Lockstep
    ));
    let shared = config("v{{ .Version }}", "v{{ .Version }}");
    assert!(matches!(
        detect_repo_shape(inheriting.path(), Some(&shared), Some(&ws)),
        RepoShape::Lockstep
    ));
}

#[test]
fn shared_root_aggregate_name_lockstep_is_project_name() {
    let config = anodizer_core::config::Config {
        project_name: "ws".to_string(),
        crates: vec![
            crate_cfg("a", "crates/a", "v{{ .Version }}"),
            crate_cfg("b", "crates/b", "v{{ .Version }}"),
        ],
        ..Default::default()
    };
    let ws = WorkspaceInfo {
        root: std::path::PathBuf::new(),
        workspace_package_version: Some("0.1.0".to_string()),
        members: vec![],
    };
    let root = empty_root();
    assert_eq!(
        shared_root_aggregate_name(root.path(), &config, Some(&ws)),
        Some("ws")
    );
}

#[test]
fn shared_root_aggregate_name_flat_aggregate_is_project_name() {
    // Same explicit prefix on every flat crate → FlatAggregate → the
    // project name selects the shared unit.
    let config = anodizer_core::config::Config {
        project_name: "agg".to_string(),
        crates: vec![
            crate_cfg("a", "crates/a", "v{{ .Version }}"),
            crate_cfg("b", "crates/b", "v{{ .Version }}"),
        ],
        ..Default::default()
    };
    let root = empty_root();
    assert_eq!(
        shared_root_aggregate_name(root.path(), &config, None),
        Some("agg")
    );
}

#[test]
fn shared_root_aggregate_name_empty_universe_single_is_project_name() {
    // Config-less repos (Cargo.toml fallback) have no crate universe at
    // all; the project name is the only spelling that can select the
    // repo-level unit.
    let config = anodizer_core::config::Config {
        project_name: "solo".to_string(),
        ..Default::default()
    };
    let root = empty_root();
    assert_eq!(
        shared_root_aggregate_name(root.path(), &config, None),
        Some("solo")
    );
}

#[test]
fn shared_root_aggregate_name_none_on_per_crate_and_named_single() {
    // Per-crate: every selectable name is a universe crate — the project
    // name selects nothing.
    let per_crate = anodizer_core::config::Config {
        project_name: "ws".to_string(),
        crates: vec![
            crate_cfg("a", "crates/a", "a-v{{ .Version }}"),
            crate_cfg("b", "crates/b", "b-v{{ .Version }}"),
        ],
        ..Default::default()
    };
    let root = empty_root();
    assert_eq!(
        shared_root_aggregate_name(root.path(), &per_crate, None),
        None
    );
    // Single WITH a configured crate: that crate's own name is the
    // selectable spelling, so the project name stays invalid.
    let single = anodizer_core::config::Config {
        project_name: "proj".to_string(),
        crates: vec![crate_cfg("app", ".", "v{{ .Version }}")],
        ..Default::default()
    };
    assert_eq!(shared_root_aggregate_name(root.path(), &single, None), None);
}

#[test]
fn detect_repo_shape_mixed_config_keeps_top_level_crates_as_tracks() {
    // Top-level `crates:` alongside `workspaces:`: the workspace group
    // stays intact and each top-level crate not in any group becomes
    // its own singleton track — never silently dropped from tag
    // dispatch. A top-level duplicate of a group member stays with its
    // group (no double dispatch).
    let config = anodizer_core::config::Config {
        project_name: "ws".to_string(),
        crates: vec![
            crate_cfg("root", ".", "root-v{{ .Version }}"),
            crate_cfg("member", "crates/member", "member-v{{ .Version }}"),
        ],
        workspaces: Some(vec![anodizer_core::config::WorkspaceConfig {
            name: "grp".to_string(),
            crates: vec![
                crate_cfg("member", "crates/member", "member-v{{ .Version }}"),
                crate_cfg("sibling", "crates/sibling", "sibling-v{{ .Version }}"),
            ],
            ..Default::default()
        }]),
        ..Default::default()
    };
    let root = empty_root();
    let shape = detect_repo_shape(root.path(), Some(&config), None);
    match shape {
        RepoShape::PerCrate(groups) => {
            let names: Vec<Vec<&str>> = groups
                .iter()
                .map(|g| g.iter().map(|c| c.name.as_str()).collect())
                .collect();
            assert_eq!(names, vec![vec!["member", "sibling"], vec!["root"]]);
        }
        other => panic!(
            "expected PerCrate, got {:?}",
            std::mem::discriminant(&other)
        ),
    }
}

#[test]
fn detect_repo_shape_flat_multi_crate_returns_per_crate() {
    let config = anodizer_core::config::Config {
        project_name: "ws".to_string(),
        crates: vec![
            crate_cfg("core", "crates/core", "core-v{{ .Version }}"),
            crate_cfg("cli", "crates/cli", "v{{ .Version }}"),
        ],
        ..Default::default()
    };
    let root = empty_root();
    let shape = detect_repo_shape(root.path(), Some(&config), None);
    match shape {
        RepoShape::PerCrate(groups) => {
            assert_eq!(groups.len(), 2);
            // Flat layout: each crate is its own singleton group.
            assert_eq!(groups[0][0].name, "core");
            assert_eq!(groups[1][0].name, "cli");
        }
        other => panic!(
            "expected PerCrate, got {:?}",
            std::mem::discriminant(&other)
        ),
    }
}

#[test]
fn detect_repo_shape_hybrid_workspaces_returns_per_crate_groups() {
    // workspaces: with two groups (one singleton, one lockstep pair) →
    // PerCrate, preserving group boundaries so each group bumps as a unit.
    let ws1 = anodizer_core::config::WorkspaceConfig {
        name: "group-a".to_string(),
        crates: vec![crate_cfg("core", "crates/core", "core-v{{ .Version }}")],
        ..Default::default()
    };
    let ws2 = anodizer_core::config::WorkspaceConfig {
        name: "group-b".to_string(),
        crates: vec![
            crate_cfg("bin-a", "crates/bin-a", "bin-a-v{{ .Version }}"),
            crate_cfg("bin-b", "crates/bin-b", "bin-b-v{{ .Version }}"),
        ],
        ..Default::default()
    };
    let config = anodizer_core::config::Config {
        project_name: "myproj".to_string(),
        workspaces: Some(vec![ws1, ws2]),
        ..Default::default()
    };
    let root = empty_root();
    let shape = detect_repo_shape(root.path(), Some(&config), None);
    match shape {
        RepoShape::PerCrate(groups) => {
            assert_eq!(groups.len(), 2);
            assert_eq!(groups[0].len(), 1);
            assert_eq!(groups[0][0].name, "core");
            assert_eq!(groups[1].len(), 2);
            assert_eq!(groups[1][0].name, "bin-a");
            assert_eq!(groups[1][1].name, "bin-b");
        }
        other => panic!(
            "expected PerCrate, got {:?}",
            std::mem::discriminant(&other)
        ),
    }
}

#[test]
fn detect_repo_shape_workspaces_block_wins_over_workspace_package_version() {
    let ws1 = anodizer_core::config::WorkspaceConfig {
        name: "group".to_string(),
        crates: vec![
            crate_cfg("a", "crates/a", "a-v{{ .Version }}"),
            crate_cfg("b", "crates/b", "b-v{{ .Version }}"),
        ],
        ..Default::default()
    };
    let config = anodizer_core::config::Config {
        project_name: "p".to_string(),
        workspaces: Some(vec![ws1]),
        ..Default::default()
    };
    let ws = WorkspaceInfo {
        root: std::path::PathBuf::new(),
        workspace_package_version: Some("0.2.0".to_string()),
        members: vec![],
    };
    let root = empty_root();
    let shape = detect_repo_shape(root.path(), Some(&config), Some(&ws));
    match shape {
        RepoShape::PerCrate(groups) => {
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0].len(), 2);
        }
        other => panic!(
            "expected PerCrate (workspaces: declaration wins over [workspace.package].version), got {:?}",
            std::mem::discriminant(&other)
        ),
    }
}

#[test]
fn detect_repo_shape_single_flat_crate_returns_single() {
    // A flat config with exactly one crate is NOT per-crate (no group
    // routing needed); it falls through to the single-crate path.
    let config = anodizer_core::config::Config {
        project_name: "solo".to_string(),
        crates: vec![crate_cfg("solo", ".", "v{{ .Version }}")],
        ..Default::default()
    };
    let root = empty_root();
    let shape = detect_repo_shape(root.path(), Some(&config), None);
    assert!(matches!(shape, RepoShape::Single));
}

/// A `WorkspaceInfo` with no `[workspace.package].version`, so the Cargo
/// signal does NOT force `Lockstep` — the prefix axis decides. Passed
/// explicitly so the result is hermetic regardless of the test's cwd.
fn ws_no_lockstep() -> WorkspaceInfo {
    WorkspaceInfo {
        root: std::path::PathBuf::new(),
        workspace_package_version: None,
        members: vec![],
    }
}

#[test]
fn detect_repo_shape_same_prefix_flat_crates_returns_flat_aggregate() {
    // ≥2 flat crates all on `v{{ Version }}` with no workspace version:
    // one shared tag prefix is one shared tag namespace, so they release in
    // lockstep — `v0.2.0` cannot be two crates' independent tag — but each
    // carries its own `[package].version`, so the shape is `FlatAggregate`
    // (bumped by N per-crate manifests), not genuine `Lockstep`.
    let config = anodizer_core::config::Config {
        project_name: "ws".to_string(),
        crates: vec![
            crate_cfg("core", "crates/core", "v{{ .Version }}"),
            crate_cfg("cli", "crates/cli", "v{{ .Version }}"),
        ],
        ..Default::default()
    };
    let root = empty_root();
    let shape = detect_repo_shape(root.path(), Some(&config), Some(&ws_no_lockstep()));
    match shape {
        RepoShape::FlatAggregate(crates) => {
            assert_eq!(crates.len(), 2, "carries the flat crate list");
            assert_eq!(crates[0].name, "core");
            assert_eq!(crates[1].name, "cli");
        }
        other => panic!(
            "same-prefix flat crates must classify as FlatAggregate, got {:?}",
            std::mem::discriminant(&other)
        ),
    }
}

#[test]
fn detect_repo_shape_distinct_prefix_flat_crates_returns_per_crate() {
    // Distinct prefixes (`core-v*` + `v*`) are independent tracks → PerCrate.
    let config = anodizer_core::config::Config {
        project_name: "ws".to_string(),
        crates: vec![
            crate_cfg("core", "crates/core", "core-v{{ .Version }}"),
            crate_cfg("cli", "crates/cli", "v{{ .Version }}"),
        ],
        ..Default::default()
    };
    let root = empty_root();
    let shape = detect_repo_shape(root.path(), Some(&config), Some(&ws_no_lockstep()));
    match shape {
        RepoShape::PerCrate(groups) => assert_eq!(groups.len(), 2),
        other => panic!(
            "expected PerCrate for distinct prefixes, got {:?}",
            std::mem::discriminant(&other)
        ),
    }
}

#[test]
fn detect_repo_shape_no_tag_template_flat_crates_returns_per_crate() {
    // No `tag_template` → no extractable shared prefix (each would fall back
    // to a per-crate `{crate}-v`), so the crates stay distinct → PerCrate.
    let config = anodizer_core::config::Config {
        project_name: "ws".to_string(),
        crates: vec![
            crate_cfg("core", "crates/core", ""),
            crate_cfg("cli", "crates/cli", ""),
        ],
        ..Default::default()
    };
    let root = empty_root();
    let shape = detect_repo_shape(root.path(), Some(&config), Some(&ws_no_lockstep()));
    match shape {
        RepoShape::PerCrate(groups) => assert_eq!(groups.len(), 2),
        other => panic!(
            "expected PerCrate when no tag_template yields a shared prefix, got {:?}",
            std::mem::discriminant(&other)
        ),
    }
}

#[test]
fn detect_repo_shape_explicit_workspaces_shared_prefix_still_per_crate() {
    // An explicit `workspaces:` block is operator intent and wins at step 1,
    // even when its crates coincidentally share one tag prefix — the
    // same-prefix → FlatAggregate collapse applies ONLY to inferred flat
    // `crates:`.
    let ws1 = anodizer_core::config::WorkspaceConfig {
        name: "group-a".to_string(),
        crates: vec![crate_cfg("a", "crates/a", "v{{ .Version }}")],
        ..Default::default()
    };
    let ws2 = anodizer_core::config::WorkspaceConfig {
        name: "group-b".to_string(),
        crates: vec![crate_cfg("b", "crates/b", "v{{ .Version }}")],
        ..Default::default()
    };
    let config = anodizer_core::config::Config {
        project_name: "p".to_string(),
        workspaces: Some(vec![ws1, ws2]),
        ..Default::default()
    };
    let root = empty_root();
    let shape = detect_repo_shape(root.path(), Some(&config), Some(&ws_no_lockstep()));
    match shape {
        RepoShape::PerCrate(groups) => assert_eq!(groups.len(), 2),
        other => panic!(
            "explicit workspaces: must stay PerCrate despite a shared prefix, got {:?}",
            std::mem::discriminant(&other)
        ),
    }
}

// flat-aggregate coherence guard tests

/// Write a two-crate flat workspace whose members share `v{{ Version }}` but
/// carry the supplied `[package].version` values, returning the root dir.
fn flat_aggregate_versions_fixture(
    core_ver: &str,
    cli_ver: &str,
) -> (tempfile::TempDir, anodizer_core::config::Config) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for (name, ver) in [("core", core_ver), ("cli", cli_ver)] {
        let dir = root.join(format!("crates/{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"{ver}\"\n"),
        )
        .unwrap();
    }
    let config = anodizer_core::config::Config {
        project_name: "agg".to_string(),
        crates: vec![
            crate_cfg("core", "crates/core", "v{{ .Version }}"),
            crate_cfg("cli", "crates/cli", "v{{ .Version }}"),
        ],
        ..Default::default()
    };
    (tmp, config)
}

#[test]
fn coherence_guard_passes_when_versions_agree() {
    let (tmp, config) = flat_aggregate_versions_fixture("0.2.0", "0.2.0");
    let res = guard_flat_aggregate_coherence(Some(&config), Some(&ws_no_lockstep()), tmp.path());
    assert!(res.is_ok(), "all-agree flat aggregate must pass: {res:?}");
}

#[test]
fn coherence_guard_rejects_divergent_versions() {
    let (tmp, config) = flat_aggregate_versions_fixture("0.5.0", "0.1.0");
    let err = guard_flat_aggregate_coherence(Some(&config), Some(&ws_no_lockstep()), tmp.path())
        .unwrap_err()
        .to_string();
    assert!(err.contains("core"), "names conflicting crate core: {err}");
    assert!(err.contains("cli"), "names conflicting crate cli: {err}");
    assert!(err.contains("0.5.0") && err.contains("0.1.0"), "{err}");
    assert!(err.contains("prefix 'v'"), "names the shared prefix: {err}");
    assert!(
        err.contains("[workspace.package].version"),
        "steers toward lockstep: {err}"
    );
    assert!(
        err.contains("distinct tag_template prefix"),
        "steers toward independent prefixes: {err}"
    );
}

/// Top-level `crates:` with independent `[package].version`s, no
/// `tag_template`, and an explicit `tag.tag_prefix`: the operator named one
/// repo-wide family, so the crates form one aggregate and must agree on a
/// version. The fold runs against a non-lockstep TempDir root.
fn independent_crates_with_repo_prefix_fixture(
    core_ver: &str,
    cli_ver: &str,
) -> (tempfile::TempDir, anodizer_core::config::Config) {
    let (tmp, mut config) = flat_aggregate_versions_fixture(core_ver, cli_ver);
    std::fs::write(
        tmp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/core\", \"crates/cli\"]\n",
    )
    .unwrap();
    for c in &mut config.crates {
        c.tag_template = None;
    }
    config.tag = Some(anodizer_core::config::TagConfig {
        tag_prefix: Some("v".to_string()),
        ..Default::default()
    });
    config.populate_derived_tag_templates(tmp.path());
    (tmp, config)
}

#[test]
fn independent_crates_with_a_repo_tag_prefix_bail_with_both_remedies() {
    let (tmp, config) = independent_crates_with_repo_prefix_fixture("0.5.0", "0.1.0");
    assert!(
        matches!(
            detect_repo_shape(tmp.path(), Some(&config), Some(&ws_no_lockstep())),
            RepoShape::FlatAggregate(ref crates) if crates.len() == 2
        ),
        "one derived family makes one aggregate"
    );
    let err = guard_flat_aggregate_coherence(Some(&config), Some(&ws_no_lockstep()), tmp.path())
        .unwrap_err()
        .to_string();
    assert!(err.contains("prefix 'v'"), "names the shared prefix: {err}");
    assert!(
        err.contains("distinct tag_template prefix"),
        "first way out — a template per crate: {err}"
    );
    assert!(
        err.contains("remove `tag.tag_prefix: \"v\"`"),
        "second way out — drop the repo prefix so `<name>-v` applies: {err}"
    );
}

#[test]
fn independent_crates_with_a_repo_tag_prefix_and_one_version_cut_one_tag() {
    let (tmp, config) = independent_crates_with_repo_prefix_fixture("0.2.0", "0.2.0");
    let shape = detect_repo_shape(tmp.path(), Some(&config), Some(&ws_no_lockstep()));
    let RepoShape::FlatAggregate(crates) = shape else {
        panic!(
            "one shared family must aggregate, got {:?}",
            std::mem::discriminant(&shape)
        );
    };
    assert_eq!(crates.len(), 2);
    assert_eq!(
        shared_tag_prefix(&crates).as_deref(),
        Some("v"),
        "the aggregate cuts one `v<version>` tag"
    );
    let res = guard_flat_aggregate_coherence(Some(&config), Some(&ws_no_lockstep()), tmp.path());
    assert!(res.is_ok(), "agreeing versions pass: {res:?}");
}

/// Mixed shape: top-level crates sharing one extractable prefix alongside
/// `workspaces:` join as ONE aggregate group — separate singleton groups
/// would cut divergent tags (v0.2.0 AND v0.1.1) into one `v*` namespace.
#[test]
fn detect_repo_shape_mixed_shared_prefix_leftovers_join_one_group() {
    let config = anodizer_core::config::Config {
        project_name: "mixed".to_string(),
        crates: vec![
            crate_cfg("alpha", "crates/alpha", "v{{ .Version }}"),
            crate_cfg("beta", "crates/beta", "v{{ .Version }}"),
        ],
        workspaces: Some(vec![anodizer_core::config::WorkspaceConfig {
            name: "grp".to_string(),
            crates: vec![crate_cfg("gamma", "tools/gamma", "gamma-v{{ .Version }}")],
            ..Default::default()
        }]),
        ..Default::default()
    };
    let root = empty_root();
    let shape = detect_repo_shape(root.path(), Some(&config), None);
    match shape {
        RepoShape::PerCrate(groups) => {
            let names: Vec<Vec<&str>> = groups
                .iter()
                .map(|g| g.iter().map(|c| c.name.as_str()).collect())
                .collect();
            assert_eq!(
                names,
                vec![vec!["gamma"], vec!["alpha", "beta"]],
                "shared-prefix leftovers must join as one aggregate group"
            );
        }
        other => panic!(
            "expected PerCrate, got {:?}",
            std::mem::discriminant(&other)
        ),
    }
}

/// Mixed shape: leftovers with DISTINCT prefixes stay independent
/// singleton groups — no shared namespace, no aggregation.
#[test]
fn detect_repo_shape_mixed_distinct_prefix_leftovers_stay_singletons() {
    let config = anodizer_core::config::Config {
        project_name: "mixed".to_string(),
        crates: vec![
            crate_cfg("alpha", "crates/alpha", "alpha-v{{ .Version }}"),
            crate_cfg("beta", "crates/beta", "beta-v{{ .Version }}"),
        ],
        workspaces: Some(vec![anodizer_core::config::WorkspaceConfig {
            name: "grp".to_string(),
            crates: vec![crate_cfg("gamma", "tools/gamma", "gamma-v{{ .Version }}")],
            ..Default::default()
        }]),
        ..Default::default()
    };
    let root = empty_root();
    let shape = detect_repo_shape(root.path(), Some(&config), None);
    match shape {
        RepoShape::PerCrate(groups) => {
            let names: Vec<Vec<&str>> = groups
                .iter()
                .map(|g| g.iter().map(|c| c.name.as_str()).collect())
                .collect();
            assert_eq!(names, vec![vec!["gamma"], vec!["alpha"], vec!["beta"]]);
        }
        other => panic!(
            "expected PerCrate, got {:?}",
            std::mem::discriminant(&other)
        ),
    }
}

/// The mixed shape's leftover aggregate gets the SAME coherence check as
/// a flat aggregate: divergent `[package].version` under one shared
/// prefix is an impossible config and must error before tagging.
#[test]
fn coherence_guard_rejects_divergent_mixed_leftovers() {
    let (tmp, mut config) = flat_aggregate_versions_fixture("0.5.0", "0.1.0");
    config.workspaces = Some(vec![anodizer_core::config::WorkspaceConfig {
        name: "grp".to_string(),
        crates: vec![crate_cfg("gamma", "tools/gamma", "gamma-v{{ .Version }}")],
        ..Default::default()
    }]);
    let err = guard_flat_aggregate_coherence(Some(&config), Some(&ws_no_lockstep()), tmp.path())
        .unwrap_err()
        .to_string();
    assert!(err.contains("core") && err.contains("cli"), "{err}");
    assert!(err.contains("0.5.0") && err.contains("0.1.0"), "{err}");
}

/// Agreeing mixed leftovers pass the guard.
#[test]
fn coherence_guard_passes_agreeing_mixed_leftovers() {
    let (tmp, mut config) = flat_aggregate_versions_fixture("0.2.0", "0.2.0");
    config.workspaces = Some(vec![anodizer_core::config::WorkspaceConfig {
        name: "grp".to_string(),
        crates: vec![crate_cfg("gamma", "tools/gamma", "gamma-v{{ .Version }}")],
        ..Default::default()
    }]);
    let res = guard_flat_aggregate_coherence(Some(&config), Some(&ws_no_lockstep()), tmp.path());
    assert!(res.is_ok(), "agreeing mixed leftovers must pass: {res:?}");
}

/// A missing member manifest is skipped, not errored: the guard fires only
/// on versions it can actually read.
#[test]
fn coherence_guard_skips_missing_manifests() {
    let tmp = tempfile::tempdir().unwrap();
    let config = anodizer_core::config::Config {
        project_name: "agg".to_string(),
        crates: vec![
            crate_cfg("core", "crates/core", "v{{ .Version }}"),
            crate_cfg("cli", "crates/cli", "v{{ .Version }}"),
        ],
        ..Default::default()
    };
    // No Cargo.toml on disk → every member skipped → no versions to compare.
    let res = guard_flat_aggregate_coherence(Some(&config), Some(&ws_no_lockstep()), tmp.path());
    assert!(res.is_ok(), "missing manifests must be skipped: {res:?}");
}

/// Non-flat-aggregate shapes (here a distinct-prefix `PerCrate`) are a no-op
/// even with divergent versions — one tag never spans both crates.
#[test]
fn coherence_guard_noop_for_non_flat_aggregate() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for (name, ver) in [("core", "0.5.0"), ("cli", "0.1.0")] {
        let dir = root.join(format!("crates/{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"{ver}\"\n"),
        )
        .unwrap();
    }
    let config = anodizer_core::config::Config {
        project_name: "p".to_string(),
        crates: vec![
            crate_cfg("core", "crates/core", "core-v{{ .Version }}"),
            crate_cfg("cli", "crates/cli", "cli-v{{ .Version }}"),
        ],
        ..Default::default()
    };
    let res = guard_flat_aggregate_coherence(Some(&config), Some(&ws_no_lockstep()), root);
    assert!(
        res.is_ok(),
        "distinct-prefix PerCrate is not guarded: {res:?}"
    );
}

/// A member whose manifest is PRESENT but carries no literal
/// `[package].version` (a virtual / workspace-inheriting manifest) must be
/// skipped, not compared as a `0.0.0` sentinel: it neither trips the guard
/// against a real sibling nor masks a real divergence.
#[test]
fn coherence_guard_skips_versionless_member() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // `core` carries a real version; `cli` declares no `[package].version`.
    std::fs::create_dir_all(root.join("crates/core")).unwrap();
    std::fs::write(
        root.join("crates/core/Cargo.toml"),
        "[package]\nname = \"core\"\nversion = \"0.2.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("crates/cli")).unwrap();
    std::fs::write(
        root.join("crates/cli/Cargo.toml"),
        "[package]\nname = \"cli\"\nversion.workspace = true\n",
    )
    .unwrap();
    let config = anodizer_core::config::Config {
        project_name: "agg".to_string(),
        crates: vec![
            crate_cfg("core", "crates/core", "v{{ .Version }}"),
            crate_cfg("cli", "crates/cli", "v{{ .Version }}"),
        ],
        ..Default::default()
    };
    let res = guard_flat_aggregate_coherence(Some(&config), Some(&ws_no_lockstep()), root);
    assert!(
        res.is_ok(),
        "versionless member must be skipped, not compared as 0.0.0: {res:?}"
    );
}

/// A 3-way divergence names EVERY member (not just the first conflicting
/// pair), so a `[0.2.0, 0.2.0, 0.5.0]` split is fully visible.
#[test]
fn coherence_guard_lists_all_members_on_n_way_divergence() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for (name, ver) in [("a", "0.2.0"), ("b", "0.2.0"), ("c", "0.5.0")] {
        let dir = root.join(format!("crates/{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"{ver}\"\n"),
        )
        .unwrap();
    }
    let config = anodizer_core::config::Config {
        project_name: "agg".to_string(),
        crates: vec![
            crate_cfg("a", "crates/a", "v{{ .Version }}"),
            crate_cfg("b", "crates/b", "v{{ .Version }}"),
            crate_cfg("c", "crates/c", "v{{ .Version }}"),
        ],
        ..Default::default()
    };
    let err = guard_flat_aggregate_coherence(Some(&config), Some(&ws_no_lockstep()), root)
        .unwrap_err()
        .to_string();
    // All three members appear with their versions — including the two that
    // agree (`a`/`b`), which a first-pair-only message would have dropped.
    assert!(err.contains("'a' (0.2.0)"), "lists member a: {err}");
    assert!(err.contains("'b' (0.2.0)"), "lists member b: {err}");
    assert!(err.contains("'c' (0.5.0)"), "lists member c: {err}");
}

/// A strict SUBSET of a flat `crates:` list sharing one prefix
/// aggregates BY prefix: `alpha`+`beta` (both `v*`) form one group,
/// `gamma` (`gamma-v*`) stays independent — never three singletons
/// cutting divergent tags into the shared `v*` namespace, and never a
/// whole-list collapse swallowing `gamma`.
#[test]
fn detect_repo_shape_flat_prefix_subset_groups_by_prefix() {
    let config = anodizer_core::config::Config {
        project_name: "p".to_string(),
        crates: vec![
            crate_cfg("alpha", "crates/alpha", "v{{ .Version }}"),
            crate_cfg("beta", "crates/beta", "v{{ .Version }}"),
            crate_cfg("gamma", "crates/gamma", "gamma-v{{ .Version }}"),
        ],
        ..Default::default()
    };
    let root = empty_root();
    let shape = detect_repo_shape(root.path(), Some(&config), None);
    match shape {
        RepoShape::PerCrate(groups) => {
            let names: Vec<Vec<&str>> = groups
                .iter()
                .map(|g| g.iter().map(|c| c.name.as_str()).collect())
                .collect();
            assert_eq!(
                names,
                vec![vec!["alpha", "beta"], vec!["gamma"]],
                "shared-prefix subset must aggregate; unique prefix stays singleton"
            );
        }
        other => panic!(
            "expected PerCrate, got {:?}",
            std::mem::discriminant(&other)
        ),
    }
}

/// The SAME subset rule in the mixed shape: leftovers `alpha`+`beta`
/// (both `v*`) aggregate while leftover `delta` (`delta-v*`) stays a
/// singleton track alongside the workspace group.
#[test]
fn detect_repo_shape_mixed_leftover_prefix_subset_groups_by_prefix() {
    let config = anodizer_core::config::Config {
        project_name: "mixed".to_string(),
        crates: vec![
            crate_cfg("alpha", "crates/alpha", "v{{ .Version }}"),
            crate_cfg("beta", "crates/beta", "v{{ .Version }}"),
            crate_cfg("delta", "crates/delta", "delta-v{{ .Version }}"),
        ],
        workspaces: Some(vec![anodizer_core::config::WorkspaceConfig {
            name: "grp".to_string(),
            crates: vec![crate_cfg("gamma", "tools/gamma", "gamma-v{{ .Version }}")],
            ..Default::default()
        }]),
        ..Default::default()
    };
    let root = empty_root();
    let shape = detect_repo_shape(root.path(), Some(&config), None);
    match shape {
        RepoShape::PerCrate(groups) => {
            let names: Vec<Vec<&str>> = groups
                .iter()
                .map(|g| g.iter().map(|c| c.name.as_str()).collect())
                .collect();
            assert_eq!(
                names,
                vec![vec!["gamma"], vec!["alpha", "beta"], vec!["delta"]],
                "leftover shared-prefix subset must aggregate; unique prefix stays singleton"
            );
        }
        other => panic!(
            "expected PerCrate, got {:?}",
            std::mem::discriminant(&other)
        ),
    }
}

/// The coherence guard fires on a divergent shared-prefix SUBSET of a
/// flat list — the shape is `PerCrate` (gamma keeps it from collapsing to
/// `FlatAggregate`), but alpha/beta still share the `v*` namespace and
/// must agree on `[package].version`.
#[test]
fn coherence_guard_rejects_divergent_flat_prefix_subset() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for (name, ver) in [("alpha", "0.5.0"), ("beta", "0.1.0"), ("gamma", "0.9.0")] {
        let dir = root.join(format!("crates/{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"{ver}\"\n"),
        )
        .unwrap();
    }
    let config = anodizer_core::config::Config {
        project_name: "p".to_string(),
        crates: vec![
            crate_cfg("alpha", "crates/alpha", "v{{ .Version }}"),
            crate_cfg("beta", "crates/beta", "v{{ .Version }}"),
            crate_cfg("gamma", "crates/gamma", "gamma-v{{ .Version }}"),
        ],
        ..Default::default()
    };
    let err = guard_flat_aggregate_coherence(Some(&config), Some(&ws_no_lockstep()), root)
        .unwrap_err()
        .to_string();
    assert!(err.contains("alpha") && err.contains("beta"), "{err}");
    assert!(err.contains("0.5.0") && err.contains("0.1.0"), "{err}");
    assert!(
        !err.contains("gamma"),
        "gamma has its own namespace and must not be blamed: {err}"
    );
}

/// An agreeing shared-prefix subset passes even when the independent
/// crate's version differs — `gamma` creates tags into its OWN namespace,
/// so its version never conflicts with the `v*` aggregate.
#[test]
fn coherence_guard_passes_agreeing_flat_subset_with_divergent_singleton() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for (name, ver) in [("alpha", "0.2.0"), ("beta", "0.2.0"), ("gamma", "0.9.0")] {
        let dir = root.join(format!("crates/{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"{ver}\"\n"),
        )
        .unwrap();
    }
    let config = anodizer_core::config::Config {
        project_name: "p".to_string(),
        crates: vec![
            crate_cfg("alpha", "crates/alpha", "v{{ .Version }}"),
            crate_cfg("beta", "crates/beta", "v{{ .Version }}"),
            crate_cfg("gamma", "crates/gamma", "gamma-v{{ .Version }}"),
        ],
        ..Default::default()
    };
    let res = guard_flat_aggregate_coherence(Some(&config), Some(&ws_no_lockstep()), root);
    assert!(res.is_ok(), "independent singleton must not trip: {res:?}");
}

/// The divergent-subset rule in the MIXED shape: leftovers alpha/beta
/// share `v*` with divergent versions alongside a `workspaces:` group →
/// error; the singleton leftover stays out of it.
#[test]
fn coherence_guard_rejects_divergent_mixed_leftover_subset() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for (name, ver) in [("alpha", "0.5.0"), ("beta", "0.1.0"), ("delta", "0.9.0")] {
        let dir = root.join(format!("crates/{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"{ver}\"\n"),
        )
        .unwrap();
    }
    let config = anodizer_core::config::Config {
        project_name: "mixed".to_string(),
        crates: vec![
            crate_cfg("alpha", "crates/alpha", "v{{ .Version }}"),
            crate_cfg("beta", "crates/beta", "v{{ .Version }}"),
            crate_cfg("delta", "crates/delta", "delta-v{{ .Version }}"),
        ],
        workspaces: Some(vec![anodizer_core::config::WorkspaceConfig {
            name: "grp".to_string(),
            crates: vec![crate_cfg("gamma", "tools/gamma", "gamma-v{{ .Version }}")],
            ..Default::default()
        }]),
        ..Default::default()
    };
    let err = guard_flat_aggregate_coherence(Some(&config), Some(&ws_no_lockstep()), root)
        .unwrap_err()
        .to_string();
    assert!(err.contains("alpha") && err.contains("beta"), "{err}");
    assert!(
        !err.contains("delta"),
        "delta has its own namespace and must not be blamed: {err}"
    );
}

// anodizer-output line format tests

#[test]
fn anodizer_output_format_empty() {
    let crates: Vec<String> = vec![];
    let json = serde_json::to_string(&crates).unwrap();
    assert_eq!(json, "[]");
    let line = format!("anodizer-output crates={}", json);
    assert_eq!(line, "anodizer-output crates=[]");
}

#[test]
fn anodizer_output_format_single_crate() {
    let crates = vec!["myproj-core".to_string()];
    let json = serde_json::to_string(&crates).unwrap();
    let line = format!("anodizer-output crates={}", json);
    assert_eq!(line, "anodizer-output crates=[\"myproj-core\"]");
}

#[test]
fn anodizer_output_format_multi_crate() {
    let crates = vec!["core".to_string(), "bin-a".to_string(), "bin-b".to_string()];
    let json = serde_json::to_string(&crates).unwrap();
    let line = format!("anodizer-output crates={}", json);
    assert_eq!(
        line,
        "anodizer-output crates=[\"core\",\"bin-a\",\"bin-b\"]"
    );
}

#[test]
fn anodizer_output_versions_format_empty() {
    // Zero-change push must emit a stable `versions={}` literal so
    // downstream `fromJson()` parsers always see a valid empty object.
    let versions: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let json = serde_json::to_string(&versions).unwrap();
    assert_eq!(json, "{}");
}

#[test]
fn anodizer_output_versions_format_single_crate() {
    let mut versions = std::collections::HashMap::new();
    versions.insert("cfgd-core".to_string(), "0.4.0".to_string());
    let json = serde_json::to_string(&versions).unwrap();
    // serde_json::to_string for a single-entry map is deterministic.
    assert_eq!(json, "{\"cfgd-core\":\"0.4.0\"}");
}

// skip_ci_suffix

#[test]
fn skip_ci_suffix_on_appends_marker_with_leading_space() {
    assert_eq!(skip_ci_suffix(true), " [skip ci]");
}

#[test]
fn skip_ci_suffix_off_is_empty() {
    assert_eq!(skip_ci_suffix(false), "");
}

// shared_tag_prefix

#[test]
fn shared_tag_prefix_uniform_prefix_returns_it() {
    let crates = vec![
        crate_cfg("a", "crates/a", "v{{ .Version }}"),
        crate_cfg("b", "crates/b", "v{{ .Version }}"),
    ];
    assert_eq!(shared_tag_prefix(&crates), Some("v".to_string()));
}

#[test]
fn shared_tag_prefix_divergent_prefixes_returns_none() {
    let crates = vec![
        crate_cfg("a", "crates/a", "a-v{{ .Version }}"),
        crate_cfg("b", "crates/b", "b-v{{ .Version }}"),
    ];
    assert_eq!(shared_tag_prefix(&crates), None);
}

#[test]
fn shared_tag_prefix_single_crate_returns_its_prefix() {
    let crates = vec![crate_cfg("core", "crates/core", "core-v{{ .Version }}")];
    assert_eq!(shared_tag_prefix(&crates), Some("core-v".to_string()));
}

#[test]
fn shared_tag_prefix_empty_slice_returns_none() {
    assert_eq!(shared_tag_prefix(&[]), None);
}

// message_has_token (whole-word, not substring)

#[test]
fn message_has_token_matches_standalone_word() {
    assert!(message_has_token("fix: a bug #patch", "#patch"));
}

#[test]
fn message_has_token_reads_the_subject_line_only() {
    assert!(!message_has_token(
        "fix: a bug\n\nmentions #none in prose",
        "#none"
    ));
    assert!(message_has_token("fix: a bug #minor\n\nbody", "#minor"));
}

#[test]
fn a_squashed_bullet_drives_the_bump_like_a_commit_of_its_own() {
    use anodizer_core::git::messages_with_squashed;
    let bump = |subject: &str, body: &str| {
        detect_bump_from_tokens(
            &messages_with_squashed(subject, body, true),
            "#major",
            "#minor",
            "#patch",
            "#none",
            "none",
        )
    };
    assert_eq!(
        bump("chore: squashed PR (#40)", "* fix: a bug (#41)"),
        BumpKind::Patch
    );
    assert_eq!(
        bump("chore: squashed PR (#40)", "* chore: x #minor (#41)"),
        BumpKind::Minor
    );
    assert_eq!(
        bump("fix: squashed PR (#40)", "* ci: hold this one #none (#41)"),
        BumpKind::None,
        "a #none on a squashed bullet vetoes the inferred bump the same way"
    );
    assert_eq!(
        bump(
            "fix: squashed PR (#40)",
            "* fix: x (#41)\n\nBREAKING CHANGE: api removed"
        ),
        BumpKind::Major,
        "a footer in the squash body is read the way `anodizer bump` reads it"
    );
    assert_eq!(
        bump("chore: squashed PR (#40)", "- not a commit subject"),
        BumpKind::None
    );
}

#[test]
fn message_has_token_rejects_substring_within_word() {
    assert!(!message_has_token("this is #handsome", "#hand"));
    assert!(!message_has_token("#patches galore", "#patch"));
}

#[test]
fn message_has_token_matches_token_anywhere_in_the_subject_and_never_in_the_body() {
    assert!(message_has_token("fix: a #major thing", "#major"));
    assert!(!message_has_token(
        "subject\nbody line #major footer",
        "#major"
    ));
}

// detect_conventional_bump

#[test]
fn detect_conventional_bump_feat_is_minor() {
    let msgs = vec!["feat: add thing".to_string()];
    assert_eq!(detect_conventional_bump(&msgs), Some(BumpKind::Minor));
}

#[test]
fn detect_conventional_bump_fix_is_patch() {
    let msgs = vec!["fix(core): correct it".to_string()];
    assert_eq!(detect_conventional_bump(&msgs), Some(BumpKind::Patch));
}

#[test]
fn detect_conventional_bump_breaking_shorthand_is_major() {
    let msgs = vec!["feat!: drop old API".to_string()];
    assert_eq!(detect_conventional_bump(&msgs), Some(BumpKind::Major));
}

#[test]
fn detect_conventional_bump_chore_only_is_none() {
    let msgs = vec!["chore: bump deps".to_string(), "docs: tweak".to_string()];
    assert_eq!(detect_conventional_bump(&msgs), None);
}

#[test]
fn detect_conventional_bump_major_wins_over_minor_and_patch() {
    let msgs = vec![
        "fix: x".to_string(),
        "feat: y".to_string(),
        "refactor!: z".to_string(),
    ];
    assert_eq!(detect_conventional_bump(&msgs), Some(BumpKind::Major));
}

/// The conventional layer's classification, over the corpus `bump` previews
/// through the same decision.
#[test]
fn conventional_classification_reads_every_marker() {
    let corpus: &[(&[&str], Option<BumpKind>)] = &[
        (&["revert: undo broken feature"], Some(BumpKind::Patch)),
        (
            &["feat: x\n\nBREAKING CHANGE removed the old endpoint"],
            Some(BumpKind::Major),
        ),
        (
            &["fix: y\n\nBREAKING-CHANGE: dropped the flag"],
            Some(BumpKind::Major),
        ),
        (&["feat!: drop legacy auth"], Some(BumpKind::Major)),
        (&["feat(core)!: rewrite pipeline"], Some(BumpKind::Major)),
        (&["refactor!: drop the shim"], Some(BumpKind::Major)),
        (&["feat: new stage"], Some(BumpKind::Minor)),
        (&["feat(build): add cache key"], Some(BumpKind::Minor)),
        (&["fix: race"], Some(BumpKind::Patch)),
        (&["perf: faster loop"], Some(BumpKind::Patch)),
        (&["feat(broken: unclosed scope"], Some(BumpKind::Minor)),
        (&["chore: deps", "docs: tweak"], None),
        (&["random subject"], None),
        (&["fix: a", "feat: b", "chore: c"], Some(BumpKind::Minor)),
        (&["fix: a", "feat!: b"], Some(BumpKind::Major)),
    ];

    for (msgs, expected_tag) in corpus {
        let msgs: Vec<String> = msgs.iter().map(|s| s.to_string()).collect();
        assert_eq!(
            detect_conventional_bump(&msgs),
            *expected_tag,
            "classification for {msgs:?}"
        );
    }
}

// plan_changelog_targets / collapse_targets_to_flat_aggregate /
// plan_version_files_rewrites — small fixture builder for GroupTagResult.

/// A bare `version_files` enrollment (whole-file sweep).
fn vf(path: &str) -> anodizer_core::config::VersionFileEntry {
    anodizer_core::config::VersionFileEntry::Path(path.to_string())
}

/// A `version_files` enrollment scoped to the occurrences `anchor` selects.
fn vf_at(path: &str, anchor: &str) -> anodizer_core::config::VersionFileEntry {
    anodizer_core::config::VersionFileEntry::Anchored(anodizer_core::config::AnchoredVersionFile {
        path: path.to_string(),
        match_pattern: anchor.to_string(),
    })
}

fn group_result(
    crate_names: &[&str],
    new_tags: &[(&str, &str)],
    version_updates: &[(&str, &str)],
    old_version: Option<&str>,
    prev_tag: Option<&str>,
    crate_version_files: Vec<Vec<anodizer_core::config::VersionFileEntry>>,
) -> GroupTagResult {
    GroupTagResult {
        crate_names: crate_names.iter().map(|s| s.to_string()).collect(),
        new_tags: new_tags
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect(),
        version_updates: version_updates
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect(),
        old_version: old_version.map(str::to_string),
        prev_tag: prev_tag.map(str::to_string),
        crate_version_files,
        chosen: super::plan::Chosen::Bump(BumpKind::Patch),
    }
}

#[test]
fn plan_changelog_targets_one_target_per_bumped_crate() {
    let root = Path::new("/ws");
    let groups = vec![
        group_result(
            &["core"],
            &[("core-v0.2.0", "msg")],
            &[("crates/core", "0.2.0")],
            Some("0.1.0"),
            Some("core-v0.1.0"),
            vec![vec![]],
        ),
        group_result(
            &["cli"],
            &[("cli-v1.0.0", "msg")],
            &[("crates/cli", "1.0.0")],
            None,
            None,
            vec![vec![]],
        ),
    ];
    let targets = plan_changelog_targets(root, &groups);
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].crate_name, "core");
    assert_eq!(targets[0].crate_dir, root.join("crates/core"));
    assert_eq!(targets[0].from_tag.as_deref(), Some("core-v0.1.0"));
    assert_eq!(targets[0].to_version, "0.2.0");
    assert_eq!(targets[0].full_tag, "core-v0.2.0");
    assert_eq!(targets[1].crate_name, "cli");
    assert_eq!(targets[1].from_tag, None);
    assert_eq!(targets[1].full_tag, "cli-v1.0.0");
}

#[test]
fn collapse_targets_to_flat_aggregate_collapses_lockstep_set() {
    let root = Path::new("/ws");
    let groups = vec![group_result(
        &["a", "b"],
        &[("v0.5.0", "m"), ("v0.5.0", "m")],
        &[("crates/a", "0.5.0"), ("crates/b", "0.5.0")],
        Some("0.4.0"),
        Some("v0.4.0"),
        vec![vec![], vec![]],
    )];
    let mut targets = plan_changelog_targets(root, &groups);
    assert_eq!(targets.len(), 2, "precondition: two per-crate targets");
    let config = anodizer_core::config::Config {
        project_name: "myproj".to_string(),
        ..Default::default()
    };
    let collapsed = collapse_targets_to_flat_aggregate(&mut targets, root, Some(&config), true);
    assert!(collapsed);
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].crate_name, "myproj");
    assert_eq!(targets[0].crate_dir, root.to_path_buf());
    assert_eq!(targets[0].from_tag.as_deref(), Some("v0.4.0"));
    assert_eq!(targets[0].to_version, "0.5.0");
}

#[test]
fn collapse_targets_to_flat_aggregate_noop_when_collapse_false() {
    let root = Path::new("/ws");
    let mut targets = plan_changelog_targets(
        root,
        &[group_result(
            &["a", "b"],
            &[("v1.0.0", "m"), ("v1.0.0", "m")],
            &[("crates/a", "1.0.0"), ("crates/b", "1.0.0")],
            Some("0.9.0"),
            Some("v0.9.0"),
            vec![vec![], vec![]],
        )],
    );
    let config = anodizer_core::config::Config::default();
    let collapsed = collapse_targets_to_flat_aggregate(&mut targets, root, Some(&config), false);
    assert!(!collapsed);
    assert_eq!(targets.len(), 2, "targets must be left untouched");
}

#[test]
fn collapse_targets_to_flat_aggregate_noop_for_single_target() {
    let root = Path::new("/ws");
    let mut targets = plan_changelog_targets(
        root,
        &[group_result(
            &["solo"],
            &[("v1.0.0", "m")],
            &[("crates/solo", "1.0.0")],
            Some("0.9.0"),
            Some("v0.9.0"),
            vec![vec![]],
        )],
    );
    let config = anodizer_core::config::Config::default();
    assert!(!collapse_targets_to_flat_aggregate(
        &mut targets,
        root,
        Some(&config),
        true
    ));
    assert_eq!(targets.len(), 1);
}

#[test]
fn plan_version_files_rewrites_dedupes_identical_lockstep_pair() {
    // Two crates in one group enroll the same file with the same (old,new):
    // a lockstep set dedupes to a single rewrite.
    let groups = vec![group_result(
        &["a", "b"],
        &[("v0.2.0", "m"), ("v0.2.0", "m")],
        &[("crates/a", "0.2.0"), ("crates/b", "0.2.0")],
        Some("0.1.0"),
        Some("v0.1.0"),
        vec![vec![vf("README.md")], vec![vf("README.md")]],
    )];
    let plan = plan_version_files_rewrites(&groups).unwrap();
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].path, "README.md");
    assert_eq!(plan[0].old, "0.1.0");
    assert_eq!(plan[0].new, "0.2.0");
}

/// A shared file whose enrolling crates bump from DISTINCT old versions is
/// safe: each pair rewrites only its own literal, so both plan entries survive.
#[test]
fn plan_version_files_rewrites_distinct_olds_both_rewrite() {
    let groups = vec![
        group_result(
            &["a"],
            &[("a-v0.10.0", "m")],
            &[("crates/a", "0.10.0")],
            Some("0.9.0"),
            Some("a-v0.9.0"),
            vec![vec![vf("shared.txt")]],
        ),
        group_result(
            &["b"],
            &[("b-v0.8.0", "m")],
            &[("crates/b", "0.8.0")],
            Some("0.7.0"),
            Some("b-v0.7.0"),
            vec![vec![vf("shared.txt")]],
        ),
    ];
    let plan = plan_version_files_rewrites(&groups).unwrap();
    assert_eq!(plan.len(), 2, "plan: {plan:?}");
    assert_eq!(
        (plan[0].old.as_str(), plan[0].new.as_str()),
        ("0.9.0", "0.10.0")
    );
    assert_eq!(
        (plan[1].old.as_str(), plan[1].new.as_str()),
        ("0.7.0", "0.8.0")
    );
}

/// One old version cannot become two different new ones in the same file.
#[test]
fn plan_version_files_rewrites_same_old_different_new_bails() {
    let groups = vec![
        group_result(
            &["a"],
            &[("a-v0.8.0", "m")],
            &[("crates/a", "0.8.0")],
            Some("0.7.0"),
            Some("a-v0.7.0"),
            vec![vec![vf("shared.txt")]],
        ),
        group_result(
            &["b"],
            &[("b-v0.7.1", "m")],
            &[("crates/b", "0.7.1")],
            Some("0.7.0"),
            Some("b-v0.7.0"),
            vec![vec![vf("shared.txt")]],
        ),
    ];
    let err = plan_version_files_rewrites(&groups)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("bumping FROM the same version") && err.contains("shared.txt"),
        "conflict must name the hazard and the file, got: {err}"
    );
}

/// One crate's NEW version being another's OLD version is a chain: the second
/// rewrite would consume the first's output, and no apply order fixes it.
#[test]
fn plan_version_files_rewrites_chain_bails() {
    let groups = vec![
        group_result(
            &["a"],
            &[("a-v0.2.0", "m")],
            &[("crates/a", "0.2.0")],
            Some("0.1.0"),
            Some("a-v0.1.0"),
            vec![vec![vf("shared.txt")]],
        ),
        group_result(
            &["b"],
            &[("b-v0.3.0", "m")],
            &[("crates/b", "0.3.0")],
            Some("0.2.0"),
            Some("b-v0.2.0"),
            vec![vec![vf("shared.txt")]],
        ),
    ];
    let err = plan_version_files_rewrites(&groups)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("chain") && err.contains("shared.txt"),
        "conflict must name the chain and the file, got: {err}"
    );
}

/// The chain test is on the MATCHER, not string equality: `0.1.0` is found
/// inside `0.1.0-rc2` by the word-boundary matcher, so a prerelease bump beside
/// a release bump of the same base corrupts the first rewrite's output.
#[test]
fn plan_version_files_rewrites_prefix_chain_bails() {
    let groups = vec![
        group_result(
            &["a"],
            &[("a-v0.1.0-rc2", "m")],
            &[("crates/a", "0.1.0-rc2")],
            Some("0.1.0-rc1"),
            Some("a-v0.1.0-rc1"),
            vec![vec![vf("shared.txt")]],
        ),
        group_result(
            &["b"],
            &[("b-v0.2.0", "m")],
            &[("crates/b", "0.2.0")],
            Some("0.1.0"),
            Some("b-v0.1.0"),
            vec![vec![vf("shared.txt")]],
        ),
    ];
    let err = plan_version_files_rewrites(&groups)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("chain") && err.contains("shared.txt"),
        "prefix chain must be refused, got: {err}"
    );
}

/// Two crates sharing one file AND one literal are legal once each scopes
/// itself to its own occurrence with a `match` anchor.
#[test]
fn plan_version_files_rewrites_distinct_anchors_do_not_conflict() {
    let groups = vec![
        group_result(
            &["operator"],
            &[("operator-v0.8.0", "m")],
            &[("crates/operator", "0.8.0")],
            Some("0.7.0"),
            Some("operator-v0.7.0"),
            vec![vec![vf_at(
                "values.yaml",
                r"operator:\s+image:.*:v{version}",
            )]],
        ),
        group_result(
            &["csi"],
            &[("csi-v0.7.1", "m")],
            &[("crates/csi", "0.7.1")],
            Some("0.7.0"),
            Some("csi-v0.7.0"),
            vec![vec![vf_at("values.yaml", r"csi:\s+image:.*:v{version}")]],
        ),
    ];
    let plan = plan_version_files_rewrites(&groups).unwrap();
    assert_eq!(plan.len(), 2, "plan: {plan:?}");
    assert_eq!(
        plan[0].anchor.as_deref(),
        Some(r"operator:\s+image:.*:v{version}")
    );
    assert_eq!(
        plan[1].anchor.as_deref(),
        Some(r"csi:\s+image:.*:v{version}")
    );
}

/// A bare entry beside an anchored one, both bumping FROM one old version to
/// two different new ones, is planned: the engine lets the anchored entry
/// claim its region first and the bare sweep take the rest, so the file can
/// hold both new versions. cfgd reaches this shape the day the operator's
/// version equals cfgd's and the two bump differently in one release.
#[test]
fn plan_version_files_rewrites_bare_beside_anchored_plans_both() {
    let groups = vec![
        group_result(
            &["cfgd"],
            &[("cfgd-v0.11.0", "m")],
            &[("crates/cfgd", "0.11.0")],
            Some("0.10.0"),
            Some("cfgd-v0.10.0"),
            vec![vec![vf("docs/installation.md")]],
        ),
        group_result(
            &["operator"],
            &[("operator-v0.10.1", "m")],
            &[("crates/operator", "0.10.1")],
            Some("0.10.0"),
            Some("operator-v0.10.0"),
            vec![vec![vf_at("docs/installation.md", r"Operator\s+{version}")]],
        ),
    ];
    let plan = plan_version_files_rewrites(&groups).unwrap();
    let got: Vec<(Option<&str>, &str, &str)> = plan
        .iter()
        .map(|r| (r.anchor.as_deref(), r.old.as_str(), r.new.as_str()))
        .collect();
    assert_eq!(
        got,
        vec![
            (None, "0.10.0", "0.11.0"),
            (Some(r"Operator\s+{version}"), "0.10.0", "0.10.1"),
        ],
        "plan: {plan:?}"
    );

    // What the engine writes for that plan: the anchored line takes the
    // anchored new version, every other occurrence the bare one.
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("docs")).unwrap();
    let file = dir.path().join("docs/installation.md");
    std::fs::write(
        &file,
        "cfgd 0.10.0\nOperator 0.10.0\ndownload/v0.10.0/cfgd\n",
    )
    .unwrap();
    anodizer_core::version_files::rewrite_version_in_files(dir.path(), &plan, false).unwrap();
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "cfgd 0.11.0\nOperator 0.10.1\ndownload/v0.11.0/cfgd\n"
    );
}

/// Two BARE entries on one file bumping from one old version to two new ones
/// stay refused: nothing scopes either sweep, so one literal would have to
/// become two versions.
#[test]
fn plan_version_files_rewrites_two_bare_entries_still_conflict() {
    let groups = vec![
        group_result(
            &["operator"],
            &[("operator-v0.8.0", "m")],
            &[("crates/operator", "0.8.0")],
            Some("0.7.0"),
            Some("operator-v0.7.0"),
            vec![vec![vf("values.yaml")]],
        ),
        group_result(
            &["csi"],
            &[("csi-v0.7.1", "m")],
            &[("crates/csi", "0.7.1")],
            Some("0.7.0"),
            Some("csi-v0.7.0"),
            vec![vec![vf("values.yaml")]],
        ),
    ];
    let err = plan_version_files_rewrites(&groups)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("bumping FROM the same version to different versions")
            && err.contains("values.yaml"),
        "two bare sweeps must still be refused, got: {err}"
    );
}

/// A bare entry and an anchored one whose bumps chain stay refused: the bare
/// sweep's matcher would consume the anchored entry's output.
#[test]
fn plan_version_files_rewrites_bare_beside_anchored_still_refuses_a_chain() {
    let groups = vec![
        group_result(
            &["cfgd"],
            &[("cfgd-v0.10.1", "m")],
            &[("crates/cfgd", "0.10.1")],
            Some("0.10.0"),
            Some("cfgd-v0.10.0"),
            vec![vec![vf("docs/installation.md")]],
        ),
        group_result(
            &["operator"],
            &[("operator-v0.11.0", "m")],
            &[("crates/operator", "0.11.0")],
            Some("0.10.1"),
            Some("operator-v0.10.1"),
            vec![vec![vf_at("docs/installation.md", r"Operator\s+{version}")]],
        ),
    ];
    let err = plan_version_files_rewrites(&groups)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("whose bumps chain") && err.contains("whole-file entry overlaps match"),
        "the chain must still be refused and name the overlap, got: {err}"
    );
}

/// Two lockstep crates enrolling the same file with the same anchor and the
/// same pair dedupe to one rewrite — while two DIFFERENT anchors on one file at
/// the same pair stay two rewrites, because the anchor is part of the dedupe
/// key.
#[test]
fn plan_version_files_rewrites_dedupes_identical_anchored_pair() {
    let shared = r"pin: v{version}";
    let groups = vec![group_result(
        &["a", "b"],
        &[("v0.2.0", "m"), ("v0.2.0", "m")],
        &[("crates/a", "0.2.0"), ("crates/b", "0.2.0")],
        Some("0.1.0"),
        Some("v0.1.0"),
        vec![
            vec![
                vf_at("values.yaml", shared),
                vf_at("chart.yaml", r"one: v{version}"),
            ],
            vec![
                vf_at("values.yaml", shared),
                vf_at("chart.yaml", r"two: v{version}"),
            ],
        ],
    )];
    let plan = plan_version_files_rewrites(&groups).unwrap();
    let values: Vec<&FileRewrite> = plan.iter().filter(|r| r.path == "values.yaml").collect();
    assert_eq!(
        values.len(),
        1,
        "identical anchored pair not deduped: {plan:?}"
    );
    assert_eq!(values[0].anchor.as_deref(), Some(shared));
    let chart: Vec<Option<&str>> = plan
        .iter()
        .filter(|r| r.path == "chart.yaml")
        .map(|r| r.anchor.as_deref())
        .collect();
    assert_eq!(
        chart,
        vec![Some(r"one: v{version}"), Some(r"two: v{version}")],
        "two anchors on one file must both survive: {plan:?}"
    );
}

/// A config with no `crates:` block has only its top-level `version_files`, and
/// the repo-level tag path must plan a rewrite for every entry of it — bare and
/// anchored alike. `check version-files` reads the same list, so an enrollment
/// this path skipped would be reported stale by a guard nothing can satisfy.
#[test]
fn top_level_version_files_drive_a_single_crate_plan() {
    let config = anodizer_core::config::Config {
        project_name: "app".to_string(),
        version_files: Some(vec![
            vf("README.md"),
            vf_at("chart.yaml", r"app: v{version}"),
        ]),
        ..Default::default()
    };

    let files = top_level_version_files(&config);
    assert_eq!(files.len(), 2, "top-level enrollment dropped: {files:?}");

    let plan = version_files_plan(&files, "1.2.3", "1.3.0", "app").unwrap();
    let got: Vec<(&str, Option<&str>)> = plan
        .iter()
        .map(|r| (r.path.as_str(), r.anchor.as_deref()))
        .collect();
    assert_eq!(
        got,
        vec![
            ("README.md", None),
            ("chart.yaml", Some(r"app: v{version}")),
        ],
        "plan: {plan:?}"
    );
}

/// A bare entry beside an anchored one on ONE owner's ONE bump is a single
/// rewrite, not a chain: the engine claims the anchored region first and sweeps
/// the rest, so both entries plan and each occurrence moves exactly once. The
/// prerelease target is the sharp case — `1.2.3` does fire inside `1.2.3-rc1`.
#[test]
fn version_files_plan_keeps_an_identical_pair_on_one_file() {
    for files in [
        vec![vf("chart.yaml"), vf_at("chart.yaml", r"pin: v{version}")],
        vec![vf_at("chart.yaml", r"pin: v{version}"), vf("chart.yaml")],
    ] {
        let plan = version_files_plan(&files, "1.2.3", "1.2.3-rc1", "app").unwrap();
        let mut anchors: Vec<Option<&str>> = plan.iter().map(|r| r.anchor.as_deref()).collect();
        anchors.sort();
        assert_eq!(
            anchors,
            vec![None, Some(r"pin: v{version}")],
            "plan: {plan:?}"
        );
    }
}

/// An identical pair is one rewrite whatever enrolled it: two crates on one
/// shared file, both moving `1.2.3 → 1.2.3-rc1`, are not a chain even though
/// the new version still matches the old matcher — every entry selects from the
/// original content and each occurrence is claimed once.
#[test]
fn identical_pair_from_two_owners_is_not_a_chain() {
    let groups = vec![
        group_result(
            &["core"],
            &[("core-v1.2.3-rc1", "Release")],
            &[("crates/core", "1.2.3-rc1")],
            Some("1.2.3"),
            Some("core-v1.2.3"),
            vec![vec![vf("shared.md")]],
        ),
        group_result(
            &["cli"],
            &[("cli-v1.2.3-rc1", "Release")],
            &[("crates/cli", "1.2.3-rc1")],
            Some("1.2.3"),
            Some("cli-v1.2.3"),
            vec![vec![vf_at("shared.md", r"pin: v{version}")]],
        ),
    ];
    let plan = plan_version_files_rewrites(&groups).unwrap();
    let mut anchors: Vec<Option<&str>> = plan.iter().map(|r| r.anchor.as_deref()).collect();
    anchors.sort();
    assert_eq!(
        anchors,
        vec![None, Some(r"pin: v{version}")],
        "plan: {plan:?}"
    );
}

/// A GENUINE chain from one owner: two entries on one file bumping
/// `1.2.3 → 1.2.4` and `1.2.4 → 1.2.5`, where the second matcher still fires on
/// the first's output. The refusal names the two ENTRIES, because with a single
/// owner "crates" sends the author hunting for a second crate that isn't there.
#[test]
fn one_owner_chain_names_the_two_entries() {
    let groups = vec![
        group_result(
            &["app"],
            &[("app-v1.2.4", "Release")],
            &[("crates/app", "1.2.4")],
            Some("1.2.3"),
            Some("app-v1.2.3"),
            vec![vec![vf("chart.yaml")]],
        ),
        group_result(
            &["app"],
            &[("app-v1.2.5", "Release")],
            &[("crates/app", "1.2.5")],
            Some("1.2.4"),
            Some("app-v1.2.4"),
            vec![vec![vf_at("chart.yaml", r"pin: v{version}")]],
        ),
    ];
    let err = plan_version_files_rewrites(&groups)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(
            "is enrolled twice by app whose bumps chain (the whole-file entry 1.2.3 → 1.2.4 \
             then match pin: v{version} 1.2.4 → 1.2.5)"
        ),
        "err: {err}"
    );
    assert!(!err.contains("enrolled by crates"), "err: {err}");
}

/// Two owners keep the crate-named wording: the author has two crates to
/// reconcile, and naming them is what makes the conflict findable.
#[test]
fn two_owner_chain_names_the_crates() {
    let groups = vec![
        group_result(
            &["core"],
            &[("core-v0.2.0", "Release")],
            &[("crates/core", "0.2.0")],
            Some("0.1.0"),
            Some("core-v0.1.0"),
            vec![vec![vf("shared.md")]],
        ),
        group_result(
            &["cli"],
            &[("cli-v0.3.0", "Release")],
            &[("crates/cli", "0.3.0")],
            Some("0.2.0"),
            Some("cli-v0.2.0"),
            vec![vec![vf("shared.md")]],
        ),
    ];
    let err = plan_version_files_rewrites(&groups)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(
            "is enrolled by crates whose bumps chain (core 0.1.0 → 0.2.0 then cli 0.2.0 → 0.3.0)"
        ),
        "err: {err}"
    );
}

/// A single declared crate that enrolls nothing of its own is checked by
/// `check version-files` against the TOP-LEVEL list at that crate's version, so
/// the repo-level tag path must rewrite that same list. Returning nothing here
/// is the tag/check divergence: the file is validated forever and bumped never.
#[test]
fn top_level_version_files_cover_a_single_declared_crate() {
    let config = anodizer_core::config::Config {
        project_name: "app".to_string(),
        crates: vec![anodizer_core::config::CrateConfig {
            name: "app".to_string(),
            path: "crates/app".to_string(),
            ..Default::default()
        }],
        version_files: Some(vec![vf("README.md")]),
        ..Default::default()
    };
    assert_eq!(
        top_level_version_files(&config),
        vec![vf("README.md")],
        "a one-crate config's top-level enrollment was dropped"
    );
}

/// Commit everything under `dir` in a new repository.
fn commit_all_in_a_new_repo(dir: &Path) {
    use anodizer_core::test_helpers::spawn::git_test_ok;
    git_test_ok(dir, &["init", "-q", "-b", "master"]);
    git_test_ok(dir, &["config", "user.email", "ada@x.com"]);
    git_test_ok(dir, &["config", "user.name", "Ada"]);
    git_test_ok(dir, &["add", "."]);
    git_test_ok(dir, &["commit", "-q", "-m", "initial"]);
}

/// The one gate every bump path shares: a repo that commits a `Cargo.lock`
/// gets it refreshed and staged, a repo with none is left alone (the refresh
/// must never CREATE a lockfile the release never asked for), and a lockfile
/// git ignores or does not track is refreshed, handed to the commit, and
/// left out of it by `stage_and_commit_in`.
#[test]
fn refresh_cargo_lock_stages_the_lockfile_only_where_git_tracks_it() {
    let log = StageLogger::new("tag", Verbosity::Normal);
    let manifest = "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
    let stale_lock = "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.0.1\"\n";
    let package = |dir: &Path| {
        std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "").unwrap();
    };

    let bare = tempfile::tempdir().unwrap();
    package(bare.path());
    commit_all_in_a_new_repo(bare.path());
    assert!(
        refresh_cargo_lock(bare.path(), bare.path(), &log)
            .unwrap()
            .is_none(),
        "a repo with no lockfile has none to stage"
    );
    assert!(
        !bare.path().join("Cargo.lock").is_file(),
        "the refresh created a lockfile the repo does not commit"
    );

    let locked = tempfile::tempdir().unwrap();
    package(locked.path());
    std::fs::write(locked.path().join("Cargo.lock"), stale_lock).unwrap();
    commit_all_in_a_new_repo(locked.path());
    assert!(
        refresh_cargo_lock(locked.path(), locked.path(), &log)
            .unwrap()
            .as_deref()
            == Some("Cargo.lock"),
        "a committed lockfile must be refreshed and staged"
    );

    for ignored in [true, false] {
        let repo = tempfile::tempdir().unwrap();
        package(repo.path());
        if ignored {
            std::fs::write(repo.path().join(".gitignore"), "Cargo.lock\n").unwrap();
        }
        commit_all_in_a_new_repo(repo.path());
        std::fs::write(repo.path().join("Cargo.lock"), stale_lock).unwrap();
        let state = if ignored { "ignored" } else { "untracked" };
        let refreshed = refresh_cargo_lock(repo.path(), repo.path(), &log).unwrap();
        assert_eq!(
            refreshed.as_deref(),
            Some("Cargo.lock"),
            "an {state} lockfile is handed to the commit"
        );
        let lock = refreshed.unwrap();
        assert!(
            !anodizer_core::git::stage_and_commit_in(
                repo.path(),
                &[lock.as_str()],
                "bump",
                false,
                &log
            )
            .unwrap(),
            "an {state} lockfile alone makes no commit"
        );
        let tracked = anodizer_core::git::git_command_in(repo.path())
            .args(["ls-files", "--", "Cargo.lock"])
            .output()
            .unwrap();
        assert!(
            tracked.stdout.is_empty(),
            "an {state} lockfile stays out of the index"
        );
        assert!(
            std::fs::read_to_string(repo.path().join("Cargo.lock"))
                .unwrap()
                .contains("name = \"app\"\nversion = \"0.1.0\""),
            "the lockfile is still refreshed"
        );
    }

    // A crate that belongs to no Cargo workspace refreshes the lockfile
    // beside its own manifest, named under the project root.
    let repo = tempfile::tempdir().unwrap();
    let a = repo.path().join("a");
    std::fs::create_dir_all(a.join("src")).unwrap();
    std::fs::write(
        a.join("Cargo.toml"),
        "[package]\nname = \"a\"\nversion = \"1.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(a.join("src/lib.rs"), "").unwrap();
    std::fs::write(
        a.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    commit_all_in_a_new_repo(repo.path());
    assert_eq!(
        refresh_cargo_lock(repo.path(), &a, &log)
            .unwrap()
            .as_deref(),
        Some("a/Cargo.lock")
    );
    assert!(
        std::fs::read_to_string(a.join("Cargo.lock"))
            .unwrap()
            .contains("name = \"a\"\nversion = \"1.1.0\""),
        "the crate's own lockfile carries the bumped version"
    );
}

/// A `cargo update` that fails after the version writeback stops the bump
/// before its commit, naming the lockfile and carrying cargo's message, so a
/// tag never records a lockfile cargo did not refresh.
#[test]
fn a_lock_refresh_cargo_refuses_stops_the_bump_with_cargos_message() {
    let log = StageLogger::new("tag", Verbosity::Normal);
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join("src")).unwrap();
    std::fs::write(repo.path().join("src/lib.rs"), "").unwrap();
    std::fs::write(
        repo.path().join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.2.0\"\nedition = \"2024\"\n\n\
         [dependencies]\ngone = { path = \"../gone\" }\n",
    )
    .unwrap();
    std::fs::write(
        repo.path().join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    commit_all_in_a_new_repo(repo.path());
    let err = refresh_cargo_lock(repo.path(), repo.path(), &log)
        .expect_err("a refused refresh must stop the bump");
    let text = format!("{err:#}");
    assert!(
        text.contains("`cargo update --workspace` failed to refresh")
            && text.contains("so the bump is not committed")
            && text.contains("gone"),
        "{text}"
    );
}

/// A refusal `bump`'s writeback meets in the plan pass (a root manifest with
/// no `[workspace.package]` table) stops `bump --commit --dry-run` as it
/// stops the real run, with or without `--allow-dirty`, and nothing is
/// written; an error that is not deterministic is left to the real run.
#[test]
fn a_plan_pass_refusal_stops_a_bump_dry_run_as_it_stops_the_real_run() {
    let log = StageLogger::new("bump", Verbosity::Quiet);
    let repo = tempfile::tempdir().unwrap();
    let manifest = "[workspace]\nmembers = []\nresolver = \"2\"\n";
    std::fs::write(repo.path().join("Cargo.toml"), manifest).unwrap();
    commit_all_in_a_new_repo(repo.path());
    let root_manifest = repo.path().join("Cargo.toml");
    for dry_run in [true, false] {
        for allow_dirty in [false, true] {
            let case = format!("dry_run={dry_run} allow_dirty={allow_dirty}");
            let err = refuse_writes_over_edits(repo.path(), dry_run, allow_dirty, &log, |_| {
                crate::commands::bump::cargo_edit::rewrite_workspace_package_version(
                    &root_manifest,
                    "1.0.1",
                )
            })
            .expect_err(&case);
            assert!(
                anodizer_core::error_class::is_deterministic(&err),
                "{case}: {err:#}"
            );
            assert_eq!(
                format!("{err:#}"),
                "root Cargo.toml has no [workspace.package] table",
                "{case}"
            );
            assert_eq!(
                std::fs::read_to_string(&root_manifest).unwrap(),
                manifest,
                "{case}"
            );
        }
        refuse_writes_over_edits(repo.path(), dry_run, true, &log, |_| -> Result<()> {
            anyhow::bail!("a failure the real run meets again")
        })
        .unwrap_or_else(|err| panic!("dry_run={dry_run}: {err:#}"));
    }
}

/// The three ways the repo-level bump can find no version to write, each with
/// its own repair job and its own message — and each rendered on ONE line: a
/// `bail!` literal that carries its source indentation ships runs of spaces to
/// the terminal. The missing and versionless messages are compared whole; the
/// unparseable one embeds toml_edit's own diagnostic, so only the two halves
/// written here are compared.
#[test]
fn repo_level_bump_refuses_each_unusable_manifest_on_one_line() {
    let log = StageLogger::new("tag", Verbosity::Normal);
    // `exact` is the whole message where this file owns every byte of it; the
    // unparseable case is `(prefix, suffix)` because toml_edit's multi-line
    // diagnostic sits between the two halves this file writes.
    enum Expect {
        Exact(&'static str),
        Halves(&'static str, &'static str),
    }
    let cases: Vec<(&str, Option<&str>, Expect)> = vec![
        (
            "missing",
            None,
            Expect::Exact(
                "version_files: the repo-level bump must write 1.2.4 into Cargo.toml, but that \
                 manifest does not exist; create it, declare the crate under `crates:`, or drop \
                 the version_files enrollment",
            ),
        ),
        (
            "unparseable",
            Some("[package\nname = \"app\"\n"),
            Expect::Halves(
                "version_files: the repo-level bump must write 1.2.4 into Cargo.toml, but that \
                 manifest cannot be read:",
                "; fix the manifest, declare the crate under `crates:`, or drop the version_files \
                 enrollment",
            ),
        ),
        (
            "versionless",
            Some("[workspace]\nmembers = [\"crates/app\"]\n"),
            Expect::Exact(
                "version_files: the repo-level bump must write 1.2.4 into a manifest, but \
                 Cargo.toml declares no [package].version; give the manifest a version, \
                 declare the crate under `crates:`, or drop the version_files enrollment",
            ),
        ),
    ];

    for (shape, manifest, expect) in cases {
        let tmp = tempfile::tempdir().unwrap();
        if let Some(body) = manifest {
            std::fs::write(tmp.path().join("Cargo.toml"), body).unwrap();
        }
        let config = Config::default();
        let err = bump_repo_level(
            tmp.path(),
            &RepoLevelBump {
                manifest_dir: ".",
                files: &[anodizer_core::config::VersionFileEntry::Path(
                    "docs/install.md".to_string(),
                )],
                old_tag: "v1.2.3",
                new_version: "1.2.4",
                new_tag: "v1.2.4",
                project_name: "app",
                config: &config,
                changelog_enabled: false,
                dry_run: true,
                skip_ci_suffix: "",
            },
            &log,
        )
        .unwrap_err()
        .to_string();
        match expect {
            Expect::Exact(expected) => assert_eq!(err, expected, "{shape}"),
            Expect::Halves(prefix, suffix) => {
                assert!(
                    err.starts_with(prefix),
                    "{shape}: expected {prefix:?}, got {err:?}"
                );
                assert!(
                    err.ends_with(suffix),
                    "{shape}: expected the repair sentence {suffix:?}, got {err:?}"
                );
            }
        }
    }
}

/// The repo-level bump writes the manifest `check version-files` reads: the
/// repo root's when no crate is declared, the single declared crate's when one
/// is and it opted into `version_sync`.
#[test]
fn repo_level_manifest_dir_is_the_root_without_crates() {
    let config = anodizer_core::config::Config {
        project_name: "app".to_string(),
        version_files: Some(vec![vf("README.md")]),
        ..Default::default()
    };
    assert_eq!(repo_level_manifest_dir(&config), Some(".".to_string()));
}

#[test]
fn repo_level_manifest_dir_is_a_lone_version_synced_crate() {
    let config = anodizer_core::config::Config {
        project_name: "app".to_string(),
        crates: vec![anodizer_core::config::CrateConfig {
            name: "app".to_string(),
            path: "crates/app".to_string(),
            version_sync: Some(anodizer_core::config::VersionSyncConfig {
                enabled: Some(true),
                mode: None,
            }),
            ..Default::default()
        }],
        version_files: Some(vec![vf("README.md")]),
        ..Default::default()
    };
    assert_eq!(
        repo_level_manifest_dir(&config),
        Some("crates/app".to_string())
    );
}

/// No `version_sync` opt-in, no manifest write — and the arm then leaves the
/// enrolled files alone too, exactly as `--crate` does.
#[test]
fn repo_level_manifest_dir_is_none_without_version_sync() {
    let config = anodizer_core::config::Config {
        project_name: "app".to_string(),
        crates: vec![anodizer_core::config::CrateConfig {
            name: "app".to_string(),
            path: "crates/app".to_string(),
            ..Default::default()
        }],
        version_files: Some(vec![vf("README.md")]),
        ..Default::default()
    };
    assert_eq!(repo_level_manifest_dir(&config), None);
}

/// Several declared crates dispatch to the lockstep or per-crate engine, each
/// of which bumps its own manifests.
#[test]
fn repo_level_manifest_dir_is_none_with_several_crates() {
    let crate_cfg = |name: &str| anodizer_core::config::CrateConfig {
        name: name.to_string(),
        path: format!("crates/{name}"),
        ..Default::default()
    };
    let config = anodizer_core::config::Config {
        project_name: "app".to_string(),
        crates: vec![crate_cfg("a"), crate_cfg("b")],
        version_files: Some(vec![vf("README.md")]),
        ..Default::default()
    };
    assert_eq!(repo_level_manifest_dir(&config), None);
}

/// A crate's own `version_files` wins over the top-level list — the same
/// precedence `resolve_version_files` gives `check version-files`.
#[test]
fn top_level_version_files_yield_to_a_crates_own_list() {
    let config = anodizer_core::config::Config {
        project_name: "app".to_string(),
        crates: vec![anodizer_core::config::CrateConfig {
            name: "app".to_string(),
            path: "crates/app".to_string(),
            version_files: Some(vec![vf("OWN.md")]),
            ..Default::default()
        }],
        version_files: Some(vec![vf("README.md")]),
        ..Default::default()
    };
    assert_eq!(top_level_version_files(&config), vec![vf("OWN.md")]);
}

/// Several declared crates reach the lockstep or per-crate engine, each of
/// which resolves its own list; planning the top-level list here too would
/// sweep the same files twice in one bump.
#[test]
fn top_level_version_files_are_empty_when_several_crates_are_declared() {
    let crate_cfg = |name: &str| anodizer_core::config::CrateConfig {
        name: name.to_string(),
        path: format!("crates/{name}"),
        ..Default::default()
    };
    let config = anodizer_core::config::Config {
        project_name: "app".to_string(),
        crates: vec![crate_cfg("a"), crate_cfg("b")],
        version_files: Some(vec![vf("README.md")]),
        ..Default::default()
    };
    assert!(top_level_version_files(&config).is_empty());
}

#[test]
fn plan_version_files_rewrites_skips_group_with_no_old_version() {
    // A first-tag group (old_version=None) has nothing to rewrite from.
    let groups = vec![group_result(
        &["new"],
        &[("new-v0.1.0", "m")],
        &[("crates/new", "0.1.0")],
        None,
        None,
        vec![vec![vf("VERSION")]],
    )];
    let plan = plan_version_files_rewrites(&groups).unwrap();
    assert!(plan.is_empty());
}

/// The version-files page quotes what `anodizer tag` and
/// `anodizer check version-files` print, so a reworded warning, finding or
/// bail leaves the page showing a line the binary no longer produces. Each
/// documented situation is reproduced on a temporary repo and the page's
/// lines have to be exactly what the real code emitted.
#[test]
fn the_lines_quoted_in_the_version_files_docs_are_what_the_commands_produce() {
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("general/version-files.md");
    let quoted = |label: &str| -> Vec<String> {
        page.lines()
            .filter_map(|line| line.trim_start().strip_prefix(label))
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let warnings = quoted("Warning ");
    let errors = quoted("Error ");

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let write = |rel: &str, body: &str| {
        let at = root.join(rel);
        std::fs::create_dir_all(at.parent().expect("parent")).expect("mkdir");
        std::fs::write(at, body).expect("write fixture");
    };

    // A bare enrollment whose file never carried the old version: warned, and
    // the tag run continues.
    write(
        "docs/install.md",
        "curl -sSfL https://example.invalid/i.sh\n",
    );
    let (log, capture) = StageLogger::with_capture("tag", Verbosity::Normal);
    version_plan::rewrite_and_stage_version_files(
        root,
        &[FileRewrite {
            path: "docs/install.md".to_string(),
            anchor: None,
            old: "0.1.0".to_string(),
            new: "0.2.0".to_string(),
            owner: "myapp".to_string(),
        }],
        false,
        &log,
    )
    .expect("a bare zero-match entry warns rather than failing");

    // An anchored enrollment that selects no region: refused before any file
    // is written.
    write(
        "chart/cfgd/values.yaml",
        "csi:\n  image: other/image:1.0.0\n",
    );
    let anchored = version_plan::rewrite_and_stage_version_files(
        root,
        &[FileRewrite {
            path: "chart/cfgd/values.yaml".to_string(),
            anchor: Some(r"csi:\s+image:.*:v{version}".to_string()),
            old: "0.7.0".to_string(),
            new: "0.8.0".to_string(),
            owner: "cfgd-csi".to_string(),
        }],
        false,
        &log,
    )
    .expect_err("an anchored entry matching nothing fails the tag");

    // The drift guard over an enrolled chart that no longer carries the
    // crate's declared version.
    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/myapp\"]\nresolver = \"2\"\n",
    );
    write(
        "crates/myapp/Cargo.toml",
        "[package]\nname = \"myapp\"\nversion = \"0.2.0\"\nedition = \"2024\"\n",
    );
    write("crates/myapp/src/lib.rs", "");
    write(
        "charts/myapp/Chart.yaml",
        "version: 0.1.0\nappVersion: v0.1.0\n",
    );
    let config: Config = serde_yaml_ng::from_str(
        "project_name: myapp\n\
         crates:\n  - name: myapp\n    path: crates/myapp\n    \
         tag_template: \"v{{ .Version }}\"\n    version_files:\n      \
         - charts/myapp/Chart.yaml\n",
    )
    .expect("the loader accepts the fixture config");
    let (guard_log, guard_capture) = StageLogger::with_capture("check", Verbosity::Normal);
    let stale = crate::commands::check::version_files::run_guard(&config, root, &guard_log)
        .expect_err("a drifted enrollment fails the guard");

    let mut produced_errors: Vec<String> = guard_capture
        .all_messages()
        .into_iter()
        .filter(|(level, _)| *level == anodizer_core::log::LogLevel::Error)
        .map(|(_, message)| message)
        .collect();
    produced_errors.push(format!("{stale:#}"));
    produced_errors.push(format!("{anchored:#}"));

    assert_eq!(
        warnings,
        capture.warn_messages(),
        "the page's Warning lines"
    );
    assert_eq!(errors, produced_errors, "the page's Error lines");
    assert_eq!(warnings.len(), 1, "the warnings the page quotes");
    assert_eq!(errors.len(), 3, "the errors the page quotes");
}

/// The changelog page quotes the refusal a shared tag prefix over divergent
/// crate versions raises. The page's own two-crate example is built on a
/// temporary workspace and the produced refusal compared with the page, so a
/// reworded message leaves the docs showing a line the binary no longer
/// prints.
#[test]
fn the_refusal_quoted_in_the_changelog_docs_is_what_the_guard_produces() {
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("more/changelog.md");
    let quoted: Vec<String> = page
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("Error "))
        .filter(|line| !line.contains('\u{2026}'))
        .map(str::to_string)
        .collect();

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let member = |rel: &str, name: &str, version: &str| {
        let dir = root.join(rel);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\n"),
        )
        .expect("write manifest");
    };
    member("crates/core", "core", "0.2.0");
    member("crates/cli", "cli", "0.3.0");

    let shared = |name: &str, path: &str| CrateConfig {
        name: name.to_string(),
        path: path.to_string(),
        tag_template: Some("v{{ Version }}".to_string()),
        ..Default::default()
    };
    let err = repo_shape::check_shared_prefix_version_coherence(
        &[shared("core", "crates/core"), shared("cli", "crates/cli")],
        root,
        None,
    )
    .expect_err("one shared prefix cannot carry two versions");

    assert_eq!(quoted.len(), 1, "the refusals the page quotes");
    assert_eq!(quoted[0], format!("{err:#}"));
}

/// The monorepo page and the changelog page carry one table of workspace
/// shapes, so the two cannot describe a shape two ways.
#[test]
fn the_workspace_shapes_table_is_the_same_on_the_monorepo_and_changelog_pages() {
    let table = |page: &str| -> Vec<String> {
        anodizer_core::test_helpers::docs_pages::read_docs_page(page)
            .lines()
            .skip_while(|l| !l.starts_with("| Shape | Config signal |"))
            .take_while(|l| l.starts_with('|'))
            .map(str::to_string)
            .collect()
    };
    let monorepo = table("advanced/monorepo.md");
    assert_eq!(
        monorepo.len(),
        7,
        "header, rule and five shapes: {monorepo:#?}"
    );
    assert_eq!(monorepo, table("more/changelog.md"));
    assert!(
        monorepo.iter().any(|l| l.starts_with("| **Multi-track** |")
            && l.contains("at least one crate writes its own `[package].version`")),
        "{monorepo:#?}"
    );
}

/// Bodies of `tag` and `bump` that may fail with an unclassed error, each as
/// (path suffix, function, reason).
const UNCLASSED_FAILURES: &[(&str, &str, &str)] = &[(
    "cli/src/commands/tag/mod.rs",
    "refresh_cargo_lock",
    "`cargo update` failing after the writeback wrote the manifests: a network or registry failure may pass on a second run",
)];

/// Every bare `bail!` / `anyhow!` / `ensure!` among `bodies`, and every
/// `.context(` / `.with_context(` on a value a method returns as an
/// `Option` (`.get(..)`, `.and_then(..)`, `.as_table_mut()`, …), which
/// builds a new error with no class just as `bail!` does, as (function, the
/// call). A `.context(` on a `Result` wraps an error that keeps its class
/// and is not counted.
fn unclassed_failures(bodies: &[String]) -> Vec<(String, String)> {
    let call = anodizer_core::test_helpers::test_sources::cached_regex(
        r"(?:^|[^\w:.])(?:anyhow::)?(bail|anyhow|ensure)!\(|\.(?:and_then|get|get_mut|as_table|as_table_mut|as_str|as_array|as_array_mut|as_integer|as_bool|first|last|next|find|find_map|parent|file_name|file_stem|strip_prefix|strip_suffix|split_once|checked_add|checked_sub|pop|max|min|position|nth|filter|ok|cloned|copied)\((?:[^()]|\((?:[^()]|\([^()]*\))*\))*\)\s*\.(context|with_context)\(",
    );
    let name = anodizer_core::test_helpers::test_sources::cached_regex(r"\bfn\s+(\w+)");
    let mut found = Vec::new();
    for body in bodies {
        let code = anodizer_core::test_helpers::test_sources::without_comments_or_literals(body);
        let Some(fn_name) = name.captures(&code).map(|c| c[1].to_string()) else {
            continue;
        };
        for c in call.captures_iter(&code) {
            let shown = match (c.get(1), c.get(2)) {
                (Some(m), _) => format!("{}!", m.as_str()),
                (_, Some(m)) => format!(".{}(", m.as_str()),
                _ => unreachable!("the pattern captures one of the two"),
            };
            found.push((fn_name.clone(), shown));
        }
    }
    found
}

#[test]
fn every_tag_and_bump_refusal_exits_deterministic() {
    use anodizer_core::test_helpers::test_sources::{function_bodies, production_corpus};
    let mut seen = std::collections::BTreeSet::new();
    let mut offenders = Vec::new();
    let mut read = 0;
    for source in production_corpus() {
        let path = source.path.to_string_lossy().replace('\\', "/");
        let in_scope = (path.contains("cli/src/commands/tag/") && !path.contains("/rollback/"))
            || path.contains("cli/src/commands/bump/");
        if !in_scope {
            continue;
        }
        read += 1;
        for (func, call) in unclassed_failures(&source.bodies) {
            match UNCLASSED_FAILURES
                .iter()
                .find(|(p, f, _)| path.ends_with(p) && *f == func)
            {
                Some(entry) => {
                    seen.insert(entry.1);
                }
                None => offenders.push(format!("{path}: {func}: {call}")),
            }
        }
    }
    assert!(read >= 15, "read only {read} tag and bump sources");
    assert!(
        offenders.is_empty(),
        "a refusal of tag or bump stops the run before anything is written, so it exits 2: \
         write it with refuse!/refusal! (crates/cli/src/commands/mod.rs), or list it in \
         UNCLASSED_FAILURES with its reason:\n{}",
        offenders.join("\n")
    );
    for (p, f, _) in UNCLASSED_FAILURES {
        assert!(seen.contains(f), "stale UNCLASSED_FAILURES entry {p} {f}");
    }
    // The matcher, both ways.
    let fixture = function_bodies(
        "fn a() {\n    bail!(\"x\")\n}\nfn b() {\n    anyhow::anyhow!(\"y\");\n}\nfn c() {\n    refuse!(\"z\");\n    let s = \"bail!(\";\n}\nfn d() {\n    x.bail!(1)\n}\n\
         fn e() {\n    ensure!(ok, \"e\");\n}\n\
         fn f() {\n    let w = doc.get_mut(\"workspace\").and_then(|w| w.as_table_mut()).context(\"no table\")?;\n}\n\
         fn g() {\n    let v = m.get(\"k\")\n        .with_context(|| format!(\"no {k}\"))?;\n}\n\
         fn h() {\n    std::fs::read(p).context(\"read\")?;\n    m.get(\"k\").ok_or_else(|| refusal!(\"no k\"))?;\n}\n",
    );
    assert_eq!(
        unclassed_failures(&fixture),
        vec![
            ("a".to_string(), "bail!".to_string()),
            ("b".to_string(), "anyhow!".to_string()),
            ("e".to_string(), "ensure!".to_string()),
            ("f".to_string(), ".context(".to_string()),
            ("g".to_string(), ".with_context(".to_string()),
        ]
    );
}

/// The `part=` table on the auto-tagging page lists every value `tag`
/// prints: each `Chosen` part and `none`. The match below has no wildcard,
/// so a new way of choosing a version fails to compile until it is listed.
#[test]
fn the_part_table_on_the_auto_tagging_page_lists_every_part_tag_prints() {
    let every = [
        Chosen::Bump(BumpKind::Major),
        Chosen::Bump(BumpKind::Minor),
        Chosen::Bump(BumpKind::Patch),
        Chosen::Initial,
        Chosen::Custom,
        Chosen::Manifest,
    ];
    for chosen in every {
        match chosen {
            Chosen::Bump(_) | Chosen::Initial | Chosen::Custom | Chosen::Manifest => {}
        }
    }
    let mut printed: Vec<String> = every.iter().map(|c| c.part()).collect();
    printed.push("none".to_string());
    printed.sort();

    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/auto-tagging.md");
    let mut in_table = false;
    let mut listed: Vec<String> = Vec::new();
    for line in page.lines() {
        if line.starts_with("| `part=` |") {
            in_table = true;
            continue;
        }
        if !in_table || line.starts_with("|---") {
            continue;
        }
        let Some(cell) = line.strip_prefix('|').and_then(|l| l.split('|').next()) else {
            break;
        };
        listed.extend(cell.split('`').skip(1).step_by(2).map(str::to_string));
    }
    listed.sort();
    assert_eq!(listed, printed, "the page's part= table");
}
