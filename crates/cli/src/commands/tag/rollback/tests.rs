use super::deletion::*;
use super::guard::*;
use super::registry_probe::*;
use super::release_probe::*;
use super::run::*;
use super::tags::*;
use super::types::*;
use anodizer_core::git;
use anodizer_core::log::{StageLogger, Verbosity};
use anyhow::Result;

#[test]
fn classifies_lockstep_release_tags() {
    assert_eq!(classify_tag("v1.2.3"), Some(TagKind::Lockstep));
    assert_eq!(classify_tag("v0.0.1"), Some(TagKind::Lockstep));
    assert_eq!(classify_tag("v10.20.30"), Some(TagKind::Lockstep));
}

#[test]
fn classifies_lockstep_prerelease_and_build_tags() {
    assert_eq!(classify_tag("v1.2.3-rc.1"), Some(TagKind::Lockstep));
    assert_eq!(classify_tag("v1.2.3-beta.10"), Some(TagKind::Lockstep));
    assert_eq!(classify_tag("v1.2.3+build.42"), Some(TagKind::Lockstep));
    assert_eq!(
        classify_tag("v1.2.3-rc.1+build.42"),
        Some(TagKind::Lockstep)
    );
}

#[test]
fn classifies_per_crate_tags() {
    assert_eq!(classify_tag("mycrate-v1.2.3"), Some(TagKind::PerCrate));
    assert_eq!(
        classify_tag("cfgd-operator-v0.4.0"),
        Some(TagKind::PerCrate)
    );
    assert_eq!(
        classify_tag("my_crate-v1.2.3-rc.1"),
        Some(TagKind::PerCrate)
    );
}

/// Writer/reader agreement. The unwind probes `run-<tag>/` for every tag
/// `classify_tag` accepts, while the release wrote that dir under
/// `derive_run_id`, which falls back to the short commit for any tag
/// `validate_run_id` rejects. A tag accepted here but rejected there is a
/// silent miss: the tag and its GitHub release get deleted with the
/// publisher state left live.
#[test]
fn every_classified_tag_is_a_valid_run_id() {
    for tag in [
        "v1.2.3",
        "v1.2.3-rc.1",
        "v1.2.3+build.42",
        "v1.2.3-rc.1+build.42",
        "mycrate-v1.2.3",
        "my_crate-v1.2.3-rc.1+sha.abc",
    ] {
        assert!(
            classify_tag(tag).is_some(),
            "fixture must be a tag the rollback claims: {tag}"
        );
        anodizer_stage_publish::rollback::validate_run_id(tag).unwrap_or_else(|e| {
            panic!("{tag} is rolled back by tag but written under a different run id: {e}")
        });
    }
}

#[test]
fn rejects_non_anodizer_shaped_tags() {
    assert_eq!(classify_tag("foo-bar"), None);
    assert_eq!(classify_tag("v1.2"), None);
    assert_eq!(classify_tag("v1"), None);
    assert_eq!(classify_tag("release-1.2.3"), None);
    assert_eq!(classify_tag("tag-without-version"), None);
    assert_eq!(classify_tag(""), None);
    assert_eq!(classify_tag("v1.2.3.4"), None);
}

#[test]
fn scope_lockstep_excludes_per_crate() {
    assert!(scope_includes(Scope::Lockstep, TagKind::Lockstep));
    assert!(!scope_includes(Scope::Lockstep, TagKind::PerCrate));
}

#[test]
fn scope_per_crate_excludes_lockstep() {
    assert!(scope_includes(Scope::PerCrate, TagKind::PerCrate));
    assert!(!scope_includes(Scope::PerCrate, TagKind::Lockstep));
}

#[test]
fn scope_all_accepts_both() {
    assert!(scope_includes(Scope::All, TagKind::Lockstep));
    assert!(scope_includes(Scope::All, TagKind::PerCrate));
}

#[test]
fn scope_parser_round_trip() {
    assert_eq!("all".parse::<Scope>().unwrap(), Scope::All);
    assert_eq!("lockstep".parse::<Scope>().unwrap(), Scope::Lockstep);
    assert_eq!("per-crate".parse::<Scope>().unwrap(), Scope::PerCrate);
    assert_eq!("percrate".parse::<Scope>().unwrap(), Scope::PerCrate);
    assert!("nope".parse::<Scope>().is_err());
}

#[test]
fn mode_parser_round_trip() {
    assert_eq!("revert".parse::<Mode>().unwrap(), Mode::Revert);
    assert_eq!("reset".parse::<Mode>().unwrap(), Mode::Reset);
    assert!("rewind".parse::<Mode>().is_err());
}

#[test]
fn revert_message_uses_lockstep_as_subject() {
    let msg = build_revert_message(
        "abcdef1234567890",
        &[
            "mycrate-v1.0.0".into(),
            "v1.0.0".into(),
            "other-v1.0.0".into(),
        ],
        false,
    );
    assert!(
        msg.starts_with(
            "chore(release): rollback v1.0.0, mycrate-v1.0.0, other-v1.0.0 [skip ci]\n"
        ),
        "{msg}"
    );
    assert!(msg.contains("Reverts abcdef1."));
    assert!(msg.contains("Tags deleted: mycrate-v1.0.0, v1.0.0, other-v1.0.0"));
}

#[test]
fn revert_message_names_every_tag_in_the_order_given_when_no_lockstep() {
    let msg = build_revert_message(
        "abcdef1234567890",
        &["mycrate-v1.0.0".into(), "other-v1.0.0".into()],
        false,
    );
    assert!(
        msg.starts_with("chore(release): rollback mycrate-v1.0.0, other-v1.0.0 [skip ci]\n"),
        "{msg}"
    );
}

/// A subject naming every tag past 72 characters names the first and how
/// many more; the body still lists each.
#[test]
fn revert_message_names_the_first_tag_and_how_many_more_past_the_subject_limit() {
    let tags: Vec<String> = [
        "alpha-v1.0.0",
        "bravo-v2.0.0",
        "charlie-v3.0.0",
        "delta-v4.0.0",
    ]
    .map(String::from)
    .to_vec();
    let msg = build_revert_message("abcdef1234567890", &tags, false);
    let subject = msg.lines().next().unwrap();
    assert_eq!(
        subject,
        "chore(release): rollback alpha-v1.0.0 and 3 more [skip ci]"
    );
    assert!(
        msg.contains("Tags deleted: alpha-v1.0.0, bravo-v2.0.0, charlie-v3.0.0, delta-v4.0.0"),
        "{msg}"
    );
    let one = build_revert_message("abcdef1234567890", &["core-v1.0.0".into()], false);
    assert!(
        one.starts_with("chore(release): rollback core-v1.0.0 [skip ci]\n"),
        "{one}"
    );
    let none = build_revert_message("abcdef1234567890", &[], false);
    assert!(
        none.starts_with("chore(release): rollback release [skip ci]\n"),
        "{none}"
    );
}

#[test]
fn revert_message_dry_run_marks_pending_tag_deletion() {
    let msg = build_revert_message("abcdef1234567890", &["v1.0.0".into()], true);
    assert!(
        msg.contains("Tags that WOULD be deleted: v1.0.0"),
        "dry-run preview must distinguish pending deletion: {msg}"
    );
    assert!(
        !msg.contains("\nTags deleted:"),
        "dry-run preview must NOT emit the real-run label: {msg}"
    );
}

#[test]
fn per_crate_regex_rejects_leading_digit() {
    // Cargo crate names must start with a letter; the rollback
    // regex must not accept `9-foo-v1.2.3` as a per-crate tag.
    assert_eq!(classify_tag("9-foo-v1.2.3"), None);
    assert_eq!(classify_tag("0bad-v1.0.0"), None);
    // Underscore-leading is still accepted (matches cargo identifier rules).
    assert_eq!(classify_tag("_foo-v1.2.3"), Some(TagKind::PerCrate));
}

#[test]
fn safety_check_prefix_admits_anodizer_revert_only() {
    // anodizer's own prior revert subject — admissible.
    let anodizer_subject = "Revert \"chore(release): rollback v1.2.3 [skip ci]\"";
    assert!(
        anodizer_subject.starts_with(ANODIZER_REVERT_SUBJECT_PREFIX.as_str()),
        "anodizer-generated revert must be recognised"
    );
    // GitHub's "Revert this PR" button subject — must NOT be admitted.
    let github_subject = "Revert \"feat: add new flag\"";
    assert!(
        !github_subject.starts_with(ANODIZER_REVERT_SUBJECT_PREFIX.as_str()),
        "unrelated revert PR subjects must NOT be admitted as anodizer-shaped"
    );
}

// Fixture-repo integration tests — exercise the safety-check path
// and dry-run no-mutation guarantee against a real tempdir git repo.

use std::path::Path;
use std::process::Command;

fn run_git(dir: &Path, args: &[&str]) {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@test.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@test.com");
            cmd
        },
        "git",
    );
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Build a repo with: initial commit -> bump commit (tagged vX.Y.Z),
/// optionally followed by extra commits to exercise the safety check.
fn init_bump_repo(dir: &Path, extra_commits: usize) -> String {
    run_git(dir, &["init", "-b", "master"]);
    run_git(dir, &["config", "user.email", "test@test.com"]);
    run_git(dir, &["config", "user.name", "test"]);
    std::fs::write(dir.join("README"), "init").unwrap();
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "initial"]);

    std::fs::write(dir.join("Cargo.toml"), "[package]\nversion = \"1.0.0\"\n").unwrap();
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "chore(release): v1.0.0"]);
    run_git(dir, &["tag", "v1.0.0"]);

    let bump_sha = String::from_utf8(
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(["rev-parse", "HEAD"]).current_dir(dir);
                cmd
            },
            "git",
        )
        .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    for i in 0..extra_commits {
        let fname = format!("extra-{i}.txt");
        std::fs::write(dir.join(&fname), "x").unwrap();
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-m", &format!("feat: extra work {i}")]);
    }

    bump_sha
}

/// Give a fixture repo a resolvable non-github.com origin: the
/// published-state guard's probe is inapplicable there (warn +
/// proceed), letting tests exercise their actual subject without
/// tripping the unresolvable-origin fail-closed refusal. The URL is
/// never contacted — these tests run with `dry_run` / `no_push`.
fn add_non_github_origin(dir: &Path) {
    run_git(
        dir,
        &["remote", "add", "origin", "https://gitlab.example/o/r.git"],
    );
}

/// Write a config with no crates.io-targeting crate, satisfying the
/// guard's fail-closed config requirement without arming the index
/// probe — the run-path tests below exercise git mechanics, not the
/// probe.
fn write_minimal_config(dir: &Path) {
    std::fs::write(dir.join(".anodizer.yaml"), "project_name: fixture\n").unwrap();
}

fn opts_for(dir: &Path, sha: Option<String>) -> RollbackOpts {
    let _ = dir; // cwd is process-global; the with-guard helpers below set it
    RollbackOpts {
        config: None,
        sha,
        dry_run: false,
        no_push: true,
        force: false,
        all_tags: false,
        scope: Scope::All,
        mode: Mode::Revert,
        branch: None,
        verbose: false,
        debug: false,
        quiet: true,
    }
}

/// Process-wide cwd swap. Marked `serial(cwd)` — the workspace-canonical
/// cwd serial group — so these swappers mutually exclude with every other
/// cwd-touching test in this binary (e.g. `helpers::resolve_git_context`).
use serial_test::serial;

#[test]
#[serial(cwd)]
fn safety_check_fires_when_non_bump_commits_sit_on_top() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let bump_sha = init_bump_repo(dir, 2);
    add_non_github_origin(dir);
    write_minimal_config(dir);

    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    let opts = opts_for(dir, Some(bump_sha));
    let err = run(opts).expect_err("safety check should fire");
    let msg = format!("{err}");
    assert!(msg.contains("cannot rollback"), "got: {msg}");
    assert!(
        msg.contains("non-bump commit"),
        "missing safety-check phrasing: {msg}"
    );
}

#[test]
#[serial(cwd)]
fn safety_check_passes_against_clean_head_at_bump_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let _bump_sha = init_bump_repo(dir, 0);
    add_non_github_origin(dir);
    write_minimal_config(dir);

    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    // HEAD == bump_sha; safety check trivially passes (no commits
    // between HEAD and target).
    let mut opts = opts_for(dir, None);
    opts.dry_run = true; // don't mutate the fixture
    run(opts).expect("safety check should pass at HEAD == bump commit");

    // Tag still present (dry-run guarantee).
    let tags = git::get_tags_at_head_in(dir).unwrap();
    assert_eq!(tags, vec!["v1.0.0".to_string()]);
}

#[test]
#[serial(cwd)]
fn dry_run_makes_no_mutations() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let _bump_sha = init_bump_repo(dir, 0);
    let head_before = String::from_utf8(
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(["rev-parse", "HEAD"]).current_dir(dir);
                cmd
            },
            "git",
        )
        .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    add_non_github_origin(dir);
    write_minimal_config(dir);

    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    let mut opts = opts_for(dir, None);
    opts.dry_run = true;
    run(opts).expect("dry-run should succeed");

    // Tag still present.
    let tags = git::get_tags_at_head_in(dir).unwrap();
    assert_eq!(tags, vec!["v1.0.0".to_string()]);
    // HEAD unchanged.
    let head_after = String::from_utf8(
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(["rev-parse", "HEAD"]).current_dir(dir);
                cmd
            },
            "git",
        )
        .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    assert_eq!(head_before, head_after);
}

#[test]
#[serial(cwd)]
fn no_push_skips_remote_ops_but_does_local_revert() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let bump_sha = init_bump_repo(dir, 0);
    // Non-github origin only; `no_push` keeps push_branch_in from contacting it.
    add_non_github_origin(dir);
    write_minimal_config(dir);

    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    let opts = RollbackOpts {
        config: None,
        sha: None,
        dry_run: false,
        no_push: true,
        force: false,
        all_tags: false,
        scope: Scope::All,
        mode: Mode::Revert,
        branch: None,
        verbose: false,
        debug: false,
        quiet: true,
    };
    run(opts).expect("no-push rollback should succeed locally");

    // Local tag gone.
    let tags = git::get_tags_at_sha_in(dir, &bump_sha).unwrap();
    assert!(
        tags.is_empty(),
        "expected no tags at bump_sha; got {tags:?}"
    );

    // Revert commit sits on top of the bump.
    let subj = git::commit_subject_in(dir, "HEAD").unwrap();
    assert!(
        subj.starts_with("chore(release): rollback v1.0.0"),
        "unexpected HEAD subject: {subj}"
    );
}

#[test]
#[serial(cwd)]
fn a_tag_on_a_commit_of_the_operators_own_is_deleted_and_the_commit_kept_in_both_modes() {
    for mode in [Mode::Revert, Mode::Reset] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let _ = init_bump_repo(dir, 0);
        // A tag made by hand on a commit of the operator's own, with work
        // under it a revert or reset would undo.
        std::fs::write(dir.join("work.txt"), "x").unwrap();
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-m", "fix: core thing"]);
        run_git(dir, &["tag", "core-v0.1.1"]);
        add_non_github_origin(dir);
        write_minimal_config(dir);
        let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

        let mut opts = opts_for(dir, None);
        opts.mode = mode;
        run(opts).unwrap_or_else(|e| panic!("{mode:?}: {e:#}"));

        assert!(
            git::get_tags_at_head_in(dir).unwrap().is_empty(),
            "{mode:?}"
        );
        assert_eq!(
            git::commit_subject_in(dir, "HEAD").unwrap(),
            "fix: core thing",
            "{mode:?}: the operator's commit must stay HEAD"
        );
        assert!(dir.join("work.txt").exists(), "{mode:?}");
    }
}

#[test]
#[serial(cwd)]
fn skips_tags_not_matching_anodizer_shape() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let bump_sha = init_bump_repo(dir, 0);
    add_non_github_origin(dir);
    write_minimal_config(dir);
    // Add a non-anodizer tag at the same SHA.
    run_git(dir, &["tag", "internal-release"]);

    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    let opts = RollbackOpts {
        config: None,
        sha: None,
        dry_run: false,
        no_push: true,
        force: false,
        all_tags: false,
        scope: Scope::All,
        mode: Mode::Revert,
        branch: None,
        verbose: false,
        debug: false,
        quiet: true,
    };
    run(opts).expect("rollback should ignore non-anodizer tag");

    // Non-anodizer tag survived; anodizer tag is gone.
    let surviving = git::get_tags_at_sha_in(dir, &bump_sha).unwrap();
    assert_eq!(surviving, vec!["internal-release".to_string()]);
}

// --branch flag + detached-HEAD branch resolution.

#[test]
fn resolve_push_branch_honors_explicit_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    // No git init required — explicit branch short-circuits before
    // hitting git_output_in.
    // Explicit short-circuits before any git query; SHA is irrelevant.
    let b = resolve_push_branch(
        dir,
        "0000000000000000000000000000000000000000",
        Some("release/v9.9.9-prep"),
    )
    .unwrap();
    assert_eq!(b, "release/v9.9.9-prep");
}

