//! Tests for the homebrew-core bump publisher: pure formula rewrite,
//! config derivation defaults, the fork+PR / direct-commit run paths driven
//! against an in-process scripted GitHub API, preflight, rollback decode,
//! and the single-crate / lockstep / per-crate config-mode axis.

use std::sync::{Arc, Mutex};

use anodizer_core::config::{
    CommitAuthorConfig, CrateConfig, HomebrewCoreConfig, PullRequestConfig, ReleaseConfig,
    RepositoryConfig, ScmRepoConfig, StringOrBool,
};
use anodizer_core::context::Context;
use anodizer_core::test_helpers::TestContextBuilder;
use anodizer_core::test_helpers::scripted_responder::{
    RequestLog, ScriptedRoute, spawn_scripted_responder,
};
use anodizer_core::{PreflightCheck, Publisher};
use base64::Engine as _;

use super::formula::{
    FormulaRewrite, flat_formula_path, formula_is_current, rewrite_formula, sharded_formula_path,
};
use super::publish::publish_to_homebrew_core;
use super::publisher::HomebrewCorePublisher;
use super::resolve::{
    TOKEN_ENV_VARS, bump_branch, resolve_commit_message, resolve_download_url,
    resolve_formula_name, resolve_pr_token, resolve_token, resolve_upstream,
};
use crate::util::TokenSource;

const OLD_URL: &str = "https://github.com/acme/my-tool/archive/refs/tags/v1.0.0.tar.gz";
const NEW_URL: &str = "https://github.com/acme/my-tool/archive/refs/tags/v1.2.3.tar.gz";

fn old_sha() -> String {
    "11".repeat(32)
}
fn new_sha() -> String {
    "22".repeat(32)
}

/// Archive-form formula with an explicit `version` stanza and a `bottle`
/// block whose keyed `sha256` lines must survive the rewrite untouched.
fn archive_formula() -> String {
    format!(
        r#"class MyTool < Formula
  desc "A tool"
  homepage "https://example.com"
  url "{OLD_URL}"
  sha256 "{old}"
  license "MIT"
  version "1.0.0"

  bottle do
    sha256 cellar: :any_skip_relocation, arm64_sonoma: "{bottle_a}"
    sha256 arm64_ventura: "{bottle_b}"
  end

  def install
    bin.install "my-tool"
  end
end
"#,
        old = old_sha(),
        bottle_a = "aa".repeat(32),
        bottle_b = "bb".repeat(32),
    )
}

/// Archive-form formula with NO explicit `version` stanza (Homebrew derives
/// the version from the url).
fn archive_formula_no_version() -> String {
    format!(
        r#"class MyTool < Formula
  desc "A tool"
  homepage "https://example.com"
  url "{OLD_URL}"
  sha256 "{old}"

  def install
    bin.install "my-tool"
  end
end
"#,
        old = old_sha(),
    )
}

/// Git-form formula: `url ..., tag:, revision:`. Carries a standalone
/// `sha256` too, proving it is left alone once the tag form is
/// detected (a git-based bump only moves `tag:`/`revision:`).
fn git_formula() -> String {
    format!(
        r#"class MyTool < Formula
  desc "A tool"
  homepage "https://example.com"
  url "https://github.com/acme/my-tool.git",
      tag: "v1.0.0",
      revision: "{old_rev}"
  sha256 "{old}"

  def install
    bin.install "my-tool"
  end
end
"#,
        old_rev = "0".repeat(40),
        old = old_sha(),
    )
}

fn rw(sha256: Option<String>, tag: Option<&str>, revision: Option<&str>) -> FormulaRewrite {
    FormulaRewrite {
        url: Some(NEW_URL.to_string()),
        sha256,
        version: "1.2.3".to_string(),
        tag: tag.map(str::to_string),
        revision: revision.map(str::to_string),
    }
}

#[test]
fn rewrite_archive_form_bumps_url_sha256_and_version() {
    let (out, summary) =
        rewrite_formula(&archive_formula(), &rw(Some(new_sha()), None, None)).expect("rewrite");
    assert!(out.contains(&format!("url \"{NEW_URL}\"")), "{out}");
    assert!(out.contains(&format!("sha256 \"{}\"", new_sha())), "{out}");
    assert!(out.contains("version \"1.2.3\""), "{out}");
    assert!(summary.url_rewritten);
    assert!(summary.sha256_rewritten);
    assert!(summary.version_rewritten);
    assert!(!summary.tag_rewritten);
}

#[test]
fn rewrite_archive_form_leaves_bottle_sha256_lines_untouched() {
    let (out, _) =
        rewrite_formula(&archive_formula(), &rw(Some(new_sha()), None, None)).expect("rewrite");
    // The bottle block's keyed digests carry a key before the digest and are
    // structurally different from the source `sha256 "..."` stanza.
    assert!(
        out.contains(&format!("arm64_sonoma: \"{}\"", "aa".repeat(32))),
        "bottle arm64_sonoma digest must survive: {out}"
    );
    assert!(
        out.contains(&format!("arm64_ventura: \"{}\"", "bb".repeat(32))),
        "bottle arm64_ventura digest must survive: {out}"
    );
    // Only ONE standalone source digest is rewritten.
    assert_eq!(out.matches(&new_sha()).count(), 1, "{out}");
}

#[test]
fn rewrite_git_form_bumps_tag_and_revision_and_leaves_url_and_sha256_alone() {
    let new_rev = "f".repeat(40);
    // url is None (the default git-form bump: no explicit download_url), sha256
    // is supplied but must be ignored — git formulae have no source sha, and
    // the `.git` clone url must survive untouched.
    let (out, summary) = rewrite_formula(
        &git_formula(),
        &FormulaRewrite {
            url: None,
            sha256: Some(new_sha()),
            version: "1.2.3".to_string(),
            tag: Some("v1.2.3".to_string()),
            revision: Some(new_rev.clone()),
        },
    )
    .expect("rewrite");
    assert!(out.contains("tag: \"v1.2.3\""), "tag rewritten: {out}");
    assert!(
        out.contains(&format!("revision: \"{new_rev}\"")),
        "revision rewritten: {out}"
    );
    assert!(summary.tag_rewritten);
    assert!(summary.revision_rewritten);
    assert!(!summary.url_rewritten, "git form leaves the .git url alone");
    assert!(!summary.sha256_rewritten, "git form must not touch sha256");
    // The `.git` clone url is preserved verbatim.
    assert!(
        out.contains("url \"https://github.com/acme/my-tool.git\""),
        "git clone url must be left alone: {out}"
    );
    // The original source sha256 stanza is preserved verbatim.
    assert!(
        out.contains(&format!("sha256 \"{}\"", old_sha())),
        "source sha256 must be left alone in git form: {out}"
    );
    assert!(!out.contains(&new_sha()), "{out}");
}

#[test]
fn rewrite_git_form_rewrites_url_only_when_explicitly_supplied() {
    // When the caller supplies a url (user set download_url), the git-form
    // rewrite DOES move the url stanza in addition to tag/revision.
    let new_rev = "f".repeat(40);
    let (out, summary) = rewrite_formula(
        &git_formula(),
        &FormulaRewrite {
            url: Some("https://github.com/acme/my-tool-moved.git".to_string()),
            sha256: None,
            version: "1.2.3".to_string(),
            tag: Some("v1.2.3".to_string()),
            revision: Some(new_rev.clone()),
        },
    )
    .expect("rewrite");
    assert!(summary.url_rewritten, "explicit url is rewritten: {out}");
    assert!(
        out.contains("url \"https://github.com/acme/my-tool-moved.git\""),
        "{out}"
    );
    assert!(out.contains("tag: \"v1.2.3\""), "{out}");
}

#[test]
fn detect_git_form_ignores_tag_outside_the_url_stanza() {
    use super::formula::detect_git_form;
    // Archive formula whose `desc`/`resource` region mentions "tag:" — the
    // substring scan this replaces would false-positive, wrongly skipping the
    // sha256 rewrite for an archive bump.
    let text = format!(
        r#"class MyTool < Formula
  desc "A tool with tag: support"
  url "{OLD_URL}"
  sha256 "{old}"

  resource "docs" do
    url "https://example.com/docs.git",
        tag: "v9"
  end
end
"#,
        old = old_sha(),
    );
    assert!(
        !detect_git_form(&text),
        "the main formula url is archive-form; a resource's tag: must not flip it"
    );
    assert!(detect_git_form(&git_formula()), "real git form detected");
    assert!(!detect_git_form(&archive_formula()), "archive form");
}

#[test]
fn detect_git_form_survives_inline_comment_on_url_line() {
    use super::formula::detect_git_form;
    // A trailing `#` comment after the url line's comma must not terminate the
    // stanza before the `tag:`/`revision:` continuation lines are reached — the
    // naive `ends_with(',')` check (before comment-stripping) misread this as
    // archive form and clobbered the `.git` url.
    let text = format!(
        r#"class MyTool < Formula
  desc "A tool"
  url "https://github.com/acme/my-tool.git", # upstream moved here
      tag: "v1.0.0",
      revision: "{rev}"
  def install
  end
end
"#,
        rev = "0".repeat(40),
    );
    assert!(
        detect_git_form(&text),
        "an inline comment after the url comma must not hide the git form"
    );
}

#[test]
fn rewrite_git_form_with_inline_comment_moves_tag_not_url() {
    // The regression this guards: a `#`-commented url line was misclassified as
    // archive form, so the `.git` url got overwritten and tag/revision were
    // never bumped. With comment-aware stanza detection the git-form path holds.
    let new_rev = "f".repeat(40);
    let text = format!(
        r#"class MyTool < Formula
  url "https://github.com/acme/my-tool.git", # note
      tag: "v1.0.0",
      revision: "{old_rev}"
  def install
  end
end
"#,
        old_rev = "0".repeat(40),
    );
    let (out, summary) = rewrite_formula(
        &text,
        &FormulaRewrite {
            url: None,
            sha256: None,
            version: "1.2.3".to_string(),
            tag: Some("v1.2.3".to_string()),
            revision: Some(new_rev.clone()),
        },
    )
    .expect("rewrite");
    assert!(summary.tag_rewritten, "tag must move: {out}");
    assert!(summary.revision_rewritten, "revision must move: {out}");
    assert!(!summary.url_rewritten, "the .git url must survive: {out}");
    assert!(
        out.contains("url \"https://github.com/acme/my-tool.git\", # note"),
        "url line + its comment preserved verbatim: {out}"
    );
    assert!(out.contains("tag: \"v1.2.3\""), "{out}");
    assert!(out.contains(&format!("revision: \"{new_rev}\"")), "{out}");
}

#[test]
fn rewrite_archive_form_without_version_stanza_is_ok() {
    let (out, summary) = rewrite_formula(
        &archive_formula_no_version(),
        &rw(Some(new_sha()), None, None),
    )
    .expect("rewrite");
    assert!(summary.url_rewritten);
    assert!(summary.sha256_rewritten);
    assert!(!summary.version_rewritten, "no version stanza to rewrite");
    assert!(!out.contains("version \""), "{out}");
}

#[test]
fn rewrite_errors_when_no_url_stanza() {
    let text = "class MyTool < Formula\n  sha256 \"abc\"\nend\n";
    let err = rewrite_formula(text, &rw(Some(new_sha()), None, None)).unwrap_err();
    assert!(err.to_string().contains("url"), "{err:#}");
}

#[test]
fn rewrite_errors_when_archive_form_missing_sha256_digest() {
    // Archive-form formula has a source `sha256` stanza but the caller
    // supplied no new digest, which is a hard error.
    let err = rewrite_formula(&archive_formula(), &rw(None, None, None)).unwrap_err();
    assert!(err.to_string().contains("sha256"), "{err:#}");
}

#[test]
fn rewrite_preserves_trailing_newline_presence() {
    let with_nl = archive_formula();
    assert!(with_nl.ends_with('\n'));
    let (out, _) = rewrite_formula(&with_nl, &rw(Some(new_sha()), None, None)).expect("rewrite");
    assert!(out.ends_with('\n'), "trailing newline preserved");

    let without_nl = with_nl.trim_end_matches('\n').to_string();
    let (out, _) = rewrite_formula(&without_nl, &rw(Some(new_sha()), None, None)).expect("rewrite");
    assert!(!out.ends_with('\n'), "absent trailing newline stays absent");
}

/// Archive-form formula carrying a standalone `revision 2` line between the
/// `version` stanza and the bottle block. Dropping that line must leave the
/// output byte-identical to the revision-less [`archive_formula`] rewrite.
fn archive_formula_with_revision() -> String {
    format!(
        r#"class MyTool < Formula
  desc "A tool"
  homepage "https://example.com"
  url "{OLD_URL}"
  sha256 "{old}"
  license "MIT"
  version "1.0.0"
  revision 2

  bottle do
    sha256 cellar: :any_skip_relocation, arm64_sonoma: "{bottle_a}"
    sha256 arm64_ventura: "{bottle_b}"
  end

  def install
    bin.install "my-tool"
  end
end
"#,
        old = old_sha(),
        bottle_a = "aa".repeat(32),
        bottle_b = "bb".repeat(32),
    )
}

/// Git-form formula carrying BOTH the keyed `revision:` field (the git SHA
/// inside the url stanza) and a standalone `revision 3` line. Only the
/// standalone line is dropped; the keyed field is bumped as usual.
fn git_formula_with_revision() -> String {
    format!(
        r#"class MyTool < Formula
  desc "A tool"
  homepage "https://example.com"
  url "https://github.com/acme/my-tool.git",
      tag: "v1.0.0",
      revision: "{old_rev}"
  revision 3

  def install
    bin.install "my-tool"
  end
end
"#,
        old_rev = "0".repeat(40),
    )
}

