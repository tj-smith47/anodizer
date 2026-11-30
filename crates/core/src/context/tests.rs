use super::skip::NON_PUBLISHER_RELEASE_SKIPS;
use super::*;
use crate::config::Config;
use crate::git::{GitInfo, SemVer};
use crate::test_helpers::env::{EnvGuard, env_mutex};
use std::collections::{BTreeMap, BTreeSet};

/// A `StageLogger` built via `Context::logger` before a secret is issued
/// into `env_source` (e.g. crates.io Trusted Publishing overlaying
/// `CARGO_REGISTRY_TOKEN` mid-run via `begin_cargo_trusted_publishing`)
/// must still redact that secret: the logger holds a live handle to the
/// context's redaction table, not a frozen construction-time snapshot.
#[test]
fn stage_logger_redacts_secret_issued_after_construction() {
    let mut ctx = Context::new(Config::default(), ContextOptions::default());
    ctx.set_env_source(crate::MapEnvSource::new());
    let log = ctx.logger("cargo");

    ctx.set_env_source(crate::MapEnvSource::new().with("SOMETHING_TOKEN", "supersecret123"));

    let redacted = log.redact("publish failed: token=supersecret123 rejected");
    assert!(
        !redacted.contains("supersecret123"),
        "logger built before the secret is added must still redact it: {redacted}"
    );
    assert!(
        redacted.contains("$SOMETHING_TOKEN"),
        "redacted output should substitute the env-var name: {redacted}"
    );
}

/// `env_for_redact` must honor an injected/sealed `env_source` instead of
/// unconditionally reading `std::env::vars()` — otherwise a hermetic test
/// that seals its env can still leak an unrelated real ambient
/// secret-suffixed var into a `StageLogger`'s redaction table (silently
/// masking substrings of literal test fixture text that happen to
/// collide with the ambient value).
#[test]
fn env_for_redact_honors_injected_env_source_not_real_process_env() {
    let _g = env_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let key = "ANODIZER_T3_ENV_REDACT_FIXTURE_TOKEN";
    let _env = EnvGuard::set(key, "should-not-leak");

    let mut ctx = Context::new(Config::default(), ContextOptions::default());
    ctx.set_env_source(crate::MapEnvSource::new());
    let log = ctx.logger("test");
    let redacted = log.redact("value=should-not-leak");

    assert_eq!(
        redacted, "value=should-not-leak",
        "a sealed env_source must not let the real ambient var mask this literal value"
    );
}

/// `VALID_RELEASE_SKIPS` MUST recognize every publisher token. Driven off
/// [`PublisherKind::iter`] so a newly added publisher that is not folded
/// into the `--skip` vocabulary fails immediately. Holds the nine tokens
/// that had silently dropped out of the former hand-maintained literal.
#[test]
fn valid_release_skips_is_superset_of_every_publisher_token() {
    let skips: BTreeSet<&str> = VALID_RELEASE_SKIPS.iter().copied().collect();
    for k in PublisherKind::iter() {
        assert!(
            skips.contains(k.token()),
            "VALID_RELEASE_SKIPS missing publisher token `{}` — `--skip={}` would be \
             silently rejected",
            k.token(),
            k.token(),
        );
    }
    for previously_missing in [
        "npm",
        "gemfury",
        "cloudsmith",
        "artifactory",
        "uploads",
        "dockerhub",
        "mcp",
        "schemastore",
        "upstream-aur",
    ] {
        assert!(
            skips.contains(previously_missing),
            "publisher token `{previously_missing}` (one of the nine that had dropped out \
             of the old literal) is still not a recognized --skip value"
        );
    }
}

/// The non-publisher half of the vocabulary must stay disjoint from the
/// publisher tokens, so the union has a single, unambiguous owner per
/// token. (`snapcraft`/`snapcraft-publish` and `release`/`github-release`
/// are the deliberately-distinct stage-vs-publisher pairs.)
#[test]
fn non_publisher_release_skips_disjoint_from_publisher_tokens() {
    let publisher_tokens: BTreeSet<&str> =
        PublisherKind::iter().map(PublisherKind::token).collect();
    for stage in NON_PUBLISHER_RELEASE_SKIPS {
        assert!(
            !publisher_tokens.contains(stage),
            "`{stage}` is listed in NON_PUBLISHER_RELEASE_SKIPS but is also a publisher token"
        );
    }
}

/// By construction: the token set `anodizer vocabulary` emits equals
/// [`VALID_RELEASE_SKIPS`] exactly — same members, no duplicates. Both are
/// derived from the same SSOT ([`NON_PUBLISHER_RELEASE_SKIPS`] ∪
/// [`PublisherKind::iter`]), so a newly added publisher or stage token
/// flows into both at once; this test checks that they never diverge.
#[test]
fn release_skip_vocabulary_token_set_equals_valid_release_skips() {
    let vocab = release_skip_vocabulary();
    let emitted: BTreeSet<&str> = vocab.iter().map(|t| t.token).collect();
    let valid: BTreeSet<&str> = VALID_RELEASE_SKIPS.iter().copied().collect();
    assert_eq!(
        emitted, valid,
        "`anodizer vocabulary` token set drifted from VALID_RELEASE_SKIPS"
    );
    assert_eq!(
        vocab.len(),
        emitted.len(),
        "release_skip_vocabulary emitted a duplicate token"
    );
}

/// Each vocabulary entry classifies itself consistently with the SSOT:
/// publisher entries carry [`PublisherKind::is_publish_stage`]; the
/// non-publisher stage tokens are never marked as publishers or publish
/// stages.
#[test]
fn release_skip_vocabulary_flags_match_publisher_kind() {
    let vocab = release_skip_vocabulary();
    for entry in &vocab {
        if entry.is_publisher {
            let kind = PublisherKind::iter()
                .find(|k| k.token() == entry.token)
                .unwrap_or_else(|| panic!("publisher entry `{}` has no kind", entry.token));
            assert_eq!(
                entry.is_publish_stage,
                kind.is_publish_stage(),
                "is_publish_stage for `{}` drifted from PublisherKind",
                entry.token
            );
        } else {
            assert!(
                !entry.is_publish_stage,
                "non-publisher token `{}` must not be a publish stage",
                entry.token
            );
            assert!(
                NON_PUBLISHER_RELEASE_SKIPS.contains(&entry.token)
                    || ROOT_HOOK_LANE_SKIPS.contains(&entry.token),
                "non-publisher entry `{}` is in neither NON_PUBLISHER_RELEASE_SKIPS \
                 nor ROOT_HOOK_LANE_SKIPS",
                entry.token
            );
        }
    }
}

/// Every root hook lane is a `--skip` token on BOTH commands, so a caller's
/// one skip list works on whichever command a job runs. The lane half of
/// each vocabulary is the same slice, which is what keeps them from drifting
/// apart one token at a time.
#[test]
fn both_skip_vocabularies_carry_every_root_hook_lane() {
    for lane in ROOT_HOOK_LANE_SKIPS {
        assert!(
            VALID_RELEASE_SKIPS.contains(lane),
            "`release --skip={lane}` would be rejected"
        );
        assert!(
            VALID_BUILD_SKIPS.contains(lane),
            "`build --skip={lane}` would be rejected"
        );
    }
    assert_eq!(
        ROOT_HOOK_LANE_SKIPS,
        &["before", "after", "always", "on-error"],
        "the lane tokens are part of the published CLI; changing one is a breaking change \
         for every consumer scripting against it"
    );
}

/// A `--skip` token that names nothing must be a hard error, never a silent
/// no-op: an ignored token means the operator's suppression request quietly
/// did not happen.
///
/// `pre-hooks` / `post-hooks` are checked by name. They were in the `build`
/// vocabulary while nothing in the codebase read either one, so passing them
/// was accepted and did nothing at all.
#[test]
fn unknown_skip_tokens_are_rejected_by_both_vocabularies() {
    for token in ["pre-hooks", "post-hooks", "on_error", "not-a-lane"] {
        let value = vec![token.to_string()];
        let build_err = validate_skip_values(&value, &VALID_BUILD_SKIPS)
            .expect_err("build must reject an unknown --skip token");
        assert!(
            build_err.contains(token),
            "the build error must name the offending token: {build_err}"
        );
        let release_err = validate_skip_values(&value, &VALID_RELEASE_SKIPS)
            .expect_err("release must reject an unknown --skip token");
        assert!(
            release_err.contains(token),
            "the release error must name the offending token: {release_err}"
        );
    }
}

/// The `build` vocabulary stays narrow on purpose: beyond the shared hook
/// lanes it holds only gates `anodizer build`'s own code consults, so a
/// token it accepts is a token that does something.
#[test]
fn build_skip_vocabulary_is_lanes_plus_the_gates_build_reads() {
    let expected: BTreeSet<&str> = ROOT_HOOK_LANE_SKIPS
        .iter()
        .copied()
        .chain(["validate", "sign", "notarize"])
        .collect();
    let actual: BTreeSet<&str> = VALID_BUILD_SKIPS.iter().copied().collect();
    assert_eq!(expected, actual);
}

fn make_git_info(dirty: bool, prerelease: Option<&str>) -> GitInfo {
    let tag = match prerelease {
        Some(pre) => format!("v1.2.3-{pre}"),
        None => "v1.2.3".to_string(),
    };
    GitInfo {
        tag,
        tag_source: crate::git::TagSource::default(),
        commit: "abc123def456abc123def456abc123def456abc1".to_string(),
        short_commit: "abc123d".to_string(),
        branch: "main".to_string(),
        dirty,
        semver: SemVer {
            major: 1,
            minor: 2,
            patch: 3,
            prerelease: prerelease.map(|s| s.to_string()),
            build_metadata: None,
            text: None,
        },
        commit_date: "2026-03-25T10:30:00+00:00".to_string(),
        commit_timestamp: "1774463400".to_string(),
        previous_tag: Some("v1.2.2".to_string()),
        remote_url: "https://github.com/test/repo.git".to_string(),
        summary: "v1.2.3-0-gabc123d".to_string(),
        tag_subject: "Release v1.2.3".to_string(),
        tag_contents: "Release v1.2.3\n\nFull release notes here.".to_string(),
        tag_body: "Full release notes here.".to_string(),
        first_commit: None,
    }
}

#[test]
fn test_context_template_vars() {
    let mut config = Config::default();
    config.project_name = "test-project".to_string();
    let ctx = Context::new(config, ContextOptions::default());
    assert_eq!(
        ctx.template_vars().get("ProjectName"),
        Some(&"test-project".to_string())
    );
}

#[test]
fn validate_skip_values_hint_dedups_overlapping_vocabulary() {
    // The release skip vocabulary is `VALID_RELEASE_SKIPS ++ publisher
    // names`, which legitimately overlap. A bad token must report a hint
    // listing each valid option exactly ONCE, in first-seen order, without the
    // duplicates a raw `valid.join(", ")` produces.
    let valid = ["homebrew", "cargo", "npm", "homebrew", "cargo", "uploads"];
    let err = validate_skip_values(&["bogus".to_string()], &valid).unwrap_err();
    let opts = err
        .split("Valid options: ")
        .nth(1)
        .expect("hint must carry a Valid options list");
    assert_eq!(
        opts, "homebrew, cargo, npm, uploads",
        "valid options must be de-duplicated in first-seen order"
    );
}

#[test]
fn validate_skip_values_dedups_repeated_invalid_tokens() {
    // The token must not be a substring of any valid option, or `matches`
    // would count the valid-options hint too (`uploads` contains `upload`).
    let err = validate_skip_values(
        &["bogusxyz".to_string(), "bogusxyz".to_string()],
        &VALID_RELEASE_SKIPS,
    )
    .unwrap_err();
    assert_eq!(
        err.matches("bogusxyz").count(),
        1,
        "a repeated invalid token must be reported once: {err}"
    );
}

#[test]
fn test_context_should_skip() {
    let config = Config::default();
    let opts = ContextOptions {
        skip_stages: vec!["publish".to_string(), "announce".to_string()],
        ..Default::default()
    };
    let ctx = Context::new(config, opts);
    assert!(ctx.should_skip("publish"));
    assert!(ctx.should_skip("announce"));
    assert!(!ctx.should_skip("build"));
}