#[test]
fn resolve_push_branch_hard_fails_on_detached_head_without_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    // Build a repo whose HEAD is detached AND no branch points at
    // it: commit twice on master, then `git checkout --detach` the
    // older sha — master now points past HEAD.
    run_git(dir, &["init", "-b", "master"]);
    run_git(dir, &["config", "user.email", "t@t.com"]);
    run_git(dir, &["config", "user.name", "t"]);
    std::fs::write(dir.join("a"), "1").unwrap();
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "c1"]);
    let older_sha = String::from_utf8(
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(["rev-parse", "HEAD"]).current_dir(dir);
                cmd
            },
            "git",
        )
        .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    std::fs::write(dir.join("a"), "2").unwrap();
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "c2"]);
    run_git(dir, &["checkout", "--detach", &older_sha]);

    // An empty env source means the `GITHUB_REF_NAME` fallback can't
    // supply a value, then verify the hard-fail reports the remediation.
    let env = anodizer_core::MapEnvSource::new();

    // No remote configured → SHA-derivation returns empty, falls
    // through to get_current_branch_in, which fails on detached
    // HEAD with no env fallback → operator-friendly hard-fail.
    let err = resolve_push_branch_with_env(dir, &older_sha, None, &env).unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("cannot determine branch for revert push"),
        "missing hard-fail phrasing: {msg}"
    );
    assert!(
        msg.contains("--branch <name>"),
        "hard-fail must name the remediation flag: {msg}"
    );
}

#[test]
fn resolve_push_branch_hard_fails_when_github_ref_name_looks_like_tag() {
    // Same shape as above (detached HEAD with no pointing branch),
    // but GITHUB_REF_NAME is set to a tag-shaped value. The
    // is_branchlike guard in get_current_branch_in must reject it,
    // and resolve_push_branch must return the operator-friendly
    // hard-fail (not silently push to a branch named after the tag).
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    run_git(dir, &["init", "-b", "master"]);
    run_git(dir, &["config", "user.email", "t@t.com"]);
    run_git(dir, &["config", "user.name", "t"]);
    std::fs::write(dir.join("a"), "1").unwrap();
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "c1"]);
    let older_sha = String::from_utf8(
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(["rev-parse", "HEAD"]).current_dir(dir);
                cmd
            },
            "git",
        )
        .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    std::fs::write(dir.join("a"), "2").unwrap();
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "c2"]);
    run_git(dir, &["checkout", "--detach", &older_sha]);

    let env = anodizer_core::MapEnvSource::new().with("GITHUB_REF_NAME", "v0.4.5");

    let err = resolve_push_branch_with_env(dir, &older_sha, None, &env).unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("cannot determine branch for revert push"),
        "tag-shaped GITHUB_REF_NAME must trigger the operator-facing hard-fail: {msg}"
    );
}

#[test]
fn resolve_push_branch_explicit_branch_wins_over_detached_head() {
    // Even when auto-resolution would hard-fail, --branch wins.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    run_git(dir, &["init", "-b", "master"]);
    run_git(dir, &["config", "user.email", "t@t.com"]);
    run_git(dir, &["config", "user.name", "t"]);
    std::fs::write(dir.join("a"), "1").unwrap();
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "c1"]);
    let older_sha = String::from_utf8(
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(["rev-parse", "HEAD"]).current_dir(dir);
                cmd
            },
            "git",
        )
        .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    std::fs::write(dir.join("a"), "2").unwrap();
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "c2"]);
    run_git(dir, &["checkout", "--detach", &older_sha]);

    // --branch short-circuits before any env read, so an empty env source
    // proves the explicit flag wins regardless of `GITHUB_REF_NAME`.
    let env = anodizer_core::MapEnvSource::new();
    let b = resolve_push_branch_with_env(dir, &older_sha, Some("master"), &env).unwrap();
    assert_eq!(b, "master");
}

// Published-release guard. Drives `check_no_published_releases`
// with a stub `gh` script in a tempdir (no PATH mutation) against a
// fixture repo whose origin is GitHub-shaped (local config only —
// no network is touched; the stub answers the API call).

/// Write an executable stub standing in for the `gh` CLI.
#[cfg(unix)]
fn write_gh_stub(dir: &Path, body: &str) -> std::path::PathBuf {
    let path = dir.join("gh-stub");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &path,
        &format!("#!/bin/sh\n{body}\n"),
    );
    path
}

/// Fixture repo with a GitHub-shaped origin so
/// `resolve_repo_slug_in` resolves owner/repo without a network.
fn init_github_origin_repo(dir: &Path) {
    let _ = init_bump_repo(dir, 0);
    run_git(
        dir,
        &["remote", "add", "origin", "https://github.com/o/r.git"],
    );
}

/// The cause the standard library gives for a program path that does not
/// exist: `ENOENT` on Unix and `ERROR_FILE_NOT_FOUND` on Windows, both 2.
const MISSING_PROGRAM_CAUSE: &str = "(os error 2)";

fn quiet_log() -> StageLogger {
    StageLogger::new("test", Verbosity::Quiet)
}

/// crates.io index probe stub that must never be consulted — used by
/// tests whose fixtures carry no repo config (no tag→crate mapping
/// exists), checking that the probe layer stays quiet on that path.
fn probe_untouched(_: &str, _: &str) -> Result<bool> {
    panic!("crates.io index probe must not be consulted on this path")
}

/// Moderated-registry probe stub reporting "never submitted", so tests
/// targeting the crates.io layer (or the summary/release layers)
/// exercise their subject in isolation.
#[cfg(unix)]
fn moderated_probe_clear(_: &str, _: &str) -> Result<Option<String>> {
    Ok(None)
}

/// Winget sibling of [`moderated_probe_clear`].
#[cfg(unix)]
fn winget_probe_clear(_: &WingetProbeSpec) -> Result<Option<String>> {
    Ok(None)
}

/// npm/pypi immutable-registry probe stub reporting "not published", so
/// tests targeting other layers (crates.io, summary, release) exercise
/// their subject in isolation.
#[cfg(unix)]
fn immutable_probe_clear(_: &str, _: &str, _: &str) -> Result<bool> {
    Ok(false)
}

/// npm/pypi probe stub that must never be consulted. It checks that a path
/// leaves the immutable-registry probe layer quiet (no npm/pypi config, or
/// the tag doesn't version the entry).
fn immutable_probe_untouched(_: &str, _: &str, _: &str) -> Result<bool> {
    panic!("npm/pypi burn probe must not be consulted on this path")
}

/// Wrap a crates.io index probe into the full [`BurnProbes`] set with
/// clear npm/pypi + moderated-registry probes.
#[cfg(unix)]
fn probes_with_crates_io(index: &(dyn Fn(&str, &str) -> Result<bool> + Sync)) -> BurnProbes<'_> {
    BurnProbes {
        crates_io: index,
        npm: &immutable_probe_clear,
        pypi: &immutable_probe_clear,
        chocolatey: &moderated_probe_clear,
        winget: &winget_probe_clear,
    }
}

/// Wrap an npm + a pypi immutable-registry probe into the full
/// [`BurnProbes`] set with a clear (never-burned) crates.io probe and
/// clear moderated-registry probes.
#[cfg(unix)]
fn probes_with_npm_pypi<'a>(
    npm: &'a (dyn Fn(&str, &str, &str) -> Result<bool> + Sync),
    pypi: &'a (dyn Fn(&str, &str, &str) -> Result<bool> + Sync),
) -> BurnProbes<'a> {
    BurnProbes {
        crates_io: &crates_io_probe_clear,
        npm,
        pypi,
        chocolatey: &moderated_probe_clear,
        winget: &winget_probe_clear,
    }
}

/// crates.io index probe stub reporting "not published" — used by the
/// npm/pypi tests so the crates.io layer clears and their subject (the
/// immutable-registry probe) is exercised in isolation.
#[cfg(unix)]
fn crates_io_probe_clear(_: &str, _: &str) -> Result<bool> {
    Ok(false)
}

/// One crates.io-targeting crate plus a top-level `pypis:`/`npms:` entry
/// versioned by that crate's tag family, for the npm/pypi burn-probe tests.
#[cfg(unix)]
fn config_with_pypi(
    crate_name: &str,
    tag_tmpl: &str,
    entry: anodizer_core::config::PypiConfig,
) -> anodizer_core::config::Config {
    let mut config = single_crate_config(crate_name, tag_tmpl);
    config.pypis = Some(vec![entry]);
    config
}

#[cfg(unix)]
fn config_with_npm(
    crate_name: &str,
    tag_tmpl: &str,
    entry: anodizer_core::config::NpmConfig,
) -> anodizer_core::config::Config {
    let mut config = single_crate_config(crate_name, tag_tmpl);
    config.npms = Some(vec![entry]);
    config
}

#[cfg(unix)]
fn single_crate_config(crate_name: &str, tag_tmpl: &str) -> anodizer_core::config::Config {
    let mut config = anodizer_core::config::Config::default();
    config.crates = vec![anodizer_core::config::CrateConfig {
        name: crate_name.to_string(),
        tag_template: Some(tag_tmpl.to_string()),
        ..Default::default()
    }];
    config
}

/// Config with no crates.io-targeting crate: layer 2 has nothing to
/// probe, so layer-1/3 tests exercise their subject in isolation.
/// Named (rather than inlining `Config::default()` at call sites) so
/// the six guard tests state the fixture's INTENT — "no cargo crate"
/// is the property under test, not an incidental default.
#[cfg(unix)]
fn no_cargo_config() -> anodizer_core::config::Config {
    anodizer_core::config::Config::default()
}