#[test]
fn rewrite_archive_form_drops_standalone_revision_line() {
    let (out, summary) = rewrite_formula(
        &archive_formula_with_revision(),
        &rw(Some(new_sha()), None, None),
    )
    .expect("rewrite");
    assert!(summary.revision_removed, "the revision line was dropped");
    assert!(
        !out.contains("revision 2"),
        "stale `revision 2` must be gone: {out}"
    );
    // Byte-stable: the ONLY change vs the revision-less fixture is the removed
    // line — everything else (url/sha256/version/bottle) is identical.
    let (base, _) =
        rewrite_formula(&archive_formula(), &rw(Some(new_sha()), None, None)).expect("base");
    assert_eq!(out, base, "output equals the revision-less rewrite");
}

#[test]
fn rewrite_git_form_drops_standalone_revision_but_keeps_keyed_revision() {
    let new_rev = "f".repeat(40);
    let (out, summary) = rewrite_formula(
        &git_formula_with_revision(),
        &FormulaRewrite {
            url: None,
            sha256: None,
            version: "1.2.3".to_string(),
            tag: Some("v1.2.3".to_string()),
            revision: Some(new_rev.clone()),
        },
    )
    .expect("rewrite");
    assert!(summary.revision_removed, "standalone revision dropped");
    assert!(summary.revision_rewritten, "keyed git revision bumped");
    assert!(
        !out.contains("revision 3"),
        "standalone `revision 3` must be gone: {out}"
    );
    assert!(
        out.contains(&format!("revision: \"{new_rev}\"")),
        "the keyed git revision field must still be bumped: {out}"
    );
    assert!(out.contains("tag: \"v1.2.3\""), "{out}");
}

#[test]
fn rewrite_drops_revision_and_swallows_double_blank() {
    // The revision line sits between two blank lines; removing it must not
    // leave a double blank behind.
    let text = format!(
        r#"class MyTool < Formula
  url "{OLD_URL}"
  sha256 "{old}"
  version "1.0.0"

  revision 5

  def install
  end
end
"#,
        old = old_sha(),
    );
    let (out, summary) = rewrite_formula(&text, &rw(Some(new_sha()), None, None)).expect("rewrite");
    assert!(summary.revision_removed);
    assert!(!out.contains("revision 5"), "{out}");
    assert!(
        !out.contains("\n\n\n"),
        "the double blank left by the removed revision was swallowed: {out:?}"
    );
}

#[test]
fn rewrite_revisionless_formula_is_unaffected() {
    // git-cliff shape / any formula without a standalone `revision N` line is
    // untouched by the revision-reset logic.
    let (out, summary) =
        rewrite_formula(&archive_formula(), &rw(Some(new_sha()), None, None)).expect("rewrite");
    assert!(
        !summary.revision_removed,
        "no revision line to drop → flag stays false"
    );
    assert!(out.contains(&format!("url \"{NEW_URL}\"")), "{out}");
    // The keyed git `revision:` field is NOT a standalone revision line, so a
    // plain git-form bump also never trips revision_removed.
    let (_, git_summary) = rewrite_formula(
        &git_formula(),
        &FormulaRewrite {
            url: None,
            sha256: None,
            version: "1.2.3".to_string(),
            tag: Some("v1.2.3".to_string()),
            revision: Some("f".repeat(40)),
        },
    )
    .expect("git rewrite");
    assert!(
        !git_summary.revision_removed,
        "the keyed git `revision:` field must not be mistaken for a standalone revision line"
    );
}

/// Archive-form formula with a `resource "docs" do url ...; sha256 ... end`
/// block. The resource's url/sha256 sit AFTER the top-level ones and must
/// survive the first-match rewrite untouched.
fn resource_formula() -> String {
    format!(
        r#"class MyTool < Formula
  desc "A tool"
  url "{OLD_URL}"
  sha256 "{old}"
  version "1.0.0"

  resource "docs" do
    url "https://example.com/docs-1.0.0.tar.gz"
    sha256 "{res}"
  end

  def install
    bin.install "my-tool"
  end
end
"#,
        old = old_sha(),
        res = "cc".repeat(32),
    )
}

#[test]
fn rewrite_leaves_resource_url_and_sha256_untouched() {
    let res_sha = "cc".repeat(32);
    let (out, summary) =
        rewrite_formula(&resource_formula(), &rw(Some(new_sha()), None, None)).expect("rewrite");
    // Top-level stanzas moved.
    assert!(out.contains(&format!("url \"{NEW_URL}\"")), "{out}");
    assert!(out.contains(&format!("sha256 \"{}\"", new_sha())), "{out}");
    assert!(summary.url_rewritten && summary.sha256_rewritten && summary.version_rewritten);
    // The resource's own url + sha256 are byte-identical.
    assert!(
        out.contains("url \"https://example.com/docs-1.0.0.tar.gz\""),
        "resource url must survive: {out}"
    );
    assert!(
        out.contains(&format!("sha256 \"{res_sha}\"")),
        "resource sha256 must survive: {out}"
    );
    // Exactly one source digest was rewritten (the top-level one).
    assert_eq!(out.matches(&new_sha()).count(), 1, "{out}");
}

#[test]
fn sharded_and_flat_paths() {
    assert_eq!(sharded_formula_path("my-tool"), "Formula/m/my-tool.rb");
    assert_eq!(flat_formula_path("my-tool"), "Formula/my-tool.rb");
    // Digit-named formula shards under its digit.
    assert_eq!(sharded_formula_path("7zip"), "Formula/7/7zip.rb");
    // Shard char is lowercased.
    assert_eq!(sharded_formula_path("Zsh"), "Formula/z/Zsh.rb");
}

#[test]
fn formula_is_current_matches_url_tag_or_version() {
    let archive = archive_formula();
    // url already at the new release.
    assert!(formula_is_current(&archive, OLD_URL, None, "9.9.9"));
    // version stanza carries the queried version.
    assert!(formula_is_current(
        &archive,
        "https://x/none",
        None,
        "1.0.0"
    ));
    // tag match (git form).
    assert!(formula_is_current(
        &git_formula(),
        "https://x/none",
        Some("v1.0.0"),
        "9.9.9"
    ));
    // Negative: nothing matches the new release.
    assert!(!formula_is_current(
        &archive,
        NEW_URL,
        Some("v1.2.3"),
        "1.2.3"
    ));
}

fn demo_crate(name: &str, path: &str) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: path.to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        ..Default::default()
    }
}

fn crate_with_github(name: &str, owner: &str, repo: &str) -> CrateConfig {
    CrateConfig {
        release: Some(ReleaseConfig {
            github: Some(ScmRepoConfig {
                owner: owner.to_string(),
                name: repo.to_string(),
                token: None,
            }),
            ..Default::default()
        }),
        ..demo_crate(name, ".")
    }
}

fn ctx_with(crates: Vec<CrateConfig>) -> anodizer_core::context::Context {
    TestContextBuilder::new()
        .project_name("demo-project")
        .tag("v1.2.3")
        .crates(crates)
        .build()
}

#[test]
fn resolve_formula_name_defaults_to_primary_crate_then_project() {
    // Explicit name (templated) wins.
    let ctx = ctx_with(vec![demo_crate("core", ".")]);
    let cfg = HomebrewCoreConfig {
        name: Some("{{ .ProjectName }}-cli".into()),
        ..Default::default()
    };
    assert_eq!(
        resolve_formula_name(&ctx, &cfg).unwrap(),
        "demo-project-cli"
    );

    // Primary crate name when name/ids unset.
    assert_eq!(
        resolve_formula_name(&ctx, &HomebrewCoreConfig::default()).unwrap(),
        "core"
    );

    // Project name when there are no crates at all.
    let bare = TestContextBuilder::new()
        .project_name("bare")
        .tag("v1.2.3")
        .build();
    assert_eq!(
        resolve_formula_name(&bare, &HomebrewCoreConfig::default()).unwrap(),
        "bare"
    );
}