#[test]
fn publisher_deselected_empty_selectors_runs_everything() {
    let ctx = Context::new(Config::default(), ContextOptions::default());
    assert!(!ctx.publisher_deselected("npm"));
    assert!(!ctx.publisher_deselected("cargo"));
    assert!(!ctx.publisher_deselected("anything"));
}

#[test]
fn publisher_deselected_skip_denylists() {
    let opts = ContextOptions {
        skip_stages: vec!["npm".to_string()],
        ..Default::default()
    };
    let ctx = Context::new(Config::default(), opts);
    assert!(ctx.publisher_deselected("npm"));
    assert!(!ctx.publisher_deselected("cargo"));
}

#[test]
fn publisher_deselected_allowlist_excludes_unlisted() {
    let opts = ContextOptions {
        publisher_allowlist: vec!["cargo".to_string()],
        ..Default::default()
    };
    let ctx = Context::new(Config::default(), opts);
    assert!(!ctx.publisher_deselected("cargo"));
    assert!(ctx.publisher_deselected("npm"));
}

#[test]
fn publisher_deselected_skip_wins_over_allowlist() {
    let opts = ContextOptions {
        skip_stages: vec!["cargo".to_string()],
        publisher_allowlist: vec!["cargo".to_string()],
        ..Default::default()
    };
    let ctx = Context::new(Config::default(), opts);
    assert!(ctx.publisher_deselected("cargo"));
}

#[test]
fn any_publisher_selected_matches_deselection_dual() {
    let opts = ContextOptions {
        publisher_allowlist: vec!["cargo".to_string()],
        ..Default::default()
    };
    let ctx = Context::new(Config::default(), opts);
    assert!(ctx.any_publisher_selected(&["npm", "cargo"]));
    assert!(!ctx.any_publisher_selected(&["npm", "blob"]));
    assert!(!ctx.any_publisher_selected(&[]));
}

#[test]
fn test_context_render_template() {
    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    let ctx = Context::new(config, ContextOptions::default());
    let result = ctx.render_template("{{ .ProjectName }}-release").unwrap();
    assert_eq!(result, "myapp-release");
}

#[test]
fn test_populate_git_vars_sets_all_expected_vars() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    let v = ctx.template_vars();
    assert_eq!(v.get("Tag"), Some(&"v1.2.3".to_string()));
    assert_eq!(v.get("Version"), Some(&"1.2.3".to_string()));
    assert_eq!(v.get("RawVersion"), Some(&"1.2.3".to_string()));
    assert_eq!(v.get("Major"), Some(&"1".to_string()));
    assert_eq!(v.get("Minor"), Some(&"2".to_string()));
    assert_eq!(v.get("Patch"), Some(&"3".to_string()));
    assert_eq!(v.get("Prerelease"), Some(&"".to_string()));
    assert_eq!(
        v.get("FullCommit"),
        Some(&"abc123def456abc123def456abc123def456abc1".to_string())
    );
    assert_eq!(v.get("ShortCommit"), Some(&"abc123d".to_string()));
    assert_eq!(v.get("Branch"), Some(&"main".to_string()));
    assert_eq!(
        v.get("CommitDate"),
        Some(&"2026-03-25T10:30:00+00:00".to_string())
    );
    assert_eq!(v.get("CommitTimestamp"), Some(&"1774463400".to_string()));
    assert_eq!(v.get("PreviousTag"), Some(&"v1.2.2".to_string()));
    // Base mirrors the numeric base semver, set before any
    // snapshot/nightly version templating overwrites Version.
    assert_eq!(v.get("Base"), Some(&"1.2.3".to_string()));
}

#[test]
fn test_nightly_build_defaults_to_zero_without_git_info() {
    // No git_info (synthetic snapshot/scratch build): NightlyBuild must
    // render as "0" so version_templates referencing it never fail.
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = None;
    ctx.populate_git_vars();
    assert_eq!(
        ctx.template_vars().get_structured("NightlyBuild"),
        Some(&serde_json::Value::from(0u64))
    );
}

#[test]
fn test_commit_is_alias_for_full_commit() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    let v = ctx.template_vars();
    assert_eq!(v.get("Commit"), v.get("FullCommit"));
}

#[test]
fn test_populate_git_vars_prerelease() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, Some("rc.1")));
    ctx.populate_git_vars();

    let v = ctx.template_vars();
    assert_eq!(v.get("Version"), Some(&"1.2.3-rc.1".to_string()));
    assert_eq!(v.get("RawVersion"), Some(&"1.2.3".to_string()));
    assert_eq!(v.get("Prerelease"), Some(&"rc.1".to_string()));
}

#[test]
fn test_build_metadata_template_var() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    let mut info = make_git_info(false, None);
    info.tag = "v1.2.3+build.42".to_string();
    info.semver.build_metadata = Some("build.42".to_string());
    ctx.git_info = Some(info);
    ctx.populate_git_vars();

    let v = ctx.template_vars();
    assert_eq!(v.get("BuildMetadata"), Some(&"build.42".to_string()));
    // Version should include build metadata (strip v prefix only)
    assert_eq!(v.get("Version"), Some(&"1.2.3+build.42".to_string()));
}

#[test]
fn test_build_metadata_empty_when_none() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get("BuildMetadata"),
        Some(&"".to_string())
    );
}

#[test]
fn test_populate_git_vars_monorepo_prefixed_tag() {
    // Workspace tags like "core-v0.3.2" should produce Version="0.3.2",
    // not "core-v0.3.2" (which breaks RPM Version fields and templates).
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    let mut info = make_git_info(false, None);
    info.tag = "core-v0.3.2".to_string();
    info.semver = SemVer {
        major: 0,
        minor: 3,
        patch: 2,
        prerelease: None,
        build_metadata: None,
        text: None,
    };
    ctx.git_info = Some(info);
    ctx.populate_git_vars();

    let v = ctx.template_vars();
    assert_eq!(v.get("Tag"), Some(&"core-v0.3.2".to_string()));
    assert_eq!(v.get("Version"), Some(&"0.3.2".to_string()));
    assert_eq!(v.get("RawVersion"), Some(&"0.3.2".to_string()));
    assert_eq!(v.get("Major"), Some(&"0".to_string()));
    assert_eq!(v.get("Minor"), Some(&"3".to_string()));
    assert_eq!(v.get("Patch"), Some(&"2".to_string()));
}

#[test]
fn test_populate_git_vars_monorepo_prefixed_tag_with_prerelease() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    let mut info = make_git_info(false, None);
    info.tag = "operator-v1.0.0-rc.1".to_string();
    info.semver = SemVer {
        major: 1,
        minor: 0,
        patch: 0,
        prerelease: Some("rc.1".to_string()),
        build_metadata: None,
        text: None,
    };
    ctx.git_info = Some(info);
    ctx.populate_git_vars();

    let v = ctx.template_vars();
    assert_eq!(v.get("Tag"), Some(&"operator-v1.0.0-rc.1".to_string()));
    assert_eq!(v.get("Version"), Some(&"1.0.0-rc.1".to_string()));
    assert_eq!(v.get("RawVersion"), Some(&"1.0.0".to_string()));
}

#[test]
fn test_git_tree_state_clean() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    let v = ctx.template_vars();
    assert_eq!(
        v.get_structured("IsGitDirty"),
        Some(&serde_json::Value::Bool(false))
    );
    assert_eq!(v.get("GitTreeState"), Some(&"clean".to_string()));
}

#[test]
fn test_git_tree_state_dirty() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(true, None));
    ctx.populate_git_vars();

    let v = ctx.template_vars();
    assert_eq!(
        v.get_structured("IsGitDirty"),
        Some(&serde_json::Value::Bool(true))
    );
    assert_eq!(v.get("GitTreeState"), Some(&"dirty".to_string()));
}

/// An apostrophe in the branch is rendered as written, never HTML-escaped
/// or stripped.
#[test]
fn a_branch_apostrophe_renders_unchanged() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    let mut info = make_git_info(false, None);
    info.branch = "feature/o'brien".to_string();
    ctx.git_info = Some(info);
    ctx.populate_git_vars();
    let rendered = ctx.render_template("{{ Branch }}").unwrap();
    assert_eq!(rendered, "feature/o'brien");
}

#[test]
fn test_is_snapshot_reflects_context_options() {
    let config = Config::default();
    let opts = ContextOptions {
        snapshot: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsSnapshot"),
        Some(&serde_json::Value::Bool(true))
    );

    // Non-snapshot
    let config2 = Config::default();
    let opts2 = ContextOptions {
        snapshot: false,
        ..Default::default()
    };
    let mut ctx2 = Context::new(config2, opts2);
    ctx2.git_info = Some(make_git_info(false, None));
    ctx2.populate_git_vars();

    assert_eq!(
        ctx2.template_vars().get_structured("IsSnapshot"),
        Some(&serde_json::Value::Bool(false))
    );
}

#[test]
fn test_is_draft_defaults_to_false() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsDraft"),
        Some(&serde_json::Value::Bool(false))
    );
}

#[test]
fn test_previous_tag_empty_when_none() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    let mut info = make_git_info(false, None);
    info.previous_tag = None;
    ctx.git_info = Some(info);
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get("PreviousTag"),
        Some(&"".to_string())
    );
}

/// Regression: `populate_time_vars` MUST derive `Date` / `Timestamp` /
/// `Now` (and the calendar fields) from `SOURCE_DATE_EPOCH` when the
/// env var is set — the standard reproducible-build contract the
/// determinism harness depends on. Two from-clean runs of the same
/// commit otherwise emit `dist/metadata.json` files that differ in
/// the embedded `date` field, drifting `metadata.json` AND its
/// `.sha256` sidecar across runs. CI run 25975073213 exposed this
/// drift on every platform shard before the fix went in.
#[test]
fn populate_time_vars_uses_source_date_epoch_when_set() {
    // 1_715_000_000 = 2024-05-06T12:53:20+00:00 — picked to be safely
    // earlier than wall-clock so a wall-clock-derived assertion would
    // visibly fail.
    let env = crate::MapEnvSource::new().with("SOURCE_DATE_EPOCH", "1715000000");
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.set_env_source(env);
    ctx.populate_time_vars().unwrap();

    let v = ctx.template_vars();
    assert_eq!(
        v.get("Timestamp"),
        Some(&"1715000000".to_string()),
        "Timestamp must equal SOURCE_DATE_EPOCH seconds"
    );
    assert_eq!(
        v.get("Date"),
        Some(&"2024-05-06T12:53:20+00:00".to_string()),
        "Date must be RFC 3339 derived from SDE"
    );
    assert_eq!(v.get("Year"), Some(&"2024".to_string()));
    assert_eq!(v.get("Month"), Some(&"05".to_string()));
    assert_eq!(v.get("Day"), Some(&"06".to_string()));
}

#[test]
fn test_populate_time_vars() {
    // Wall-clock fallback path: empty MapEnvSource has no
    // SOURCE_DATE_EPOCH, so this drives the chrono::Utc::now() branch.
    let env = crate::MapEnvSource::new();
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.set_env_source(env);
    ctx.populate_time_vars().unwrap();

    let v = ctx.template_vars();

    // Date should be RFC 3339 format (e.g. 2026-03-30T12:00:00+00:00)
    let date = v
        .get("Date")
        .unwrap_or_else(|| panic!("Date should be set"));
    assert!(
        date.contains('T') && date.len() > 10,
        "Date should be RFC 3339, got: {date}"
    );

    // Timestamp should be numeric
    let ts = v
        .get("Timestamp")
        .unwrap_or_else(|| panic!("Timestamp should be set"));
    assert!(
        ts.parse::<i64>().is_ok(),
        "Timestamp should be a numeric string, got: {ts}"
    );

    // Now should be ISO 8601
    let now = v.get("Now").unwrap_or_else(|| panic!("Now should be set"));
    assert!(now.contains('T'), "Now should be ISO 8601, got: {now}");
}

#[test]
fn test_env_vars_accessible_in_templates() {
    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set_env("MY_VAR", "hello-world");
    ctx.template_vars_mut().set_env("DEPLOY_ENV", "staging");

    let result = ctx
        .render_template("{{ .Env.MY_VAR }}-{{ .Env.DEPLOY_ENV }}")
        .unwrap();
    assert_eq!(result, "hello-world-staging");
}