/// Minimal in-memory repo config: one crates.io-targeting cargo crate
/// per `(name, tag_template)` pair.
fn config_with_cargo_crates(crates: &[(&str, &str)]) -> anodizer_core::config::Config {
    let mut config = anodizer_core::config::Config::default();
    config.crates = crates
        .iter()
        .map(|(name, tmpl)| anodizer_core::config::CrateConfig {
            name: name.to_string(),
            tag_template: Some(tmpl.to_string()),
            publish: Some(anodizer_core::config::PublishConfig {
                cargo: Some(anodizer_core::config::CargoPublishConfig::default()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .collect();
    config
}

#[test]
#[cfg(unix)]
fn guard_refuses_when_release_is_published() {
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo '{"id": 1, "draft": false}'"#);

    let err = check_no_published_releases(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &tmp.path().join("dist"),
        &quiet_log(),
        &[],
    )
    .expect_err("published release must block rollback");
    let msg = err.to_string();
    assert!(msg.contains("refusing to roll back"), "got: {msg}");
    assert!(msg.contains("v1.0.0"), "must name the blocking tag: {msg}");
    assert!(
        msg.contains("--force"),
        "must name the override flag: {msg}"
    );
    assert!(
        err.downcast_ref::<RollbackRefusal>().is_some(),
        "a published-release refusal must be typed for the failure policy"
    );
    assert!(
        msg.contains("ORPHAN"),
        "must warn the release may be an orphan of a pre-cleanup rollback: {msg}"
    );
    let sha = anodizer_core::git::rev_verify_commit_in(tmp.path(), "v1.0.0").unwrap();
    let hint = format!(
        "gh run download <release-run-id> -n run-summary-{sha} -D {}",
        tmp.path().join("dist").display()
    );
    assert!(
        msg.contains(&hint),
        "must name the run-summary artifact fetch for the tag's commit: {msg}"
    );
}

#[test]
#[cfg(unix)]
fn published_release_refusal_keeps_a_placeholder_sha_for_an_unresolvable_tag() {
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo '{"id": 1, "draft": false}'"#);

    let err = check_no_published_releases(
        tmp.path(),
        &gh,
        &["v9.9.9".to_string()],
        &tmp.path().join("dist"),
        &quiet_log(),
        &[],
    )
    .expect_err("published release must block rollback");
    let msg = err.to_string();
    assert!(
        msg.contains("-n run-summary-<sha> -D"),
        "a tag with no local commit keeps the <sha> placeholder: {msg}"
    );
}

#[test]
#[cfg(unix)]
fn guard_allows_when_release_is_draft() {
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo '{"id": 1, "draft": true}'"#);

    check_no_published_releases(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &tmp.path().join("dist"),
        &quiet_log(),
        &[],
    )
    .expect("draft release is reversible; rollback may proceed");
}

#[test]
#[cfg(unix)]
fn guard_treats_missing_draft_field_as_published() {
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo '{"id": 1}'"#);

    let err = check_no_published_releases(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &tmp.path().join("dist"),
        &quiet_log(),
        &[],
    )
    .expect_err("a release whose draft state is unknown must block");
    assert!(err.to_string().contains("refusing to roll back"));
}

#[test]
#[cfg(unix)]
fn guard_allows_when_no_release_exists() {
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(
        tmp.path(),
        r#"echo 'gh: HTTP 404: Not Found (https://api.github.com/...)' >&2; exit 1"#,
    );

    check_no_published_releases(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &tmp.path().join("dist"),
        &quiet_log(),
        &[],
    )
    .expect("404 means no release; rollback may proceed");
}

#[test]
fn guard_fails_closed_on_indeterminate_probe() {
    // gh binary missing entirely — with a GitHub-shaped origin and
    // no summary, an unanswerable probe means zero evidence the
    // version is safe to destroy: refuse and point at --force.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let missing = tmp.path().join("nonexistent-gh");

    let err = check_no_published_releases(
        tmp.path(),
        &missing,
        &["v1.0.0".to_string()],
        &tmp.path().join("dist"),
        &quiet_log(),
        &[],
    )
    .expect_err("indeterminate probe must fail closed");
    let msg = err.to_string();
    assert!(msg.contains("could not determine"), "got: {msg}");
    assert!(
        msg.contains("failed to spawn gh CLI (") && msg.contains(MISSING_PROGRAM_CAUSE),
        "the probe's reason must carry the spawn error's cause: {msg}"
    );
    assert!(msg.contains("v1.0.0"), "must name the tag: {msg}");
    assert!(msg.contains("--force"), "must name the escape hatch: {msg}");
    assert!(
        err.downcast_ref::<RollbackRefusal>().is_none(),
        "an indeterminate (transient) fail-closed is mechanical, not a \
             by-design refusal — it must NOT be typed as RollbackRefusal"
    );
}

#[test]
fn guard_fails_closed_when_origin_unresolvable() {
    // No 'origin' remote at all — zero evidence either way, so the
    // guard must refuse, not warn-and-proceed.
    let tmp = tempfile::tempdir().unwrap();
    let _ = init_bump_repo(tmp.path(), 0);
    let gh = tmp.path().join("gh-never-spawned");

    let err = check_no_published_releases(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &tmp.path().join("dist"),
        &quiet_log(),
        &[],
    )
    .expect_err("unresolvable origin must fail closed");
    let msg = err.to_string();
    assert!(msg.contains("refusing to roll back"), "got: {msg}");
    assert!(msg.contains("'origin'"), "must name the remote: {msg}");
    assert!(msg.contains("--force"), "must name the escape hatch: {msg}");
}

#[test]
fn guard_proceeds_for_resolvable_non_github_origin() {
    // Origin resolves but is not github.com-shaped — the one
    // genuinely-inapplicable case: no github.com release can exist,
    // so the guard warns and proceeds without spawning the probe.
    let tmp = tempfile::tempdir().unwrap();
    let _ = init_bump_repo(tmp.path(), 0);
    run_git(
        tmp.path(),
        &["remote", "add", "origin", "https://gitlab.com/o/r.git"],
    );
    let gh = tmp.path().join("gh-never-spawned");

    check_no_published_releases(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &tmp.path().join("dist"),
        &quiet_log(),
        &[],
    )
    .expect("non-github.com origin carries no probe signal; rollback may proceed");
}

#[test]
#[cfg(unix)]
fn guard_fails_closed_on_gh_auth_error() {
    // gh present but erroring (auth/network) — same fail-closed
    // ruling as a missing gh, with the probe error reported.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(
        tmp.path(),
        r#"echo 'gh: HTTP 401: Bad credentials' >&2; exit 1"#,
    );

    let err = check_no_published_releases(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &tmp.path().join("dist"),
        &quiet_log(),
        &[],
    )
    .expect_err("auth-failed probe must fail closed");
    assert!(
        err.to_string().contains("401"),
        "must carry the probe error"
    );
}

#[test]
#[serial(cwd)]
#[cfg(unix)]
fn run_refuses_rollback_when_release_is_published() {
    // End-to-end through `run_with_gh`: the stub `gh` reports a
    // published release for v1.0.0 → rollback must refuse before
    // any mutation (tag intact, HEAD untouched).
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_github_origin_repo(dir);
    let gh = write_gh_stub(dir, r#"echo '{"id": 1, "draft": false}'"#);

    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    let err =
        run_with_gh(opts_for(dir, None), &gh).expect_err("published release must refuse rollback");
    assert!(err.to_string().contains("refusing to roll back"));

    let tags = git::get_tags_at_head_in(dir).unwrap();
    assert!(
        tags.contains(&"v1.0.0".to_string()),
        "tag must survive a refused rollback; got {tags:?}"
    );
}

#[test]
#[serial(cwd)]
#[cfg(unix)]
fn run_force_bypasses_published_release_guard() {
    // Same fixture, but --force: the guard is skipped (the stub gh
    // would refuse) and the local rollback completes. The stub
    // lives OUTSIDE the repo so the revert's dirty-tree check
    // doesn't trip on an untracked file.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_github_origin_repo(dir);
    let stub_dir = tempfile::tempdir().unwrap();
    let _gh = write_gh_stub(stub_dir.path(), r#"echo '{"id": 1, "draft": false}'"#);

    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    let mut opts = opts_for(dir, None);
    opts.force = true;
    run(opts).expect("--force rollback must proceed without the guard");
    let tags = git::get_tags_at_head_in(dir).unwrap();
    assert!(
        !tags.contains(&"v1.0.0".to_string()),
        "tag must be deleted under --force"
    );
}

// GitHub release cleanup: a rolled-back tag's release belongs to the
// aborted attempt and is deleted alongside the tag (matched by tag).

/// gh stub that records every invocation's args to `record` and
/// answers GETs with a release object (id 7) while accepting DELETEs.
#[cfg(unix)]
fn write_recording_gh_stub(dir: &Path, record: &Path) -> std::path::PathBuf {
    write_gh_stub(
        dir,
        &format!(
            "echo \"$@\" >> {record}\n\
                 case \"$*\" in *DELETE*) exit 0;; *) echo '{{\"id\": 7, \"draft\": true}}';; esac",
            record = record.display()
        ),
    )
}

#[test]
#[cfg(unix)]
fn release_cleanup_deletes_release_matched_by_tag() {
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let record = tmp.path().join("gh-calls.log");
    let gh = write_recording_gh_stub(tmp.path(), &record);

    delete_release_at_tag(
        tmp.path(),
        &gh,
        "v1.0.0",
        true,
        &DraftListings::new(),
        &quiet_log(),
    );

    let calls = std::fs::read_to_string(&record).expect("gh must have been consulted");
    assert!(
        calls.contains("/repos/o/r/releases/tags/v1.0.0"),
        "lookup must match by THIS tag only: {calls}"
    );
    assert!(
        calls.contains("-X DELETE /repos/o/r/releases/7"),
        "must delete the release id the tag lookup returned: {calls}"
    );
}

/// A gh stub whose tag lookup answers `HTTP 404`, whose repository lookup
/// answers that the credential can push, and whose releases listing runs
/// `listing`; it records every call to `record`.
#[cfg(unix)]
fn write_lookup_404_gh_stub(dir: &Path, record: &Path, listing: &str) -> std::path::PathBuf {
    write_lookup_404_gh_stub_with(dir, record, r#"{"push": true}"#, listing)
}

/// [`write_lookup_404_gh_stub`] with the repository lookup answering
/// `permissions`.
#[cfg(unix)]
fn write_lookup_404_gh_stub_with(
    dir: &Path,
    record: &Path,
    permissions: &str,
    listing: &str,
) -> std::path::PathBuf {
    write_lookup_404_gh_stub_as(dir, record, permissions, "ghp_classic", listing)
}

/// [`write_lookup_404_gh_stub_with`] whose `gh auth token` prints `token`.
#[cfg(unix)]
fn write_lookup_404_gh_stub_as(
    dir: &Path,
    record: &Path,
    permissions: &str,
    token: &str,
    listing: &str,
) -> std::path::PathBuf {
    write_gh_stub(
        dir,
        &format!(
            "echo \"$@\" >> {record}\n\
                 case \"$*\" in 'auth token') echo '{token}';; \
                 *releases/tags/*) echo 'gh: Not Found (HTTP 404)' >&2; exit 1;; \
                 *releases\\?per_page*) {listing};; \
                 'api /repos/o/r') echo '{{\"permissions\": {permissions}}}';; \
                 'api /user') echo '{{\"login\": \"octo\"}}';; \
                 *collaborators/octo/permission*) echo '{{\"role_name\": \"write\"}}';; \
                 *) exit 0;; esac",
            record = record.display()
        ),
    )
}

#[test]
#[cfg(unix)]
fn release_cleanup_noop_when_no_release_exists() {
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let record = tmp.path().join("gh-calls.log");
    let gh = write_lookup_404_gh_stub(
        tmp.path(),
        &record,
        r#"echo '[{"id": 3, "tag_name": "v0.9.0"}]'"#,
    );

    let outcome = delete_release_at_tag(
        tmp.path(),
        &gh,
        "v1.0.0",
        true,
        &DraftListings::new(),
        &quiet_log(),
    );

    assert!(matches!(outcome, ReleaseCleanup::Cleared));
    let calls = std::fs::read_to_string(&record).expect("lookup must have run");
    assert!(
        calls.contains("api /repos/o/r\n")
            && calls.contains("api --paginate /repos/o/r/releases?per_page=100"),
        "a 404 is read as absent only beside a listing of every page by a credential that can \
         push: {calls}"
    );
    assert!(
        !calls.contains("DELETE"),
        "no release means no DELETE call: {calls}"
    );
}

/// A lookup 404 the same credential cannot back with a releases listing,
/// or one the listing contradicts, keeps the tag of an attributed rollback.
#[test]
#[cfg(unix)]
fn release_cleanup_keeps_the_tag_when_a_404_has_no_listing_behind_it() {
    for (listing, why) in [
        (
            "echo 'gh: Not Found (HTTP 404)' >&2; exit 1",
            "cannot tell an absent target from one this credential cannot see: listing the \
             releases of o/r answered: gh api GET /repos/o/r/releases?per_page=100 failed: gh: \
             Not Found (HTTP 404)",
        ),
        (
            "echo 'gh: Bad credentials (HTTP 401)' >&2; exit 1",
            "cannot tell an absent target from one this credential cannot see",
        ),
        (
            "echo 'gh: Forbidden (HTTP 403)' >&2; exit 1",
            "cannot tell an absent target from one this credential cannot see",
        ),
        (
            r#"echo '[{"id": 7, "tag_name": "v1.0.0"}]'"#,
            "yet the releases of o/r still list v1.0.0",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        init_github_origin_repo(tmp.path());
        let record = tmp.path().join("gh-calls.log");
        let gh = write_lookup_404_gh_stub(tmp.path(), &record, listing);
        let (log, capture) = StageLogger::with_capture("tag-rollback", Verbosity::Normal);

        let outcome =
            delete_release_at_tag(tmp.path(), &gh, "v1.0.0", true, &DraftListings::new(), &log);

        if why.contains("cannot tell") {
            assert!(matches!(outcome, ReleaseCleanup::Unproven), "{listing}");
        } else {
            assert!(matches!(outcome, ReleaseCleanup::Retained), "{listing}");
        }
        let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        assert!(
            lines.iter().any(|m| m.contains(why)),
            "{listing}: {lines:#?}"
        );
        let unattributed = delete_release_at_tag(
            tmp.path(),
            &gh,
            "v1.0.0",
            false,
            &DraftListings::new(),
            &quiet_log(),
        );
        assert!(
            matches!(unattributed, ReleaseCleanup::Cleared),
            "an unattributed tag's release is never this rollback's to keep the tag for"
        );
        let calls = std::fs::read_to_string(&record).unwrap();
        assert!(!calls.contains("DELETE"), "{calls}");
    }

    // A credential that cannot push is shown no draft, so an empty listing
    // proves nothing and the listing is not read.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let record = tmp.path().join("gh-calls.log");
    let gh = write_lookup_404_gh_stub_with(tmp.path(), &record, r#"{"push": false}"#, "echo '[]'");
    let (log, capture) = StageLogger::with_capture("tag-rollback", Verbosity::Normal);
    let outcome =
        delete_release_at_tag(tmp.path(), &gh, "v1.0.0", true, &DraftListings::new(), &log);
    assert!(matches!(outcome, ReleaseCleanup::Unproven));
    let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
    assert!(
        lines.iter().any(|m| m.contains(
            "cannot tell an absent target from one this credential cannot see: listing the \
             releases of o/r answered: the credential gh holds cannot push to o/r (GET /repos/o/r \
             answered permissions.push = false), so its listing would leave out draft releases"
        )),
        "{lines:#?}"
    );
    let calls = std::fs::read_to_string(&record).unwrap();
    assert!(!calls.contains("releases?per_page"), "{calls}");
}

/// A fine-grained or GitHub App user token's listing proves an absence only
/// when the release run recorded that its token's listing held its own
/// draft: with no record, or a recorded `false`, an attributed rollback
/// keeps the tag as unproven; with `true` the 404 reads as absent. No
/// release is read back by id.
/// A fine-grained or App user token proves a release absent only through
/// the release run's record that the same token's listing held its draft:
/// the record is read for the repository `origin` names and the tag, its
/// token's SHA-256 must be the one gh
/// holds, and a record of another token, of another repository, one written
/// before the token was kept, a recorded `false` and no record leave the
/// release unproven and keep the tag. Neither the token nor its hash is
/// printed.
#[test]
#[cfg(unix)]
fn a_scoped_token_proves_a_release_absent_only_through_the_runs_recorded_listing() {
    use anodizer_core::git::credential_fingerprint;
    use anodizer_core::publish_evidence::DraftListing;
    let fine = "is a fine-grained personal access token, whose own repository grant can hide \
                draft releases its user's role shows";
    let app_user = "is a GitHub App user-to-server token, which sees only what both its user \
                    and the App may see";
    let no_record = "no release run recorded whether its token's listing held its own draft";
    let said_no = "the release run recorded that its token's listing of the releases did not \
                   hold its own draft";
    let no_token = "the release run recorded no token it can compare beside its draft listing \
                    (the release ran with an installation, classic or OAuth token, whose hash is \
                    not kept, or wrote its record before the token was kept)";
    let refused = |kind: &str, why: &str| {
        format!(
            "the credential gh holds {kind}, and {why} on o/r, so the listing cannot be shown \
             to hold draft releases"
        )
    };
    let another = |kind: &str| {
        format!(
            "the credential gh holds {kind}, and the run's draft listing on o/r was proved with \
             a different token (fine-grained personal access token), so the listing cannot be \
             shown to hold draft releases; {}",
            anodizer_core::git::rollback_token_remedy(None)
        )
    };
    let elsewhere = |kind: &str| {
        format!(
            "the credential gh holds {kind}, and the release run recorded its draft listing \
             under o/other, not o/r (the repository was renamed, or the release went to a \
             repository origin does not name), so the listing cannot be shown to hold draft \
             releases; run the rollback from a checkout whose origin is o/other, or confirm \
             the release is gone and pass --force"
        )
    };
    let records = |owner: &str, repo: &str, made: &[(bool, Option<&str>)]| -> DraftListings {
        [(
            (owner.to_string(), repo.to_string(), "v1.0.0".to_string()),
            (
                format!("{owner}/{repo}"),
                made.iter()
                    .map(|(held, by)| DraftListing {
                        held: *held,
                        by: by.map(credential_fingerprint),
                    })
                    .collect(),
            ),
        )]
        .into()
    };
    let listing = |owner: &str, repo: &str, held: bool, by: Option<&str>| -> DraftListings {
        records(owner, repo, &[(held, by)])
    };
    for (token, kind) in [("github_pat_fine", fine), ("ghu_app_user", app_user)] {
        for (case, recorded, why) in [
            (
                "no record",
                DraftListings::new(),
                Some(refused(kind, no_record)),
            ),
            (
                "a recorded false",
                listing("o", "r", false, Some(token)),
                Some(refused(kind, said_no)),
            ),
            (
                "a record naming no token",
                listing("o", "r", true, None),
                Some(refused(kind, no_token)),
            ),
            (
                "a record of another token",
                listing("o", "r", true, Some("github_pat_other")),
                Some(another(kind)),
            ),
            (
                "a record of another repository",
                listing("o", "other", true, Some(token)),
                Some(elsewhere(kind)),
            ),
            ("the same token", listing("o", "r", true, Some(token)), None),
            (
                "a re-run with this token beside a first run's true",
                records(
                    "o",
                    "r",
                    &[(true, Some("github_pat_old")), (true, Some(token))],
                ),
                None,
            ),
            (
                "a re-run with this token beside a first run's false",
                records(
                    "o",
                    "r",
                    &[(false, Some("github_pat_old")), (true, Some(token))],
                ),
                None,
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            init_github_origin_repo(tmp.path());
            let record = tmp.path().join("gh-calls.log");
            let gh = write_lookup_404_gh_stub_as(
                tmp.path(),
                &record,
                r#"{"push": true}"#,
                token,
                r#"echo '[{"id": 5, "tag_name": "v0.9.0", "draft": true}]'"#,
            );
            let (log, capture) = StageLogger::with_capture("tag-rollback", Verbosity::Normal);
            let outcome = delete_release_at_tag(tmp.path(), &gh, "v1.0.0", true, &recorded, &log);
            let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
            let case = format!("{token}: {case}");
            match &why {
                Some(why) => {
                    assert!(matches!(outcome, ReleaseCleanup::Unproven), "{case}");
                    let want = format!(
                        "cannot tell an absent target from one this credential cannot see: \
                         listing the releases of o/r answered: {why}"
                    );
                    assert!(
                        lines.iter().any(|m| m.contains(&want)),
                        "{case}: {lines:#?}"
                    );
                    let mut opts = opts_for(tmp.path(), None);
                    opts.no_push = false;
                    let attributed: std::collections::HashSet<String> =
                        ["v1.0.0".to_string()].into();
                    delete_tags(
                        tmp.path(),
                        "origin",
                        &gh,
                        &["v1.0.0".to_string()],
                        &attributed,
                        &recorded,
                        &opts,
                        &quiet_log(),
                    );
                    let kept = git::get_tags_at_head_in(tmp.path()).unwrap();
                    assert!(kept.contains(&"v1.0.0".to_string()), "{case}: {kept:?}");
                }
                None => assert!(
                    matches!(outcome, ReleaseCleanup::Cleared),
                    "{case}: {lines:#?}"
                ),
            }
            let hash = credential_fingerprint(token).sha256;
            assert!(
                !lines.iter().any(|m| m.contains(token) || m.contains(&hash)),
                "neither the token nor its hash is printed: {lines:#?}"
            );
            let calls = std::fs::read_to_string(&record).unwrap();
            assert!(
                !calls.contains("releases/5"),
                "{case}: no read by id: {calls}"
            );
            assert!(!calls.contains("DELETE"), "{calls}");
        }
    }
}

/// The rollback reads each repository's and tag's draft-listing records from
/// the run records in dist, all of them read once: two repositories that
/// share a tag keep their own records, an owner and name are folded to one
/// case and the repository is kept as the first record wrote it, every
/// distinct record of one release is kept (two runs, two tokens), and a
/// target that recorded no answer is left out, so the rollback treats it as
/// unproven. An unreadable summary is warned about once however many readers
/// ask.
#[test]
#[cfg(unix)]
fn the_draft_listing_records_are_read_per_repository_and_tag_and_every_one_is_kept() {
    use anodizer_core::git::credential_fingerprint;
    use anodizer_core::publish_evidence::{
        DraftListing, GithubReleaseExtra, GithubReleaseTargetSnapshot,
    };
    use anodizer_core::{PublishEvidence, PublishEvidenceExtra};
    type Target<'a> = (&'a str, &'a str, &'a str, Option<bool>, Option<&'a str>);
    let row = |targets: Vec<Target<'_>>| {
        let mut evidence = PublishEvidence::new("github-release");
        evidence.extra = PublishEvidenceExtra::GithubRelease(GithubReleaseExtra {
            github_release_targets: targets
                .into_iter()
                .map(
                    |(owner, repo, tag, drafts_listed, by)| GithubReleaseTargetSnapshot {
                        forge: None,
                        crate_name: "app".into(),
                        owner: owner.into(),
                        repo: repo.into(),
                        tag: tag.into(),
                        release_id: Some(5),
                        drafts_listed,
                        drafts_listed_by: by.map(credential_fingerprint),
                    },
                )
                .collect(),
        });
        let mut result = summary_result(
            anodizer_stage_release::publisher::GithubReleasePublisher::PUBLISHER_NAME,
            anodizer_core::publish_report::PublisherGroup::Assets,
            "succeeded",
        );
        result.evidence = Some(evidence);
        result
    };
    let tmp = tempfile::tempdir().unwrap();
    write_summary(
        tmp.path(),
        "run-a",
        "v1.0.0",
        true,
        vec![row(vec![
            ("Acme", "Widget", "v1.0.0", Some(true), Some("ghu_one")),
            ("acme", "gadget", "v1.0.0", Some(false), Some("ghu_one")),
            ("acme", "widget", "v2.0.0", Some(true), Some("ghu_one")),
            ("acme", "widget", "v3.0.0", None, Some("ghu_one")),
            ("acme", "widget", "v4.0.0", Some(true), Some("ghu_one")),
        ])],
    );
    write_summary(
        tmp.path(),
        "run-b",
        "v2.0.0",
        true,
        vec![row(vec![
            ("acme", "widget", "v2.0.0", Some(false), Some("ghu_one")),
            ("acme", "widget", "v4.0.0", Some(true), Some("ghu_two")),
        ])],
    );
    let broken = tmp.path().join("dist/run-c/summary.json");
    std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
    std::fs::write(&broken, "not json").unwrap();
    let (log, capture) = StageLogger::with_capture("tag-rollback", Verbosity::Normal);
    let summaries = RunSummaries::default();
    let config = anodizer_core::config::Config::default();
    let read = recorded_draft_listings(tmp.path(), &config, &summaries, &log);
    let again = recorded_draft_listings(tmp.path(), &config, &summaries, &log);
    assert_eq!(read, again);
    let key = |repo: &str, tag: &str| ("acme".to_string(), repo.to_string(), tag.to_string());
    let held = |held: bool, by: Option<&str>| DraftListing {
        held,
        by: by.map(credential_fingerprint),
    };
    let want: DraftListings = [
        (
            key("widget", "v1.0.0"),
            ("Acme/Widget".to_string(), vec![held(true, Some("ghu_one"))]),
        ),
        (
            key("gadget", "v1.0.0"),
            (
                "acme/gadget".to_string(),
                vec![held(false, Some("ghu_one"))],
            ),
        ),
        (
            key("widget", "v2.0.0"),
            (
                "acme/widget".to_string(),
                vec![held(true, Some("ghu_one")), held(false, Some("ghu_one"))],
            ),
        ),
        (
            key("widget", "v4.0.0"),
            (
                "acme/widget".to_string(),
                vec![held(true, Some("ghu_one")), held(true, Some("ghu_two"))],
            ),
        ),
    ]
    .into();
    assert_eq!(read, want);
    let unreadable = capture
        .all_messages()
        .into_iter()
        .filter(|(_, m)| m.starts_with("ignoring unreadable run summary"))
        .count();
    assert_eq!(unreadable, 1, "the summaries are read once");
}

/// A whole rollback reads the run summaries once: with `--all-tags`, the
/// guard and the draft-listing record all asking, an unreadable summary is
/// warned about once.
#[test]
#[serial(cwd)]
#[cfg(unix)]
fn a_rollback_warns_about_an_unreadable_run_summary_once() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(
        dir.join(".anodizer.yaml"),
        "crates:\n  - name: mycrate\n    path: .\n    tag_template: \"v{{ Version }}\"\n",
    )
    .unwrap();
    init_github_origin_repo(dir);
    write_summary(dir, "run-v1.0.0", "v1.0.0", false, vec![]);
    write_run_report(dir, "run-v1.0.0", "orphan-mgr");
    let broken = dir.join("dist/run-v0.9.0/summary.json");
    std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
    std::fs::write(broken, "not json").unwrap();

    let stub_dir = tempfile::tempdir().unwrap();
    let gh = write_gh_stub(stub_dir.path(), r#"echo '{"id": 1, "draft": true}'"#);
    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    let mut opts = opts_for(dir, None);
    opts.dry_run = true;
    opts.all_tags = true;
    let (log, capture) = StageLogger::with_capture("tag-rollback", Verbosity::Normal);
    run_with_logger(opts, &gh, log).expect("dry-run rollback must succeed");
    let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
    let warned = lines
        .iter()
        .filter(|m| {
            m.starts_with("ignoring unreadable run summary")
                && m.ends_with("run-v0.9.0/summary.json: not a recognized run summary document")
        })
        .count();
    assert_eq!(warned, 1, "{lines:#?}");
}

#[test]
#[cfg(unix)]
fn release_cleanup_skipped_for_non_github_origin() {
    let tmp = tempfile::tempdir().unwrap();
    let _ = init_bump_repo(tmp.path(), 0);
    run_git(
        tmp.path(),
        &["remote", "add", "origin", "https://gitlab.com/o/r.git"],
    );
    let record = tmp.path().join("gh-calls.log");
    let gh = write_recording_gh_stub(tmp.path(), &record);

    delete_release_at_tag(
        tmp.path(),
        &gh,
        "v1.0.0",
        true,
        &DraftListings::new(),
        &quiet_log(),
    );

    assert!(
        !record.exists(),
        "gh must never be spawned for a non-github.com origin"
    );
}

/// A tag with NO run summary is not attributed to this rollback: any
/// GitHub release it carries (a human's draft notes, a prior reversible
/// release) must be LEFT IN PLACE, never deleted — even though the tag
/// itself is removed.
#[test]
#[cfg(unix)]
fn release_cleanup_preserves_unattributed_release() {
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let record = tmp.path().join("gh-calls.log");
    let gh = write_recording_gh_stub(tmp.path(), &record);

    let outcome = delete_release_at_tag(
        tmp.path(),
        &gh,
        "v1.0.0",
        false,
        &DraftListings::new(),
        &quiet_log(),
    );

    assert!(matches!(outcome, ReleaseCleanup::Cleared));
    let calls = std::fs::read_to_string(&record).expect("lookup must have run");
    assert!(
        !calls.contains("DELETE"),
        "an unattributed release must never be deleted: {calls}"
    );
}

/// When an OWNED release lookup succeeds but the DELETE fails, the tag is
/// RETAINED so the rollback stays retryable, never orphaning the release
/// under a deleted tag.
#[test]
#[cfg(unix)]
fn release_cleanup_retains_tag_when_release_delete_fails() {
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let record = tmp.path().join("gh-calls.log");
    let gh = write_gh_stub(
        tmp.path(),
        &format!(
            "echo \"$@\" >> {record}\n\
                 case \"$*\" in *DELETE*) echo 'gh: HTTP 500' >&2; exit 1;; \
                 *) echo '{{\"id\": 7}}';; esac",
            record = record.display()
        ),
    );

    let outcome = delete_release_at_tag(
        tmp.path(),
        &gh,
        "v1.0.0",
        true,
        &DraftListings::new(),
        &quiet_log(),
    );

    assert!(
        matches!(outcome, ReleaseCleanup::Retained),
        "a failed owned-release delete must retain the tag for retry"
    );
}

/// A lookup whose gh binary cannot be spawned warns with the cause of the
/// spawn failure, not only the context the gh helper wraps it in.
#[test]
fn release_cleanup_warning_names_the_cause_of_a_failed_lookup() {
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let missing = tmp.path().join("nonexistent-gh");
    let (log, capture) = StageLogger::with_capture("tag-rollback", Verbosity::Normal);

    let outcome = delete_release_at_tag(
        tmp.path(),
        &missing,
        "v1.0.0",
        true,
        &DraftListings::new(),
        &log,
    );

    assert!(matches!(outcome, ReleaseCleanup::Retained));
    let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
    let warning = lines
        .iter()
        .find(|m| m.contains("could not look up the GitHub release at v1.0.0 for cleanup"))
        .unwrap_or_else(|| panic!("the failed lookup must warn; got {lines:#?}"));
    assert!(
        warning.contains("failed to spawn gh CLI (") && warning.contains(MISSING_PROGRAM_CAUSE),
        "the warning must carry the spawn error's cause: {warning}"
    );
}

// Summary-based published-state guard: the run summary on disk is
// the primary evidence; the gh probe is consulted only for tags
// with no summary. Proven with gh stubs whose answer CONTRADICTS
// the summary, so the assertion shows which source decided.

/// Write a run summary for `tag` under the repo's dist tree.
/// `rel` is the run-dir path relative to dist (e.g. "run-v1.0.0"
/// or "mycrate/run-mycrate-v1.0.0"), `results` the per-publisher
/// rows. The top-level flags are computed the way the producer
/// computes them (via the public types), so these fixtures cannot
/// drift from the real writer's shape.
#[cfg(unix)]
fn write_summary(
    repo: &Path,
    rel: &str,
    tag: &str,
    irreversibly_published: bool,
    results: Vec<anodizer_stage_publish::run_summary::RunSummaryResult>,
) {
    use anodizer_stage_publish::run_summary::{
        DeterminismAllowlist, RunSummary, write_summary_json,
    };
    let summary = RunSummary {
        schema_version: RunSummary::CURRENT_SCHEMA_VERSION,
        anodizer_version: "0.0.0-test".to_string(),
        tag: tag.to_string(),
        tags: Vec::new(),
        submitter_gated: false,
        announce_gated: false,
        publishers_succeeded: 0,
        publishers_failed: 0,
        irreversibly_published,
        verify_release: None,
        retry_backoff_secs: 0.0,
        retry_by_scope: vec![],
        results,
        determinism_allowlist: DeterminismAllowlist::default(),
    };
    write_summary_json(&summary, &repo.join("dist").join(rel).join("summary.json"))
        .expect("write summary fixture");
}

#[cfg(unix)]
fn summary_result(
    name: &str,
    group: anodizer_core::publish_report::PublisherGroup,
    status: &str,
) -> anodizer_stage_publish::run_summary::RunSummaryResult {
    anodizer_stage_publish::run_summary::RunSummaryResult {
        name: name.to_string(),
        group,
        required: true,
        status: status.to_string(),
        evidence: None,
        entry_skips: Vec::new(),
        entry_owners: Default::default(),
        crate_name: None,
    }
}

/// A schema-v1 `summary.json` still has to feed the burn guard. `RunSummary`
/// is `deny_unknown_fields` and v1's `failure_policy` key is written ONLY
/// when a run failed — exactly the summaries a rollback interrogates — so a
/// strict read drops them as "unreadable" and the guard permits a rollback
/// it should refuse. The fixture below is a verbatim v1 document whose
/// burned publisher (snapcraft) has no network-probe backstop, so the
/// summary is the only evidence there is.
#[test]
#[cfg(unix)]
fn guard_refuses_on_a_v1_summary_carrying_failure_policy() {
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    // 404 = "no release" = the gh probe alone would PERMIT.
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    let run_dir = tmp.path().join("dist").join("run-v1.0.0");
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(
        run_dir.join("summary.json"),
        r#"{
            "schema_version": 1,
            "anodize_version": "0.21.0",
            "tag": "v1.0.0",
            "submitter_gated": false,
            "announce_gated": false,
            "publishers_succeeded": 1,
            "publishers_failed": 1,
            "irreversibly_published": true,
            "failure_policy": {
                "configured": "rollback",
                "action": "held",
                "degraded": true,
                "burned_publishers": ["snapcraft"],
                "rollback_error": null
            },
            "results": [
                {
                    "name": "snapcraft",
                    "group": "Submitter",
                    "required": true,
                    "status": "succeeded",
                    "evidence": null
                }
            ],
            "determinism_allowlist": { "compile_time": [], "runtime": [] }
        }"#,
    )
    .unwrap();

    let err = check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &no_cargo_config(),
        &probes_with_crates_io(&probe_untouched),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect_err("a v1 summary recording an irreversible publish must block the rollback");
    let msg = err.to_string();
    assert!(
        msg.contains("a one-way-door publisher already accepted each version"),
        "the v1 summary must be READ, not skipped as unreadable: {msg}"
    );
    assert!(
        msg.contains("v1.0.0"),
        "the refusal must name the tag: {msg}"
    );
}

#[test]
#[cfg(unix)]
fn guard_refuses_when_summary_shows_irreversible_publish() {
    use anodizer_core::publish_report::PublisherGroup;
    // The gh stub answers 404 (no release — would PERMIT), so the
    // refusal can only come from the summary: the summary is the
    // primary evidence and must win.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    write_summary(
        tmp.path(),
        "run-v1.0.0",
        "v1.0.0",
        true,
        vec![
            summary_result("cargo", PublisherGroup::Submitter, "succeeded"),
            summary_result(
                "chocolatey",
                PublisherGroup::Submitter,
                "pending-moderation",
            ),
            summary_result("github-release", PublisherGroup::Assets, "succeeded"),
        ],
    );

    let err = check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &no_cargo_config(),
        &probes_with_crates_io(&probe_untouched),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect_err("irreversible publish in the summary must block rollback");
    let msg = err.to_string();
    assert!(
        msg.contains("version burned at cargo, chocolatey"),
        "got: {msg}"
    );
    assert!(
        !msg.contains("github-release"),
        "reversible publishers must not be blamed: {msg}"
    );
    assert!(
        msg.contains("--force"),
        "must name the override flag: {msg}"
    );
    assert!(
        msg.contains("cut the NEXT version"),
        "must suggest fix-forward: {msg}"
    );
    assert!(
        err.downcast_ref::<RollbackRefusal>().is_some(),
        "a burn-evidence refusal must be typed so the failure policy \
             renders it as protection, not breakage"
    );
}

#[test]
#[cfg(unix)]
fn guard_permits_when_summary_shows_only_reversible_publishers() {
    use anodizer_core::publish_report::PublisherGroup;
    // The gh stub reports a published release (would REFUSE), but
    // the summary proves only reversible publishers published — a
    // same-version re-cut is still possible, so rollback proceeds
    // and the probe is never consulted for this tag.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo '{"id": 1, "draft": false}'"#);
    write_summary(
        tmp.path(),
        "run-v1.0.0",
        "v1.0.0",
        false,
        vec![
            summary_result("github-release", PublisherGroup::Assets, "succeeded"),
            summary_result("homebrew", PublisherGroup::Manager, "succeeded"),
            summary_result(
                "cargo",
                PublisherGroup::Submitter,
                "skipped-submitter-gated",
            ),
        ],
    );

    check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &no_cargo_config(),
        &probes_with_crates_io(&probe_untouched),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect("reversible-only summary must permit rollback without probing GitHub");
}

#[test]
#[cfg(unix)]
fn guard_refuses_on_legacy_summary_without_the_flag() {
    // A summary written before `irreversibly_published` existed
    // (raw JSON, field absent) still blocks via the per-result
    // group/status rows.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    let dir = tmp.path().join("dist").join("run-v1.0.0");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("summary.json"),
        r#"{
                "schema_version": 1,
                "anodize_version": "0.7.0",
                "tag": "v1.0.0",
                "submitter_gated": false,
                "announce_gated": false,
                "results": [{
                    "name": "cargo",
                    "group": "Submitter",
                    "required": true,
                    "status": "succeeded",
                    "evidence": null
                }],
                "determinism_allowlist": {"compile_time": [], "runtime": []}
            }"#,
    )
    .unwrap();

    let err = check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &no_cargo_config(),
        &probes_with_crates_io(&probe_untouched),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect_err("legacy summary with a Submitter that published must block");
    assert!(err.to_string().contains("version burned at cargo"));
}

#[test]
#[cfg(unix)]
fn guard_falls_back_to_release_probe_when_no_summary_matches_the_tag() {
    use anodizer_core::publish_report::PublisherGroup;
    // A summary exists but for a DIFFERENT tag: the guarded tag has
    // no summary evidence, so the gh probe decides — and it reports
    // a published release, so rollback refuses.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo '{"id": 1, "draft": false}'"#);
    write_summary(
        tmp.path(),
        "run-v0.9.0",
        "v0.9.0",
        false,
        vec![summary_result(
            "github-release",
            PublisherGroup::Assets,
            "succeeded",
        )],
    );

    let err = check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &no_cargo_config(),
        &probes_with_crates_io(&probe_untouched),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect_err("unsummarized tag must fall back to the release probe");
    assert!(
        err.to_string()
            .contains("a published GitHub release exists")
    );
}

#[test]
#[cfg(unix)]
fn guard_reads_per_crate_summary_layout() {
    use anodizer_core::publish_report::PublisherGroup;
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    write_summary(
        tmp.path(),
        "mycrate/run-mycrate-v1.0.0",
        "mycrate-v1.0.0",
        true,
        vec![summary_result(
            "cargo",
            PublisherGroup::Submitter,
            "succeeded",
        )],
    );

    let err = check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["mycrate-v1.0.0".to_string()],
        &no_cargo_config(),
        &probes_with_crates_io(&probe_untouched),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect_err("per-crate summary must be found and must block");
    assert!(err.to_string().contains("version burned at cargo"));
}

/// The run summary the release writes is found for every tag the run cut,
/// in each config mode: a workspace whose crates tag separately writes one
/// summary named after its first crate's tag and lists the others in it, so
/// a rollback of `app-v2.0.0` alone, or of both tags, reads that summary and
/// passes the guard on a clean release. The gh stub answers a published
/// release, which refuses any tag the guard cannot find a summary for.
#[test]
#[cfg(unix)]
fn guard_finds_the_run_summary_of_every_tag_a_release_cut_in_every_mode() {
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
    };
    use anodizer_stage_publish::run_summary::{RunSummary, write_summary_json};
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        run_git(
            repo.path(),
            &["remote", "add", "origin", "https://github.com/o/r.git"],
        );
        let gh = write_gh_stub(repo.path(), r#"echo '{"id": 1, "draft": false}'"#);
        let config = scope_mode_config(mode, |_| {});
        let ctx = scope_mode_ctx(repo.path(), config.clone(), Default::default());
        let summary = RunSummary::from_context(&ctx);
        write_summary_json(
            &summary,
            &repo
                .path()
                .join("dist")
                .join(format!("run-{}", summary.tag))
                .join("summary.json"),
        )
        .expect("write summary");
        let rollbacks: Vec<Vec<String>> = if mode == "per-crate" {
            assert_eq!(summary.tag, "core-v1.0.0", "{mode}");
            assert_eq!(summary.tags, vec!["app-v2.0.0", "core-v1.0.0"], "{mode}");
            vec![
                vec!["app-v2.0.0".to_string()],
                vec!["core-v1.0.0".to_string(), "app-v2.0.0".to_string()],
            ]
        } else {
            assert_eq!(summary.tag, "v1.0.0", "{mode}");
            assert!(summary.tags.is_empty(), "{mode}: {:?}", summary.tags);
            vec![vec!["v1.0.0".to_string()]]
        };
        for tags in rollbacks {
            let unsummarized = check_not_irreversibly_published(
                repo.path(),
                &gh,
                &tags,
                &config,
                &probes_with_crates_io(&|_, _| Ok(false)),
                &super::registry_probe::RunSummaries::default(),
                &quiet_log(),
            )
            .unwrap_or_else(|e| panic!("{mode} {tags:?}: the guard must pass: {e:#}"));
            assert!(unsummarized.is_empty(), "{mode} {tags:?}: {unsummarized:?}");
        }
    }
}

#[test]
#[cfg(unix)]
fn guard_ignores_malformed_summary_and_falls_back_to_probe() {
    // Unparseable summary carries no evidence: warn, then let the
    // probe decide (404 here → rollback permitted).
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    let dir = tmp.path().join("dist").join("run-v1.0.0");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("summary.json"), "not json {").unwrap();

    check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &no_cargo_config(),
        &probes_with_crates_io(&probe_untouched),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect("malformed summary + 404 probe must permit rollback");
}

// Global crates.io index probe (layer 2): the run summary answers a
// per-run question, but whether a version is burned on crates.io is
// GLOBAL state — a PRIOR run may have published it, and that run's
// summary lives on another runner's disk.

#[test]
fn crates_io_versions_for_tag_maps_tag_families_to_crates() {
    // The tag family prefix comes from the crate's tag_template, NOT
    // the crate name: cfgd's `crd-v...` tags belong to `cfgd-crd`.
    let config = config_with_cargo_crates(&[
        ("cfgd-crd", "crd-v{{ Version }}"),
        ("cfgd", "v{{ Version }}"),
    ]);
    assert_eq!(
        crates_io_versions_for_tag(&config, "crd-v0.5.0").probes,
        vec![("cfgd-crd".to_string(), "0.5.0".to_string())]
    );
    assert_eq!(
        crates_io_versions_for_tag(&config, "v0.5.0").probes,
        vec![("cfgd".to_string(), "0.5.0".to_string())]
    );
    let unmapped = crates_io_versions_for_tag(&config, "other-v1.0.0");
    assert!(
        unmapped.probes.is_empty() && unmapped.matched_non_crates_io == 0,
        "a tag outside every configured family maps to nothing"
    );
}

#[test]
fn crates_io_versions_for_tag_lockstep_maps_every_sharing_crate() {
    // Lockstep workspaces share one `v...` family across all crates —
    // a lockstep tag must probe every crates.io-targeting crate.
    let config = config_with_cargo_crates(&[("core", "v{{ Version }}"), ("cli", "v{{ Version }}")]);
    assert_eq!(
        crates_io_versions_for_tag(&config, "v1.2.3").probes,
        vec![
            ("core".to_string(), "1.2.3".to_string()),
            ("cli".to_string(), "1.2.3".to_string()),
        ]
    );
}

#[test]
fn crates_io_versions_for_tag_excludes_custom_registry_crates() {
    // A custom `registry:` points at a different index; the crates.io
    // probe carries no signal for it (same scoping judgment the
    // publisher's guard applies).
    let mut config = config_with_cargo_crates(&[("corp-crate", "v{{ Version }}")]);
    config.crates[0]
        .publish
        .as_mut()
        .expect("fixture publish block")
        .cargo
        .as_mut()
        .expect("fixture cargo block")
        .registry = Some("corp".to_string());
    let mapping = crates_io_versions_for_tag(&config, "v1.0.0");
    assert!(mapping.probes.is_empty());
    assert_eq!(
        mapping.matched_non_crates_io, 1,
        "the family matched — the crate just probes a different index"
    );
}

#[test]
#[cfg(unix)]
fn crates_io_probe_refuses_burned_version_despite_clean_summary() {
    use anodizer_core::publish_report::PublisherGroup;
    // The v0.5.0 attempt-#5 regression: this run's summary for
    // crd-v0.5.0 shows only reversible publishers (clean), but
    // cfgd-crd@0.5.0 is live on crates.io from a PRIOR run — the
    // per-run summary must not permit deleting a tag whose version is
    // globally burned.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    write_summary(
        tmp.path(),
        "cfgd-crd/run-crd-v0.5.0",
        "crd-v0.5.0",
        false,
        vec![summary_result(
            "github-release",
            PublisherGroup::Assets,
            "succeeded",
        )],
    );
    let config = config_with_cargo_crates(&[("cfgd-crd", "crd-v{{ Version }}")]);
    let probe = |name: &str, version: &str| -> Result<bool> {
        assert_eq!(
            (name, version),
            ("cfgd-crd", "0.5.0"),
            "probe must target the crate name + version the tag stamps on crates.io"
        );
        Ok(true)
    };

    let err = check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["crd-v0.5.0".to_string()],
        &config,
        &probes_with_crates_io(&probe),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect_err("a version live on the crates.io index must refuse rollback");
    let msg = err.to_string();
    assert!(
        msg.contains("live on the crates.io index"),
        "must name the global registry state: {msg}"
    );
    assert!(
        msg.contains("cfgd-crd@0.5.0"),
        "must name the burned crate@version: {msg}"
    );
    assert!(
        msg.contains("prior attempt"),
        "must explain the source: {msg}"
    );
    assert!(
        msg.contains("cut the NEXT version"),
        "must suggest fix-forward: {msg}"
    );
    assert!(msg.contains("--force"), "must name the escape hatch: {msg}");
    assert!(
        err.downcast_ref::<RollbackRefusal>().is_some(),
        "an index-burn refusal must be typed for the failure policy"
    );
    assert!(
        !msg.contains("No local run summary corroborates"),
        "a summarized tag's index burn is corroborated — no ownership caveat: {msg}"
    );
}

/// Index-only burn evidence (no run summary for the tag at all):
/// existence on crates.io proves publication, not ownership. The refusal
/// notes the absence of a corroborating summary — leading with the likely
/// own-prior-run explanation and pointing at the crates.io page so the
/// rarer foreign-ownership case can be ruled out.
#[test]
#[cfg(unix)]
fn crates_io_refusal_notes_possible_squatting_without_summary() {
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    let config = config_with_cargo_crates(&[("test-project", "v{{ Version }}")]);
    let probe = |_: &str, _: &str| -> Result<bool> { Ok(true) };

    let err = check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v0.1.0".to_string()],
        &config,
        &probes_with_crates_io(&probe),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect_err("index-live version must refuse rollback");
    let msg = err.to_string();
    assert!(
        msg.contains("No local run summary corroborates"),
        "uncorroborated index evidence must raise the ownership caveat: {msg}"
    );
    assert!(
        msg.contains("most likely a prior run of yours"),
        "the caveat must lead with the likely own-publish explanation, not squatting: {msg}"
    );
    assert!(
        msg.contains("https://crates.io/crates/test-project"),
        "must link the crates.io page to verify ownership: {msg}"
    );
    assert!(
        err.downcast_ref::<RollbackRefusal>().is_some(),
        "still a typed refusal"
    );
}

#[test]
#[cfg(unix)]
fn crates_io_probe_permits_absent_version_with_clean_summary() {
    use anodizer_core::publish_report::PublisherGroup;
    // Clean summary AND the version positively absent from the index:
    // nothing irreversible anywhere ⇒ rollback permitted.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    write_summary(
        tmp.path(),
        "run-v1.0.0",
        "v1.0.0",
        false,
        vec![summary_result(
            "github-release",
            PublisherGroup::Assets,
            "succeeded",
        )],
    );
    let config = config_with_cargo_crates(&[("mycrate", "v{{ Version }}")]);
    let probe = |_: &str, _: &str| -> Result<bool> { Ok(false) };

    check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &config,
        &probes_with_crates_io(&probe),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect("clean summary + version absent from the index must permit rollback");
}

#[test]
#[cfg(unix)]
fn crates_io_probe_unreachable_index_fails_closed() {
    use anodizer_core::publish_report::PublisherGroup;
    // The index cannot be consulted: publication state is unverifiable,
    // so the guard must refuse (fail closed) rather than gamble a
    // destructive tag delete on a transient outage.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    write_summary(
        tmp.path(),
        "run-v1.0.0",
        "v1.0.0",
        false,
        vec![summary_result(
            "github-release",
            PublisherGroup::Assets,
            "succeeded",
        )],
    );
    let config = config_with_cargo_crates(&[("mycrate", "v{{ Version }}")]);
    let probe = |_: &str, _: &str| -> Result<bool> { Err(anyhow::anyhow!("connection refused")) };

    let err = check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &config,
        &probes_with_crates_io(&probe),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect_err("an unreachable index must fail closed");
    let msg = err.to_string();
    assert!(
        msg.contains("could not be reached"),
        "must explain the index is unreachable: {msg}"
    );
    assert!(
        msg.contains("no proof that any listed version is safe to destroy"),
        "must explain publication state is unverifiable: {msg}"
    );
    assert!(msg.contains("--force"), "must name the escape hatch: {msg}");
}