#[test]
fn resolve_upstream_defaults_to_homebrew_core() {
    assert_eq!(
        resolve_upstream(&HomebrewCoreConfig::default()),
        ("Homebrew".to_string(), "homebrew-core".to_string())
    );
    let cfg = HomebrewCoreConfig {
        repository: Some(RepositoryConfig {
            owner: Some("myorg".into()),
            name: Some("homebrew-taps".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        resolve_upstream(&cfg),
        ("myorg".to_string(), "homebrew-taps".to_string())
    );
}

#[test]
fn resolve_download_url_defaults_to_github_source_tarball() {
    let ctx = ctx_with(vec![crate_with_github("core", "acme", "widget")]);
    assert_eq!(
        resolve_download_url(&ctx, ctx.template_vars(), &HomebrewCoreConfig::default()).unwrap(),
        "https://github.com/acme/widget/archive/refs/tags/v1.2.3.tar.gz"
    );
    // Explicit templated override wins.
    let cfg = HomebrewCoreConfig {
        download_url: Some("https://cdn.example.com/{{ .Version }}.tar.gz".into()),
        ..Default::default()
    };
    assert_eq!(
        resolve_download_url(&ctx, ctx.template_vars(), &cfg).unwrap(),
        "https://cdn.example.com/1.2.3.tar.gz"
    );
}

#[test]
fn resolve_commit_message_default_and_template() {
    let ctx = ctx_with(vec![demo_crate("core", ".")]);
    assert_eq!(
        resolve_commit_message(&ctx, &HomebrewCoreConfig::default(), "my-tool", "1.2.3").unwrap(),
        "my-tool 1.2.3"
    );
    let cfg = HomebrewCoreConfig {
        commit_msg_template: Some("bump {{ .Version }}".into()),
        ..Default::default()
    };
    assert_eq!(
        resolve_commit_message(&ctx, &cfg, "my-tool", "1.2.3").unwrap(),
        "bump 1.2.3"
    );
}

#[test]
fn bump_branch_names_formula_and_version() {
    assert_eq!(bump_branch("my-tool", "1.2.3"), "bump-my-tool-1.2.3");
}

#[test]
fn resolve_token_ladder() {
    // repository.token wins over the env ladder — no env var recorded.
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .env("HOMEBREW_CORE_GITHUB_TOKEN", "hc-tok")
        .build();
    let cfg = HomebrewCoreConfig {
        repository: Some(RepositoryConfig {
            token: Some("cfg-tok".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let got = resolve_token(&ctx, &cfg).unwrap().unwrap();
    assert_eq!(got.token, "cfg-tok");
    assert_eq!(got.source, TokenSource::RepositoryField);

    // HOMEBREW_CORE_GITHUB_TOKEN precedes COMMITTER_TOKEN + GITHUB ladder.
    let got = resolve_token(&ctx, &HomebrewCoreConfig::default())
        .unwrap()
        .unwrap();
    assert_eq!(got.token, "hc-tok");
    assert_eq!(
        got.source,
        TokenSource::EnvVar("HOMEBREW_CORE_GITHUB_TOKEN".into())
    );

    // COMMITTER_TOKEN (mislav/bump-homebrew-formula-action's name) is next, and
    // the ACTUAL var is recorded (whichever entry of TOKEN_ENV_VARS was read).
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .env("COMMITTER_TOKEN", "committer-tok")
        .build();
    let got = resolve_token(&ctx, &HomebrewCoreConfig::default())
        .unwrap()
        .unwrap();
    assert_eq!(got.token, "committer-tok");
    assert_eq!(
        got.source,
        TokenSource::EnvVar("COMMITTER_TOKEN".into()),
        "the real matched env var is recorded for rollback"
    );

    // Standard GitHub ladder is the final fallback.
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .env("GITHUB_TOKEN", "gh-tok")
        .build();
    let got = resolve_token(&ctx, &HomebrewCoreConfig::default())
        .unwrap()
        .unwrap();
    assert_eq!(got.token, "gh-tok");
    assert_eq!(got.source, TokenSource::EnvVar("GITHUB_TOKEN".into()));

    // Empty env values are filtered (a blank secret is not a token).
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .env("HOMEBREW_CORE_GITHUB_TOKEN", "")
        .env("GITHUB_TOKEN", "")
        .build();
    assert!(
        resolve_token(&ctx, &HomebrewCoreConfig::default())
            .unwrap()
            .is_none()
    );
}

/// homebrew-core reads the order every pull-request publisher shares: its
/// own variables before the run token, the run token on a GitHub run before
/// the GitHub variables, and a `pull_request.token` ahead of all of them for
/// the pull request. The run token records no variable.
#[test]
fn homebrew_core_reads_the_shared_token_order() {
    let run = TestContextBuilder::new()
        .sealed_env()
        .token(Some("run-tok".into()))
        .env("GITHUB_TOKEN", "gh-tok")
        .build();
    let got = resolve_token(&run, &HomebrewCoreConfig::default())
        .unwrap()
        .unwrap();
    assert_eq!(got.token, "run-tok", "the run token precedes GITHUB_TOKEN");
    assert_eq!(got.source, TokenSource::RunToken);

    let own = TestContextBuilder::new()
        .sealed_env()
        .token(Some("run-tok".into()))
        .env("COMMITTER_TOKEN", " committer-tok\n")
        .build();
    let got = resolve_token(&own, &HomebrewCoreConfig::default())
        .unwrap()
        .unwrap();
    assert_eq!(
        got.token, "committer-tok",
        "the publisher variable precedes the run token"
    );
    assert_eq!(got.source, TokenSource::EnvVar("COMMITTER_TOKEN".into()));

    let cfg = HomebrewCoreConfig {
        repository: Some(RepositoryConfig {
            token: Some("repo-tok".into()),
            pull_request: Some(anodizer_core::config::PullRequestConfig {
                token: Some("pr-tok".into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        resolve_pr_token(&own, &cfg)
            .unwrap()
            .map(|t| (t.token, t.source)),
        Some(("pr-tok".to_string(), TokenSource::PullRequestField))
    );
    assert_eq!(
        resolve_token(&own, &cfg).unwrap().unwrap().token,
        "repo-tok"
    );
    assert_eq!(
        resolve_pr_token(&run, &HomebrewCoreConfig::default())
            .unwrap()
            .map(|t| (t.token, t.source)),
        Some(("run-tok".to_string(), TokenSource::RunToken))
    );
}

/// Every source the bump token can come from, set at once.
#[derive(Clone)]
struct TokenSources {
    pull_request: bool,
    repository: bool,
    run_token: bool,
    vars: Vec<&'static str>,
}

impl TokenSources {
    fn all() -> Self {
        let mut vars: Vec<&'static str> = TOKEN_ENV_VARS.to_vec();
        vars.extend(anodizer_core::git::GITHUB_TOKEN_ENV_LADDER);
        Self {
            pull_request: true,
            repository: true,
            run_token: true,
            vars,
        }
    }

    fn build(&self, token_type: anodizer_core::scm::ScmTokenType) -> (Context, HomebrewCoreConfig) {
        let mut builder = TestContextBuilder::new().sealed_env();
        for var in &self.vars {
            builder = builder.env(*var, format!("{var}-value"));
        }
        if self.run_token {
            builder = builder.token(Some("run-value".into()));
        }
        let mut ctx = builder.build();
        ctx.token_type = token_type;
        let cfg = HomebrewCoreConfig {
            repository: Some(RepositoryConfig {
                token: self.repository.then(|| "repository-value".into()),
                pull_request: Some(anodizer_core::config::PullRequestConfig {
                    token: self.pull_request.then(|| "pull-request-value".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        (ctx, cfg)
    }

    fn remove(&mut self, source: &TokenSource) {
        match source {
            TokenSource::PullRequestField => self.pull_request = false,
            TokenSource::RepositoryField => self.repository = false,
            TokenSource::RunToken => self.run_token = false,
            TokenSource::EnvVar(name) => self.vars.retain(|v| v != name),
        }
    }
}

/// A token resolver of this publisher, `resolve_token` or `resolve_pr_token`.
type Resolver =
    fn(&Context, &HomebrewCoreConfig) -> anyhow::Result<Option<super::resolve::ResolvedToken>>;

/// A missing-token hint of this publisher.
type Hint = fn(&Context) -> String;

/// The sources `resolve` reads, in the order it reads them: resolve with
/// every source set, record the one that answered, take it away, repeat.
fn read_order(token_type: anodizer_core::scm::ScmTokenType, resolve: Resolver) -> Vec<TokenSource> {
    let mut sources = TokenSources::all();
    let mut order = Vec::new();
    loop {
        let (ctx, cfg) = sources.build(token_type);
        let Some(got) = resolve(&ctx, &cfg).expect("renders") else {
            return order;
        };
        sources.remove(&got.source);
        order.push(got.source);
    }
}

/// The missing-token hints list the sources the resolvers read, in the order
/// they read them, on a GitHub run and on a GitLab run, whose run token the
/// resolvers never read. On a GitHub run the run token's item says where the
/// CLI took it from and the GitHub variables are named only there.
#[test]
fn the_token_hints_list_the_sources_in_the_order_the_resolvers_read() {
    use anodizer_core::scm::ScmTokenType;
    for token_type in [ScmTokenType::GitHub, ScmTokenType::GitLab] {
        let cases: [(&str, Resolver, Hint); 2] = [
            ("bump", resolve_token, super::resolve::token_order_hint),
            (
                "pull request",
                resolve_pr_token,
                super::resolve::pr_token_order_hint,
            ),
        ];
        for (name, resolve, hint) in cases {
            let order = read_order(token_type, resolve);
            let (ctx, _) = TokenSources::all().build(token_type);
            crate::util::hint_probe::assert_hint_lists(
                name,
                token_type,
                &hint(&ctx),
                &order,
                "homebrew_cores[]",
            );
        }
    }
}

/// A run that has a GitHub run token requires no variable, since the bump
/// reads that token. A GitLab run's `--token` is a GitLab credential the
/// bump never reads, so its requirement still lists every variable.
#[test]
fn only_a_github_run_token_satisfies_the_token_requirement() {
    let mut run = TestContextBuilder::new()
        .sealed_env()
        .token(Some("run-tok".into()))
        .build();
    run.config.homebrew_cores = Some(vec![HomebrewCoreConfig::default()]);
    assert_eq!(
        HomebrewCorePublisher::new().requirements(&run),
        Vec::new(),
        "the run token satisfies the bump, so no variable is required"
    );

    run.token_type = anodizer_core::scm::ScmTokenType::GitLab;
    let want: Vec<String> = TOKEN_ENV_VARS
        .iter()
        .chain(anodizer_core::git::GITHUB_TOKEN_ENV_LADDER)
        .map(|v| v.to_string())
        .collect();
    match HomebrewCorePublisher::new().requirements(&run).as_slice() {
        [anodizer_core::EnvRequirement::EnvAnyOf { vars, .. }] => assert_eq!(
            vars, &want,
            "a GitLab --token is not read, so the variables are still required"
        ),
        other => panic!("a GitLab run requires the token variables, got {other:?}"),
    }
}

/// The rollback warning names the source the bump's token came from, each
/// source in its own words, and a snapshot that recorded none says so.
#[test]
fn the_rollback_warning_names_the_source_the_bump_used() {
    let ctx = TestContextBuilder::new().sealed_env().build();
    let cases = [
        (
            Some(TokenSource::PullRequestField),
            "the bump's token came from `repository.pull_request.token`",
        ),
        (
            Some(TokenSource::RepositoryField),
            "the bump's token came from `repository.token`",
        ),
        (
            Some(TokenSource::EnvVar("COMMITTER_TOKEN".into())),
            "the bump's token came from $COMMITTER_TOKEN",
        ),
        (
            Some(TokenSource::RunToken),
            "the bump's token came from the run's GitHub token",
        ),
        (None, "the bump recorded no token source"),
    ];
    for (source, want) in cases {
        let t = hbc_target(false, source.clone());
        let warning = super::publisher::rollback_no_token_warning(&ctx, &t);
        let (said, order) = warning
            .split_once("; the rollback read ")
            .unwrap_or_else(|| panic!("the warning states the order: {warning}"));
        assert!(said.ends_with(want), "{source:?}: {warning}");
        assert_eq!(
            order.strip_suffix(')'),
            Some(super::resolve::pr_token_order_hint(&ctx).as_str()),
            "{source:?}: {warning}"
        );
    }

    let legacy: anodizer_core::publish_evidence::HomebrewCoreTargetSnapshot = serde_json::from_str(
        r#"{"formula":"my-tool","version":"1.2.3","upstream_owner":"Homebrew",
                "upstream_repo":"homebrew-core","head_owner":"forkuser",
                "branch":"bump-my-tool-1.2.3","direct_commit":false,
                "token_env_var":"COMMITTER_TOKEN"}"#,
    )
    .expect("a report from a build that recorded the variable decodes");
    assert!(
        super::publisher::rollback_no_token_warning(&ctx, &legacy)
            .contains("the bump's token came from $COMMITTER_TOKEN;"),
        "an older report's variable is read as the source"
    );
}

fn leak_resp(status: &str, body: &str) -> &'static str {
    Box::leak(
        format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_boxed_str(),
    )
}

/// A `GET /contents` response carrying `content` base64-encoded (as the
/// GitHub contents API returns it) plus a stable blob sha.
fn contents_resp(content: &str) -> &'static str {
    let b64 = base64::engine::general_purpose::STANDARD.encode(content);
    let body = format!("{{\"sha\":\"blob123\",\"content\":\"{b64}\"}}");
    leak_resp("200 OK", &body)
}

fn repo_resp(default_branch: &str, can_push: bool) -> &'static str {
    let body = format!(
        "{{\"default_branch\":\"{default_branch}\",\"permissions\":{{\"push\":{can_push}}}}}"
    );
    leak_resp("200 OK", &body)
}

/// Build a context whose env source points the GitHub API base at the
/// scripted responder and carries a bump token.
fn run_ctx(
    addr: &std::net::SocketAddr,
    crates: Vec<CrateConfig>,
    cfg: HomebrewCoreConfig,
) -> anodizer_core::context::Context {
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(crates)
        .env("ANODIZER_GITHUB_API_BASE", format!("http://{addr}"))
        .env("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_test")
        .build();
    ctx.config.homebrew_cores = Some(vec![cfg]);
    ctx
}

/// A homebrew-core entry with the download URL + sha256 fixed so the run
/// path never touches the network for the digest.
fn pinned_cfg() -> HomebrewCoreConfig {
    HomebrewCoreConfig {
        name: Some("my-tool".into()),
        download_url: Some(NEW_URL.into()),
        sha256: Some(new_sha()),
        ..Default::default()
    }
}

/// `routes` plus the answer `Homebrew/homebrew-core` gives the preflight's
/// empty `POST …/pulls` when the token may open a pull request there.
fn with_pr_probe(mut routes: Vec<ScriptedRoute>) -> Vec<ScriptedRoute> {
    routes.push(ScriptedRoute {
        method: "POST",
        path_pattern: "/repos/Homebrew/homebrew-core/pulls",
        response: leak_resp("422 Unprocessable Entity", r#"{"status":"422"}"#),
        times: None,
    });
    routes
}

fn logged(log: &Arc<Mutex<Vec<RequestLog>>>) -> Vec<RequestLog> {
    log.lock().unwrap().clone()
}

fn find<'a>(reqs: &'a [RequestLog], method: &str, path: &str) -> Option<&'a RequestLog> {
    reqs.iter().find(|r| r.method == method && r.path == path)
}

/// The full fork+PR route set for a `Homebrew/homebrew-core` bump.
fn core_fork_pr_routes() -> Vec<ScriptedRoute> {
    vec![
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core",
            response: repo_resp("master", false),
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core/contents/Formula/m/my-tool.rb?ref=master",
            response: contents_resp(&archive_formula()),
            times: None,
        },
        ScriptedRoute {
            method: "POST",
            path_pattern: "/repos/Homebrew/homebrew-core/forks",
            response: leak_resp("202 Accepted", "{\"owner\":{\"login\":\"forkuser\"}}"),
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core/pulls?state=open&head=forkuser:bump-my-tool-1.2.3&per_page=100",
            response: leak_resp("200 OK", "[]"),
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core/git/ref/heads/master",
            response: leak_resp("200 OK", "{\"object\":{\"sha\":\"base123\"}}"),
            times: None,
        },
        ScriptedRoute {
            method: "POST",
            path_pattern: "/repos/forkuser/homebrew-core/git/refs",
            response: leak_resp("201 Created", "{}"),
            times: None,
        },
        ScriptedRoute {
            method: "PUT",
            path_pattern: "/repos/forkuser/homebrew-core/contents/Formula/m/my-tool.rb",
            response: leak_resp("200 OK", "{}"),
            times: None,
        },
        ScriptedRoute {
            method: "POST",
            path_pattern: "/repos/Homebrew/homebrew-core/pulls",
            response: leak_resp(
                "201 Created",
                "{\"number\":42,\"html_url\":\"https://github.com/Homebrew/homebrew-core/pull/42\"}",
            ),
            times: None,
        },
    ]
}

#[test]
fn run_fork_pr_happy_path_bumps_core_formula() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, log) = spawn_scripted_responder(core_fork_pr_routes());
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], pinned_cfg());
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    assert_eq!(targets.len(), 1);
    let t = &targets[0];
    assert_eq!(t.formula, "my-tool");
    assert_eq!(t.version, "1.2.3");
    assert_eq!(t.head_owner, "forkuser");
    assert_eq!(t.branch, "bump-my-tool-1.2.3");
    assert!(!t.direct_commit);
    assert_eq!(
        t.pr_url.as_deref(),
        Some("https://github.com/Homebrew/homebrew-core/pull/42")
    );

    let reqs = logged(&log);
    // The created branch references the base sha.
    let refs = find(&reqs, "POST", "/repos/forkuser/homebrew-core/git/refs").expect("refs POST");
    assert!(
        refs.body.contains("refs/heads/bump-my-tool-1.2.3"),
        "{}",
        refs.body
    );
    assert!(refs.body.contains("base123"), "{}", refs.body);

    // The committed formula carries the rewritten url + sha256.
    let put = find(
        &reqs,
        "PUT",
        "/repos/forkuser/homebrew-core/contents/Formula/m/my-tool.rb",
    )
    .expect("PUT contents");
    let v: serde_json::Value = serde_json::from_str(&put.body).expect("put json");
    let committed = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(v["content"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert!(
        committed.contains(&format!("url \"{NEW_URL}\"")),
        "{committed}"
    );
    assert!(
        committed.contains(&format!("sha256 \"{}\"", new_sha())),
        "{committed}"
    );

    // The PR is opened against the upstream base with the fork head.
    let pr = find(&reqs, "POST", "/repos/Homebrew/homebrew-core/pulls").expect("PR POST");
    assert!(pr.body.contains("\"base\":\"master\""), "{}", pr.body);
    assert!(
        pr.body.contains("\"head\":\"forkuser:bump-my-tool-1.2.3\""),
        "{}",
        pr.body
    );
    assert!(
        pr.body.contains("\"title\":\"my-tool 1.2.3\""),
        "{}",
        pr.body
    );
    assert!(
        pr.body.contains("Bump"),
        "PR body names the bump: {}",
        pr.body
    );
}

#[test]
fn run_git_form_bumps_tag_and_revision_not_url_and_does_not_fail() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // End-to-end git-form bump: the committed formula moves tag:/revision:
    // and leaves the `.git` url untouched — the regression of a tarball url
    // clobbering the git url must not recur, and the bump must not hard-fail.
    let mut routes = core_fork_pr_routes();
    // Serve a git-form formula.
    routes[1].response = contents_resp(&git_formula());
    let (addr, log) = spawn_scripted_responder(routes);

    // No download_url / sha256 configured: the git form must neither rewrite
    // the url nor download anything to hash. crate_with_github supplies coords
    // so the (unused) default download_url still resolves.
    let cfg = HomebrewCoreConfig {
        name: Some("my-tool".into()),
        ..Default::default()
    };
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .commit(&"f".repeat(40))
        .crates(vec![crate_with_github("my-tool", "acme", "my-tool")])
        .env("ANODIZER_GITHUB_API_BASE", format!("http://{addr}"))
        .env("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_test")
        .build();
    ctx.config.homebrew_cores = Some(vec![cfg]);

    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("git-form publish");
    assert_eq!(targets.len(), 1, "git-form bump opened a PR");

    let reqs = logged(&log);
    let put = find(
        &reqs,
        "PUT",
        "/repos/forkuser/homebrew-core/contents/Formula/m/my-tool.rb",
    )
    .expect("PUT contents");
    let v: serde_json::Value = serde_json::from_str(&put.body).expect("put json");
    let committed = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(v["content"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert!(
        committed.contains("tag: \"v1.2.3\""),
        "tag bumped: {committed}"
    );
    assert!(
        committed.contains(&format!("revision: \"{}\"", "f".repeat(40))),
        "revision bumped: {committed}"
    );
    // The `.git` clone url survives; the default tarball url was never written.
    assert!(
        committed.contains("url \"https://github.com/acme/my-tool.git\""),
        "git url must be left alone: {committed}"
    );
    assert!(
        !committed.contains("archive/refs/tags"),
        "no tarball url clobbered the git url: {committed}"
    );
}

#[test]
fn run_locates_flat_path_when_sharded_absent_and_can_push_uses_same_repo_branch() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // Personal formula repo the token can push to: no fork, a same-repo bump
    // branch, and the formula lives at the flat `Formula/<name>.rb` layout.
    let routes = vec![
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/myorg/tap",
            response: repo_resp("main", true),
            times: None,
        },
        // Sharded path is unregistered → 404 → the probe falls to flat.
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/myorg/tap/contents/Formula/my-tool.rb?ref=main",
            response: contents_resp(&archive_formula()),
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/myorg/tap/pulls?state=open&head=myorg:bump-my-tool-1.2.3&per_page=100",
            response: leak_resp("200 OK", "[]"),
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/myorg/tap/git/ref/heads/main",
            response: leak_resp("200 OK", "{\"object\":{\"sha\":\"b\"}}"),
            times: None,
        },
        ScriptedRoute {
            method: "POST",
            path_pattern: "/repos/myorg/tap/git/refs",
            response: leak_resp("201 Created", "{}"),
            times: None,
        },
        ScriptedRoute {
            method: "PUT",
            path_pattern: "/repos/myorg/tap/contents/Formula/my-tool.rb",
            response: leak_resp("200 OK", "{}"),
            times: None,
        },
        ScriptedRoute {
            method: "POST",
            path_pattern: "/repos/myorg/tap/pulls",
            response: leak_resp("201 Created", "{\"number\":7,\"html_url\":\"https://x/7\"}"),
            times: None,
        },
    ];
    let (addr, log) = spawn_scripted_responder(routes);
    let mut cfg = pinned_cfg();
    cfg.repository = Some(RepositoryConfig {
        owner: Some("myorg".into()),
        name: Some("tap".into()),
        ..Default::default()
    });
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], cfg);
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].head_owner, "myorg", "same-repo branch, no fork");
    let reqs = logged(&log);
    // The flat path was committed to; the same-repo PR head has no owner prefix.
    assert!(find(&reqs, "PUT", "/repos/myorg/tap/contents/Formula/my-tool.rb").is_some());
    let pr = find(&reqs, "POST", "/repos/myorg/tap/pulls").expect("PR");
    assert!(
        pr.body.contains("\"head\":\"bump-my-tool-1.2.3\""),
        "{}",
        pr.body
    );
}

#[test]
fn run_direct_commit_to_personal_repo_when_can_push() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let routes = vec![
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/myorg/tap",
            response: repo_resp("main", true),
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/myorg/tap/contents/Formula/m/my-tool.rb?ref=main",
            response: contents_resp(&archive_formula()),
            times: None,
        },
        ScriptedRoute {
            method: "PUT",
            path_pattern: "/repos/myorg/tap/contents/Formula/m/my-tool.rb",
            response: leak_resp("200 OK", r#"{"content":{"sha":"bump222"}}"#),
            times: None,
        },
    ];
    let (addr, log) = spawn_scripted_responder(routes);
    let mut cfg = pinned_cfg();
    cfg.repository = Some(RepositoryConfig {
        owner: Some("myorg".into()),
        name: Some("tap".into()),
        ..Default::default()
    });
    cfg.direct_commit = Some(StringOrBool::Bool(true));
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], cfg);
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    assert_eq!(targets.len(), 1);
    assert!(targets[0].direct_commit, "direct commit recorded");
    assert!(targets[0].pr_url.is_none(), "no PR opened on direct commit");
    assert_eq!(
        targets[0].direct_commit_file,
        Some(anodizer_core::publish_evidence::DirectCommitFile {
            path: "Formula/m/my-tool.rb".into(),
            branch: "main".into(),
            previous_sha: "blob123".into(),
            bumped_sha: "bump222".into(),
        }),
        "the rewritten file is recorded so a rollback can write it back"
    );
    let reqs = logged(&log);
    assert_eq!(reqs.len(), 3, "repo + locate + commit only; no PR");
    let put = find(
        &reqs,
        "PUT",
        "/repos/myorg/tap/contents/Formula/m/my-tool.rb",
    )
    .expect("PUT");
    assert!(
        put.body.contains("\"branch\":\"main\""),
        "commit to base branch: {}",
        put.body
    );
}

#[test]
fn run_direct_commit_against_core_is_forced_to_fork_pr() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // `direct_commit: true` is ignored for Homebrew/homebrew-core: it never
    // accepts direct pushes, so the bump still forks + PRs.
    let (addr, log) = spawn_scripted_responder(core_fork_pr_routes());
    let mut cfg = pinned_cfg();
    cfg.direct_commit = Some(StringOrBool::Bool(true));
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], cfg);
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    assert_eq!(targets.len(), 1);
    assert!(!targets[0].direct_commit, "core is never a direct commit");
    assert!(targets[0].pr_url.is_some(), "core bump opens a PR");
    let reqs = logged(&log);
    assert!(find(&reqs, "POST", "/repos/Homebrew/homebrew-core/pulls").is_some());
}