#[test]
fn test_populate_git_vars_without_git_info_still_sets_snapshot() {
    let config = Config::default();
    let opts = ContextOptions {
        snapshot: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    // Don't set git_info — populate_git_vars should still set IsSnapshot/IsDraft
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsSnapshot"),
        Some(&serde_json::Value::Bool(true))
    );
    assert_eq!(
        ctx.template_vars().get_structured("IsDraft"),
        Some(&serde_json::Value::Bool(false))
    );
    // Git-specific vars should NOT be set
    assert_eq!(ctx.template_vars().get("Tag"), None);
}

#[test]
fn test_is_nightly_set_when_nightly_mode_active() {
    let config = Config::default();
    let opts = ContextOptions {
        nightly: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsNightly"),
        Some(&serde_json::Value::Bool(true)),
        "IsNightly should be 'true' when nightly mode is active"
    );
    assert!(ctx.is_nightly(), "is_nightly() should return true");
}

#[test]
fn test_is_nightly_false_by_default() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsNightly"),
        Some(&serde_json::Value::Bool(false)),
        "IsNightly should default to 'false'"
    );
    assert!(
        !ctx.is_nightly(),
        "is_nightly() should return false by default"
    );
}

#[test]
fn test_version_returns_populated_value() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(ctx.version(), "1.2.3");
}

#[test]
fn test_version_returns_empty_when_not_set() {
    let config = Config::default();
    let ctx = Context::new(config, ContextOptions::default());
    assert_eq!(ctx.version(), "");
}

#[test]
fn test_is_nightly_without_git_info() {
    let config = Config::default();
    let opts = ContextOptions {
        nightly: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    // No git_info set — populate_git_vars still sets IsNightly
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsNightly"),
        Some(&serde_json::Value::Bool(true)),
        "IsNightly should be set even without git info"
    );
}

#[test]
fn test_is_git_clean_when_not_dirty() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsGitClean"),
        Some(&serde_json::Value::Bool(true))
    );
}

#[test]
fn test_is_git_clean_when_dirty() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(true, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsGitClean"),
        Some(&serde_json::Value::Bool(false))
    );
}

#[test]
fn test_git_url_set_from_git_info() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get("GitURL"),
        Some(&"https://github.com/test/repo.git".to_string())
    );
}

#[test]
fn test_summary_set_from_git_info() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get("Summary"),
        Some(&"v1.2.3-0-gabc123d".to_string())
    );
}

#[test]
fn test_tag_subject_set_from_git_info() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get("TagSubject"),
        Some(&"Release v1.2.3".to_string())
    );
}

#[test]
fn test_tag_contents_set_from_git_info() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get("TagContents"),
        Some(&"Release v1.2.3\n\nFull release notes here.".to_string())
    );
}

#[test]
fn test_tag_body_set_from_git_info() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get("TagBody"),
        Some(&"Full release notes here.".to_string())
    );
}

#[test]
fn test_is_single_target_false_by_default() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsSingleTarget"),
        Some(&serde_json::Value::Bool(false))
    );
}

#[test]
fn test_is_single_target_true_when_set() {
    let config = Config::default();
    let opts = ContextOptions {
        single_target: Some("x86_64-unknown-linux-gnu".to_string()),
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsSingleTarget"),
        Some(&serde_json::Value::Bool(true))
    );
}

#[test]
#[serial_test::serial(path_env)]
fn test_populate_runtime_vars() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.populate_runtime_vars();

    let v = ctx.template_vars();

    let goos = v
        .get("RuntimeGoos")
        .unwrap_or_else(|| panic!("RuntimeGoos should be set"));
    assert!(
        !goos.is_empty(),
        "RuntimeGoos should not be empty, got: {goos}"
    );
    // RuntimeGoos uses Go naming (e.g. "darwin" not "macos")
    assert_eq!(goos, map_os_to_goos(std::env::consts::OS));

    let goarch = v
        .get("RuntimeGoarch")
        .unwrap_or_else(|| panic!("RuntimeGoarch should be set"));
    assert!(
        !goarch.is_empty(),
        "RuntimeGoarch should not be empty, got: {goarch}"
    );
    // RuntimeGoarch uses Go naming (e.g. "amd64" not "x86_64")
    assert_eq!(goarch, map_arch_to_goarch(std::env::consts::ARCH));
}

#[test]
fn test_map_arch_to_goarch_matches_shared_table() {
    // Host template vars and triple-derived asset tokens share one table:
    // loongarch64 must reach "loong64" (the former private copy passed it
    // through verbatim, so host renders never matched asset names) and the
    // endian-ambiguous hosts resolve by this build's endianness.
    assert_eq!(map_arch_to_goarch("x86_64"), "amd64");
    assert_eq!(map_arch_to_goarch("aarch64"), "arm64");
    assert_eq!(map_arch_to_goarch("x86"), "386");
    assert_eq!(map_arch_to_goarch("loongarch64"), "loong64");
    assert_eq!(map_arch_to_goarch("sparc64"), "sparc64");
    assert_eq!(
        map_arch_to_goarch("powerpc64"),
        crate::target::rust_arch_to_goarch("powerpc64", cfg!(target_endian = "little")).unwrap()
    );
    // GOARCH for 32-bit ARM really is "arm" — passthrough, not a mapping gap.
    assert_eq!(map_arch_to_goarch("arm"), "arm");
}