#[test]
#[cfg(unix)]
fn crates_io_probe_bails_when_tag_maps_to_no_crate() {
    // The config publishes to crates.io, but the guarded tag matches no
    // crate's tag family: the probe is blind for that tag and must fail
    // closed instead of silently narrowing itself to zero crates.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    let config = config_with_cargo_crates(&[("myapp", "app-v{{ Version }}")]);
    let probe = |_: &str, _: &str| -> Result<bool> {
        panic!("an unmapped tag must never reach the index probe")
    };

    let err = check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &config,
        &probes_with_crates_io(&probe),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect_err("an unmappable tag must fail closed");
    let msg = err.to_string();
    assert!(
        msg.contains("each tag listed below maps to no crate"),
        "must name the mapping failure: {msg}"
    );
    assert!(msg.contains("v1.0.0"), "must name the tag: {msg}");
    assert!(
        msg.contains("tag_template"),
        "must point at the family mapping to fix: {msg}"
    );
    assert!(msg.contains("--force"), "must name the escape hatch: {msg}");
}

#[test]
#[cfg(unix)]
fn crates_io_probe_proceeds_when_mapped_crates_skip_crates_io() {
    // The tag maps to a crate, but that crate publishes to a custom
    // registry: no crates.io one-way door exists for it, so the guard
    // proceeds without probing (distinct from the unmapped-tag bail).
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    let mut config = config_with_cargo_crates(&[
        ("corp-crate", "corp-v{{ Version }}"),
        ("public-crate", "pub-v{{ Version }}"),
    ]);
    config.crates[0]
        .publish
        .as_mut()
        .expect("fixture publish block")
        .cargo
        .as_mut()
        .expect("fixture cargo block")
        .registry = Some("corp".to_string());
    let probe = |_: &str, _: &str| -> Result<bool> {
        panic!("a custom-registry crate must never reach the crates.io probe")
    };

    check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["corp-v1.0.0".to_string()],
        &config,
        &probes_with_crates_io(&probe),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect("a mapped crate outside crates.io carries no cargo one-way door");
}