#[test]
fn run_skips_when_open_pr_already_exists() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let mut routes = core_fork_pr_routes();
    // The find-open-PR probe returns a live PR from an earlier run.
    routes[3].response = leak_resp("200 OK", "[{\"number\":7}]");
    let (addr, log) = spawn_scripted_responder(routes);
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], pinned_cfg());
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    assert!(targets.is_empty(), "an open PR is an idempotent skip");
    let reqs = logged(&log);
    assert!(
        find(&reqs, "POST", "/repos/forkuser/homebrew-core/git/refs").is_none(),
        "no branch is created when a PR already exists"
    );
}

#[test]
fn run_records_snapshot_when_create_pr_returns_already_exists() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // A concurrent run opened the PR between the idempotency probe (empty) and
    // this create → 422 already-exists. The target MUST still be recorded so
    // rollback can find+close the PR by head+branch.
    let mut routes = core_fork_pr_routes();
    // Idempotency probe stays empty; the create returns 422 already-exists.
    routes[7].response = leak_resp(
        "422 Unprocessable Entity",
        "{\"message\":\"A pull request already exists for forkuser:bump-my-tool-1.2.3.\"}",
    );
    let (addr, _log) = spawn_scripted_responder(routes);
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], pinned_cfg());
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    assert_eq!(
        targets.len(),
        1,
        "already-exists still yields rollback evidence"
    );
    let t = &targets[0];
    assert_eq!(t.head_owner, "forkuser");
    assert_eq!(t.branch, "bump-my-tool-1.2.3");
    assert!(!t.direct_commit);
    assert!(t.pr_url.is_none(), "no PR url from the 422 outcome");
    assert_eq!(
        t.token_source,
        Some(TokenSource::EnvVar(TOKEN_ENV_VARS[0].into()))
    );
}

#[test]
fn run_skips_repo_get_when_base_branch_explicit_on_core_path() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // With an explicit base branch, a Homebrew/homebrew-core bump never
    // needs GET /repos (default_branch derived, can_push never consulted on the
    // fork path). Routes omit it entirely — a lazy fetch means it is not called.
    let routes: Vec<ScriptedRoute> = core_fork_pr_routes().into_iter().skip(1).collect();
    let (addr, log) = spawn_scripted_responder(routes);
    let mut cfg = pinned_cfg();
    cfg.repository = Some(RepositoryConfig {
        owner: Some("Homebrew".into()),
        name: Some("homebrew-core".into()),
        branch: Some("master".into()),
        ..Default::default()
    });
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], cfg);
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    assert_eq!(targets.len(), 1);
    let reqs = logged(&log);
    assert!(
        find(&reqs, "GET", "/repos/Homebrew/homebrew-core").is_none(),
        "GET /repos must be skipped on the explicit-branch core path: {reqs:?}"
    );
}

#[test]
fn run_skips_when_formula_already_current() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // The formula's url already points at the new release.
    let current = archive_formula().replace(OLD_URL, NEW_URL);
    let routes = vec![
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core",
            response: repo_resp("master", false),
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core/contents/Formula/m/my-tool.rb?ref=master",
            response: contents_resp(&current),
            times: None,
        },
    ];
    let (addr, log) = spawn_scripted_responder(routes);
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], pinned_cfg());
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    assert!(targets.is_empty(), "already-current is an idempotent skip");
    assert_eq!(
        logged(&log).len(),
        2,
        "repo + locate only; no fork/branch/PR"
    );
}

#[test]
fn run_hard_errors_when_formula_not_found() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // Both sharded and flat probes 404 (unregistered).
    let routes = vec![ScriptedRoute {
        method: "GET",
        path_pattern: "/repos/Homebrew/homebrew-core",
        response: repo_resp("master", false),
        times: None,
    }];
    let (addr, _log) = spawn_scripted_responder(routes);
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], pinned_cfg());
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    let err = publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).unwrap_err();
    assert!(err.to_string().contains("not found"), "{err:#}");
    assert!(targets.is_empty());
}

#[test]
fn run_dry_run_opens_no_pr() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, log) = spawn_scripted_responder(core_fork_pr_routes());
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate("my-tool", ".")])
        .dry_run(true)
        .env("ANODIZER_GITHUB_API_BASE", format!("http://{addr}"))
        .env("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_test")
        .build();
    ctx.config.homebrew_cores = Some(vec![pinned_cfg()]);
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("dry-run");
    assert!(targets.is_empty());
    assert_eq!(logged(&log).len(), 0, "dry-run makes no requests");
}

#[test]
fn run_hard_errors_when_token_missing() {
    // Env carries the API base but no token var → the run bails before any call.
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate("my-tool", ".")])
        .env("ANODIZER_GITHUB_API_BASE", "http://127.0.0.1:1")
        .build();
    ctx.config.homebrew_cores = Some(vec![pinned_cfg()]);
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    let err = publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).unwrap_err();
    assert!(err.to_string().contains("token is required"), "{err:#}");
}

#[test]
fn run_builds_evidence_with_pr_ref_and_snapshot() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _log) = spawn_scripted_responder(core_fork_pr_routes());
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], pinned_cfg());
    let evidence = HomebrewCorePublisher::new().run(&mut ctx).expect("run");
    assert_eq!(evidence.publisher, "homebrew-core");
    assert_eq!(
        evidence.primary_ref.as_deref(),
        Some("https://github.com/Homebrew/homebrew-core/pull/42")
    );
    match &evidence.extra {
        anodizer_core::PublishEvidenceExtra::HomebrewCore(e) => {
            assert_eq!(e.homebrew_core_targets.len(), 1);
            let t = &e.homebrew_core_targets[0];
            assert_eq!(t.head_owner, "forkuser");
            assert_eq!(t.branch, "bump-my-tool-1.2.3");
            assert_eq!(
                t.token_source,
                Some(TokenSource::EnvVar(TOKEN_ENV_VARS[0].into()))
            );
        }
        other => panic!("expected HomebrewCore evidence, got {other:?}"),
    }
}