#[test]
fn test_populate_release_notes_var_with_changelogs() {
    let mut config = Config::default();
    config.crates.push(crate::config::CrateConfig {
        name: "my-crate".to_string(),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.stage_outputs
        .changelogs
        .insert("my-crate".to_string(), "## Changes\n- fix bug".to_string());
    ctx.populate_release_notes_var();

    assert_eq!(
        ctx.template_vars().get("ReleaseNotes"),
        Some(&"## Changes\n- fix bug".to_string())
    );
}

#[test]
fn test_populate_release_notes_var_empty_when_no_changelogs() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.populate_release_notes_var();

    assert_eq!(
        ctx.template_vars().get("ReleaseNotes"),
        Some(&"".to_string())
    );
}

#[test]
fn test_populate_release_notes_var_prefers_aggregate_body() {
    // Single-track workspace: the aggregate body spans the whole workspace and
    // must win over the release crate's per-crate slice, so `ReleaseNotes`
    // matches the GitHub release body instead of collapsing to one crate's path.
    let mut config = Config::default();
    config.crates.push(crate::config::CrateConfig {
        name: "app".to_string(),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.stage_outputs
        .changelogs
        .insert("app".to_string(), "app-slice".to_string());
    ctx.stage_outputs.release_body_changelog = Some("whole-workspace".to_string());
    ctx.populate_release_notes_var();

    assert_eq!(
        ctx.template_vars().get("ReleaseNotes"),
        Some(&"whole-workspace".to_string()),
        "aggregate body must be preferred over the per-crate slice"
    );
}

#[test]
fn test_populate_release_notes_var_deterministic_with_multiple_crates() {
    let mut config = Config::default();
    config.crates.push(crate::config::CrateConfig {
        name: "crate-a".to_string(),
        ..Default::default()
    });
    config.crates.push(crate::config::CrateConfig {
        name: "crate-b".to_string(),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.stage_outputs
        .changelogs
        .insert("crate-a".to_string(), "notes-a".to_string());
    ctx.stage_outputs
        .changelogs
        .insert("crate-b".to_string(), "notes-b".to_string());
    ctx.populate_release_notes_var();

    // Should always pick the first crate in config order, not arbitrary HashMap order
    assert_eq!(
        ctx.template_vars().get("ReleaseNotes"),
        Some(&"notes-a".to_string())
    );
}

#[test]
fn test_populate_release_notes_var_sees_workspace_only_crates() {
    // Pure-`workspaces:` config: the crates carrying the changelogs never
    // appear in the top-level `crates:` list, so the lookup must read the whole
    // crate universe or `ReleaseNotes` renders empty.
    let config = Config {
        workspaces: Some(vec![crate::config::WorkspaceConfig {
            name: "grp".to_string(),
            crates: vec![crate::config::CrateConfig {
                name: "member".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        }]),
        ..Default::default()
    };
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.stage_outputs
        .changelogs
        .insert("member".to_string(), "## member notes".to_string());
    ctx.populate_release_notes_var();

    assert_eq!(
        ctx.template_vars().get("ReleaseNotes"),
        Some(&"## member notes".to_string()),
        "a workspace-only crate's changelog must populate ReleaseNotes"
    );
}

#[test]
fn test_outputs_accessible_in_templates() {
    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set_output("build_id", "abc123");
    ctx.template_vars_mut()
        .set_output("deploy_url", "https://example.com");

    let result = ctx
        .render_template("{{ .Outputs.build_id }}-{{ .Outputs.deploy_url }}")
        .unwrap();
    assert_eq!(result, "abc123-https://example.com");
}

#[test]
fn test_artifact_ext_and_target_template_vars() {
    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("ArtifactName", "myapp.tar.gz");
    ctx.template_vars_mut().set("ArtifactExt", ".tar.gz");
    ctx.template_vars_mut()
        .set("Target", "x86_64-unknown-linux-gnu");

    let result = ctx
        .render_template("{{ .ArtifactExt }}_{{ .Target }}")
        .unwrap();
    assert_eq!(result, ".tar.gz_x86_64-unknown-linux-gnu");
}

#[test]
fn test_checksums_template_var() {
    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    let mut ctx = Context::new(config, ContextOptions::default());
    let checksum_text = "abc123  myapp.tar.gz\ndef456  myapp.zip\n";
    ctx.template_vars_mut().set("Checksums", checksum_text);

    let result = ctx.render_template("{{ .Checksums }}").unwrap();
    assert_eq!(result, checksum_text);
}

// Pro template variable tests

#[test]
fn test_prefixed_tag_with_tag_prefix() {
    let mut config = Config::default();
    config.tag = Some(crate::config::TagConfig {
        tag_prefix: Some("api/".to_string()),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get("PrefixedTag"),
        Some(&"api/v1.2.3".to_string())
    );
}

#[test]
fn test_prefixed_tag_without_tag_prefix() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    // No tag_prefix configured — PrefixedTag should equal Tag
    assert_eq!(
        ctx.template_vars().get("PrefixedTag"),
        Some(&"v1.2.3".to_string())
    );
}

#[test]
fn test_prefixed_previous_tag_with_tag_prefix() {
    let mut config = Config::default();
    config.tag = Some(crate::config::TagConfig {
        tag_prefix: Some("api/".to_string()),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get("PrefixedPreviousTag"),
        Some(&"api/v1.2.2".to_string())
    );
}

#[test]
fn test_prefixed_previous_tag_empty_when_no_previous() {
    let mut config = Config::default();
    config.tag = Some(crate::config::TagConfig {
        tag_prefix: Some("api/".to_string()),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    let mut info = make_git_info(false, None);
    info.previous_tag = None;
    ctx.git_info = Some(info);
    ctx.populate_git_vars();

    // When there is no previous tag, PrefixedPreviousTag should be empty
    // (not just the prefix).
    assert_eq!(
        ctx.template_vars().get("PrefixedPreviousTag"),
        Some(&"".to_string())
    );
}

#[test]
fn test_prefixed_summary_with_tag_prefix() {
    let mut config = Config::default();
    config.tag = Some(crate::config::TagConfig {
        tag_prefix: Some("api/".to_string()),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get("PrefixedSummary"),
        Some(&"api/v1.2.3-0-gabc123d".to_string())
    );
}

#[test]
fn test_is_release_true_for_normal_release() {
    let config = Config::default();
    let opts = ContextOptions {
        snapshot: false,
        nightly: false,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsRelease"),
        Some(&serde_json::Value::Bool(true))
    );
}

#[test]
fn test_is_release_false_for_snapshot() {
    let config = Config::default();
    let opts = ContextOptions {
        snapshot: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsRelease"),
        Some(&serde_json::Value::Bool(false))
    );
}

#[test]
fn test_is_release_false_for_nightly() {
    let config = Config::default();
    let opts = ContextOptions {
        nightly: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsRelease"),
        Some(&serde_json::Value::Bool(false))
    );
}

#[test]
fn test_is_merging_true_when_merge_flag_set() {
    let config = Config::default();
    let opts = ContextOptions {
        merge: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsMerging"),
        Some(&serde_json::Value::Bool(true))
    );
}

#[test]
fn test_is_merging_false_by_default() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsMerging"),
        Some(&serde_json::Value::Bool(false))
    );
}

#[test]
fn test_refresh_artifacts_var_empty() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.refresh_artifacts_var();

    // Should render as an empty array
    let result = ctx
        .render_template("{% for a in Artifacts %}{{ a.name }}{% endfor %}")
        .unwrap();
    assert_eq!(result, "");
}

#[test]
fn test_refresh_artifacts_var_with_artifacts() {
    use crate::artifact::{Artifact, ArtifactKind};
    use std::collections::HashMap;
    use std::path::PathBuf;

    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    // Artifacts are created with empty `name` — ArtifactRegistry::add()
    // auto-derives the name from the path's filename component when name
    // is empty (see artifact.rs add() implementation).
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: PathBuf::from("dist/myapp-1.0.0-linux-amd64.tar.gz"),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("format".to_string(), "tar.gz".to_string())]),
        size: None,
    });
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: PathBuf::from("dist/myapp"),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::new(),
        size: None,
    });
    ctx.refresh_artifacts_var();

    // Iterate over artifacts and collect names
    let result = ctx
        .render_template("{% for a in Artifacts %}{{ a.name }},{% endfor %}")
        .unwrap();
    assert!(result.contains("myapp-1.0.0-linux-amd64.tar.gz"));
    assert!(result.contains("myapp"));

    // Check kind field
    let result_kinds = ctx
        .render_template("{% for a in Artifacts %}{{ a.kind }},{% endfor %}")
        .unwrap();
    assert!(result_kinds.contains("archive"));
    assert!(result_kinds.contains("binary"));
}

#[test]
fn test_populate_metadata_var_with_mod_timestamp() {
    let mut config = Config::default();
    config.metadata = Some(crate::config::MetadataConfig {
        mod_timestamp: Some("{{ .CommitTimestamp }}".to_string()),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.populate_metadata_var().unwrap();

    // Metadata should be accessible as a nested map with PascalCase keys
    let result = ctx.render_template("{{ Metadata.ModTimestamp }}").unwrap();
    assert_eq!(result, "{{ .CommitTimestamp }}");
}

#[test]
fn test_populate_metadata_var_empty_when_no_config() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.populate_metadata_var().unwrap();

    // Should render empty strings for missing fields (PascalCase keys)
    let result = ctx.render_template("{{ Metadata.Description }}").unwrap();
    assert_eq!(result, "");
}

#[test]
fn test_populate_metadata_var_reads_from_config() {
    let mut config = Config::default();
    config.metadata = Some(crate::config::MetadataConfig {
        description: Some("A test project".to_string()),
        homepage: Some("https://example.com".to_string()),
        documentation: Some("https://docs.example.com".to_string()),
        license: Some("MIT".to_string()),
        repository: Some("https://github.com/example/test".to_string()),
        maintainers: Some(vec!["Alice".to_string(), "Bob".to_string()]),
        mod_timestamp: Some("1234567890".to_string()),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.populate_metadata_var().unwrap();

    let desc = ctx.render_template("{{ Metadata.Description }}").unwrap();
    assert_eq!(desc, "A test project");

    let home = ctx.render_template("{{ Metadata.Homepage }}").unwrap();
    assert_eq!(home, "https://example.com");

    let repo = ctx.render_template("{{ Metadata.Repository }}").unwrap();
    assert_eq!(repo, "https://github.com/example/test");

    let docs = ctx.render_template("{{ Metadata.Documentation }}").unwrap();
    assert_eq!(docs, "https://docs.example.com");

    let lic = ctx.render_template("{{ Metadata.License }}").unwrap();
    assert_eq!(lic, "MIT");

    let ts = ctx.render_template("{{ Metadata.ModTimestamp }}").unwrap();
    assert_eq!(ts, "1234567890");
}

#[test]
fn test_populate_metadata_var_license_falls_back_to_derived() {
    // No top-level `metadata.license`: the var must derive from the
    // primary crate's Cargo.toml-derived license (here, a dual SPDX
    // expression), not render empty.
    let mut config = Config::default();
    config.crates = vec![crate::config::CrateConfig {
        name: "anodizer".to_string(),
        ..Default::default()
    }];
    config.derived_metadata.insert(
        "anodizer".to_string(),
        crate::config::MetadataConfig {
            description: Some("Derived desc".to_string()),
            homepage: Some("https://derived.example".to_string()),
            documentation: Some("https://derived.docs".to_string()),
            license: Some("MIT OR Apache-2.0".to_string()),
            ..Default::default()
        },
    );
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.populate_metadata_var().unwrap();

    assert_eq!(
        ctx.render_template("{{ Metadata.License }}").unwrap(),
        "MIT OR Apache-2.0"
    );
    assert_eq!(
        ctx.render_template("{{ Metadata.Description }}").unwrap(),
        "Derived desc"
    );
    assert_eq!(
        ctx.render_template("{{ Metadata.Homepage }}").unwrap(),
        "https://derived.example"
    );
    assert_eq!(
        ctx.render_template("{{ Metadata.Documentation }}").unwrap(),
        "https://derived.docs"
    );
}

#[test]
fn test_populate_metadata_var_top_level_license_wins_over_derived() {
    // Explicit top-level `metadata.license` still wins over the derived
    // Cargo.toml value.
    let mut config = Config::default();
    config.crates = vec![crate::config::CrateConfig {
        name: "anodizer".to_string(),
        ..Default::default()
    }];
    config.derived_metadata.insert(
        "anodizer".to_string(),
        crate::config::MetadataConfig {
            license: Some("MIT OR Apache-2.0".to_string()),
            ..Default::default()
        },
    );
    config.metadata = Some(crate::config::MetadataConfig {
        license: Some("GPL-3.0".to_string()),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.populate_metadata_var().unwrap();

    assert_eq!(
        ctx.render_template("{{ Metadata.License }}").unwrap(),
        "GPL-3.0"
    );
}

#[test]
fn test_populate_metadata_var_documentation_renders() {
    let mut config = Config::default();
    config.metadata = Some(crate::config::MetadataConfig {
        documentation: Some("https://docs.rs/anodizer".to_string()),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.populate_metadata_var().unwrap();

    let docs = ctx.render_template("{{ Metadata.Documentation }}").unwrap();
    assert_eq!(docs, "https://docs.rs/anodizer");
}

#[test]
fn test_populate_metadata_var_documentation_empty_when_unset() {
    let mut ctx = Context::new(Config::default(), ContextOptions::default());
    ctx.populate_metadata_var().unwrap();

    let docs = ctx.render_template("{{ Metadata.Documentation }}").unwrap();
    assert_eq!(docs, "");
}

#[test]
fn test_populate_metadata_var_full_description_inline() {
    use crate::config::ContentSource;
    let mut config = Config::default();
    config.metadata = Some(crate::config::MetadataConfig {
        full_description: Some(ContentSource::Inline(
            "A long-form description of the project.".to_string(),
        )),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.populate_metadata_var().unwrap();
    let rendered = ctx
        .render_template("{{ Metadata.FullDescription }}")
        .unwrap();
    assert_eq!(rendered, "A long-form description of the project.");
}

#[test]
fn test_populate_metadata_var_full_description_from_file() {
    use crate::config::ContentSource;
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = tmp.path().join("DESCRIPTION.md");
    std::fs::write(&desc_path, "read from disk").unwrap();
    let mut config = Config::default();
    config.metadata = Some(crate::config::MetadataConfig {
        full_description: Some(ContentSource::FromFile {
            from_file: desc_path.to_string_lossy().into_owned(),
        }),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.populate_metadata_var().unwrap();
    let rendered = ctx
        .render_template("{{ Metadata.FullDescription }}")
        .unwrap();
    assert_eq!(rendered, "read from disk");
}

#[test]
fn test_populate_metadata_var_full_description_from_url_resolves() {
    let _offline = crate::test_helpers::network_guard::offline_process_locked();
    // `from_url` routes through the shared `content_source::resolve`
    // helper. A oneshot HTTP responder keeps the test
    // hermetic (no real network) and verify the body ends up in the
    // rendered Metadata.FullDescription variable.
    use crate::config::ContentSource;
    use crate::test_helpers::responder::spawn_oneshot_http_responder;

    let body = "long form description body";
    let body_len = body.len();
    let response: &'static str = Box::leak(
        format!("HTTP/1.1 200 OK\r\nContent-Length: {body_len}\r\n\r\n{body}").into_boxed_str(),
    );
    let (addr, _calls) = spawn_oneshot_http_responder(vec![response]);

    let mut config = Config::default();
    config.metadata = Some(crate::config::MetadataConfig {
        full_description: Some(ContentSource::FromUrl {
            from_url: format!("http://{addr}/description.md"),
            headers: None,
        }),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.populate_metadata_var()
        .expect("from_url should resolve through content_source");
    let rendered = ctx
        .render_template("{{ Metadata.FullDescription }}")
        .unwrap();
    assert_eq!(rendered, body);
}

#[test]
fn test_populate_metadata_var_commit_author() {
    use crate::config::CommitAuthorConfig;
    let mut config = Config::default();
    config.metadata = Some(crate::config::MetadataConfig {
        commit_author: Some(CommitAuthorConfig {
            name: Some("Alice Developer".to_string()),
            email: Some("alice@example.com".to_string()),
            signing: None,
            use_github_app_token: false,
        }),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.populate_metadata_var().unwrap();
    let name = ctx
        .render_template("{{ Metadata.CommitAuthor.Name }}")
        .unwrap();
    assert_eq!(name, "Alice Developer");
    let email = ctx
        .render_template("{{ Metadata.CommitAuthor.Email }}")
        .unwrap();
    assert_eq!(email, "alice@example.com");
}

#[test]
fn test_artifact_id_template_var() {
    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("ArtifactID", "default");

    let result = ctx.render_template("{{ .ArtifactID }}").unwrap();
    assert_eq!(result, "default");
}

#[test]
fn test_artifact_id_empty_when_not_set() {
    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("ArtifactID", "");

    let result = ctx.render_template("{{ .ArtifactID }}").unwrap();
    assert_eq!(result, "");
}

#[test]
fn test_pro_vars_rendered_in_templates() {
    // Test that all Pro vars can be used in templates together
    let mut config = Config::default();
    config.tag = Some(crate::config::TagConfig {
        tag_prefix: Some("api/".to_string()),
        ..Default::default()
    });
    let opts = ContextOptions {
        snapshot: false,
        nightly: false,
        merge: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    let result = ctx
        .render_template(
            "{% if IsRelease %}release{% endif %}-{% if IsMerging %}merge{% endif %}-{{ .PrefixedTag }}",
        )
        .unwrap();
    assert_eq!(result, "release-merge-api/v1.2.3");
}

#[test]
fn test_is_release_without_git_info() {
    // IsRelease should still be set even without git info
    let config = Config::default();
    let opts = ContextOptions {
        snapshot: false,
        nightly: false,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsRelease"),
        Some(&serde_json::Value::Bool(true))
    );
}

#[test]
fn test_is_merging_without_git_info() {
    // IsMerging should still be set even without git info
    let config = Config::default();
    let opts = ContextOptions {
        merge: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    ctx.populate_git_vars();

    assert_eq!(
        ctx.template_vars().get_structured("IsMerging"),
        Some(&serde_json::Value::Bool(true))
    );
}

// Monorepo template variable tests

/// Parity proof: in monorepo mode `populate_git_vars` derives `Version`
/// from the shared `SemVer::version_string()` helper — the SAME source the
/// build stage's per-crate `crate_template_overrides` uses — so the two
/// can't drift. Exercised with a prerelease + build-metadata tag, the case
/// where the old raw string-strip and the struct derivation could diverge.
#[test]
fn test_monorepo_version_matches_shared_semver_helper() {
    let mut config = Config::default();
    config.monorepo = Some(crate::config::MonorepoConfig {
        tag_prefix: Some("core/".to_string()),
        dir: None,
    });
    let mut ctx = Context::new(config, ContextOptions::default());

    let semver = SemVer {
        major: 2,
        minor: 1,
        patch: 0,
        prerelease: Some("rc.1".to_string()),
        build_metadata: Some("build.7".to_string()),
        text: None,
    };
    let mut info = make_git_info(false, None);
    info.tag = "core/v2.1.0-rc.1+build.7".to_string();
    info.semver = semver.clone();
    ctx.git_info = Some(info);
    ctx.populate_git_vars();

    let v = ctx.template_vars();
    // populate_git_vars (monorepo path) and the build stage's per-crate
    // derivation both route through SemVer::version_string().
    assert_eq!(v.get("Version"), Some(&semver.version_string()));
    assert_eq!(v.get("Version"), Some(&"2.1.0-rc.1+build.7".to_string()));
    assert_eq!(v.get("RawVersion"), Some(&semver.raw_version_string()));
    assert_eq!(v.get("RawVersion"), Some(&"2.1.0".to_string()));
    // Tag is still the monorepo-stripped value.
    assert_eq!(v.get("Tag"), Some(&"v2.1.0-rc.1+build.7".to_string()));
}

#[test]
fn test_monorepo_tag_prefix_strips_tag_for_template_var() {
    let mut config = Config::default();
    config.monorepo = Some(crate::config::MonorepoConfig {
        tag_prefix: Some("subproject1/".to_string()),
        dir: None,
    });
    let mut ctx = Context::new(config, ContextOptions::default());

    // Simulate a monorepo tag: the full prefixed tag is stored in git_info.
    let mut info = make_git_info(false, None);
    info.tag = "subproject1/v1.2.3".to_string();
    info.previous_tag = Some("subproject1/v1.2.2".to_string());
    info.summary = "subproject1/v1.2.3-0-gabc123d".to_string();
    ctx.git_info = Some(info);
    ctx.populate_git_vars();

    let v = ctx.template_vars();
    // Tag should have the prefix stripped.
    assert_eq!(v.get("Tag"), Some(&"v1.2.3".to_string()));
    // Version should derive from stripped tag.
    assert_eq!(v.get("Version"), Some(&"1.2.3".to_string()));
    // PrefixedTag should retain the full tag.
    assert_eq!(
        v.get("PrefixedTag"),
        Some(&"subproject1/v1.2.3".to_string())
    );
    // PreviousTag should be stripped (consistent with Tag).
    assert_eq!(v.get("PreviousTag"), Some(&"v1.2.2".to_string()));
    // PrefixedPreviousTag should retain the full tag.
    assert_eq!(
        v.get("PrefixedPreviousTag"),
        Some(&"subproject1/v1.2.2".to_string())
    );
    // Summary should be stripped.
    assert_eq!(v.get("Summary"), Some(&"v1.2.3-0-gabc123d".to_string()));
    // PrefixedSummary should retain the full summary.
    assert_eq!(
        v.get("PrefixedSummary"),
        Some(&"subproject1/v1.2.3-0-gabc123d".to_string())
    );
}

#[test]
fn test_monorepo_prefixed_previous_tag() {
    let mut config = Config::default();
    config.monorepo = Some(crate::config::MonorepoConfig {
        tag_prefix: Some("svc/".to_string()),
        dir: None,
    });
    let mut ctx = Context::new(config, ContextOptions::default());

    let mut info = make_git_info(false, None);
    info.tag = "svc/v2.0.0".to_string();
    info.previous_tag = Some("svc/v1.9.0".to_string());
    ctx.git_info = Some(info);
    ctx.populate_git_vars();

    let v = ctx.template_vars();
    // PrefixedPreviousTag should be the full previous tag.
    assert_eq!(
        v.get("PrefixedPreviousTag"),
        Some(&"svc/v1.9.0".to_string())
    );
    // PreviousTag should be stripped (prefix removed), consistent with Tag.
    assert_eq!(v.get("PreviousTag"), Some(&"v1.9.0".to_string()));
}

#[test]
fn test_no_monorepo_falls_back_to_tag_prefix() {
    // When monorepo is not set, PrefixedTag should use tag.tag_prefix.
    let mut config = Config::default();
    config.tag = Some(crate::config::TagConfig {
        tag_prefix: Some("release/".to_string()),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    let v = ctx.template_vars();
    // Tag is plain "v1.2.3" (not stripped because no monorepo).
    assert_eq!(v.get("Tag"), Some(&"v1.2.3".to_string()));
    // PrefixedTag should prepend tag_prefix.
    assert_eq!(v.get("PrefixedTag"), Some(&"release/v1.2.3".to_string()));
    assert_eq!(
        v.get("PrefixedPreviousTag"),
        Some(&"release/v1.2.2".to_string())
    );
}

#[test]
fn an_explicit_v_tag_prefix_is_not_doubled_onto_a_v_tag() {
    // `tag.tag_prefix: "v"` beside the tags it already describes is the
    // common spelling; prepending it blindly rendered `vv1.2.3` into every
    // template that reads PrefixedTag.
    let mut config = Config::default();
    config.tag = Some(crate::config::TagConfig {
        tag_prefix: Some("v".to_string()),
        ..Default::default()
    });
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.git_info = Some(make_git_info(false, None));
    ctx.populate_git_vars();

    let v = ctx.template_vars();
    assert_eq!(v.get("PrefixedTag"), Some(&"v1.2.3".to_string()));
    assert_eq!(v.get("PrefixedPreviousTag"), Some(&"v1.2.2".to_string()));
    assert_eq!(
        v.get("PrefixedSummary"),
        Some(&"v1.2.3-0-gabc123d".to_string()),
        "the summary already opens with the tag, so the prefix is already there"
    );
}

#[test]
fn test_monorepo_overrides_tag_prefix_for_prefixed_vars() {
    // When both monorepo.tag_prefix and tag.tag_prefix are set,
    // monorepo should take precedence for PrefixedTag.
    let mut config = Config::default();
    config.tag = Some(crate::config::TagConfig {
        tag_prefix: Some("release/".to_string()),
        ..Default::default()
    });
    config.monorepo = Some(crate::config::MonorepoConfig {
        tag_prefix: Some("svc/".to_string()),
        dir: None,
    });
    let mut ctx = Context::new(config, ContextOptions::default());

    let mut info = make_git_info(false, None);
    info.tag = "svc/v1.2.3".to_string();
    info.previous_tag = Some("svc/v1.2.2".to_string());
    ctx.git_info = Some(info);
    ctx.populate_git_vars();

    let v = ctx.template_vars();
    // Monorepo takes precedence: Tag is stripped.
    assert_eq!(v.get("Tag"), Some(&"v1.2.3".to_string()));
    // PrefixedTag is the full monorepo tag, NOT tag_prefix-prepended.
    assert_eq!(v.get("PrefixedTag"), Some(&"svc/v1.2.3".to_string()));
}

#[test]
fn test_monorepo_prefixed_summary() {
    let mut config = Config::default();
    config.monorepo = Some(crate::config::MonorepoConfig {
        tag_prefix: Some("pkg/".to_string()),
        dir: None,
    });
    let mut ctx = Context::new(config, ContextOptions::default());

    let mut info = make_git_info(false, None);
    info.tag = "pkg/v1.2.3".to_string();
    // In a real monorepo, `git describe` already includes the prefix in the summary.
    info.summary = "pkg/v1.2.3-0-gabc123d".to_string();
    ctx.git_info = Some(info);
    ctx.populate_git_vars();

    // PrefixedSummary is info.summary as-is (already contains prefix).
    assert_eq!(
        ctx.template_vars().get("PrefixedSummary"),
        Some(&"pkg/v1.2.3-0-gabc123d".to_string())
    );
    // Summary should have the prefix stripped.
    assert_eq!(
        ctx.template_vars().get("Summary"),
        Some(&"v1.2.3-0-gabc123d".to_string())
    );
}

#[test]
fn test_monorepo_no_previous_tag() {
    let mut config = Config::default();
    config.monorepo = Some(crate::config::MonorepoConfig {
        tag_prefix: Some("svc/".to_string()),
        dir: None,
    });
    let mut ctx = Context::new(config, ContextOptions::default());

    let mut info = make_git_info(false, None);
    info.tag = "svc/v1.0.0".to_string();
    info.previous_tag = None;
    ctx.git_info = Some(info);
    ctx.populate_git_vars();

    let v = ctx.template_vars();
    assert_eq!(v.get("PrefixedPreviousTag"), Some(&"".to_string()));
    // PreviousTag should also be empty when no previous tag exists.
    assert_eq!(v.get("PreviousTag"), Some(&"".to_string()));
}

// Integration test: full monorepo flow

#[test]
fn test_monorepo_full_flow_all_vars() {
    // End-to-end test: config with monorepo.tag_prefix + dir
    // → context creation → populate_git_vars → verify ALL template vars.
    let mut config = Config::default();
    config.project_name = "mymonorepo".to_string();
    config.monorepo = Some(crate::config::MonorepoConfig {
        tag_prefix: Some("services/api/".to_string()),
        dir: Some("services/api".to_string()),
    });

    // Verify Config helper methods work
    assert_eq!(config.monorepo_tag_prefix(), Some("services/api/"));
    assert_eq!(config.monorepo_dir(), Some("services/api"));

    let mut ctx = Context::new(config, ContextOptions::default());

    // Simulate git info as it would appear in a monorepo:
    // tag and summary already contain the prefix from git.
    let mut info = make_git_info(false, None);
    info.tag = "services/api/v2.1.0".to_string();
    info.previous_tag = Some("services/api/v2.0.5".to_string());
    info.summary = "services/api/v2.1.0-0-gabc123d".to_string();
    info.semver = crate::git::SemVer {
        major: 2,
        minor: 1,
        patch: 0,
        prerelease: None,
        build_metadata: None,
        text: None,
    };
    ctx.git_info = Some(info);
    ctx.populate_git_vars();

    let v = ctx.template_vars();

    // Base vars should have the prefix STRIPPED.
    assert_eq!(v.get("Tag"), Some(&"v2.1.0".to_string()));
    assert_eq!(v.get("Version"), Some(&"2.1.0".to_string()));
    assert_eq!(v.get("RawVersion"), Some(&"2.1.0".to_string()));
    assert_eq!(v.get("Major"), Some(&"2".to_string()));
    assert_eq!(v.get("Minor"), Some(&"1".to_string()));
    assert_eq!(v.get("Patch"), Some(&"0".to_string()));
    assert_eq!(v.get("PreviousTag"), Some(&"v2.0.5".to_string()));
    assert_eq!(v.get("Summary"), Some(&"v2.1.0-0-gabc123d".to_string()));

    // Prefixed vars should retain the FULL prefix.
    assert_eq!(
        v.get("PrefixedTag"),
        Some(&"services/api/v2.1.0".to_string())
    );
    assert_eq!(
        v.get("PrefixedPreviousTag"),
        Some(&"services/api/v2.0.5".to_string())
    );
    assert_eq!(
        v.get("PrefixedSummary"),
        Some(&"services/api/v2.1.0-0-gabc123d".to_string())
    );

    // Project name should be available.
    assert_eq!(v.get("ProjectName"), Some(&"mymonorepo".to_string()));
}

#[test]
fn render_template_for_version_blanks_semver_parts_on_non_semver() {
    // Context version is 2.0.0 — its Major/Minor/Patch must NOT leak into a
    // non-semver `--version` render.
    let mut ctx = Context::new(Config::default(), ContextOptions::default());
    let vars = ctx.template_vars_mut();
    vars.set("Version", "2.0.0");
    vars.set("Major", "2");
    vars.set("Minor", "0");
    vars.set("Patch", "0");

    let rendered = ctx
        .render_template_for_version(
            "{{ .Major }}.{{ .Minor }}.{{ .Patch }}",
            "not-a-semver",
            "not-a-semver",
        )
        .expect("render");
    // The context version (parts) must not leak — semver-part vars are blanked.
    assert!(
        !rendered.contains('2') && !rendered.contains("2.0.0"),
        "context version leaked into non-semver render: {rendered:?}"
    );

    // The raw `Version` var still resolves to the supplied non-semver string.
    let version_only = ctx
        .render_template_for_version("{{ .Version }}", "not-a-semver", "vX")
        .expect("render");
    assert_eq!(version_only, "not-a-semver");
}

#[test]
fn context_env_var_defaults_to_process_env_source() {
    let ctx = Context::new(Config::default(), ContextOptions::default());
    // A deliberately weird name no real shell will ever export.
    assert_eq!(ctx.env_var("ANODIZER_T3_UNSET_VAR"), None);
}

#[test]
fn context_env_var_routes_to_injected_source() {
    let mut ctx = Context::new(Config::default(), ContextOptions::default());
    ctx.set_env_source(crate::MapEnvSource::new().with("INJECTED", "yes"));
    assert_eq!(ctx.env_var("INJECTED"), Some("yes".to_string()));
    // The injected source REPLACES the process source — `PATH` is set
    // in every realistic execution environment, but the map does not
    // know about it, so the read must return `None`.
    assert_eq!(ctx.env_var("PATH"), None);
}

#[test]
fn retry_deadline_is_some_when_config_sets_max_elapsed() {
    let mut config = Config::default();
    config.retry = Some(crate::config::RetryConfig {
        max_elapsed: Some(crate::config::HumanDuration(
            std::time::Duration::from_secs(15 * 60),
        )),
        ..Default::default()
    });
    let ctx = Context::new(config, ContextOptions::default());
    assert!(
        ctx.retry_deadline().is_some(),
        "retry.max_elapsed: 15m must resolve to a wall-clock deadline"
    );
}

#[test]
fn retry_deadline_defaults_to_the_built_in_budget_when_config_omits_retry() {
    let ctx = Context::new(Config::default(), ContextOptions::default());
    let before = std::time::Instant::now() + crate::retry::DEFAULT_MAX_ELAPSED;
    let deadline = ctx
        .retry_deadline()
        .expect("an omitted retry config must still yield the default budget");
    let after = std::time::Instant::now() + crate::retry::DEFAULT_MAX_ELAPSED;
    // The deadline anchors at call time + the 15m default, so it ends up within
    // the [before, after] window bracketing this call.
    assert!(deadline >= before && deadline <= after);
}

#[test]
fn retry_deadline_is_one_value_for_a_whole_publisher_invocation() {
    // The gap this test covers: `retry_deadline` used to create `now + budget` on every
    // call, so a publisher resolving it at three points got three budgets and a
    // wedged registry could burn `retry.max_elapsed` once per point. Inside a
    // `PublisherRetryScope` the deadline is a READ of one anchor, so every point
    // sees the same instant no matter how much time passed between them.
    let mut config = Config::default();
    config.retry = Some(crate::config::RetryConfig {
        max_elapsed: Some(crate::config::HumanDuration(
            std::time::Duration::from_secs(15 * 60),
        )),
        ..Default::default()
    });
    let ctx = Context::new(config, ContextOptions::default());

    let scope = crate::retry::PublisherRetryScope::enter("cargo");
    let auth_deadline = ctx.retry_deadline().expect("configured budget resolves");
    std::thread::sleep(std::time::Duration::from_millis(20));
    let publish_deadline = ctx.retry_deadline().expect("configured budget resolves");
    let cleanup_deadline = {
        // Even a helper that enters its own scope cannot widen the budget.
        let _nested = crate::retry::PublisherRetryScope::enter("cargo: cleanup");
        ctx.retry_deadline().expect("configured budget resolves")
    };
    assert_eq!(auth_deadline, publish_deadline, "two reads, one budget");
    assert_eq!(
        auth_deadline, cleanup_deadline,
        "a nested scope must not re-anchor"
    );

    // A distinct later invocation (the rollback pass) anchors afresh.
    drop(scope);
    std::thread::sleep(std::time::Duration::from_millis(20));
    let _rollback = crate::retry::PublisherRetryScope::enter("cargo");
    let rollback_deadline = ctx.retry_deadline().expect("configured budget resolves");
    assert!(
        rollback_deadline > auth_deadline,
        "a later invocation must get its own budget"
    );
}

#[test]
fn retry_deadline_is_unbounded_when_the_configured_budget_cannot_be_represented() {
    // An `Instant` overflow used to panic (`Instant + Duration`). A ceiling
    // that cannot be represented is no ceiling, and `None` is how the retry
    // engines spell unbounded.
    let mut config = Config::default();
    config.retry = Some(crate::config::RetryConfig {
        max_elapsed: Some(crate::config::HumanDuration(std::time::Duration::MAX)),
        ..Default::default()
    });
    let ctx = Context::new(config, ContextOptions::default());
    assert_eq!(ctx.retry_deadline(), None);
}

#[test]
#[serial_test::serial(path_env)]
fn populate_runtime_vars_sets_rustc_version() {
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    // RustcVersion is folded into populate_runtime_vars — exercising the
    // public entry point proves the delegation wires the var through.
    ctx.populate_runtime_vars();

    let ver = ctx
        .template_vars()
        .get("RustcVersion")
        .expect("RustcVersion should be set after populate_runtime_vars");
    // On a host with rustc on PATH the var must be non-empty and start
    // with a digit (e.g. "1.96.0").  On a host without rustc the var is
    // empty but must still be present (no missing-key footgun).
    if !ver.is_empty() {
        assert!(
            ver.chars().next().is_some_and(|c| c.is_ascii_digit()),
            "RustcVersion should start with a digit: {ver}"
        );
    }
}

/// The hooks page quotes the `--skip` usage error as the operator sees it, so
/// a reword of the message or a change to the build skip vocabulary leaves the
/// page showing a line the binary no longer prints.
#[test]
fn the_skip_error_quoted_in_the_hooks_docs_is_what_the_validator_produces() {
    let page = crate::test_helpers::docs_pages::read_docs_page("general/hooks.md");
    let all: Vec<String> = page
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("Error "))
        .map(str::to_string)
        .collect();
    // The page's other Error line, the hook killed at its time limit, is
    // held by `the_kill_line_quoted_in_the_hooks_docs_is_what_a_release_prints`
    // (`crates/cli/tests/hooks_docs.rs`).
    assert_eq!(all.len(), 2, "the errors the page quotes");
    let quoted: Vec<String> = all
        .into_iter()
        .filter(|line| !line.contains("did not finish within"))
        .collect();

    let produced = validate_skip_values(&["post-hooks".to_string()], &VALID_BUILD_SKIPS)
        .expect_err("an unrecognized token is a usage error");

    assert_eq!(quoted, vec![produced], "the page's Error lines");
}

/// The first claim of a render key gets the caller's logger and every later
/// claim of it a logger that prints nothing but errors; another key is
/// claimed on its own.
#[test]
fn only_the_first_claim_of_a_render_logs() {
    use crate::log::{LogCapture, LogLevel};
    let mut ctx = Context::new(
        Config::default(),
        ContextOptions {
            verbose: true,
            ..Default::default()
        },
    );
    let cap = LogCapture::new();
    ctx.with_log_capture(cap.clone());
    let log = ctx.logger("publish");
    for (key, line) in [("a", "a1"), ("a", "a2"), ("b", "b1"), ("a", "a3")] {
        let claimed = ctx.claim_render_log(key, &log);
        claimed.verbose(line);
        claimed.warn(line);
        claimed.status(line);
    }
    for level in [LogLevel::Verbose, LogLevel::Warn, LogLevel::Status] {
        assert_eq!(cap.printed_messages(level), ["a1", "b1"], "{level:?}");
    }
}

/// Setting up a context refuses a malformed source date in every mode, with
/// the variable and the value in the message.
#[test]
fn populate_time_vars_refuses_a_malformed_source_date() {
    for snapshot in [false, true] {
        let mut ctx = Context::new(
            Config::default(),
            ContextOptions {
                snapshot,
                ..Default::default()
            },
        );
        ctx.set_env_source(crate::MapEnvSource::new().with("ANODIZE_SOURCE_DATE_EPOCH", "soon"));
        let err = ctx.populate_time_vars().unwrap_err().to_string();
        assert!(
            err.starts_with("ANODIZE_SOURCE_DATE_EPOCH is set to \"soon\""),
            "{err}"
        );
    }
}

/// `Date`, `Timestamp` and `Now` read the older spelling too.
#[test]
fn populate_time_vars_reads_the_older_source_date_spelling() {
    let mut ctx = Context::new(Config::default(), ContextOptions::default());
    ctx.set_env_source(crate::MapEnvSource::new().with("ANODIZE_SOURCE_DATE_EPOCH", "1715000000"));
    ctx.populate_time_vars().unwrap();
    assert_eq!(
        ctx.template_vars().get("Timestamp").map(String::as_str),
        Some("1715000000")
    );
}

/// The environment's source date wins over the commit time, and the commit
/// time is used when the environment sets none.
#[test]
fn resolve_reproducible_mtime_prefers_the_environment_over_the_commit_time() {
    let mut ctx = Context::new(Config::default(), ContextOptions::default());
    ctx.template_vars_mut().set("CommitTimestamp", "1715000000");
    ctx.set_env_source(crate::MapEnvSource::new().with("SOURCE_DATE_EPOCH", "1600000000"));
    assert_eq!(
        ctx.resolve_reproducible_mtime().unwrap(),
        Some(1_600_000_000)
    );
    ctx.set_env_source(crate::MapEnvSource::new().with("SOURCE_DATE_EPOCH", ""));
    assert_eq!(
        ctx.resolve_reproducible_mtime().unwrap(),
        Some(1_715_000_000)
    );
    ctx.set_env_source(crate::MapEnvSource::new().with("SOURCE_DATE_EPOCH", "x1"));
    assert!(ctx.resolve_reproducible_mtime().is_err());
}

/// A seeded determinism state is the run's date; before a stage seeds it the
/// date comes from `resolve_reproducible_mtime`.
#[test]
fn reproducible_epoch_reads_the_seeded_state_then_the_resolved_date() {
    let mut ctx = Context::new(Config::default(), ContextOptions::default());
    ctx.template_vars_mut().set("CommitTimestamp", "1715000000");
    ctx.set_env_source(crate::MapEnvSource::new().with("SOURCE_DATE_EPOCH", "1600000000"));
    assert_eq!(ctx.reproducible_epoch().unwrap(), Some(1_600_000_000));
    ctx.determinism = Some(crate::DeterminismState::seed_from_commit(1_500_000_000).unwrap());
    assert_eq!(ctx.reproducible_epoch().unwrap(), Some(1_500_000_000));
}

#[test]
fn config_or_env_secret_from_names_the_source_that_answered() {
    let mut ctx = Context::new(Config::default(), ContextOptions::default());
    ctx.set_env_source(
        crate::MapEnvSource::new()
            .with("FIRST", " ")
            .with("SECOND", " from-env\n"),
    );
    assert_eq!(
        ctx.config_or_env_secret_from("x.token", Some(" from-config "), &["FIRST", "SECOND"])
            .unwrap(),
        Some(("from-config".to_string(), SecretSource::Config))
    );
    assert_eq!(
        ctx.config_or_env_secret_from("x.token", Some(" "), &["FIRST", "SECOND"])
            .unwrap(),
        Some(("from-env".to_string(), SecretSource::Env("SECOND"))),
        "a blank field and a blank variable fall through"
    );
    assert_eq!(
        ctx.config_or_env_secret_from("x.token", None, &["FIRST"])
            .unwrap(),
        None
    );
    assert_eq!(
        ctx.config_or_env_secret("x.token", None, &["FIRST", "SECOND"])
            .unwrap(),
        Some("from-env".to_string())
    );
}

#[test]
fn the_workspace_skip_line_quoted_in_the_monorepo_docs_is_what_the_skip_reason_reads() {
    let page = crate::test_helpers::docs_pages::read_docs_page("advanced/monorepo.md");
    let yaml = page
        .split_once("optional `skip:` list:")
        .and_then(|(_, rest)| rest.split_once("```yaml\n"))
        .and_then(|(_, rest)| rest.split_once("```"))
        .expect("the workspaces example")
        .0;
    let config: Config = serde_yaml_ng::from_str(yaml).expect("the page's config loads");
    let quoted: Vec<&str> = page
        .lines()
        .filter(|l| l.starts_with("skipped ") && l.contains(" — workspace '"))
        .collect();
    let ctx = Context::new(config, ContextOptions::default());
    assert_eq!(
        quoted,
        [ctx.workspace_skip_reason("my-core", "announce").unwrap()],
        "every workspace skip line the page quotes"
    );
    assert_eq!(ctx.workspace_skip_reason("my-cli", "announce"), None);
}

/// A workspace that skips `publish` skips `announce` for its crates too, and
/// the line names the entry it lists.
#[test]
fn a_workspace_that_skips_publish_skips_announce_for_its_crates() {
    let config: Config = serde_yaml_ng::from_str(
        "project_name: p\nworkspaces:\n  - name: core\n    skip: [publish]\n    crates:\n      - name: my-core\n        path: .\n  - name: cli\n    crates:\n      - name: my-cli\n        path: .\n",
    )
    .expect("config");
    let ctx = Context::new(config, ContextOptions::default());
    assert_eq!(
        ctx.workspace_skip_reason("my-core", "announce").as_deref(),
        Some("skipped announce for crate 'my-core' — workspace 'core' skips publish")
    );
    for implied in [skip::CUSTOM_PUBLISHERS, skip::MILESTONE_CLOSE] {
        assert_eq!(
            ctx.workspace_skip_reason("my-core", implied),
            Some(format!(
                "skipped {implied} for crate 'my-core' — workspace 'core' skips publish"
            ))
        );
    }
    assert_eq!(ctx.workspace_skip_reason("my-cli", "announce"), None);
    assert_eq!(ctx.workspace_skip_reason("my-core", "cargo"), None);
    assert_eq!(
        ctx.workspace_skip_reason("my-core", "verify-release"),
        None,
        "the release still exists, so its landing checks still run"
    );
}

/// The repository-level artifacts of an owner whose release the run skips
/// are still built, a warning says no release uploads them, and the owner's
/// github-release reads as left out by its workspace; with the owner's
/// release running, nothing is printed.
#[test]
fn an_owner_whose_release_is_skipped_warns_that_no_release_uploads_its_repository_artifacts() {
    use crate::log::{LogLevel, StageLogger, Verbosity};
    let yaml = |core_skip: &str, release_skip: &str| {
        format!(
            "project_name: proj\nworkspaces:\n  - name: core\n    skip: [{core_skip}]\n    crates:\n      - name: core\n        path: core\n        tag_template: \"core-v{{{{ Version }}}}\"\n        release:{release_skip}\n          github: {{owner: o, name: r}}\n  - name: app\n    crates:\n      - name: app\n        path: app\n        tag_template: \"v{{{{ Version }}}}\"\n        release:\n          github: {{owner: o, name: r}}\n"
        )
    };
    for (core_skip, release_skip, expected) in [
        ("release", "", true),
        ("", "\n          skip: true", true),
        ("", "", false),
    ] {
        let config: Config =
            serde_yaml_ng::from_str(&yaml(core_skip, release_skip)).expect("config loads");
        let ctx = Context::new(config, ContextOptions::default());
        let (log, capture) = StageLogger::with_capture("source", Verbosity::Normal);
        assert!(!ctx.skip_repository_level(&log, "source archive"));
        let warnings = capture.printed_messages(LogLevel::Warn);
        if expected {
            assert_eq!(
                warnings,
                [
                    "no release in this run uploads the source archive of crate 'core', whose release is skipped"
                ],
                "skip: [{core_skip}], release{release_skip}"
            );
        } else {
            assert!(warnings.is_empty(), "{warnings:?}");
        }
    }
    let config: Config = serde_yaml_ng::from_str(&yaml("release", "")).unwrap();
    let ctx = Context::new(config, ContextOptions::default());
    assert_eq!(
        ctx.workspace_skip_reason("core", "github-release")
            .as_deref(),
        Some("skipped github-release for crate 'core' — workspace 'core' skips release")
    );
}

/// Production bodies that read a skip entry other names follow from
/// (a key of `SKIP_IMPLICATIONS`: `publish`, `release`) for the whole run,
/// each with the reason the per-crate channel is read there too. A new reader
/// is a site where a workspace's `skip:` may not reach.
const RUN_WIDE_SKIP_READERS: &[(&str, &str, &str)] = &[
    (
        "crates/stage-publish/src/lib.rs",
        "run_publish_pipeline",
        "inside a publish pass, whose `should_skip` reads the pass's workspace skip",
    ),
    (
        "crates/stage-publish/src/schema_validation/mod.rs",
        "validate_publisher_schemas",
        "inside a publish pass, whose `should_skip` reads the pass's workspace skip",
    ),
    (
        "crates/stage-publish/src/preflight/simulation.rs",
        "run_cargo_publish_simulation",
        "the run-wide gate; the crates come from `with_selection_for_publisher`",
    ),
    (
        "crates/cli/src/commands/preflight/mod.rs",
        "run_engine",
        "the run-wide gate; each publisher row narrows through `with_selection_for_publisher`",
    ),
    (
        "crates/stage-prepublish-guard/src/lib.rs",
        "guard_checks",
        "the run-wide gate; `validate_publisher_schemas` reads each pass",
    ),
];

/// The skip entry each `should_skip(…)` call in `body` reads: a string
/// literal as written, a const by its value in `consts` (a path is read by
/// its last segment). A call whose argument is neither (a variable) names
/// none.
fn skip_entries_read<'a>(body: &'a str, consts: &'a BTreeMap<String, String>) -> Vec<&'a str> {
    body.match_indices(".should_skip(")
        .filter_map(|(i, needle)| {
            let rest = &body[i + needle.len()..];
            let arg = rest[..rest.find(')')?].trim();
            if let Some(lit) = arg.strip_prefix('"') {
                return lit.strip_suffix('"');
            }
            let name = arg.rsplit("::").next()?;
            consts.get(name).map(String::as_str)
        })
        .collect()
}

/// Every `const NAME: &str = "value";` among `items`, by name.
fn str_consts<'a>(items: impl IntoIterator<Item = &'a String>) -> BTreeMap<String, String> {
    let re = crate::test_helpers::test_sources::cached_regex(
        r#"const\s+([A-Z][A-Z0-9_]*)\s*:\s*&(?:'static\s+)?str\s*=\s*"([^"]*)"\s*;"#,
    );
    items
        .into_iter()
        .flat_map(|item| re.captures_iter(item))
        .map(|c| (c[1].to_string(), c[2].to_string()))
        .collect()
}

fn fn_name(body: &str) -> &str {
    let after = body.split_once("fn ").map_or("", |(_, rest)| rest);
    let end = after
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(after.len());
    &after[..end]
}

/// Every name `body` calls: each whole identifier written right before a
/// `(`, with no identifier character before it.
fn called_names(body: &str) -> BTreeSet<&str> {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    body.match_indices('(')
        .filter_map(|(i, _)| {
            let head = &body[..i];
            let start = head
                .char_indices()
                .rev()
                .take_while(|&(_, c)| ident(c))
                .last()
                .map(|(j, _)| j)?;
            Some(&head[start..])
        })
        .collect()
}

/// The findings of the implied-skip scan over `(path, bodies)` pairs: a body
/// that names an entry `publish` implies (`CUSTOM_PUBLISHERS`,
/// `MILESTONE_CLOSE`) and never reaches `workspace_leaves_out`, at any call
/// depth by name; a body whose `should_skip(…)` reads a key of
/// `SKIP_IMPLICATIONS` (a literal, or a const of `consts` by its value) and is
/// not in `readers`; and a `readers` entry no body matches.
fn implied_skip_findings(
    sources: &[(String, Vec<String>)],
    consts: &BTreeMap<String, String>,
    readers: &[(&str, &str, &str)],
) -> Vec<String> {
    // Each body's called names are read once: asking `calls` for every name
    // reached so far, on every body, every round, took most of a minute.
    let graph: Vec<(&str, BTreeSet<&str>)> = sources
        .iter()
        .flat_map(|(_, bodies)| bodies)
        .map(|b| (fn_name(b), called_names(b)))
        .collect();
    let mut reach: BTreeSet<&str> = graph
        .iter()
        .filter(|(_, called)| called.contains("workspace_leaves_out"))
        .map(|(name, _)| *name)
        .collect();
    loop {
        let more: Vec<&str> = graph
            .iter()
            .filter(|(name, called)| {
                !reach.contains(name) && called.iter().any(|n| reach.contains(n))
            })
            .map(|(name, _)| *name)
            .collect();
        if more.is_empty() {
            break;
        }
        reach.extend(more);
    }
    let mut findings = Vec::new();
    let mut seen = BTreeSet::new();
    for (path, bodies) in sources {
        for body in bodies {
            let name = fn_name(body);
            let implied = body.contains("CUSTOM_PUBLISHERS") || body.contains("MILESTONE_CLOSE");
            if implied && !path.ends_with("context/skip.rs") && !reach.contains(name) {
                findings.push(format!(
                    "{path}: fn {name} reads an entry `publish` implies and never asks \
                     `workspace_leaves_out` for the crates a workspace leaves out"
                ));
            }
            let keys: BTreeSet<&str> = skip_entries_read(body, consts)
                .into_iter()
                .filter(|e| skip::SKIP_IMPLICATIONS.iter().any(|(k, _)| k == e))
                .collect();
            if keys.is_empty() {
                continue;
            }
            if readers
                .iter()
                .any(|(p, n, _)| path.ends_with(p) && *n == name)
            {
                seen.insert((path.clone(), name.to_string()));
            } else {
                for key in keys {
                    findings.push(format!(
                        "{path}: fn {name} reads `--skip={key}` for the whole run; read the \
                         crate's workspace skip too and list it in RUN_WIDE_SKIP_READERS"
                    ));
                }
            }
        }
    }
    for (p, n, _) in readers {
        if !seen
            .iter()
            .any(|(path, name)| path.ends_with(p) && name == n)
        {
            findings.push(format!("stale reader entry: {p} fn {n}"));
        }
    }
    findings
}

/// Every entry `publish` implies is read per crate, and every run-wide read
/// of `--skip=publish` is listed with its reason.
#[test]
fn every_entry_publish_implies_is_read_per_crate() {
    let sources: Vec<(String, Vec<String>)> =
        crate::test_helpers::test_sources::production_corpus()
            .iter()
            .map(|s| {
                (
                    s.path.to_string_lossy().replace('\\', "/"),
                    s.bodies.clone(),
                )
            })
            .collect();
    let consts = str_consts(
        crate::test_helpers::test_sources::production_corpus()
            .iter()
            .flat_map(|s| &s.items),
    );
    assert_eq!(
        consts.get("MILESTONE_CLOSE").map(String::as_str),
        Some(skip::MILESTONE_CLOSE),
        "the const reader no longer reads the corpus's consts"
    );
    let findings = implied_skip_findings(&sources, &consts, RUN_WIDE_SKIP_READERS);
    assert!(findings.is_empty(), "{}", findings.join("\n"));
}

#[test]
fn the_implied_skip_scan_tells_a_per_crate_read_from_a_run_wide_one() {
    let src = |path: &str, bodies: &[&str]| {
        (
            path.to_string(),
            bodies.iter().map(|b| b.to_string()).collect::<Vec<_>>(),
        )
    };
    let clean = vec![
        src(
            "crates/a/src/lib.rs",
            &[
                "fn post() {\n    if ctx.should_skip(MILESTONE_CLOSE) {}\n    close(ctx);\n}",
                "fn close() {\n    resolve(ctx);\n}",
            ],
        ),
        src(
            "crates/b/src/lib.rs",
            &["fn resolve() {\n    workspace_leaves_out(ctx, c, MILESTONE_CLOSE);\n}"],
        ),
        src(
            "crates/c/src/lib.rs",
            &["fn gate() {\n    if ctx.should_skip(\"publish\") {}\n}"],
        ),
    ];
    let readers: &[(&str, &str, &str)] = &[("crates/c/src/lib.rs", "gate", "a reason")];
    assert_eq!(
        implied_skip_findings(&clean, &BTreeMap::new(), readers),
        Vec::<String>::new()
    );

    let unread = vec![src(
        "crates/a/src/lib.rs",
        &[
            "fn post() {\n    if ctx.should_skip(CUSTOM_PUBLISHERS) {}\n    my_workspace_leaves_out(ctx);\n}",
        ],
    )];
    assert_eq!(
        implied_skip_findings(&unread, &BTreeMap::new(), &[]),
        [
            "crates/a/src/lib.rs: fn post reads an entry `publish` implies and never asks \
          `workspace_leaves_out` for the crates a workspace leaves out"
        ]
    );

    let unlisted = vec![src(
        "crates/d/src/lib.rs",
        &["fn other() {\n    if ctx.should_skip(\"publish\") {}\n}"],
    )];
    assert_eq!(
        implied_skip_findings(&unlisted, &BTreeMap::new(), readers),
        [
            "crates/d/src/lib.rs: fn other reads `--skip=publish` for the whole run; read the \
             crate's workspace skip too and list it in RUN_WIDE_SKIP_READERS",
            "stale reader entry: crates/c/src/lib.rs fn gate",
        ]
    );

    // `release` is a key too, read as a literal across a line break and
    // through a const (bare or by path); a const naming another entry and a
    // variable argument read no key.
    let consts = str_consts(&[
        "pub const RELEASE: &str = \"release\";".to_string(),
        "const PUBLISH_ENTRY: &'static str = \"publish\";".to_string(),
        "pub const SBOM: &str = \"sbom\";".to_string(),
    ]);
    assert_eq!(consts.len(), 3, "{consts:?}");
    let keyed = vec![src(
        "crates/e/src/lib.rs",
        &[
            "fn lit() {\n    if !ctx\n        .should_skip(\"release\")\n    {}\n}",
            "fn bare() {\n    if ctx.should_skip(RELEASE) {}\n}",
            "fn by_path() {\n    if ctx.should_skip(crate::names::PUBLISH_ENTRY) {}\n}",
            "fn other_entry() {\n    if ctx.should_skip(SBOM) || ctx.should_skip(\"github-release\") {}\n}",
            "fn variable() {\n    if ctx.should_skip(label) {}\n}",
        ],
    )];
    assert_eq!(
        implied_skip_findings(&keyed, &consts, &[]),
        [
            "crates/e/src/lib.rs: fn lit reads `--skip=release` for the whole run; read the \
             crate's workspace skip too and list it in RUN_WIDE_SKIP_READERS",
            "crates/e/src/lib.rs: fn bare reads `--skip=release` for the whole run; read the \
             crate's workspace skip too and list it in RUN_WIDE_SKIP_READERS",
            "crates/e/src/lib.rs: fn by_path reads `--skip=publish` for the whole run; read the \
             crate's workspace skip too and list it in RUN_WIDE_SKIP_READERS",
        ]
    );
    let listed: &[(&str, &str, &str)] = &[
        ("crates/e/src/lib.rs", "lit", "a reason"),
        ("crates/e/src/lib.rs", "bare", "a reason"),
        ("crates/e/src/lib.rs", "by_path", "a reason"),
    ];
    assert_eq!(
        implied_skip_findings(&keyed, &consts, listed),
        Vec::<String>::new()
    );
}

/// The implication table on the publisher selection page is
/// [`skip::SKIP_IMPLICATIONS`], row for row, and the line it quotes for an
/// implied name is the one `deselected_reason` prints.
#[test]
fn the_skip_implication_table_in_the_selection_docs_is_the_const() {
    let page = crate::test_helpers::docs_pages::read_docs_page("publish/selecting-publishers.md");
    let section = page
        .split_once("### What a skip entry implies\n")
        .and_then(|(_, rest)| rest.split_once("\n## "))
        .expect("the implication section")
        .0;
    let rows: Vec<(String, Vec<String>)> = section
        .lines()
        .filter(|l| l.starts_with("| `"))
        .map(|l| {
            let cells: Vec<&str> = l.trim_matches('|').split('|').map(str::trim).collect();
            let names = |cell: &str| -> Vec<String> {
                cell.split(", ")
                    .map(|n| n.trim_matches('`').to_string())
                    .collect()
            };
            (cells[0].trim_matches('`').to_string(), names(cells[1]))
        })
        .collect();
    let expected: Vec<(String, Vec<String>)> = skip::SKIP_IMPLICATIONS
        .iter()
        .map(|(entry, implied)| {
            (
                entry.to_string(),
                implied.iter().map(|n| n.to_string()).collect(),
            )
        })
        .collect();
    assert_eq!(rows, expected, "the page's table is SKIP_IMPLICATIONS");

    let quoted: Vec<&str> = section
        .lines()
        .filter(|l| l.starts_with("skipped "))
        .collect();
    let mut produced: Vec<String> = skip::SKIP_IMPLICATIONS
        .iter()
        .flat_map(|(entry, implied)| {
            let ctx = Context::new(
                Config::default(),
                ContextOptions {
                    skip_stages: vec![entry.to_string()],
                    ..Default::default()
                },
            );
            implied
                .iter()
                .map(|name| {
                    assert!(ctx.should_skip(name), "--skip={entry} skips {name}");
                    ctx.deselected_reason(name)
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let mut quoted: Vec<String> = quoted.into_iter().map(str::to_string).collect();
    produced.sort();
    quoted.sort();
    assert_eq!(quoted, produced, "one quoted line per implied name");
}

/// A name the run's `--skip` holds only through an entry implying it names
/// that entry; a name it holds itself reads `excluded via --skip`.
#[test]
fn an_implied_skip_names_the_entry_that_implies_it() {
    let ctx = Context::new(
        Config::default(),
        ContextOptions {
            skip_stages: vec!["publish".to_string()],
            ..Default::default()
        },
    );
    assert_eq!(
        ctx.deselected_reason("announce"),
        "skipped announce — implied by --skip=publish"
    );
    let ctx = Context::new(
        Config::default(),
        ContextOptions {
            skip_stages: vec!["release".to_string(), "github-release".to_string()],
            ..Default::default()
        },
    );
    assert_eq!(
        ctx.deselected_reason("github-release"),
        "skipped github-release — excluded via --skip"
    );
}

#[test]
fn a_deselected_publisher_two_stages_reach_prints_its_line_once() {
    use crate::log::{LogLevel, StageLogger, Verbosity};
    let mut config = Config::default();
    config.crates.push(crate::config::CrateConfig {
        name: "app".to_string(),
        release: Some(crate::config::ReleaseConfig::default()),
        ..Default::default()
    });
    let ctx = Context::new(
        config,
        ContextOptions {
            skip_stages: vec!["release".to_string()],
            ..Default::default()
        },
    );
    let (publish, publish_cap) = StageLogger::with_capture("publish", Verbosity::Normal);
    let (release, release_cap) = StageLogger::with_capture("release", Verbosity::Normal);
    ctx.report_deselected(&publish, "github-release");
    ctx.report_deselected(&release, "github-release");
    ctx.report_deselected(&publish, "announce");
    let mut lines = publish_cap.printed_messages(LogLevel::Status);
    lines.extend(release_cap.printed_messages(LogLevel::Status));
    assert_eq!(
        lines,
        vec![
            "skipped github-release — implied by --skip=release".to_string(),
            "skipped announce — not in --publishers allowlist".to_string(),
        ]
    );
}

/// An implied skip prints its line only when the config has the entry it
/// skips: an `announce:` block, a custom publisher, a `milestones:` block,
/// a `release:` block. A name the operator's `--skip` holds itself prints
/// whatever the config holds.
#[test]
fn an_implied_skip_of_an_entry_the_config_does_not_have_prints_nothing() {
    use crate::config::{AnnounceConfig, MilestoneConfig, PublisherConfig, ReleaseConfig};
    use crate::log::{LogLevel, StageLogger, Verbosity};
    let names = [
        "announce",
        CUSTOM_PUBLISHERS,
        MILESTONE_CLOSE,
        "github-release",
    ];
    let printed = |config: Config, skip: &[&str]| {
        let ctx = Context::new(
            config,
            ContextOptions {
                skip_stages: skip.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            },
        );
        let (log, cap) = StageLogger::with_capture("publish", Verbosity::Normal);
        for name in names {
            ctx.report_deselected(&log, name);
        }
        cap.printed_messages(LogLevel::Status)
    };
    assert!(
        printed(Config::default(), &["publish", "release"]).is_empty(),
        "nothing configured, nothing printed"
    );
    let released_crate = crate::config::CrateConfig {
        name: "a".to_string(),
        path: "a".to_string(),
        release: Some(ReleaseConfig::default()),
        ..Default::default()
    };
    let configured = Config {
        announce: Some(AnnounceConfig::default()),
        publishers: Some(vec![PublisherConfig::default()]),
        milestones: Some(vec![MilestoneConfig::default()]),
        crates: vec![released_crate],
        ..Default::default()
    };
    // The top-level `release:` block is repository metadata no stage
    // releases from, so the implied github-release skip says nothing of it.
    assert!(
        printed(
            Config {
                release: Some(ReleaseConfig::default()),
                ..Default::default()
            },
            &["publish", "release"]
        )
        .is_empty(),
        "a top-level release block alone is no configured GitHub release"
    );
    assert_eq!(
        printed(configured, &["publish", "release"]),
        [
            "skipped announce — implied by --skip=publish",
            "skipped custom publishers — implied by --skip=publish",
            "skipped milestone close — implied by --skip=publish",
            "skipped github-release — implied by --skip=release",
        ]
    );
    assert_eq!(
        printed(Config::default(), &names),
        [
            "skipped announce — excluded via --skip",
            "skipped custom publishers — excluded via --skip",
            "skipped milestone close — excluded via --skip",
            "skipped github-release — excluded via --skip",
        ]
    );
    // A workspace's `skip:` implies what `--skip` implies, and the same
    // silence holds: its `publish` says nothing about an announce the config
    // does not have, and names the workspace for one it has.
    let workspace_printed = |config: Config| {
        let ctx = Context::new(
            config,
            ContextOptions {
                skip_stages: vec!["publish".to_string()],
                workspace_run_skip: super::WorkspaceRunSkip {
                    source: "workspace 'wcore'".to_string(),
                    tokens: vec!["publish".to_string()],
                },
                ..Default::default()
            },
        );
        let (log, cap) = StageLogger::with_capture("announce", Verbosity::Normal);
        ctx.report_deselected(&log, "announce");
        cap.printed_messages(LogLevel::Status)
    };
    assert!(workspace_printed(Config::default()).is_empty());
    assert_eq!(
        workspace_printed(Config {
            announce: Some(AnnounceConfig::default()),
            ..Default::default()
        }),
        ["skipped announce — workspace 'wcore' skips publish"]
    );
}

/// A workspace skip line two steps reach (preflight and the milestone close,
/// the announce render check and the announce stage) prints once, and a
/// different line still prints.
#[test]
fn a_skip_line_two_steps_reach_prints_once() {
    use crate::log::{LogLevel, StageLogger, Verbosity};
    let ctx = Context::new(Config::default(), ContextOptions::default());
    let (guard, guard_cap) = StageLogger::with_capture("prepublish-guard", Verbosity::Normal);
    let (announce, announce_cap) = StageLogger::with_capture("announce", Verbosity::Normal);
    let core = "skipped announce for crate 'core' — workspace 'core' skips publish";
    let app = "skipped announce for crate 'app' — workspace 'app' skips announce";
    ctx.report_skip_once(&guard, core);
    ctx.report_skip_once(&announce, core);
    ctx.report_skip_once(&announce, app);
    let mut lines = guard_cap.printed_messages(LogLevel::Status);
    lines.extend(announce_cap.printed_messages(LogLevel::Status));
    assert_eq!(lines, vec![core.to_string(), app.to_string()]);
}

/// The shipped build panics with [`UNROOTED_CONTEXT`] on a context with no
/// project root; the test build reads the working directory instead, so the
/// shipped answer is called directly.
#[test]
fn a_context_without_a_project_root_is_refused_with_the_documented_text() {
    let panic = std::panic::catch_unwind(|| super::state::refuse_unrooted_context())
        .expect_err("the shipped answer panics");
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .expect("a text panic");
    assert_eq!(message, super::UNROOTED_CONTEXT);
    assert_eq!(
        super::UNROOTED_CONTEXT,
        "a run context was built without ContextOptions::project_root; \
         build it with the directory of the run's config"
    );
}