#[test]
#[cfg(unix)]
fn crates_io_probe_dedups_repeated_crate_version_probes() {
    // Under Scope::All a monorepo-prefixed and a bare tag can resolve to
    // the same crate@version; the index must be consulted once per pair.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    let mut config = config_with_cargo_crates(&[("mycrate", "v{{ Version }}")]);
    config.monorepo = Some(anodizer_core::config::MonorepoConfig {
        tag_prefix: Some("sub/".to_string()),
        ..Default::default()
    });
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let probe = |name: &str, version: &str| -> Result<bool> {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!((name, version), ("mycrate", "1.0.0"));
        Ok(false)
    };

    check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string(), "sub/v1.0.0".to_string()],
        &config,
        &probes_with_crates_io(&probe),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect("version absent from the index must permit rollback");
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the duplicate crate@version pair must be probed exactly once"
    );
}

#[test]
fn crates_io_probes_run_concurrently() {
    // Two crates share the bare `v...` family (lockstep): both probes
    // rendezvous on a barrier, which only resolves when they execute on
    // different workers at the same time — a serialized probe loop would
    // deadlock here (and trip the barrier's wait), never pass.
    let config = config_with_cargo_crates(&[("a", "v{{ Version }}"), ("b", "v{{ Version }}")]);
    let barrier = std::sync::Barrier::new(2);
    let probe = |_: &str, _: &str| -> Result<bool> {
        barrier.wait();
        Ok(false)
    };
    check_not_burned_on_crates_io(&["v1.0.0".to_string()], &[], &config, &probe, &quiet_log())
        .expect("absent versions must permit rollback");
}

// Immutable-registry (npm / pypi) burn probe: the cross-runner layer
// that catches a version a PRIOR run burned on npm/pypi with no local
// summary — the second half of the same fail-closed treatment crates.io
// gets, since both are one-way doors (immutable npm version, permanent
// PyPI filename).

#[test]
#[cfg(unix)]
fn npm_pypi_pypi_live_hit_refuses() {
    // The gh stub answers 404 (would PERMIT) and there is no summary, so
    // the refusal can only come from the live pypi probe.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    let config = config_with_pypi(
        "mytool",
        "v{{ Version }}",
        anodizer_core::config::PypiConfig::default(),
    );
    let pypi = |repository: &str, project: &str, version: &str| -> Result<bool> {
        assert_eq!(
            (project, version),
            ("mytool", "1.0.0"),
            "probe must target the pypi project + version the tag stamps"
        );
        assert!(
            repository.contains("pypi.org"),
            "an unset repository defaults to production PyPI: {repository}"
        );
        Ok(true)
    };

    let err = check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &config,
        &probes_with_npm_pypi(&immutable_probe_untouched, &pypi),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect_err("a version live on PyPI must refuse rollback");
    let msg = err.to_string();
    assert!(
        msg.contains("live on an immutable registry"),
        "must name the global registry state: {msg}"
    );
    assert!(
        msg.contains("mytool==1.0.0"),
        "must name the burned project==version: {msg}"
    );
    assert!(msg.contains("cut the NEXT version"), "fix-forward: {msg}");
    assert!(msg.contains("--force"), "must name the escape hatch: {msg}");
    assert!(
        err.downcast_ref::<RollbackRefusal>().is_some(),
        "an immutable-registry burn must be typed for the failure policy"
    );
}

#[test]
#[cfg(unix)]
fn npm_pypi_npm_live_hit_refuses() {
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    let config = config_with_npm(
        "mytool",
        "v{{ Version }}",
        anodizer_core::config::NpmConfig::default(),
    );
    let npm = |registry: &str, package: &str, version: &str| -> Result<bool> {
        assert_eq!(
            (package, version),
            ("mytool", "1.0.0"),
            "probe must target the metapackage + version the tag stamps"
        );
        assert!(
            registry.contains("registry.npmjs.org"),
            "an unset registry defaults to the public npm registry: {registry}"
        );
        Ok(true)
    };

    let err = check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &config,
        &probes_with_npm_pypi(&npm, &immutable_probe_untouched),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect_err("a version live on npm must refuse rollback");
    let msg = err.to_string();
    assert!(
        msg.contains("live on an immutable registry"),
        "must name the global registry state: {msg}"
    );
    assert!(
        msg.contains("mytool@1.0.0"),
        "must name the burned package@version: {msg}"
    );
    assert!(
        err.downcast_ref::<RollbackRefusal>().is_some(),
        "an immutable-registry burn must be typed for the failure policy"
    );
}