#[test]
fn rollback_decodes_evidence_and_closes_the_pr() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let routes = vec![
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core/pulls?state=open&head=forkuser:bump-my-tool-1.2.3&per_page=100",
            response: leak_resp("200 OK", "[{\"number\":42}]"),
            times: None,
        },
        ScriptedRoute {
            method: "PATCH",
            path_pattern: "/repos/Homebrew/homebrew-core/pulls/42",
            response: leak_resp("200 OK", "{}"),
            times: None,
        },
    ];
    let (addr, log) = spawn_scripted_responder(routes);
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate("my-tool", ".")])
        .env("ANODIZER_GITHUB_API_BASE", format!("http://{addr}"))
        .env("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_test")
        .build();

    let mut evidence = anodizer_core::PublishEvidence::new("homebrew-core");
    evidence.extra = anodizer_core::PublishEvidenceExtra::HomebrewCore(
        anodizer_core::publish_evidence::HomebrewCoreExtra {
            homebrew_core_targets: vec![
                anodizer_core::publish_evidence::HomebrewCoreTargetSnapshot {
                    formula: "my-tool".into(),
                    version: "1.2.3".into(),
                    upstream_owner: "Homebrew".into(),
                    upstream_repo: "homebrew-core".into(),
                    head_owner: "forkuser".into(),
                    branch: "bump-my-tool-1.2.3".into(),
                    direct_commit: false,
                    pr_url: Some("https://github.com/Homebrew/homebrew-core/pull/42".into()),
                    token_source: Some(TokenSource::EnvVar(TOKEN_ENV_VARS[0].into())),
                    direct_commit_file: None,
                },
            ],
        },
    );

    HomebrewCorePublisher::new()
        .rollback(&mut ctx, &evidence)
        .expect("rollback");
    let reqs = logged(&log);
    assert!(
        find(&reqs, "PATCH", "/repos/Homebrew/homebrew-core/pulls/42").is_some(),
        "rollback must close the opened PR: {reqs:?}"
    );
}

// rollback: per-branch coverage (empty / direct-commit / token-less /
// query-fail / no-open-PR / already-closed / failed-close) driven end-to-end
// over the loopback GitHub API through the Context env source (no process-env
// mutation — `find_open_pr_numbers_for_head_with_env` /
// `close_pr_via_api_with_env` resolve `ANODIZER_GITHUB_API_BASE` off `env`).

/// One recorded bump target. `direct_commit` marks the no-PR path; a
/// non-direct target carries the fork head/branch the close flow queries.
fn hbc_target(
    direct_commit: bool,
    token_source: Option<TokenSource>,
) -> anodizer_core::publish_evidence::HomebrewCoreTargetSnapshot {
    anodizer_core::publish_evidence::HomebrewCoreTargetSnapshot {
        formula: "my-tool".into(),
        version: "1.2.3".into(),
        upstream_owner: "Homebrew".into(),
        upstream_repo: "homebrew-core".into(),
        head_owner: "forkuser".into(),
        branch: "bump-my-tool-1.2.3".into(),
        direct_commit,
        pr_url: (!direct_commit)
            .then(|| "https://github.com/Homebrew/homebrew-core/pull/42".to_string()),
        token_source,
        direct_commit_file: None,
    }
}

fn hbc_evidence(
    targets: Vec<anodizer_core::publish_evidence::HomebrewCoreTargetSnapshot>,
) -> anodizer_core::PublishEvidence {
    let mut evidence = anodizer_core::PublishEvidence::new("homebrew-core");
    evidence.extra = anodizer_core::PublishEvidenceExtra::HomebrewCore(
        anodizer_core::publish_evidence::HomebrewCoreExtra {
            homebrew_core_targets: targets,
        },
    );
    evidence
}

/// What a homebrew-core rollback must end in.
enum Expect {
    /// Every target undone or already undone.
    Converged,
    /// The named target left in place as a failure.
    Left(&'static str),
    /// The named target left in place by design.
    ByDesign(&'static str),
    /// The named target answered absent without proof the token could see it.
    Unproven(&'static str),
}

/// Drive `rollback` against `routes` with a log capture attached. `token` is
/// the `(var, value)` pair injected into the Context env source, or `None` to
/// leave every token source unset (the unresolvable-token path). `expect`
/// is how the rollback must end.
fn run_hbc_rollback(
    routes: Vec<ScriptedRoute>,
    targets: Vec<anodizer_core::publish_evidence::HomebrewCoreTargetSnapshot>,
    token: Option<(&str, &str)>,
    expect: Expect,
) -> (anodizer_core::log::LogCapture, Vec<RequestLog>) {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, req_log) = spawn_scripted_responder(routes);
    let mut builder = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate("my-tool", ".")])
        .env("ANODIZER_GITHUB_API_BASE", format!("http://{addr}"));
    if let Some((k, v)) = token {
        builder = builder.env(k, v);
    }
    let mut ctx = builder.build();
    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());
    let result = HomebrewCorePublisher::new().rollback(&mut ctx, &hbc_evidence(targets));
    match expect {
        Expect::Converged => result.expect("nothing is left in place, so the rollback succeeds"),
        Expect::Left(label) => {
            let err = format!(
                "{:#}",
                result.expect_err("a target left in place fails the row")
            );
            assert!(
                err.starts_with(&format!(
                    "homebrew-core rollback left 1 target in place: {label}; "
                )),
                "{err}"
            );
        }
        Expect::ByDesign(label) => {
            let err = result.expect_err("a target left by design is reported as such");
            let by_design = err
                .downcast_ref::<anodizer_core::LeftInPlaceByDesign>()
                .unwrap_or_else(|| panic!("left in place by design: {err:#}"));
            assert_eq!(by_design.targets, [label]);
        }
        Expect::Unproven(label) => {
            let err = result.expect_err("a target not shown absent fails the row");
            let unproven = err
                .downcast_ref::<anodizer_core::AbsenceUnproven>()
                .unwrap_or_else(|| panic!("absence unproven: {err:#}"));
            assert_eq!(unproven.targets, [label]);
        }
    }
    (capture, logged(&req_log))
}

/// Empty evidence ⇒ the no-targets warning fires and no HTTP call is issued.
#[test]
fn rollback_warns_when_no_bump_prs_recorded() {
    let (cap, reqs) = run_hbc_rollback(
        vec![],
        vec![],
        Some(("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_x")),
        Expect::Converged,
    );
    assert!(
        cap.warn_messages()
            .iter()
            .any(|m| m.contains("homebrew-core") && m.contains("bump PRs")),
        "empty evidence must warn about no recorded bump PRs: {:?}",
        cap.warn_messages()
    );
    assert!(
        reqs.is_empty(),
        "no HTTP call may be made with no targets: {reqs:?}"
    );
}

/// A `direct_commit` bump recorded without its file (a record written before
/// the file was kept) is left in place by design, naming the manual revert;
/// no request is made.
#[test]
fn rollback_of_a_direct_commit_recorded_without_its_file_is_left_by_design() {
    let (cap, reqs) = run_hbc_rollback(
        vec![],
        vec![hbc_target(
            true,
            Some(TokenSource::EnvVar("HOMEBREW_CORE_GITHUB_TOKEN".into())),
        )],
        Some(("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_x")),
        Expect::ByDesign("my-tool"),
    );
    assert!(
        cap.warn_messages()
            .iter()
            .any(|m| m.contains("direct commit") && m.contains("revert the commit manually")),
        "a direct-commit target must warn to revert manually: {:?}",
        cap.warn_messages()
    );
    assert!(reqs.is_empty(), "{reqs:?}");
}

/// A direct-commit target that recorded the file it rewrote.
fn direct_target() -> anodizer_core::publish_evidence::HomebrewCoreTargetSnapshot {
    let mut t = hbc_target(
        true,
        Some(TokenSource::EnvVar("HOMEBREW_CORE_GITHUB_TOKEN".into())),
    );
    t.upstream_owner = "myorg".into();
    t.upstream_repo = "tap".into();
    t.direct_commit_file = Some(anodizer_core::publish_evidence::DirectCommitFile {
        path: "Formula/m/my-tool.rb".into(),
        branch: "main".into(),
        previous_sha: "prev111".into(),
        bumped_sha: "bump222".into(),
    });
    t
}

/// The formula file on the base branch, at blob `sha`.
fn file_at(sha: &str) -> ScriptedRoute {
    let b64 = base64::engine::general_purpose::STANDARD.encode("class MyTool < Formula\nend\n");
    ScriptedRoute {
        method: "GET",
        path_pattern: "/repos/myorg/tap/contents/Formula/m/my-tool.rb?ref=main",
        response: leak_resp(
            "200 OK",
            &format!("{{\"sha\":\"{sha}\",\"content\":\"{b64}\"}}"),
        ),
        times: None,
    }
}

/// While the file is still the blob the bump wrote, the rollback reads the
/// earlier blob and commits it back over the bumped one.
#[test]
fn rollback_writes_back_the_formula_a_direct_commit_replaced() {
    let previous = "class MyTool < Formula\n  version \"1.2.2\"\nend\n";
    let b64 = base64::engine::general_purpose::STANDARD.encode(previous);
    let (cap, reqs) = run_hbc_rollback(
        vec![
            file_at("bump222"),
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/myorg/tap/git/blobs/prev111",
                response: leak_resp("200 OK", &format!("{{\"content\":\"{b64}\"}}")),
                times: None,
            },
            ScriptedRoute {
                method: "PUT",
                path_pattern: "/repos/myorg/tap/contents/Formula/m/my-tool.rb",
                response: leak_resp("200 OK", "{\"content\":{\"sha\":\"prev111\"}}"),
                times: None,
            },
        ],
        vec![direct_target()],
        Some(("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_x")),
        Expect::Converged,
    );
    let put = find(
        &reqs,
        "PUT",
        "/repos/myorg/tap/contents/Formula/m/my-tool.rb",
    )
    .expect("the earlier formula is committed back");
    let body: serde_json::Value = serde_json::from_str(&put.body).expect("json");
    assert_eq!(body["sha"], "bump222", "{body}");
    assert_eq!(body["branch"], "main", "{body}");
    assert_eq!(body["content"], b64, "{body}");
    assert_eq!(put.header("authorization"), Some("Bearer ghp_x"));
    assert!(
        cap.all_messages().iter().any(|(_, m)| m
            == "reverted the direct commit bumping 'my-tool' to 1.2.3 (myorg/tap@main:Formula/m/my-tool.rb)"),
        "{:?}",
        cap.all_messages()
    );
}

fn contents_route(status: &'static str) -> ScriptedRoute {
    ScriptedRoute {
        method: "GET",
        path_pattern: "/repos/myorg/tap/contents/Formula/m/my-tool.rb?ref=main",
        response: leak_resp(status, "{}"),
        times: None,
    }
}

fn repo_route(status: &'static str) -> ScriptedRoute {
    ScriptedRoute {
        method: "GET",
        path_pattern: "/repos/myorg/tap",
        response: leak_resp(
            status,
            r#"{"default_branch":"main","permissions":{"push":true}}"#,
        ),
        times: None,
    }
}

/// A file already back at its earlier blob, or gone while the same token
/// reads the repository, is already undone: a retried rollback converges and
/// commits nothing.
#[test]
fn rollback_of_an_already_reverted_direct_commit_converges() {
    for routes in [
        vec![file_at("prev111")],
        vec![contents_route("404 Not Found"), repo_route("200 OK")],
    ] {
        let (cap, reqs) = run_hbc_rollback(
            routes,
            vec![direct_target()],
            Some(("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_x")),
            Expect::Converged,
        );
        assert!(!reqs.iter().any(|r| r.method == "PUT"), "{reqs:?}");
        assert!(
            cap.all_messages()
                .iter()
                .any(|(_, m)| m.contains("is already undone")),
            "{:?}",
            cap.all_messages()
        );
    }
}

/// A 404 on the formula is read as undone only when the same token reads the
/// repository; a 404, 401 or 403 on the repository read is absence unproven,
/// and a 401 or 403 on the formula read is a failure without any repository
/// read.
#[test]
fn a_direct_commit_404_the_token_cannot_back_with_a_repository_read_is_absence_unproven() {
    for (contents, repo, reads_repo) in [
        ("404 Not Found", Some("404 Not Found"), true),
        ("404 Not Found", Some("401 Unauthorized"), true),
        ("404 Not Found", Some("403 Forbidden"), true),
        ("401 Unauthorized", None, false),
        ("403 Forbidden", None, false),
    ] {
        let mut routes = vec![contents_route(contents)];
        routes.extend(repo.map(repo_route));
        let (cap, reqs) = run_hbc_rollback(
            routes,
            vec![direct_target()],
            Some(("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_x")),
            if reads_repo {
                Expect::Unproven("my-tool")
            } else {
                Expect::Left("my-tool")
            },
        );
        let case = format!("contents {contents}, repository {repo:?}");
        assert!(!reqs.iter().any(|r| r.method == "PUT"), "{case}: {reqs:?}");
        assert_eq!(
            reqs.iter().any(|r| r.path == "/repos/myorg/tap"),
            reads_repo,
            "{case}: {reqs:?}"
        );
        if reads_repo {
            assert!(
                cap.warn_messages().iter().any(|m| m.contains(
                    "answered HTTP 404; cannot tell an absent target from one this credential \
                     cannot see: reading myorg/tap failed"
                )),
                "{case}: {:?}",
                cap.warn_messages()
            );
        }
    }
}

/// A formula changed after the bump is left in place by design: writing the
/// earlier formula over it would drop that change.
#[test]
fn rollback_leaves_a_formula_changed_after_a_direct_commit_by_design() {
    let (cap, reqs) = run_hbc_rollback(
        vec![file_at("later333")],
        vec![direct_target()],
        Some(("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_x")),
        Expect::ByDesign("my-tool"),
    );
    assert!(!reqs.iter().any(|r| r.method == "PUT"), "{reqs:?}");
    assert!(
        cap.warn_messages()
            .iter()
            .any(|m| m.contains("changed after the bump")),
        "{:?}",
        cap.warn_messages()
    );
}

/// A refused write-back leaves the formula in place as a failure, which a
/// retry undoes.
#[test]
fn rollback_reports_a_refused_direct_commit_revert_as_left_in_place() {
    run_hbc_rollback(
        vec![
            file_at("bump222"),
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/myorg/tap/git/blobs/prev111",
                response: leak_resp("500 Internal Server Error", "boom"),
                times: None,
            },
        ],
        vec![direct_target()],
        Some(("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_x")),
        Expect::Left("my-tool"),
    );
}

/// No resolvable token ⇒ the skip warn naming the env vars; no HTTP call.
#[test]
fn rollback_warns_and_skips_when_no_token_resolvable() {
    let (cap, reqs) = run_hbc_rollback(
        vec![],
        vec![hbc_target(
            false,
            Some(TokenSource::EnvVar("HOMEBREW_CORE_GITHUB_TOKEN".into())),
        )],
        None,
        Expect::Left("my-tool"),
    );
    assert!(
        cap.warn_messages()
            .iter()
            .any(|m| m.contains("no GitHub token resolvable") && m.contains("my-tool")),
        "a token-less rollback must warn and skip: {:?}",
        cap.warn_messages()
    );
    assert!(
        reqs.is_empty(),
        "a token-less rollback must not reach the API: {reqs:?}"
    );
}

/// A 500 on the PR query ⇒ the actionable query-failure warn; no close is
/// attempted.
#[test]
fn rollback_warns_when_pr_query_fails() {
    let (cap, reqs) = run_hbc_rollback(
        vec![ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core/pulls?state=open&head=forkuser:bump-my-tool-1.2.3&per_page=100",
            response: leak_resp("500 Internal Server Error", "boom"),
            times: None,
        }],
        vec![hbc_target(
            false,
            Some(TokenSource::EnvVar("HOMEBREW_CORE_GITHUB_TOKEN".into())),
        )],
        Some(("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_x")),
        Expect::Left("my-tool"),
    );
    assert!(
        cap.warn_messages()
            .iter()
            .any(|m| m.contains("failed to query")
                && m.contains("open bump PRs")
                && m.contains("manual cleanup")),
        "a failed query must print the actionable warn: {:?}",
        cap.warn_messages()
    );
    assert!(
        !reqs.iter().any(|r| r.method == "PATCH"),
        "a failed query must not proceed to a close: {reqs:?}"
    );
}

/// No open PR and none merged ⇒ the PR was already closed: the rollback
/// converges with no PATCH.
#[test]
fn rollback_of_a_closed_pr_converges() {
    let (cap, reqs) = run_hbc_rollback(
        vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/Homebrew/homebrew-core/pulls?state=open&head=forkuser:bump-my-tool-1.2.3&per_page=100",
                response: leak_resp("200 OK", "[]"),
                times: None,
            },
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/Homebrew/homebrew-core/pulls?state=closed&head=forkuser:bump-my-tool-1.2.3&per_page=100",
                response: leak_resp("200 OK", "[]"),
                times: None,
            },
        ],
        vec![hbc_target(
            false,
            Some(TokenSource::EnvVar("HOMEBREW_CORE_GITHUB_TOKEN".into())),
        )],
        Some(("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_x")),
        Expect::Converged,
    );
    assert_eq!(cap.warn_count(), 0, "{:?}", cap.warn_messages());
    assert!(
        cap.all_messages().iter().any(|(_, m)| m
            == "no open PR for forkuser:bump-my-tool-1.2.3 against Homebrew/homebrew-core; nothing to close"),
        "{:?}",
        cap.all_messages()
    );
    assert!(
        !reqs.iter().any(|r| r.method == "PATCH"),
        "no PATCH may be issued when no PR is open: {reqs:?}"
    );
}

/// A merged bump PR cannot be undone by a close ⇒ left in place by design,
/// naming the merged PR; no PATCH.
#[test]
fn rollback_of_a_merged_pr_is_left_by_design() {
    let (cap, reqs) = run_hbc_rollback(
        vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/Homebrew/homebrew-core/pulls?state=open&head=forkuser:bump-my-tool-1.2.3&per_page=100",
                response: leak_resp("200 OK", "[]"),
                times: None,
            },
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/Homebrew/homebrew-core/pulls?state=closed&head=forkuser:bump-my-tool-1.2.3&per_page=100",
                response: leak_resp(
                    "200 OK",
                    r#"[{"number":42,"html_url":"https://github.com/Homebrew/homebrew-core/pull/42","merged_at":"2026-01-01T00:00:00Z"}]"#,
                ),
                times: None,
            },
        ],
        vec![hbc_target(
            false,
            Some(TokenSource::EnvVar("HOMEBREW_CORE_GITHUB_TOKEN".into())),
        )],
        Some(("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_x")),
        Expect::ByDesign("my-tool (https://github.com/Homebrew/homebrew-core/pull/42)"),
    );
    assert!(
        cap.warn_messages().iter().any(|m| m
            .contains("bump PR https://github.com/Homebrew/homebrew-core/pull/42 for formula 'my-tool' was merged")),
        "{:?}",
        cap.warn_messages()
    );
    assert!(!reqs.iter().any(|r| r.method == "PATCH"), "{reqs:?}");
}

/// PATCH returns 410 ⇒ the desired end-state (PR not open) is already true;
/// the already-closed status line fires and no failure warn does.
#[test]
fn rollback_treats_gone_pr_as_already_closed() {
    let (cap, reqs) = run_hbc_rollback(
        vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/Homebrew/homebrew-core/pulls?state=open&head=forkuser:bump-my-tool-1.2.3&per_page=100",
                response: leak_resp("200 OK", "[{\"number\":42}]"),
                times: None,
            },
            ScriptedRoute {
                method: "PATCH",
                path_pattern: "/repos/Homebrew/homebrew-core/pulls/42",
                response: leak_resp("410 Gone", "gone"),
                times: None,
            },
        ],
        vec![hbc_target(
            false,
            Some(TokenSource::EnvVar("HOMEBREW_CORE_GITHUB_TOKEN".into())),
        )],
        Some(("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_x")),
        Expect::Converged,
    );
    assert!(
        cap.all_messages()
            .iter()
            .any(|(_, m)| m.contains("#42 already closed")),
        "a 410 PATCH must record the already-closed status and no failure: {:?}",
        cap.all_messages()
    );
    assert!(
        cap.warn_messages().is_empty(),
        "an already-closed PR must not warn: {:?}",
        cap.warn_messages()
    );
    assert!(
        reqs.iter()
            .any(|r| r.method == "PATCH" && r.path.ends_with("/pulls/42")),
        "the close must issue a PATCH against the found PR: {reqs:?}"
    );
}

/// PATCH returns 500 ⇒ a genuine failure: the per-PR failure warn naming the
/// PR for manual cleanup.
#[test]
fn rollback_warns_on_failed_close() {
    let (cap, _reqs) = run_hbc_rollback(
        vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/Homebrew/homebrew-core/pulls?state=open&head=forkuser:bump-my-tool-1.2.3&per_page=100",
                response: leak_resp("200 OK", "[{\"number\":42}]"),
                times: None,
            },
            ScriptedRoute {
                method: "PATCH",
                path_pattern: "/repos/Homebrew/homebrew-core/pulls/42",
                response: leak_resp("500 Internal Server Error", "boom"),
                times: None,
            },
        ],
        vec![hbc_target(
            false,
            Some(TokenSource::EnvVar("HOMEBREW_CORE_GITHUB_TOKEN".into())),
        )],
        Some(("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_x")),
        Expect::Left("Homebrew/homebrew-core#42"),
    );
    assert!(
        cap.warn_messages()
            .iter()
            .any(|m| m.contains("failed to close bump PR")
                && m.contains("#42")
                && m.contains("close it manually")),
        "a 500 PATCH must warn as a failed close: {:?}",
        cap.warn_messages()
    );
}

#[test]
fn snapshot_serde_round_trips_without_token_value() {
    let snap = anodizer_core::publish_evidence::HomebrewCoreTargetSnapshot {
        formula: "my-tool".into(),
        version: "1.2.3".into(),
        upstream_owner: "Homebrew".into(),
        upstream_repo: "homebrew-core".into(),
        head_owner: "forkuser".into(),
        branch: "bump-my-tool-1.2.3".into(),
        direct_commit: false,
        pr_url: Some("https://x/42".into()),
        token_source: Some(TokenSource::EnvVar(TOKEN_ENV_VARS[0].into())),
        direct_commit_file: None,
    };
    let json = serde_json::to_string(&snap).unwrap();
    // The env-var NAME is carried; no token VALUE field exists on the type.
    assert!(json.contains("HOMEBREW_CORE_GITHUB_TOKEN"));
    assert!(!json.contains("\"token\":"), "no token value field: {json}");
    let back: anodizer_core::publish_evidence::HomebrewCoreTargetSnapshot =
        serde_json::from_str(&json).unwrap();
    assert_eq!(back, snap);
}

fn preflight_ctx(
    addr: &std::net::SocketAddr,
    cfg: HomebrewCoreConfig,
) -> anodizer_core::context::Context {
    run_ctx(addr, vec![demo_crate("my-tool", ".")], cfg)
}

#[test]
fn preflight_passes_when_token_present_and_formula_exists() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let routes = vec![
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core",
            response: repo_resp("master", false),
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core/contents/Formula/m/my-tool.rb?ref=master",
            response: contents_resp(&archive_formula()),
            times: None,
        },
    ];
    let (addr, _log) = spawn_scripted_responder(with_pr_probe(routes));
    let ctx = preflight_ctx(&addr, pinned_cfg());
    assert!(matches!(
        HomebrewCorePublisher::new()
            .preflight(&ctx)
            .expect("preflight"),
        PreflightCheck::Pass
    ));
}

#[test]
fn preflight_warns_when_formula_not_found() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let routes = vec![ScriptedRoute {
        method: "GET",
        path_pattern: "/repos/Homebrew/homebrew-core",
        response: repo_resp("master", false),
        times: None,
    }];
    let (addr, _log) = spawn_scripted_responder(routes);
    let ctx = preflight_ctx(&addr, pinned_cfg());
    match HomebrewCorePublisher::new()
        .preflight(&ctx)
        .expect("preflight")
    {
        PreflightCheck::Warning(m) => assert!(m.contains("not found"), "{m}"),
        other => panic!("expected Warning, got {other:?}"),
    }
}

#[test]
fn preflight_warns_when_version_already_current() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let current = archive_formula().replace(OLD_URL, NEW_URL);
    let routes = vec![
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core",
            response: repo_resp("master", false),
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core/contents/Formula/m/my-tool.rb?ref=master",
            response: contents_resp(&current),
            times: None,
        },
    ];
    let (addr, _log) = spawn_scripted_responder(with_pr_probe(routes));
    let ctx = preflight_ctx(&addr, pinned_cfg());
    match HomebrewCorePublisher::new()
        .preflight(&ctx)
        .expect("preflight")
    {
        PreflightCheck::Warning(m) => assert!(m.contains("already at"), "{m}"),
        other => panic!("expected Warning, got {other:?}"),
    }
}

/// No resolvable GitHub token ⇒ the missing-token Warning is reported (a
/// Warning, with no Blocker) even though the probe may still proceed against
/// the responder.
#[test]
fn preflight_warns_when_no_token_resolvable() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let routes = vec![
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core",
            response: repo_resp("master", false),
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core/contents/Formula/m/my-tool.rb?ref=master",
            response: contents_resp(&archive_formula()),
            times: None,
        },
    ];
    let (addr, _log) = spawn_scripted_responder(routes);
    // A ctx WITHOUT the HOMEBREW_CORE_GITHUB_TOKEN the shared `run_ctx` sets.
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate("my-tool", ".")])
        .env("ANODIZER_GITHUB_API_BASE", format!("http://{addr}"))
        .build();
    ctx.config.homebrew_cores = Some(vec![pinned_cfg()]);
    match HomebrewCorePublisher::new()
        .preflight(&ctx)
        .expect("preflight")
    {
        PreflightCheck::Warning(m) => assert!(
            m.contains("no GitHub token resolvable"),
            "the missing-token warn must name the shortfall; got: {m}"
        ),
        other => panic!("expected a missing-token Warning, got {other:?}"),
    }
}