#[test]
#[cfg(unix)]
fn npm_pypi_probes_summarized_tag_catching_recorded_failed_landing() {
    use anodizer_core::publish_report::PublisherGroup;
    // The immutable-door verification race: this run's summary for v1.0.0
    // records only a reversible publisher — npm is ABSENT because the
    // publish reached the registry but a read-timeout after the 201 made
    // anodizer record it as failed. Layer 1 sees no burned Submitter and
    // would permit the rollback; only the live npm probe proves the version
    // is burned. A summarized tag must therefore STILL be probed (parity
    // with the crates.io sibling, which probes every tag) — the regression
    // this guards is the old `unsummarized`-only skip that let this class of
    // burn through into a poisoning same-version re-cut.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    write_summary(
        tmp.path(),
        "run-v1.0.0",
        "v1.0.0",
        false,
        vec![summary_result(
            "github-release",
            PublisherGroup::Assets,
            "succeeded",
        )],
    );
    let config = config_with_npm(
        "mytool",
        "v{{ Version }}",
        anodizer_core::config::NpmConfig::default(),
    );
    let npm = |_: &str, _: &str, _: &str| -> Result<bool> { Ok(true) };

    let err = check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &config,
        &probes_with_npm_pypi(&npm, &immutable_probe_untouched),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect_err("a summarized tag whose npm version is live must still refuse");
    let msg = err.to_string();
    assert!(
        msg.contains("live on an immutable registry"),
        "the live probe must fire even for a summarized tag: {msg}"
    );
    assert!(
        msg.contains("mytool@1.0.0"),
        "must name the burned package@version: {msg}"
    );
    assert!(
        err.downcast_ref::<RollbackRefusal>().is_some(),
        "an immutable-registry burn must be typed for the failure policy"
    );
}

#[test]
#[cfg(unix)]
fn npm_pypi_unreachable_registry_fails_closed() {
    // The registry cannot be consulted: publication state is unverifiable,
    // so the guard fails closed (a mechanical bail, NOT a typed refusal).
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    let config = config_with_pypi(
        "mytool",
        "v{{ Version }}",
        anodizer_core::config::PypiConfig::default(),
    );
    let pypi =
        |_: &str, _: &str, _: &str| -> Result<bool> { Err(anyhow::anyhow!("connection refused")) };

    let err = check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &config,
        &probes_with_npm_pypi(&immutable_probe_untouched, &pypi),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect_err("an unreachable immutable registry must fail closed");
    let msg = err.to_string();
    assert!(
        msg.contains("could not be reached"),
        "must explain the registry is unreachable: {msg}"
    );
    assert!(
        msg.contains("no proof that any listed version is safe to destroy"),
        "must explain publication state is unverifiable: {msg}"
    );
    assert!(msg.contains("--force"), "must name the escape hatch: {msg}");
    assert!(
        err.downcast_ref::<RollbackRefusal>().is_none(),
        "a transient unreachable-registry fail-closed is mechanical, not a by-design refusal"
    );
}

#[test]
#[cfg(unix)]
fn npm_pypi_templated_name_fails_closed() {
    // The pypi project name is a template expression that cannot be
    // resolved outside a release run — the guard cannot name the immutable
    // project it would orphan, so it fails closed (never probes).
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    let config = config_with_pypi(
        "mytool",
        "v{{ Version }}",
        anodizer_core::config::PypiConfig {
            name: Some("{{ .ProjectName }}-tool".to_string()),
            ..Default::default()
        },
    );

    let err = check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &config,
        &probes_with_npm_pypi(&immutable_probe_untouched, &immutable_probe_untouched),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect_err("an unresolvable templated package name must fail closed");
    let msg = err.to_string();
    assert!(
        msg.contains("could not resolve the npm/pypi package name"),
        "must name the resolution failure: {msg}"
    );
    assert!(msg.contains("v1.0.0"), "must name the tag: {msg}");
    assert!(msg.contains("--force"), "must name the escape hatch: {msg}");
}

#[test]
#[cfg(unix)]
fn npm_pypi_unconfigured_config_proceeds() {
    // No npm/pypi publisher in the config: no immutable one-way door to
    // probe, so the guard proceeds without consulting either registry.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    let config = single_crate_config("mytool", "v{{ Version }}");

    check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &config,
        &probes_with_npm_pypi(&immutable_probe_untouched, &immutable_probe_untouched),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect("a config with no npm/pypi door must permit rollback without probing");
}

#[test]
#[cfg(unix)]
fn npm_pypi_entry_not_versioned_by_tag_proceeds() {
    // The npm entry maps to crate 'mytool' (family `v...`), but the
    // rolled-back tag belongs to a different family: the entry is not
    // versioned by the tag, so no probe fires.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    let config = config_with_npm(
        "mytool",
        "v{{ Version }}",
        anodizer_core::config::NpmConfig::default(),
    );

    check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["app-v1.0.0".to_string()],
        &config,
        &probes_with_npm_pypi(&immutable_probe_untouched, &immutable_probe_untouched),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect("a tag that versions no npm/pypi entry must permit rollback");
}

#[test]
#[cfg(unix)]
fn npm_pypi_summarized_clean_tag_probed_and_permitted() {
    use anodizer_core::publish_report::PublisherGroup;
    // A tag WITH a clean run summary is STILL probed live (parity with the
    // crates.io sibling — the summary alone cannot rule out the
    // recorded-failed-but-actually-published immutable-door race). When the
    // live probe confirms the version is NOT on the registry, rollback is
    // permitted. The probe returning Ok(false) here (rather than being
    // untouched) is the point: it fires, and its negative answer is what
    // clears the tag.
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    write_summary(
        tmp.path(),
        "run-v1.0.0",
        "v1.0.0",
        false,
        vec![summary_result(
            "github-release",
            PublisherGroup::Assets,
            "succeeded",
        )],
    );
    let config = config_with_npm(
        "mytool",
        "v{{ Version }}",
        anodizer_core::config::NpmConfig::default(),
    );
    let not_live = |_: &str, _: &str, _: &str| -> Result<bool> { Ok(false) };

    check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v1.0.0".to_string()],
        &config,
        &probes_with_npm_pypi(&not_live, &not_live),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect("a summarized tag the live probe confirms un-burned permits rollback");
}

/// Moderated-registry probe stub that must never be consulted — for
/// fixtures with no chocolatey/winget publisher configured.
fn moderated_probe_untouched(_: &str, _: &str) -> Result<Option<String>> {
    panic!("moderated-registry probe must not be consulted on this path")
}

/// Winget sibling of [`moderated_probe_untouched`].
fn winget_probe_untouched(_: &WingetProbeSpec) -> Result<Option<String>> {
    panic!("winget probe must not be consulted on this path")
}

fn config_with_choco_crate(choco_name: Option<&str>) -> anodizer_core::config::Config {
    let mut config = anodizer_core::config::Config::default();
    config.crates = vec![anodizer_core::config::CrateConfig {
        name: "mytool".to_string(),
        tag_template: Some("v{{ Version }}".to_string()),
        publish: Some(anodizer_core::config::PublishConfig {
            chocolatey: Some(anodizer_core::config::ChocolateyConfig {
                name: choco_name.map(str::to_string),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }];
    config
}

fn config_with_winget_crate(package_identifier: &str) -> anodizer_core::config::Config {
    let mut config = anodizer_core::config::Config::default();
    config.crates = vec![anodizer_core::config::CrateConfig {
        name: "mytool".to_string(),
        tag_template: Some("v{{ Version }}".to_string()),
        publish: Some(anodizer_core::config::PublishConfig {
            winget: Some(anodizer_core::config::WingetConfig {
                package_identifier: Some(package_identifier.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }];
    config
}

#[test]
fn moderated_registries_choco_pending_submission_refuses() {
    let config = config_with_choco_crate(None);
    let choco = |id: &str, version: &str| -> Result<Option<String>> {
        assert_eq!((id, version), ("mytool", "1.0.0"));
        Ok(Some(
            "submitted, currently: awaiting moderation".to_string(),
        ))
    };
    let probes = BurnProbes {
        crates_io: &probe_untouched,
        npm: &immutable_probe_untouched,
        pypi: &immutable_probe_untouched,
        chocolatey: &choco,
        winget: &winget_probe_untouched,
    };
    let err = check_not_burned_on_moderated_registries(
        &["v1.0.0".to_string()],
        &config,
        &probes,
        &quiet_log(),
    )
    .expect_err("a pending chocolatey submission consumes the version");
    let msg = err.to_string();
    assert!(
        msg.contains("chocolatey package 'mytool@1.0.0'"),
        "must name the burned package: {msg}"
    );
    assert!(msg.contains("awaiting moderation"), "got: {msg}");
    assert!(
        err.downcast_ref::<RollbackRefusal>().is_some(),
        "a moderated-registry burn must be a typed refusal"
    );
}

#[test]
fn moderated_registries_choco_name_override_is_probed() {
    let config = config_with_choco_crate(Some("renamed-pkg"));
    let choco = |id: &str, _: &str| -> Result<Option<String>> {
        assert_eq!(id, "renamed-pkg");
        Ok(None)
    };
    let probes = BurnProbes {
        crates_io: &probe_untouched,
        npm: &immutable_probe_untouched,
        pypi: &immutable_probe_untouched,
        chocolatey: &choco,
        winget: &winget_probe_untouched,
    };
    check_not_burned_on_moderated_registries(
        &["v1.0.0".to_string()],
        &config,
        &probes,
        &quiet_log(),
    )
    .expect("a never-submitted version must permit rollback");
}

#[test]
fn moderated_registries_winget_open_pr_refuses() {
    let config = config_with_winget_crate("Acme.MyTool");
    let winget = |spec: &WingetProbeSpec| -> Result<Option<String>> {
        assert_eq!(
            spec,
            &WingetProbeSpec {
                upstream: "microsoft/winget-pkgs".to_string(),
                package_id: "Acme.MyTool".to_string(),
                version: "2.0.0".to_string(),
                search_in_title: true,
            }
        );
        Ok(Some("an open manifest PR is pending".to_string()))
    };
    let probes = BurnProbes {
        crates_io: &probe_untouched,
        npm: &immutable_probe_untouched,
        pypi: &immutable_probe_untouched,
        chocolatey: &moderated_probe_untouched,
        winget: &winget,
    };
    let err = check_not_burned_on_moderated_registries(
        &["v2.0.0".to_string()],
        &config,
        &probes,
        &quiet_log(),
    )
    .expect_err("an open winget manifest PR consumes the version");
    let msg = err.to_string();
    assert!(
        msg.contains("winget package 'Acme.MyTool' at 2.0.0"),
        "must name the burned package: {msg}"
    );
    assert!(msg.contains("open manifest PR"), "got: {msg}");
    assert!(err.downcast_ref::<RollbackRefusal>().is_some());
}

#[test]
fn moderated_registries_probe_error_fails_open() {
    // Unlike the crates.io index probe (fail closed), the moderated
    // registries are advisory evidence: a probe failure warns and
    // proceeds so rate-limited/flaky endpoints cannot dead-end recovery.
    let config = config_with_choco_crate(None);
    let failing =
        |_: &str, _: &str| -> Result<Option<String>> { anyhow::bail!("connection reset by peer") };
    let probes = BurnProbes {
        crates_io: &probe_untouched,
        npm: &immutable_probe_untouched,
        pypi: &immutable_probe_untouched,
        chocolatey: &failing,
        winget: &winget_probe_untouched,
    };
    check_not_burned_on_moderated_registries(
        &["v1.0.0".to_string()],
        &config,
        &probes,
        &quiet_log(),
    )
    .expect("an unreachable moderated registry must warn and proceed");
}

#[test]
fn moderated_registries_skipped_when_publisher_not_configured() {
    // Cargo-only config: neither moderated-registry probe may run.
    let config = config_with_cargo_crates(&[("mycrate", "v{{ Version }}")]);
    let probes = BurnProbes {
        crates_io: &probe_untouched,
        npm: &immutable_probe_untouched,
        pypi: &immutable_probe_untouched,
        chocolatey: &moderated_probe_untouched,
        winget: &winget_probe_untouched,
    };
    check_not_burned_on_moderated_registries(
        &["v1.0.0".to_string()],
        &config,
        &probes,
        &quiet_log(),
    )
    .expect("no moderated publisher configured — nothing to probe");
}

#[test]
fn moderated_registries_templated_package_id_skips_probe() {
    // A template override cannot be resolved without a release context;
    // the probe must skip (warn) rather than probe a guessed id.
    let config = config_with_choco_crate(Some("{{ .ProjectName }}"));
    let probes = BurnProbes {
        crates_io: &probe_untouched,
        npm: &immutable_probe_untouched,
        pypi: &immutable_probe_untouched,
        chocolatey: &moderated_probe_untouched,
        winget: &winget_probe_untouched,
    };
    check_not_burned_on_moderated_registries(
        &["v1.0.0".to_string()],
        &config,
        &probes,
        &quiet_log(),
    )
    .expect("an unresolvable package id skips the advisory probe");
}

#[test]
fn moderated_registries_non_community_choco_feed_skips_probe() {
    // Only the community gallery has a moderation queue; a private feed
    // target must not be probed against community.chocolatey.org.
    let mut config = config_with_choco_crate(None);
    config.crates[0]
        .publish
        .as_mut()
        .unwrap()
        .chocolatey
        .as_mut()
        .unwrap()
        .source_repo = Some("https://nuget.internal.example/v2/".to_string());
    let probes = BurnProbes {
        crates_io: &probe_untouched,
        npm: &immutable_probe_untouched,
        pypi: &immutable_probe_untouched,
        chocolatey: &moderated_probe_untouched,
        winget: &winget_probe_untouched,
    };
    check_not_burned_on_moderated_registries(
        &["v1.0.0".to_string()],
        &config,
        &probes,
        &quiet_log(),
    )
    .expect("a non-community feed has no moderation queue — nothing to probe");
}

#[test]
fn moderated_registries_community_choco_feed_spelled_explicitly_is_probed() {
    // An explicit source_repo equal to the community push endpoint
    // (trailing-slash / case variance included) must still probe.
    let mut config = config_with_choco_crate(None);
    config.crates[0]
        .publish
        .as_mut()
        .unwrap()
        .chocolatey
        .as_mut()
        .unwrap()
        .source_repo = Some("HTTPS://PUSH.CHOCOLATEY.ORG".to_string());
    let choco = |id: &str, version: &str| -> Result<Option<String>> {
        assert_eq!((id, version), ("mytool", "1.0.0"));
        Ok(None)
    };
    let probes = BurnProbes {
        crates_io: &probe_untouched,
        npm: &immutable_probe_untouched,
        pypi: &immutable_probe_untouched,
        chocolatey: &choco,
        winget: &winget_probe_untouched,
    };
    check_not_burned_on_moderated_registries(
        &["v1.0.0".to_string()],
        &config,
        &probes,
        &quiet_log(),
    )
    .expect("the community feed spelled explicitly must still be probed");
}

#[test]
fn moderated_registries_winget_probe_uses_configured_upstream() {
    // The probe must search the same upstream the publisher would
    // submit to (repository.pull_request.base), not a hardcoded
    // microsoft/winget-pkgs.
    let mut config = config_with_winget_crate("Acme.MyTool");
    config.crates[0]
        .publish
        .as_mut()
        .unwrap()
        .winget
        .as_mut()
        .unwrap()
        .repository = Some(anodizer_core::config::RepositoryConfig {
        pull_request: Some(anodizer_core::config::PullRequestConfig {
            base: Some(anodizer_core::config::PullRequestBaseConfig {
                owner: Some("acme".to_string()),
                name: Some("winget-fork".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    });
    let winget = |spec: &WingetProbeSpec| -> Result<Option<String>> {
        assert_eq!(spec.upstream, "acme/winget-fork");
        Ok(None)
    };
    let probes = BurnProbes {
        crates_io: &probe_untouched,
        npm: &immutable_probe_untouched,
        pypi: &immutable_probe_untouched,
        chocolatey: &moderated_probe_untouched,
        winget: &winget,
    };
    check_not_burned_on_moderated_registries(
        &["v2.0.0".to_string()],
        &config,
        &probes,
        &quiet_log(),
    )
    .expect("clear upstream must permit rollback");
}

#[test]
fn moderated_registries_custom_commit_template_widens_winget_search() {
    // A custom commit_msg_template makes the PR title unpredictable, so
    // the probe must drop the in:title qualifier.
    let mut config = config_with_winget_crate("Acme.MyTool");
    config.crates[0]
        .publish
        .as_mut()
        .unwrap()
        .winget
        .as_mut()
        .unwrap()
        .commit_msg_template = Some("chore: bump {{ .Version }}".to_string());
    let winget = |spec: &WingetProbeSpec| -> Result<Option<String>> {
        assert!(
            !spec.search_in_title,
            "a custom PR-title template must widen the search to title+body"
        );
        Ok(None)
    };
    let probes = BurnProbes {
        crates_io: &probe_untouched,
        npm: &immutable_probe_untouched,
        pypi: &immutable_probe_untouched,
        chocolatey: &moderated_probe_untouched,
        winget: &winget,
    };
    check_not_burned_on_moderated_registries(
        &["v2.0.0".to_string()],
        &config,
        &probes,
        &quiet_log(),
    )
    .expect("clear search must permit rollback");
}

#[test]
fn winget_probe_token_prefers_github_token_via_env_seam() {
    let env = anodizer_core::MapEnvSource::new()
        .with("GITHUB_TOKEN", "gh-primary")
        .with("GH_TOKEN", "gh-fallback");
    assert_eq!(
        winget_probe_token(&env, None).as_deref(),
        Some("gh-primary")
    );
    let fallback_only = anodizer_core::MapEnvSource::new().with("GH_TOKEN", "gh-fallback");
    assert_eq!(
        winget_probe_token(&fallback_only, None).as_deref(),
        Some("gh-fallback")
    );
    let empty = anodizer_core::MapEnvSource::new();
    assert_eq!(winget_probe_token(&empty, None), None);

    let dir = tempfile::TempDir::new().unwrap();
    let dotenv = dir.path().join(".env");
    std::fs::write(&dotenv, "GITHUB_TOKEN=gh-dotenv\n").unwrap();
    let listed =
        anodizer_core::config::EnvFilesConfig::List(vec![dotenv.to_string_lossy().to_string()]);
    assert_eq!(
        winget_probe_token(&empty, Some(&listed)).as_deref(),
        Some("gh-dotenv"),
        "a GitHub token line in a listed env file is the last source"
    );
    assert_eq!(
        winget_probe_token(&fallback_only, Some(&listed)).as_deref(),
        Some("gh-fallback"),
        "a variable is read before the env-file line"
    );
}

#[test]
#[serial(cwd)]
fn run_without_config_fails_closed() {
    // Unparseable config: the guard cannot map tags to crates, so a
    // non-forced rollback must refuse instead of silently skipping the
    // crates.io probe (the pre-fix fail-open).
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let _bump_sha = init_bump_repo(dir, 0);
    std::fs::write(dir.join(".anodizer.yaml"), "::: not yaml {").unwrap();
    add_non_github_origin(dir);

    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    let err = run(opts_for(dir, None)).expect_err("missing config must fail closed");
    let msg = format!("{err}");
    assert!(
        msg.contains("could not load the anodizer config"),
        "must name the config failure: {msg}"
    );
    assert!(msg.contains("--force"), "must name the escape hatch: {msg}");
    // Nothing was mutated: the tag survives the refusal.
    let tags = git::get_tags_at_head_in(dir).unwrap();
    assert_eq!(tags, vec!["v1.0.0".to_string()]);
}

#[test]
#[serial(cwd)]
#[cfg(unix)]
fn run_force_bypasses_crates_io_probe() {
    // --force skips the whole published-state guard, index probe
    // included: with a committed config whose crate family matches the
    // tag (the probe WOULD map v1.0.0 → mycrate@1.0.0), the rollback
    // still completes without consulting any registry. Companion to
    // `run_force_bypasses_published_release_guard`, which tests the same
    // bypass for the GitHub-release layer.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(
            dir.join(".anodizer.yaml"),
            "crates:\n  - name: mycrate\n    path: .\n    tag_template: \"v{{ Version }}\"\n    publish:\n      cargo: {}\n",
        )
        .unwrap();
    init_github_origin_repo(dir);

    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    let mut opts = opts_for(dir, None);
    opts.force = true;
    run(opts).expect("--force rollback must proceed without the crates.io probe");
    let tags = git::get_tags_at_head_in(dir).unwrap();
    assert!(
        !tags.contains(&"v1.0.0".to_string()),
        "tag must be deleted under --force"
    );
}

// Publisher unwind: a deliberate withdrawal re-invokes each recorded
// publisher's rollback before the tags (and their GitHub releases)
// are destroyed. Wired end-to-end through `run_with_gh` so deleting
// the call site fails a test rather than silently shipping a
// tag-only rollback.

/// Seed a run dir with a `report.json` naming one Succeeded Manager
/// publisher. The name matches nothing in the current registry, so the
/// engine records `RollbackFailed(publisher not found ...)` — the
/// documented diagnostic, and unambiguous proof the engine ran.
#[cfg(unix)]
fn write_run_report(repo: &Path, rel: &str, publisher: &str) {
    let dir = repo.join("dist").join(rel);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("report.json"),
        format!(
            r#"{{
  "results": [
    {{
      "name": "{publisher}",
      "group": "Manager",
      "required": true,
      "outcome": "Succeeded",
      "evidence": {{
        "schema_version": 1,
        "publisher": "{publisher}",
        "primary_ref": null,
        "artifact_paths": [],
        "nondeterministic": null,
        "extra": {{}}
      }}
    }}
  ],
  "submitter_gated": false,
  "announce_gated": false
}}"#
        ),
    )
    .unwrap();
}

/// Seed a run dir with a `report.json` naming one Succeeded `uploads` row
/// whose evidence is the one URL it uploaded.
#[cfg(unix)]
fn write_uploads_report(repo: &Path, rel: &str, url: &str) {
    let dir = repo.join("dist").join(rel);
    std::fs::create_dir_all(&dir).unwrap();
    let mut evidence = anodizer_core::PublishEvidence::new("uploads");
    evidence.artifact_paths = vec![std::path::PathBuf::from(url)];
    let report = anodizer_core::PublishReport {
        results: vec![anodizer_core::PublisherResult {
            name: "uploads".to_string(),
            group: anodizer_core::publish_report::PublisherGroup::Manager,
            required: true,
            outcome: anodizer_core::PublisherOutcome::Succeeded,
            evidence: Some(evidence),
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        }],
        ..Default::default()
    };
    std::fs::write(
        dir.join("report.json"),
        serde_json::to_string_pretty(&report).unwrap(),
    )
    .unwrap();
}

/// The rows a run dir's `rollback.json` holds, as `(name, outcome)`.
#[cfg(unix)]
fn rollback_rows(repo: &Path, rel: &str) -> Vec<(String, String)> {
    let text = std::fs::read_to_string(repo.join("dist").join(rel).join("rollback.json"))
        .expect("the unwind persists rollback.json");
    let report: anodizer_core::PublishReport = serde_json::from_str(&text).unwrap();
    report
        .results
        .iter()
        .map(|r| (r.name.clone(), format!("{:?}", r.outcome)))
        .collect()
}

/// A publisher rollback that leaves a target in place keeps every tag and
/// the bump commit, and the next `tag rollback`, once the server answers,
/// withdraws the row and deletes the tags. Held in each config mode: a
/// single crate, a lockstep pair sharing `v{{ Version }}`, and per-crate
/// tags whose run dir sits under the crate's own dist.
#[test]
#[serial(cwd)]
#[cfg(unix)]
fn a_rollback_that_leaves_a_target_keeps_the_tags_until_a_rerun_withdraws_it() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder,
    };
    struct Mode {
        name: &'static str,
        crates: &'static str,
        tags: &'static [&'static str],
        run_dir: &'static str,
        tag: &'static str,
    }
    let modes = [
        Mode {
            name: "single crate",
            crates: "  - name: mycrate\n    path: .\n    tag_template: \"v{{ Version }}\"\n",
            tags: &["v1.0.0"],
            run_dir: "run-v1.0.0",
            tag: "v1.0.0",
        },
        Mode {
            name: "lockstep",
            crates: "  - name: core\n    path: .\n    tag_template: \"v{{ Version }}\"\n  - name: app\n    path: .\n    tag_template: \"v{{ Version }}\"\n",
            tags: &["v1.0.0"],
            run_dir: "run-v1.0.0",
            tag: "v1.0.0",
        },
        Mode {
            name: "per crate",
            crates: "  - name: core\n    path: .\n    tag_template: \"core-v{{ Version }}\"\n  - name: app\n    path: .\n    tag_template: \"app-v{{ Version }}\"\n",
            tags: &["core-v1.0.0", "app-v2.0.0"],
            run_dir: "app/run-app-v2.0.0",
            tag: "app-v2.0.0",
        },
    ];
    for mode in modes {
        let (addr, requests) = spawn_scripted_responder(vec![
            ScriptedRoute {
                method: "DELETE",
                path_pattern: "/files/app.tar.gz",
                response: "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
                times: Some(2),
            },
            ScriptedRoute {
                method: "DELETE",
                path_pattern: "/files/app.tar.gz",
                response: "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
                times: None,
            },
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(
            dir.join(".anodizer.yaml"),
            format!(
                "crates:\n{}uploads:\n  - name: mirror\n    username: ci\n    password: pw\n    target: \"http://{addr}/files/{{{{ .ArtifactName }}}}\"\n",
                mode.crates
            ),
        )
        .unwrap();
        init_github_origin_repo(dir);
        if mode.tags != ["v1.0.0"] {
            run_git(dir, &["tag", "-d", "v1.0.0"]);
            for tag in mode.tags {
                run_git(dir, &["tag", tag]);
            }
        }
        write_uploads_report(
            dir,
            mode.run_dir,
            &format!("http://{addr}/files/app.tar.gz"),
        );
        let stub_dir = tempfile::tempdir().unwrap();
        let gh = write_gh_stub(stub_dir.path(), r#"echo '{"id": 1, "draft": true}'"#);
        let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();
        let mut tags_before = git::get_tags_at_head_in(dir).unwrap();
        tags_before.sort();

        for force in [false, true] {
            let mut opts = opts_for(dir, None);
            opts.force = force;
            let err = run_with_logger(opts, &gh, quiet_log())
                .expect_err("a target left in place refuses the tag delete");
            assert_eq!(
                format!("{err:#}"),
                format!(
                    "refusing to delete the tags — the publisher unwind left published work in \
                     place: 'uploads' (rollback failed) for {}. The tags, the bump commit and \
                     each run's rollback.json are kept, so once the cause each warning above \
                     names is removed (a variable exported, a server answering again), \
                     `anodizer tag rollback` retries only these rows. To leave a publisher's \
                     work where it is and roll back the rest, set `retain_on_rollback: true` \
                     on that publisher.",
                    mode.tag
                ),
                "{} (force {force})",
                mode.name
            );
            let mut tags = git::get_tags_at_head_in(dir).unwrap();
            tags.sort();
            assert_eq!(tags, tags_before, "{}: the tags are kept", mode.name);
            let rows = rollback_rows(dir, mode.run_dir);
            assert_eq!(rows.len(), 1, "{}: {rows:?}", mode.name);
            assert!(
                rows[0].1.starts_with("RollbackFailed"),
                "{}: {rows:?}",
                mode.name
            );
        }

        run_with_logger(opts_for(dir, None), &gh, quiet_log())
            .unwrap_or_else(|e| panic!("{}: the rerun withdraws the row: {e:#}", mode.name));
        assert_eq!(
            rollback_rows(dir, mode.run_dir),
            vec![("uploads".to_string(), "RolledBack".to_string())],
            "{}",
            mode.name
        );
        let tags = git::get_tags_at_head_in(dir).unwrap_or_default();
        for tag in mode.tags {
            assert!(
                !tags.contains(&tag.to_string()),
                "{}: {tag} deleted, got {tags:?}",
                mode.name
            );
        }
        let deletes = requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "DELETE")
            .count();
        assert_eq!(deletes, 3, "{}", mode.name);
    }
}

/// The release-resilience page quotes the closing line and the refusal of a
/// rollback whose `uploads` DELETE the server refuses. Reproduced here on a
/// single crate tagged `v1.0.0`, the page's situation; the refusal is
/// compared with the page's fourth `Error` line and the closing line with
/// the status line quoted above it.
#[test]
#[serial(cwd)]
#[cfg(unix)]
fn the_left_in_place_refusal_quoted_in_the_resilience_docs_is_what_rollback_prints() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::log::LogLevel;
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder,
    };

    let page =
        anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/release-resilience.md");
    let quoted: Vec<String> = page
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("Error "))
        .filter(|line| !line.contains('\u{2026}'))
        .map(str::to_string)
        .collect();

    let (addr, _requests) = spawn_scripted_responder(vec![ScriptedRoute {
        method: "DELETE",
        path_pattern: "/files/app.tar.gz",
        response: "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
        times: None,
    }]);
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(
        dir.join(".anodizer.yaml"),
        format!(
            "crates:\n  - name: mycrate\n    path: .\n    tag_template: \"v{{{{ Version }}}}\"\nuploads:\n  - name: mirror\n    username: ci\n    password: pw\n    target: \"http://{addr}/files/{{{{ .ArtifactName }}}}\"\n"
        ),
    )
    .unwrap();
    init_github_origin_repo(dir);
    write_uploads_report(
        dir,
        "run-v1.0.0",
        &format!("http://{addr}/files/app.tar.gz"),
    );
    let stub_dir = tempfile::tempdir().unwrap();
    let gh = write_gh_stub(stub_dir.path(), r#"echo '{"id": 1, "draft": true}'"#);
    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    let (log, capture) = StageLogger::with_capture("tag", Verbosity::Normal);
    let err = run_with_logger(opts_for(dir, None), &gh, log)
        .expect_err("a target left in place refuses the tag delete");

    assert_eq!(quoted[4], format!("{err:#}"), "the page's fifth Error line");
    let closing = capture
        .all_messages()
        .into_iter()
        .find(|(level, line)| *level == LogLevel::Status && line.starts_with("rollback complete"))
        .map(|(_, line)| line)
        .expect("the unwind prints its closing line");
    assert!(
        page.contains(&format!("   • {closing}\n       Error {}", quoted[4])),
        "the page must quote the closing line above the refusal: {closing}"
    );
    assert_eq!(quoted.len(), 7, "the errors the page quotes");
}

/// A DELETE answered 404 on a record that names no credential identity is
/// no proof the target is gone: the server answers the same to a credential
/// that cannot see it. The tags stay until the operator, having checked by
/// hand, passes `--force`, which deletes them with a warning.
#[test]
#[serial(cwd)]
#[cfg(unix)]
fn an_absence_the_rollback_cannot_prove_keeps_the_tags_until_forced() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder,
    };

    let (addr, _requests) = spawn_scripted_responder(vec![ScriptedRoute {
        method: "DELETE",
        path_pattern: "/files/app.tar.gz",
        response: "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
        times: None,
    }]);
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(
        dir.join(".anodizer.yaml"),
        format!(
            "crates:\n  - name: mycrate\n    path: .\n    tag_template: \"v{{{{ Version }}}}\"\nuploads:\n  - name: mirror\n    username: ci\n    password: pw\n    target: \"http://{addr}/files/{{{{ .ArtifactName }}}}\"\n"
        ),
    )
    .unwrap();
    init_github_origin_repo(dir);
    write_uploads_report(
        dir,
        "run-v1.0.0",
        &format!("http://{addr}/files/app.tar.gz"),
    );
    let stub_dir = tempfile::tempdir().unwrap();
    let gh = write_gh_stub(stub_dir.path(), r#"echo '{"id": 1, "draft": true}'"#);
    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    let (log, _capture) = StageLogger::with_capture("tag", Verbosity::Normal);
    let err = run_with_logger(opts_for(dir, None), &gh, log)
        .expect_err("an absence the rollback cannot prove refuses the tag delete");
    assert_eq!(
        format!("{err:#}"),
        "refusing to delete the tags — the publisher unwind could not show every target \
         absent: 'uploads' (absence unproven) for v1.0.0. The server answered that each one \
         does not exist, which it also answers to a credential that cannot see it. Check \
         each target the warnings above name by hand; once it is gone, run `anodizer tag \
         rollback --force`."
    );
    assert!(
        git::get_tags_at_head_in(dir)
            .unwrap()
            .contains(&"v1.0.0".to_string()),
        "the tag is kept while the absence is unproven"
    );

    let mut forced = opts_for(dir, None);
    forced.force = true;
    let (log, capture) = StageLogger::with_capture("tag", Verbosity::Normal);
    run_with_logger(forced, &gh, log).expect("--force deletes the tags");
    assert!(
        !git::get_tags_at_head_in(dir)
            .unwrap()
            .contains(&"v1.0.0".to_string()),
        "--force deletes the tag"
    );
    assert!(
        capture.warn_messages().iter().any(|w| w
            == "the publisher unwind could not show every target absent: 'uploads' (absence \
                unproven) for v1.0.0; deleting the tags anyway, taking each as checked by hand \
                — --force"),
        "--force names what it took as checked: {:?}",
        capture.warn_messages()
    );
}

#[test]
#[serial(cwd)]
#[cfg(unix)]
fn run_unwinds_recorded_publishers_before_deleting_tags() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // A clean run summary clears the published-state guard with no
    // network (a summarized tag never reaches the gh release probe, and
    // the config publishes to no immutable registry), so what this tests
    // is the step after it: the recorded publisher state is withdrawn,
    // and the tag is deleted.
    let (addr, _requests) =
        anodizer_core::test_helpers::scripted_responder::spawn_scripted_responder(vec![
            anodizer_core::test_helpers::scripted_responder::ScriptedRoute {
                method: "DELETE",
                path_pattern: "/files/app.tar.gz",
                response: "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
                times: None,
            },
        ]);
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(
        dir.join(".anodizer.yaml"),
        format!(
            "crates:\n  - name: mycrate\n    path: .\n    tag_template: \"v{{{{ Version }}}}\"\n\
             uploads:\n  - name: mirror\n    username: ci\n    password: pw\n    target: \"http://{addr}/files/{{{{ .ArtifactName }}}}\"\n"
        ),
    )
    .unwrap();
    init_github_origin_repo(dir);
    write_summary(
        dir,
        "run-v1.0.0",
        "v1.0.0",
        false,
        vec![summary_result(
            "homebrew",
            anodizer_core::publish_report::PublisherGroup::Manager,
            "succeeded",
        )],
    );
    write_uploads_report(
        dir,
        "run-v1.0.0",
        &format!("http://{addr}/files/app.tar.gz"),
    );

    let stub_dir = tempfile::tempdir().unwrap();
    let gh = write_gh_stub(stub_dir.path(), r#"echo '{"id": 1, "draft": true}'"#);
    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    // Both steps share one logger, so its line stream is where the ORDER is
    // observable. Asserting only that both effects happened would still pass
    // if `delete_tags` ran first — the fixture publisher never reads the
    // GitHub release, so end-state alone cannot distinguish the two orders.
    let (log, capture) = StageLogger::with_capture("tag-rollback", Verbosity::Normal);
    run_with_logger(opts_for(dir, None), &gh, log).expect("rollback must complete");

    assert_eq!(
        rollback_rows(dir, "run-v1.0.0"),
        vec![("uploads".to_string(), "RolledBack".to_string())],
        "the recorded publisher must have been dispatched"
    );
    let tags = git::get_tags_at_head_in(dir).unwrap();
    assert!(
        !tags.contains(&"v1.0.0".to_string()),
        "the tag must still be deleted after the unwind; got {tags:?}"
    );

    let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
    let unwind_at = lines
        .iter()
        .position(|m| m.contains("unwinding publishers recorded for v1.0.0"))
        .unwrap_or_else(|| panic!("the unwind must announce itself; got {lines:#?}"));
    let delete_at = lines
        .iter()
        .position(|m| m.contains("deleted local tag v1.0.0"))
        .unwrap_or_else(|| panic!("the tag delete must announce itself; got {lines:#?}"));
    assert!(
        unwind_at < delete_at,
        "the publisher unwind must run BEFORE the tag delete — deleting first destroys the \
         GitHub release the github-release publisher's own rollback reads. got {lines:#?}"
    );
}

/// A refusal must be reached before anything is withdrawn. The
/// intervening-commit check is a pure `git log` read, so an ordering that
/// lets the publisher unwind run first would yank crates, close tap PRs and
/// delete blobs and only then decline to finish the rollback.
#[test]
#[serial(cwd)]
#[cfg(unix)]
fn run_refuses_intervening_commits_before_withdrawing_anything() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(
        dir.join(".anodizer.yaml"),
        "crates:\n  - name: mycrate\n    path: .\n    tag_template: \"v{{ Version }}\"\n",
    )
    .unwrap();
    let bump_sha = init_bump_repo(dir, 1);
    run_git(
        dir,
        &["remote", "add", "origin", "https://github.com/o/r.git"],
    );
    write_summary(
        dir,
        "run-v1.0.0",
        "v1.0.0",
        false,
        vec![summary_result(
            "homebrew",
            anodizer_core::publish_report::PublisherGroup::Manager,
            "succeeded",
        )],
    );
    write_run_report(dir, "run-v1.0.0", "orphan-mgr");

    let stub_dir = tempfile::tempdir().unwrap();
    let gh = write_gh_stub(stub_dir.path(), r#"echo '{"id": 1, "draft": true}'"#);
    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    let err = run_with_gh(opts_for(dir, Some(bump_sha.clone())), &gh)
        .expect_err("a non-bump commit atop the target must refuse the rollback");
    assert!(
        err.to_string().contains("cannot rollback"),
        "the refusal must be the intervening-commit one, got: {err:#}"
    );
    assert!(
        !dir.join("dist/run-v1.0.0/rollback.json").exists(),
        "a refused rollback must withdraw nothing — no rollback.json may be written"
    );
    let tags = git::get_tags_at_sha_in(dir, &bump_sha).unwrap();
    assert!(
        tags.contains(&"v1.0.0".to_string()),
        "the tag must survive a refusal; got {tags:?}"
    );
}

#[test]
#[serial(cwd)]
#[cfg(unix)]
fn run_skips_the_unwind_when_the_guard_refuses() {
    // Ordering, stated as a falsifiable assertion: the guard runs FIRST.
    // The same fixture as above, except the summary records a burned
    // one-way door. Nothing may be withdrawn — a burned version's
    // published state is exactly what the refusal protects.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(
        dir.join(".anodizer.yaml"),
        "crates:\n  - name: mycrate\n    path: .\n    tag_template: \"v{{ Version }}\"\n",
    )
    .unwrap();
    init_github_origin_repo(dir);
    write_summary(
        dir,
        "run-v1.0.0",
        "v1.0.0",
        true,
        vec![summary_result(
            "cargo",
            anodizer_core::publish_report::PublisherGroup::Submitter,
            "succeeded",
        )],
    );
    write_run_report(dir, "run-v1.0.0", "orphan-mgr");

    let stub_dir = tempfile::tempdir().unwrap();
    let gh = write_gh_stub(stub_dir.path(), r#"echo '{"id": 1, "draft": true}'"#);
    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    let err = run_with_gh(opts_for(dir, None), &gh).expect_err("a burned version must refuse");
    assert!(err.to_string().contains("refusing to roll back"), "{err:#}");
    assert!(
        !dir.join("dist/run-v1.0.0/rollback.json").exists(),
        "a refused rollback must withdraw nothing"
    );
    let tags = git::get_tags_at_head_in(dir).unwrap();
    assert!(
        tags.contains(&"v1.0.0".to_string()),
        "the tag must survive a refusal; got {tags:?}"
    );
}

#[test]
#[serial(cwd)]
#[cfg(unix)]
fn run_dry_run_previews_the_unwind_without_withdrawing() {
    // `--dry-run` must reach the unwind (so the operator sees what would
    // be withdrawn) and mutate nothing: no rollback.json, tag intact.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(
        dir.join(".anodizer.yaml"),
        "crates:\n  - name: mycrate\n    path: .\n    tag_template: \"v{{ Version }}\"\n",
    )
    .unwrap();
    init_github_origin_repo(dir);
    write_summary(dir, "run-v1.0.0", "v1.0.0", false, vec![]);
    write_run_report(dir, "run-v1.0.0", "orphan-mgr");

    let stub_dir = tempfile::tempdir().unwrap();
    let gh = write_gh_stub(stub_dir.path(), r#"echo '{"id": 1, "draft": true}'"#);
    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    let mut opts = opts_for(dir, None);
    opts.dry_run = true;
    run_with_gh(opts, &gh).expect("dry-run rollback must succeed");

    assert!(
        !dir.join("dist/run-v1.0.0/rollback.json").exists(),
        "dry-run must not withdraw anything"
    );
    let tags = git::get_tags_at_head_in(dir).unwrap();
    assert!(
        tags.contains(&"v1.0.0".to_string()),
        "dry-run must leave the tag in place; got {tags:?}"
    );
}

/// The release-resilience page quotes the burned-version refusal as the
/// operator sees it, so a reword leaves the page showing a line the binary no
/// longer prints. The documented situation — a run summary recording a cargo
/// and a chocolatey landing for `v0.8.0` — is reproduced here.
///
/// The page's other errors come from four more producers and are tested where
/// each of them lives; the error count is asserted in every one of those
/// tests, so a newly quoted line fails until it is tested somewhere.
#[test]
#[cfg(unix)]
fn the_rollback_refusal_quoted_in_the_resilience_docs_is_what_the_guard_produces() {
    use anodizer_core::publish_report::PublisherGroup;

    let page =
        anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/release-resilience.md");
    let quoted: Vec<String> = page
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("Error "))
        .filter(|line| !line.contains('\u{2026}'))
        .map(str::to_string)
        .collect();

    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    write_summary(
        tmp.path(),
        "run-v0.8.0",
        "v0.8.0",
        true,
        vec![
            summary_result("cargo", PublisherGroup::Submitter, "succeeded"),
            summary_result(
                "chocolatey",
                PublisherGroup::Submitter,
                "pending-moderation",
            ),
        ],
    );

    let err = check_not_irreversibly_published(
        tmp.path(),
        &gh,
        &["v0.8.0".to_string()],
        &no_cargo_config(),
        &probes_with_crates_io(&probe_untouched),
        &super::registry_probe::RunSummaries::default(),
        &quiet_log(),
    )
    .expect_err("a burned version must be refused");
    let refusal = err.to_string();

    assert_eq!(
        quoted[2],
        refusal
            .lines()
            .next()
            .expect("the refusal has a first line"),
        "the page's third Error line"
    );
    // The lines after the label carry the burn evidence and the next step, so
    // the page has to show the rest of the refusal too, not only the line the
    // label prefixes.
    let tail = refusal
        .split_once('\n')
        .expect("the refusal continues past its first line")
        .1;
    assert!(
        page.contains(tail),
        "the page must quote the rest of the refusal:\n{tail}"
    );
    assert_eq!(quoted.len(), 7, "the errors the page quotes");
}

/// A literal npm registry or PyPI index carrying userinfo or a token query
/// is printed through `display_url` in the burned and the unreachable
/// refusals alike.
#[test]
#[cfg(unix)]
fn a_registry_with_credentials_is_printed_masked_in_every_refusal() {
    let tmp = tempfile::tempdir().unwrap();
    init_github_origin_repo(tmp.path());
    let gh = write_gh_stub(tmp.path(), r#"echo 'gh: HTTP 404: Not Found' >&2; exit 1"#);
    let mut config = config_with_npm(
        "mytool",
        "v{{ Version }}",
        anodizer_core::config::NpmConfig {
            registry: Some("https://npmuser:NPMPASSWORD@npm.example.com/?token=NPMQUERY".into()),
            ..Default::default()
        },
    );
    config.pypis = Some(vec![anodizer_core::config::PypiConfig {
        index_url: Some("https://pyuser:PYPASSWORD@pypi.example.com/legacy/?t=PYQUERY".into()),
        ..Default::default()
    }]);
    let live = |_: &str, _: &str, _: &str| -> Result<bool> { Ok(true) };
    let unreachable =
        |_: &str, _: &str, _: &str| -> Result<bool> { Err(anyhow::anyhow!("connection refused")) };
    for (probe, what) in [
        (
            &live as &(dyn Fn(&str, &str, &str) -> Result<bool> + Sync),
            "burned",
        ),
        (&unreachable, "unreachable"),
    ] {
        let err = check_not_irreversibly_published(
            tmp.path(),
            &gh,
            &["v1.0.0".to_string()],
            &config,
            &probes_with_npm_pypi(probe, probe),
            &super::registry_probe::RunSummaries::default(),
            &quiet_log(),
        )
        .expect_err("a burned or unreachable registry refuses rollback");
        let msg = format!("{err:#}");
        for secret in ["NPMPASSWORD", "NPMQUERY", "PYPASSWORD", "PYQUERY"] {
            assert!(!msg.contains(secret), "{what}: {secret} printed: {msg}");
        }
        assert!(
            msg.contains("on https://<redacted>@npm.example.com/?token=<redacted>")
                && msg.contains("on https://<redacted>@pypi.example.com/legacy/?t=<redacted>"),
            "{what}: each registry is named by its display form: {msg}"
        );
    }
}

/// A release the same credential could not show absent keeps its tag, and
/// `--force` deletes the tag with a warning, remote and local alike.
#[test]
#[cfg(unix)]
fn an_unproven_release_keeps_its_tag_until_forced() {
    for force in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let bare = tmp.path().join("origin.git");
        std::fs::create_dir_all(&repo).unwrap();
        init_github_origin_repo(&repo);
        run_git(
            tmp.path(),
            &["init", "--bare", "-b", "master", "origin.git"],
        );
        // The slug still reads github.com/o/r; only the push goes to the bare repository.
        run_git(
            &repo,
            &[
                "config",
                &format!("url.{}.pushInsteadOf", bare.display()),
                "https://github.com/o/r.git",
            ],
        );
        run_git(&repo, &["tag", "-f", "v1.0.0"]);
        run_git(&repo, &["push", "origin", "v1.0.0"]);
        let record = tmp.path().join("gh-calls.log");
        let gh = write_lookup_404_gh_stub(
            tmp.path(),
            &record,
            "echo 'gh: Bad credentials (HTTP 401)' >&2; exit 1",
        );
        let mut opts = opts_for(&repo, None);
        opts.no_push = false;
        opts.force = force;
        let attributed: std::collections::HashSet<String> = ["v1.0.0".to_string()].into();
        let (log, capture) = StageLogger::with_capture("tag-rollback", Verbosity::Normal);

        delete_tags(
            &repo,
            "origin",
            &gh,
            &["v1.0.0".to_string()],
            &attributed,
            &Default::default(),
            &opts,
            &log,
        );

        let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        let tag_listed = |dir: &Path| {
            let out = anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(["tag", "--list", "v1.0.0"]).current_dir(dir);
                    cmd
                },
                "git",
            );
            !String::from_utf8_lossy(&out.stdout).trim().is_empty()
        };
        if force {
            assert!(
                lines.iter().any(|m| m
                    == "the GitHub release at v1.0.0 could not be shown absent; deleting the tag \
                        anyway, taking the release as checked by hand — --force"),
                "{lines:#?}"
            );
            assert!(!tag_listed(&repo), "--force deletes the local tag");
            assert!(!tag_listed(&bare), "--force deletes the remote tag");
        } else {
            assert!(
                lines.iter().any(|m| m
                    == "keeping tag v1.0.0 — its GitHub release could not be shown absent. Check \
                        the release by hand; once it is gone, run `anodizer tag rollback \
                        --force`."),
                "{lines:#?}"
            );
            assert!(tag_listed(&repo), "the local tag is kept");
            assert!(tag_listed(&bare), "the remote tag is kept");
        }
    }
}

/// A rollback of a release on a GitHub Enterprise Server runs gh against
/// the host `github_urls.api` names, under the token the release took:
/// the repository's `release.github.token` before any token in the
/// environment, rendered in the crate's scope at the tag, sent as
/// `GH_ENTERPRISE_TOKEN`, the variable gh reads for such a host. The probe of an unsummarized tag and the release delete
/// under `--force` both take it.
#[test]
#[serial(cwd)]
#[cfg(unix)]
fn a_rollback_of_an_enterprise_release_runs_gh_on_that_host_with_the_release_token() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(
        dir.join(".anodizer.yaml"),
        "github_urls:\n  api: https://ghe.example.com/api/v3/\n\
         crates:\n  - name: mycrate\n    path: .\n    tag_template: \"v{{ Version }}\"\n    \
         release:\n      github:\n        owner: o\n        name: r\n        token: \"cfg-token-{{ Version }}\"\n",
    )
    .unwrap();
    let _ = init_bump_repo(dir, 0);
    run_git(
        dir,
        &["remote", "add", "origin", "https://ghe.example.com/o/r.git"],
    );
    let stub_dir = tempfile::tempdir().unwrap();
    let calls = stub_dir.path().join("calls");
    let gh = write_gh_stub(
        stub_dir.path(),
        &format!(
            "printf '%s host=%s enterprise=%s token=%s\\n' \"$*\" \"$GH_HOST\" \
             \"$GH_ENTERPRISE_TOKEN\" \"$GH_TOKEN\" >> '{}'\n\
             case \"$*\" in *DELETE*) exit 0 ;; esac\n\
             echo '{{\"id\": 7, \"draft\": false}}'",
            calls.display()
        ),
    );
    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();

    let err = run_with_logger(opts_for(dir, None), &gh, quiet_log())
        .expect_err("a published release with no run summary refuses the rollback");
    assert!(
        format!("{err:#}").contains("v1.0.0"),
        "the refusal names the tag: {err:#}"
    );
    let probed = std::fs::read_to_string(&calls).unwrap_or_else(|e| panic!("{e}: {err:#}"));
    assert_eq!(
        probed.lines().collect::<Vec<_>>(),
        [
            "api /repos/o/r/releases/tags/v1.0.0 host=ghe.example.com enterprise=cfg-token-1.0.0 token="
        ],
        "the probe runs on the enterprise host under the release token"
    );

    std::fs::remove_file(&calls).unwrap();
    // The tags go to a local bare repository: origin's URL names the
    // enterprise host, and nothing may reach it.
    let remote = tempfile::tempdir().unwrap();
    run_git(remote.path(), &["init", "--bare", "-q"]);
    let remote_path = remote.path().display().to_string();
    run_git(dir, &["config", "remote.origin.pushurl", &remote_path]);
    run_git(dir, &["push", "-q", "origin", "v1.0.0"]);
    let mut forced = opts_for(dir, None);
    forced.force = true;
    forced.no_push = false;
    forced.mode = Mode::Reset;
    run_with_logger(forced, &gh, quiet_log()).expect("--force deletes the release and the tag");
    let deleted = std::fs::read_to_string(&calls).unwrap();
    assert_eq!(
        deleted.lines().collect::<Vec<_>>(),
        [
            "api /repos/o/r/releases/tags/v1.0.0 host=ghe.example.com enterprise=cfg-token-1.0.0 token=",
            "api -X DELETE /repos/o/r/releases/7 host=ghe.example.com enterprise=cfg-token-1.0.0 token=",
        ],
        "the release delete runs on the enterprise host under the release token"
    );
}