/// Preflight asks the upstream whether the token the bump pull request opens
/// with may open one (an empty `POST …/pulls`): the `pull_request.token`
/// when one is set, else the bump token itself, since a token that may push
/// need not be one that may open a pull request. A 403 is a warning naming
/// `repository.pull_request.token`, a 404 one naming the pull request
/// token, and a direct commit to the user's own repository is not probed.
#[test]
fn preflight_probes_the_pull_request_token_the_publish_opens_with() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let with_pr_token = || {
        let mut cfg = pinned_cfg();
        cfg.repository = Some(RepositoryConfig {
            pull_request: Some(PullRequestConfig {
                token: Some("{{ .Env.UPSTREAM_PR_TOKEN }}".into()),
                ..Default::default()
            }),
            ..Default::default()
        });
        cfg
    };
    let ctx_for = |addr: &std::net::SocketAddr, cfg: HomebrewCoreConfig| {
        let mut ctx = TestContextBuilder::new()
            .project_name("demo")
            .tag("v1.2.3")
            .crates(vec![demo_crate("my-tool", ".")])
            .sealed_env()
            .env("ANODIZER_GITHUB_API_BASE", format!("http://{addr}"))
            .env("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_test")
            .env("GITHUB_TOKEN", "ghp_ladder")
            .build();
        ctx.template_vars_mut()
            .set_env("UPSTREAM_PR_TOKEN", "ghp_pr_token");
        ctx.config.homebrew_cores = Some(vec![cfg]);
        ctx
    };
    let leaked = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
    let routes = |owner: &str, repo: &str, pulls: &'static str| {
        vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: leaked(format!("/repos/{owner}/{repo}")),
                response: repo_resp("master", false),
                times: None,
            },
            ScriptedRoute {
                method: "GET",
                path_pattern: leaked(format!(
                    "/repos/{owner}/{repo}/contents/Formula/m/my-tool.rb?ref=master"
                )),
                response: contents_resp(&archive_formula()),
                times: None,
            },
            ScriptedRoute {
                method: "POST",
                path_pattern: leaked(format!("/repos/{owner}/{repo}/pulls")),
                response: pulls,
                times: None,
            },
        ]
    };
    let unprocessable = leak_resp(
        "422 Unprocessable Entity",
        r#"{"message":"Invalid request.","status":"422"}"#,
    );
    let pr_probes = |log: &Arc<Mutex<Vec<RequestLog>>>, path: &str| -> Vec<String> {
        logged(log)
            .into_iter()
            .filter(|r| r.method == "POST" && r.path == path)
            .map(|r| r.header("Authorization").unwrap_or_default().to_string())
            .collect()
    };
    let core_pulls = "/repos/Homebrew/homebrew-core/pulls";

    let ctx = ctx_for(&"127.0.0.1:1".parse().unwrap(), with_pr_token());
    assert_eq!(
        resolve_pr_token(&ctx, &with_pr_token())
            .expect("renders")
            .map(|t| t.token)
            .as_deref(),
        Some("ghp_pr_token")
    );

    for (cfg, token) in [
        (with_pr_token(), "Bearer ghp_pr_token"),
        (pinned_cfg(), "Bearer ghp_test"),
    ] {
        let (addr, log) =
            spawn_scripted_responder(routes("Homebrew", "homebrew-core", unprocessable));
        assert!(matches!(
            HomebrewCorePublisher::new()
                .preflight(&ctx_for(&addr, cfg))
                .expect("preflight"),
            PreflightCheck::Pass
        ));
        assert_eq!(pr_probes(&log, core_pulls), vec![token.to_string()]);
    }

    let denied = leak_resp(
        "403 Forbidden",
        r#"{"message":"Resource not accessible by personal access token"}"#,
    );
    let (addr, _log) = spawn_scripted_responder(routes("Homebrew", "homebrew-core", denied));
    match HomebrewCorePublisher::new()
        .preflight(&ctx_for(&addr, pinned_cfg()))
        .expect("preflight")
    {
        PreflightCheck::Warning(m) => {
            assert!(m.contains("repository.pull_request.token"), "{m}")
        }
        other => panic!("expected a pull request token warning, got {other:?}"),
    }

    let routes_404 = vec![ScriptedRoute {
        method: "GET",
        path_pattern: "/repos/Homebrew/homebrew-core",
        response: leak_resp("404 Not Found", "{}"),
        times: None,
    }];
    let (addr, _log) = spawn_scripted_responder(routes_404);
    match HomebrewCorePublisher::new()
        .preflight(&ctx_for(&addr, with_pr_token()))
        .expect("preflight")
    {
        PreflightCheck::Warning(m) => assert!(m.contains("pull request token"), "{m}"),
        other => panic!("expected a pull request token warning, got {other:?}"),
    }

    let mut direct = pinned_cfg();
    direct.direct_commit = Some(StringOrBool::Bool(true));
    direct.repository = Some(RepositoryConfig {
        owner: Some("myorg".into()),
        name: Some("homebrew-taps".into()),
        ..Default::default()
    });
    let (addr, log) = spawn_scripted_responder(routes("myorg", "homebrew-taps", denied));
    let _ = HomebrewCorePublisher::new()
        .preflight(&ctx_for(&addr, direct))
        .expect("preflight");
    assert!(
        pr_probes(&log, "/repos/myorg/homebrew-taps/pulls").is_empty(),
        "a direct commit opens no pull request, so none is probed"
    );
}

/// The default-branch query failing ⇒ the `cannot query` Warning, so a
/// transient API blip doesn't block the release.
#[test]
fn preflight_warns_when_default_branch_query_fails() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let routes = vec![ScriptedRoute {
        method: "GET",
        path_pattern: "/repos/Homebrew/homebrew-core",
        response: leak_resp("500 Internal Server Error", "boom"),
        times: None,
    }];
    let (addr, _log) = spawn_scripted_responder(with_pr_probe(routes));
    let ctx = preflight_ctx(&addr, pinned_cfg());
    match HomebrewCorePublisher::new()
        .preflight(&ctx)
        .expect("preflight")
    {
        PreflightCheck::Warning(m) => assert!(
            m.contains("cannot query") && m.contains("homebrew-core"),
            "a failed default-branch query must warn and must not block; got: {m}"
        ),
        other => panic!("expected a query-failure Warning, got {other:?}"),
    }
}

/// The formula-locate probe erroring (contents API 500) ⇒ the `could not
/// probe` Warning — distinct from a clean Ok(None) not-found.
#[test]
fn preflight_warns_when_formula_probe_errors() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let routes = vec![
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core",
            response: repo_resp("master", false),
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core/contents/Formula/m/my-tool.rb?ref=master",
            response: leak_resp("500 Internal Server Error", "boom"),
            times: None,
        },
    ];
    let (addr, _log) = spawn_scripted_responder(with_pr_probe(routes));
    let ctx = preflight_ctx(&addr, pinned_cfg());
    match HomebrewCorePublisher::new()
        .preflight(&ctx)
        .expect("preflight")
    {
        PreflightCheck::Warning(m) => assert!(
            m.contains("could not probe formula"),
            "a probe error must warn distinctly from not-found; got: {m}"
        ),
        other => panic!("expected a probe-error Warning, got {other:?}"),
    }
}

/// Empty `--crate` selection means "all crates" — an active
/// `homebrew_cores[]` entry must keep the publisher live even with no
/// `--crate` filter applied. `homebrew_cores` is a top-level list, not
/// itself crate-scoped, so this also guards a future refactor from
/// accidentally wiring it to `selected_crates` and dropping entries.
#[test]
fn config_fully_inactive_false_with_empty_selection_and_active_entry() {
    let mut ctx = TestContextBuilder::new().build();
    ctx.config.homebrew_cores = Some(vec![HomebrewCoreConfig::default()]);

    assert!(
        !HomebrewCorePublisher::new().config_fully_inactive(&ctx),
        "an active homebrew_cores[] entry must keep the publisher live"
    );
}

/// A templated `repository.token` declares the env refs it reads ahead of
/// the variables the chain falls through to, as one any-of: a template that
/// renders blank falls through to the next source.
#[test]
fn requirements_templated_repository_token_declares_its_env_refs() {
    let mut ctx = TestContextBuilder::new().build();
    ctx.config.homebrew_cores = Some(vec![HomebrewCoreConfig {
        repository: Some(RepositoryConfig {
            token: Some("{{ .Env.MY_CORE_TOKEN }}".into()),
            ..Default::default()
        }),
        ..Default::default()
    }]);

    assert_eq!(
        HomebrewCorePublisher::new().requirements(&ctx),
        vec![anodizer_core::EnvRequirement::EnvAnyOf {
            vars: [
                "MY_CORE_TOKEN",
                "HOMEBREW_CORE_GITHUB_TOKEN",
                "COMMITTER_TOKEN",
                "ANODIZER_GITHUB_TOKEN",
                "GITHUB_TOKEN",
                "GH_TOKEN",
            ]
            .map(String::from)
            .to_vec(),
        }],
    );
}

/// With no `repository.token`, the entry declares the full any-of token
/// ladder — the dedicated homebrew-core vars followed by the standard GitHub
/// ladder — where any ONE satisfies the bump.
#[test]
fn requirements_without_token_declares_the_full_any_of_ladder() {
    let mut ctx = TestContextBuilder::new().build();
    ctx.config.homebrew_cores = Some(vec![HomebrewCoreConfig::default()]);

    assert_eq!(
        HomebrewCorePublisher::new().requirements(&ctx),
        vec![anodizer_core::EnvRequirement::EnvAnyOf {
            vars: vec![
                "HOMEBREW_CORE_GITHUB_TOKEN".to_string(),
                "COMMITTER_TOKEN".to_string(),
                "ANODIZER_GITHUB_TOKEN".to_string(),
                "GITHUB_TOKEN".to_string(),
                "GH_TOKEN".to_string(),
            ],
        }],
    );
}

#[test]
fn config_mode_single_crate_derives_name_from_the_one_crate() {
    let ctx = ctx_with(vec![demo_crate("my-tool", ".")]);
    assert_eq!(
        resolve_formula_name(&ctx, &HomebrewCoreConfig::default()).unwrap(),
        "my-tool"
    );
}

#[test]
fn config_mode_lockstep_derives_name_from_primary_crate() {
    // Two lockstep crates, no `ids:`, no explicit name → the primary
    // (first) crate names the formula.
    let ctx = ctx_with(vec![demo_crate("core", "."), demo_crate("cli", "cli")]);
    assert_eq!(
        resolve_formula_name(&ctx, &HomebrewCoreConfig::default()).unwrap(),
        "core"
    );
}

#[test]
fn config_mode_per_crate_ids_scopes_name_and_download_url() {
    // Per-crate pattern: `ids: [cli]` selects the cli crate for both the
    // formula name and the default download URL's source repo.
    let ctx = ctx_with(vec![
        crate_with_github("core", "acme", "core-repo"),
        crate_with_github("cli", "acme", "cli-repo"),
    ]);
    let cfg = HomebrewCoreConfig {
        ids: Some(vec!["cli".into()]),
        ..Default::default()
    };
    assert_eq!(resolve_formula_name(&ctx, &cfg).unwrap(), "cli");
    assert_eq!(
        resolve_download_url(&ctx, ctx.template_vars(), &cfg).unwrap(),
        "https://github.com/acme/cli-repo/archive/refs/tags/v1.2.3.tar.gz"
    );
}

/// Decode the base64 `content` of a captured PUT into the committed formula.
fn put_committed_body(put: &RequestLog) -> serde_json::Value {
    serde_json::from_str(&put.body).expect("put json")
}

#[test]
fn run_commit_author_sets_author_and_committer_in_put() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, log) = spawn_scripted_responder(core_fork_pr_routes());
    let mut cfg = pinned_cfg();
    cfg.commit_author = Some(CommitAuthorConfig {
        name: Some("Release Bot".into()),
        email: Some("release@example.com".into()),
        ..Default::default()
    });
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], cfg);
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    let reqs = logged(&log);
    let put = find(
        &reqs,
        "PUT",
        "/repos/forkuser/homebrew-core/contents/Formula/m/my-tool.rb",
    )
    .expect("PUT");
    let v = put_committed_body(put);
    assert_eq!(v["author"]["name"], "Release Bot", "{}", put.body);
    assert_eq!(v["author"]["email"], "release@example.com", "{}", put.body);
    assert_eq!(v["committer"]["name"], "Release Bot", "{}", put.body);
    assert_eq!(
        v["committer"]["email"], "release@example.com",
        "{}",
        put.body
    );
}

#[test]
fn run_use_github_app_token_omits_author_and_committer() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // `use_github_app_token: true` → the contents commit carries no author /
    // committer, so GitHub attributes it to the App-token account (the DCO/CLA
    // identity for homebrew-core).
    let (addr, log) = spawn_scripted_responder(core_fork_pr_routes());
    let mut cfg = pinned_cfg();
    cfg.commit_author = Some(CommitAuthorConfig {
        use_github_app_token: true,
        ..Default::default()
    });
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], cfg);
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    let reqs = logged(&log);
    let put = find(
        &reqs,
        "PUT",
        "/repos/forkuser/homebrew-core/contents/Formula/m/my-tool.rb",
    )
    .expect("PUT");
    let v = put_committed_body(put);
    assert!(
        v.get("author").is_none(),
        "app-token commit omits author: {}",
        put.body
    );
    assert!(
        v.get("committer").is_none(),
        "app-token commit omits committer: {}",
        put.body
    );
}

/// The 3-route personal-repo set (the token can push): repo probe, sharded
/// locate, and the direct-commit PUT to the base branch.
fn personal_direct_routes() -> Vec<ScriptedRoute> {
    vec![
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/myorg/tap",
            response: repo_resp("main", true),
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/myorg/tap/contents/Formula/m/my-tool.rb?ref=main",
            response: contents_resp(&archive_formula()),
            times: None,
        },
        ScriptedRoute {
            method: "PUT",
            path_pattern: "/repos/myorg/tap/contents/Formula/m/my-tool.rb",
            response: leak_resp("200 OK", "{}"),
            times: None,
        },
    ]
}

#[test]
fn run_pull_request_enabled_false_is_direct_commit_on_non_core() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // `repository.pull_request.enabled: false` is the peer-idiom spelling of
    // `direct_commit: true` — a pushable non-core repo commits straight to the
    // base branch and opens no PR.
    let (addr, log) = spawn_scripted_responder(personal_direct_routes());
    let mut cfg = pinned_cfg();
    cfg.repository = Some(RepositoryConfig {
        owner: Some("myorg".into()),
        name: Some("tap".into()),
        pull_request: Some(PullRequestConfig {
            enabled: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    });
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], cfg);
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    assert_eq!(targets.len(), 1);
    assert!(
        targets[0].direct_commit,
        "pull_request.enabled=false selects the direct-commit path"
    );
    assert!(targets[0].pr_url.is_none(), "no PR opened");
    let reqs = logged(&log);
    let put = find(
        &reqs,
        "PUT",
        "/repos/myorg/tap/contents/Formula/m/my-tool.rb",
    )
    .expect("PUT");
    assert!(
        put.body.contains("\"branch\":\"main\""),
        "committed to the base branch: {}",
        put.body
    );
}

#[test]
fn run_pull_request_enabled_false_still_forks_pr_for_core() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // The always-fork-and-PR rule for Homebrew/homebrew-core overrides the
    // direct-commit request that pull_request.enabled=false would otherwise be.
    let (addr, log) = spawn_scripted_responder(core_fork_pr_routes());
    let mut cfg = pinned_cfg();
    // No owner/name → resolve_upstream falls back to Homebrew/homebrew-core.
    cfg.repository = Some(RepositoryConfig {
        pull_request: Some(PullRequestConfig {
            enabled: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    });
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], cfg);
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    assert_eq!(targets.len(), 1);
    assert!(
        !targets[0].direct_commit,
        "core is never a direct commit even with pull_request.enabled=false"
    );
    assert!(targets[0].pr_url.is_some(), "core bump opens a PR");
    let reqs = logged(&log);
    assert!(find(&reqs, "POST", "/repos/Homebrew/homebrew-core/pulls").is_some());
}

#[test]
fn run_opens_the_pull_request_with_the_pull_request_token() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // The fork token pushes the bump; the pull request against the upstream
    // repository opens with `pull_request.token` when one is set.
    let (addr, log) = spawn_scripted_responder(core_fork_pr_routes());
    let mut cfg = pinned_cfg();
    cfg.repository = Some(RepositoryConfig {
        pull_request: Some(PullRequestConfig {
            token: Some("{{ .Env.UPSTREAM_PR_TOKEN }}".into()),
            ..Default::default()
        }),
        ..Default::default()
    });
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate("my-tool", ".")])
        .env("ANODIZER_GITHUB_API_BASE", format!("http://{addr}"))
        .env("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_test")
        .build();
    ctx.template_vars_mut()
        .set_env("UPSTREAM_PR_TOKEN", "ghp_pr_token");
    ctx.config.homebrew_cores = Some(vec![cfg]);
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    let reqs = logged(&log);
    let put = find(
        &reqs,
        "PUT",
        "/repos/forkuser/homebrew-core/contents/Formula/m/my-tool.rb",
    )
    .expect("PUT contents");
    assert_eq!(put.header("Authorization"), Some("Bearer ghp_test"));
    let pr = find(&reqs, "POST", "/repos/Homebrew/homebrew-core/pulls").expect("PR POST");
    assert_eq!(pr.header("Authorization"), Some("Bearer ghp_pr_token"));
}

#[test]
fn run_update_existing_pr_refreshes_branch_in_place() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let mut routes = core_fork_pr_routes();
    // An open bump PR from an earlier run.
    routes[3].response = leak_resp(
        "200 OK",
        "[{\"number\":9,\"html_url\":\"https://github.com/Homebrew/homebrew-core/pull/9\"}]",
    );
    let (addr, log) = spawn_scripted_responder(routes);
    let mut cfg = pinned_cfg();
    cfg.update_existing_pr = Some(StringOrBool::Bool(true));
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], cfg);
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    assert_eq!(
        targets.len(),
        1,
        "the refreshed PR is recorded for rollback"
    );
    assert_eq!(
        targets[0].pr_url.as_deref(),
        Some("https://github.com/Homebrew/homebrew-core/pull/9"),
        "the reused PR url is recorded so rollback/evidence can reference it"
    );
    let reqs = logged(&log);
    assert!(
        find(&reqs, "POST", "/repos/forkuser/homebrew-core/git/refs").is_some(),
        "the bump branch was force-reset to base"
    );
    assert!(
        find(
            &reqs,
            "PUT",
            "/repos/forkuser/homebrew-core/contents/Formula/m/my-tool.rb"
        )
        .is_some(),
        "the formula was re-committed in place"
    );
    assert!(
        find(&reqs, "POST", "/repos/Homebrew/homebrew-core/pulls").is_none(),
        "no duplicate PR is opened when refreshing in place"
    );
}

#[test]
fn run_default_leaves_open_pr_untouched() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // Without update_existing_pr, an already-open bump PR is left alone (the
    // warning-on-skip default).
    let mut routes = core_fork_pr_routes();
    routes[3].response = leak_resp("200 OK", "[{\"number\":9}]");
    let (addr, log) = spawn_scripted_responder(routes);
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], pinned_cfg());
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    assert!(
        targets.is_empty(),
        "the open PR is skipped, nothing recorded"
    );
    let reqs = logged(&log);
    assert!(
        find(&reqs, "POST", "/repos/forkuser/homebrew-core/git/refs").is_none(),
        "the branch is not touched on the default skip path"
    );
}

#[test]
fn run_per_crate_mode_threads_commit_author_and_updates_existing_pr() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // `ids: [cli]` scopes the bump to the cli crate: the formula name is
    // `cli`, the commit carries the configured author, and an open PR for the
    // scoped branch is refreshed in place with no duplicate opened.
    let routes = vec![
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core",
            response: repo_resp("master", false),
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core/contents/Formula/c/cli.rb?ref=master",
            response: contents_resp(&archive_formula()),
            times: None,
        },
        ScriptedRoute {
            method: "POST",
            path_pattern: "/repos/Homebrew/homebrew-core/forks",
            response: leak_resp("202 Accepted", "{\"owner\":{\"login\":\"forkuser\"}}"),
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core/pulls?state=open&head=forkuser:bump-cli-1.2.3&per_page=100",
            response: leak_resp("200 OK", "[{\"number\":11}]"),
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/Homebrew/homebrew-core/git/ref/heads/master",
            response: leak_resp("200 OK", "{\"object\":{\"sha\":\"base123\"}}"),
            times: None,
        },
        ScriptedRoute {
            method: "POST",
            path_pattern: "/repos/forkuser/homebrew-core/git/refs",
            response: leak_resp("201 Created", "{}"),
            times: None,
        },
        ScriptedRoute {
            method: "PUT",
            path_pattern: "/repos/forkuser/homebrew-core/contents/Formula/c/cli.rb",
            response: leak_resp("200 OK", "{}"),
            times: None,
        },
    ];
    let (addr, log) = spawn_scripted_responder(routes);
    let cfg = HomebrewCoreConfig {
        ids: Some(vec!["cli".into()]),
        download_url: Some(NEW_URL.into()),
        sha256: Some(new_sha()),
        commit_author: Some(CommitAuthorConfig {
            name: Some("Release Bot".into()),
            email: Some("release@example.com".into()),
            ..Default::default()
        }),
        update_existing_pr: Some(StringOrBool::Bool(true)),
        ..Default::default()
    };
    let mut ctx = run_ctx(
        &addr,
        vec![
            crate_with_github("core", "acme", "core-repo"),
            crate_with_github("cli", "acme", "cli-repo"),
        ],
        cfg,
    );
    let mut targets = Vec::new();
    let stage_log = ctx.logger("publish");
    publish_to_homebrew_core(&mut ctx, &stage_log, &mut targets).expect("publish");

    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].formula, "cli", "ids-scoped formula name");
    let reqs = logged(&log);
    let put = find(
        &reqs,
        "PUT",
        "/repos/forkuser/homebrew-core/contents/Formula/c/cli.rb",
    )
    .expect("PUT");
    let v = put_committed_body(put);
    assert_eq!(v["committer"]["name"], "Release Bot", "{}", put.body);
    assert!(
        find(&reqs, "POST", "/repos/Homebrew/homebrew-core/pulls").is_none(),
        "in-place refresh opens no duplicate PR"
    );
}

#[test]
fn reconcile_absent_without_active_entries() {
    // No `homebrew_cores:` block at all — nothing to probe, and a network
    // call here would be pure cost on every release that never configured it.
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .build();
    let state = anodizer_core::Publisher::reconcile(
        &super::publisher::HomebrewCorePublisher::new(),
        &mut { ctx },
    )
    .expect("probe must not error");
    assert!(matches!(state, anodizer_core::ReconcileState::Absent));
}

#[test]
fn reconcile_absent_under_dry_run() {
    // Dry-run is the offline snapshot/CI-lint mode; it must never hit the
    // GitHub search API even with a fully configured entry.
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .build();
    ctx.config.homebrew_cores = Some(vec![HomebrewCoreConfig::default()]);
    ctx.options.dry_run = true;
    let state = anodizer_core::Publisher::reconcile(
        &super::publisher::HomebrewCorePublisher::new(),
        &mut ctx,
    )
    .expect("probe must not error");
    assert!(matches!(state, anodizer_core::ReconcileState::Absent));
}

/// A `pull_request.token` that does not render disqualifies its entry before
/// any request is made: no fork, no branch and no pull request for it, the
/// skip is recorded, and the entry after it still bumps its formula.
#[test]
fn an_unrenderable_pull_request_token_skips_the_entry_before_any_push() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, log) = spawn_scripted_responder(core_fork_pr_routes());
    let mut broken = pinned_cfg();
    broken.id = Some("alpha".into());
    broken.repository = Some(RepositoryConfig {
        pull_request: Some(anodizer_core::config::PullRequestConfig {
            enabled: None,
            base: None,
            draft: None,
            body: None,
            token: Some("{{ PrToken }}".to_string()),
        }),
        ..Default::default()
    });
    let mut healthy = pinned_cfg();
    healthy.id = Some("beta".into());
    let mut ctx = run_ctx(&addr, vec![demo_crate("my-tool", ".")], broken);
    ctx.config.homebrew_cores.as_mut().unwrap().push(healthy);

    let evidence = HomebrewCorePublisher::new()
        .run(&mut ctx)
        .expect("a token that does not render must not fail the publisher");

    let reqs = logged(&log);
    let refs: Vec<_> = reqs
        .iter()
        .filter(|r| r.method == "POST" && r.path == "/repos/forkuser/homebrew-core/git/refs")
        .collect();
    assert_eq!(
        refs.len(),
        1,
        "only the healthy entry creates a branch: {reqs:#?}"
    );
    let prs: Vec<_> = reqs
        .iter()
        .filter(|r| r.method == "POST" && r.path == "/repos/Homebrew/homebrew-core/pulls")
        .collect();
    assert_eq!(
        prs.len(),
        1,
        "only the healthy entry opens a pull request: {reqs:#?}"
    );
    let events = ctx.skip_memento.snapshot();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].stage, "homebrew-core");
    assert_eq!(events[0].label, "alpha");
    assert!(
        events[0]
            .reason
            .starts_with("pull_request.token does not render: "),
        "{}",
        events[0].reason
    );
    assert!(!events[0].reason.contains("{{"), "{}", events[0].reason);
    assert!(
        ctx.take_pending_outcome().is_none(),
        "a skipped entry is not a failure"
    );
    assert_eq!(
        evidence.primary_ref.as_deref(),
        Some("https://github.com/Homebrew/homebrew-core/pull/42")
    );
}

/// A `homebrew_cores:` entry renders in the scope of the crate it bumps: its
/// skip template reads that crate's version in every config mode.
#[test]
fn a_homebrew_core_entry_renders_under_its_crates_version_in_every_config_mode() {
    use anodizer_core::context::ContextOptions;
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
    };
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let mut config = scope_mode_config(mode, |_| {});
        config.homebrew_cores = Some(vec![anodizer_core::config::HomebrewCoreConfig {
            ids: Some(vec!["app".to_string()]),
            skip: Some(anodizer_core::config::StringOrBool::String(format!(
                "{{{{ eq .Version \"{}\" }}}}",
                scope_mode_version(mode, "app")
            ))),
            ..Default::default()
        }]);
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        let capture = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(capture.clone());
        let root_version = ctx.template_vars().get("Version").cloned();
        let stage_log = ctx.logger("publish");
        publish_to_homebrew_core(&mut ctx, &stage_log, &mut Vec::new()).expect("publish");
        assert!(
            capture
                .all_messages()
                .iter()
                .any(|(_, m)| m == "skipped homebrew-core entry — skip evaluates true"),
            "{mode}: {:?}",
            capture.all_messages()
        );
        assert_eq!(
            ctx.template_vars().get("Version").cloned(),
            root_version,
            "{mode}"
        );
    }
}

/// Preflight compares the formula with the download URL of the crate the
/// entry bumps, rendered under that crate's own tag.
#[test]
fn preflight_compares_the_formula_with_its_crates_own_release_in_every_config_mode() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::context::ContextOptions;
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
    };
    for mode in SCOPE_MODES {
        let tag = if mode == "per-crate" {
            "app-v2.0.0"
        } else {
            "v1.0.0"
        };
        let formula = archive_formula()
            .replace(OLD_URL, &format!("https://example.com/{tag}.tar.gz"))
            .replace("version \"1.0.0\"", "version \"0.0.1\"");
        let routes = vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/Homebrew/homebrew-core",
                response: repo_resp("master", false),
                times: None,
            },
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/Homebrew/homebrew-core/contents/Formula/m/my-tool.rb?ref=master",
                response: contents_resp(&formula),
                times: None,
            },
        ];
        let (addr, _log) = spawn_scripted_responder(with_pr_probe(routes));
        let repo = two_family_repo();
        let mut config = scope_mode_config(mode, |_| {});
        config.homebrew_cores = Some(vec![HomebrewCoreConfig {
            name: Some("my-tool".into()),
            ids: Some(vec!["app".into()]),
            download_url: Some("https://example.com/{{ .Tag }}.tar.gz".into()),
            sha256: Some(new_sha()),
            ..Default::default()
        }]);
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        ctx.set_env_source(
            anodizer_core::MapEnvSource::new()
                .with("ANODIZER_GITHUB_API_BASE", format!("http://{addr}"))
                .with("HOMEBREW_CORE_GITHUB_TOKEN", "ghp_test"),
        );
        match HomebrewCorePublisher::new()
            .preflight(&ctx)
            .expect("preflight")
        {
            PreflightCheck::Warning(m) => assert!(m.contains("already at"), "{mode}: {m}"),
            other => panic!("{mode}: expected the already-current Warning, got {other:?}"),
        }
    }
}
