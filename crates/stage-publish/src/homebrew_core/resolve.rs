//! Bump-input resolution: the token ladder, formula name, formula
//! repository, download URL, commit identity, bump branch, and commit
//! message.
//!
//! Every function here derives one bump input from config plus context —
//! no network calls, no orchestration — so each is unit-testable without
//! standing up a GitHub API.

use crate::util::TokenSource;
use anodizer_core::config::HomebrewCoreConfig;
use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anyhow::{Context as _, Result, bail};

/// The publisher's own token variables, read in this order: the dedicated
/// `HOMEBREW_CORE_GITHUB_TOKEN`, then `COMMITTER_TOKEN` (the name
/// mislav/bump-homebrew-formula-action reads, so a project moving from that
/// action keeps its existing secret).
pub(crate) const TOKEN_ENV_VARS: [&str; 2] = ["HOMEBREW_CORE_GITHUB_TOKEN", "COMMITTER_TOKEN"];

/// The default formula repository when `repository:` is unset.
const CORE_OWNER: &str = "Homebrew";
const CORE_REPO: &str = "homebrew-core";

/// A resolved token plus where it came from.
pub(crate) struct ResolvedToken {
    /// The token value used to authenticate.
    pub token: String,
    /// Where the token came from, recorded in the target snapshot so a
    /// rollback that finds no token can name the source the bump used.
    pub source: TokenSource,
}

/// The sources [`resolve_token`] reads, in its order, for a message that
/// says what to set when none of them holds a token.
pub(crate) fn token_order_hint(ctx: &Context) -> String {
    crate::util::token_order_hint(
        ctx,
        crate::util::PUSH_TOKEN_ORDER,
        "homebrew_cores[]",
        &TOKEN_ENV_VARS,
    )
}

/// The sources [`resolve_pr_token`] reads, in its order.
pub(crate) fn pr_token_order_hint(ctx: &Context) -> String {
    crate::util::token_order_hint(
        ctx,
        crate::util::PR_TOKEN_ORDER,
        "homebrew_cores[]",
        &TOKEN_ENV_VARS,
    )
}

/// Resolve the bump token in the push order every publisher shares
/// ([`crate::util::resolve_repo_token`]): `repository.token`, then
/// [`TOKEN_ENV_VARS`], then the run token on a GitHub run, then
/// `ANODIZER_GITHUB_TOKEN` / `GITHUB_TOKEN` / `GH_TOKEN`. Each value is
/// trimmed and a blank one falls through. `Ok(None)` when nothing resolves;
/// `Err` only when a configured `repository.token` template fails to render.
pub(crate) fn resolve_token(
    ctx: &Context,
    cfg: &HomebrewCoreConfig,
) -> Result<Option<ResolvedToken>> {
    let configured = crate::util::configured_push_token_tracked(cfg.repository.as_ref(), &|s| {
        ctx.render_template(s)
    })?;
    Ok(configured
        .or_else(|| crate::util::resolve_env_token_tracked(ctx, &TOKEN_ENV_VARS))
        .map(|(token, source)| ResolvedToken { token, source }))
}

/// Resolve the token the bump pull request opens with: `pull_request.token`,
/// else `repository.token` ([`crate::util::configured_pr_token_tracked`]), else the
/// bump token ([`resolve_token`]). The publish opens the pull request with
/// it, and the rollback closes it with the same one.
pub(crate) fn resolve_pr_token(
    ctx: &Context,
    cfg: &HomebrewCoreConfig,
) -> Result<Option<ResolvedToken>> {
    match crate::util::configured_pr_token_tracked(cfg.repository.as_ref(), &|s| {
        ctx.render_template(s)
    })? {
        Some((token, source)) => Ok(Some(ResolvedToken { token, source })),
        None => resolve_token(ctx, cfg),
    }
}

/// What a `homebrew_cores:` entry packs: the run's binaries.
pub const PACKS: anodizer_core::crate_scope::EntryPacks = anodizer_core::crate_scope::EntryPacks {
    artifact: |a| {
        use anodizer_core::artifact::ArtifactKind;
        matches!(
            a.kind,
            ArtifactKind::Binary | ArtifactKind::UploadableBinary | ArtifactKind::UniversalBinary
        )
    },
    output: anodizer_core::crate_scope::PackedOutput::Binaries,
};

/// The crate a `homebrew_cores:` entry bumps: the crate whose binary the
/// formula builds ([`anodizer_core::crate_scope::packing_entry_owner`] over
/// [`PACKS`]), the crate its default formula name comes from. The entry
/// renders under that crate's own version and tag and is published in that
/// crate's pass.
pub(crate) fn entry_crate_name(ctx: &Context, cfg: &HomebrewCoreConfig) -> String {
    anodizer_core::crate_scope::packing_entry_owner(ctx, cfg.ids.as_deref(), &PACKS)
}

/// Resolve the formula name: `cfg.name` (templated), else the entry's crate
/// ([`entry_crate_name`]).
pub(crate) fn resolve_formula_name(ctx: &Context, cfg: &HomebrewCoreConfig) -> Result<String> {
    if let Some(raw) = cfg.name.as_deref().filter(|n| !n.is_empty()) {
        return ctx
            .render_template(raw)
            .context("homebrew-core: render name template");
    }
    Ok(entry_crate_name(ctx, cfg))
}

/// Resolve the formula repository `(owner, name)` — the configured
/// `repository:` when both halves are set, else `Homebrew/homebrew-core`.
pub(crate) fn resolve_upstream(cfg: &HomebrewCoreConfig) -> (String, String) {
    crate::util::resolve_repo_owner_name(cfg.repository.as_ref())
        .unwrap_or_else(|| (CORE_OWNER.to_string(), CORE_REPO.to_string()))
}

/// True when the bump targets `Homebrew/homebrew-core` itself, which never
/// accepts direct pushes or same-repo bot branches — always fork + PR.
pub(super) fn is_homebrew_core(owner: &str, repo: &str) -> bool {
    owner.eq_ignore_ascii_case(CORE_OWNER) && repo.eq_ignore_ascii_case(CORE_REPO)
}

/// Whether the bump commits straight to the base branch instead of opening a
/// pull request (the official `Homebrew/homebrew-core` always gets a pull
/// request whatever this says).
///
/// `direct_commit` and `repository.pull_request.enabled: false` are
/// equivalent spellings of it (the latter is the idiom shared with the
/// tap/scoop/nix publishers). When both are present and disagree, the
/// explicit `direct_commit` value wins: `pull_request.enabled` is consulted
/// only when `direct_commit` is unset, so an explicit `direct_commit: false`
/// is never overridden into a direct commit by a stale `enabled: false`.
pub(super) fn commits_directly(ctx: &Context, cfg: &HomebrewCoreConfig) -> Result<bool> {
    let pr_disabled = cfg
        .repository
        .as_ref()
        .and_then(|r| r.pull_request.as_ref())
        .and_then(|p| p.enabled)
        == Some(false);
    match cfg.direct_commit.as_ref() {
        Some(s) => s
            .try_evaluates_to_true(|tmpl| ctx.render_template(tmpl))
            .context("homebrew-core: render direct_commit template"),
        None => Ok(pr_disabled),
    }
}

/// Derive the source-repo `(owner, repo)` for the default tarball URL: the
/// entry's crate's ([`entry_crate_name`]) `release.github`, then the release
/// owner's ([`Config::owner_release`](anodizer_core::config::Config::owner_release)), then the origin remote — the latter two via the
/// canonical [`resolve_github_slug_in`](anodizer_core::git::resolve_github_slug_in)
/// (config override → remote, applied once),
/// so the repo identity is never re-parsed ad hoc.
fn source_repo_coords(ctx: &Context, cfg: &HomebrewCoreConfig) -> Option<(String, String)> {
    let universe = ctx.config.repository_universe();
    let entry_crate = entry_crate_name(ctx, cfg);
    let scoped = universe.iter().find(|c| c.name == entry_crate);
    let gh = scoped
        .and_then(|c| c.release.as_ref())
        .and_then(|r| r.github.as_ref())
        .or_else(|| ctx.config.owner_release().and_then(|r| r.github.as_ref()));
    // A configured `release.github` is the slug override; absent one, the
    // resolver derives once from the origin remote.
    let owner = gh.and_then(|g| ctx.render_template(&g.owner).ok());
    let name = gh.and_then(|g| ctx.render_template(&g.name).ok());
    anodizer_core::git::resolve_github_slug_in(
        owner.as_deref(),
        name.as_deref(),
        &ctx.project_dir(),
    )
    .ok()
    .map(|s| (s.owner().to_string(), s.name().to_string()))
}

/// Resolve the templated download URL under `vars` (the entry's crate
/// scope), defaulting to the GitHub source tarball for the release tag.
pub(crate) fn resolve_download_url(
    ctx: &Context,
    vars: &anodizer_core::template::TemplateVars,
    cfg: &HomebrewCoreConfig,
) -> Result<String> {
    if let Some(raw) = cfg.download_url.as_deref().filter(|u| !u.is_empty()) {
        return anodizer_core::template::render(raw, vars)
            .context("homebrew-core: render download_url template");
    }
    let Some((owner, repo)) = source_repo_coords(ctx, cfg) else {
        bail!(
            "homebrew-core: cannot derive the default download URL — set \
             `download_url:`, a `release.github` repo, or run inside a git \
             checkout with a github.com remote"
        );
    };
    let tag = vars.get("Tag").cloned().unwrap_or_else(|| {
        format!(
            "v{}",
            vars.get("Version").map(String::as_str).unwrap_or_default()
        )
    });
    Ok(format!(
        "{}/archive/refs/tags/{tag}.tar.gz",
        anodizer_core::github_host::repo_url(ctx.config.github_urls.as_ref(), &owner, &repo)
    ))
}

/// Resolve the contents-API commit identity from `commit_author`.
///
/// Returns `None` — omit `author`/`committer` from the PUT so GitHub
/// attributes the commit to the token's own account — when no `commit_author`
/// is configured, or when `use_github_app_token` is set (the App-token
/// account, the canonical EasyCLA/DCO identity for homebrew-core, must author
/// the commit). Otherwise returns the resolved `(name, email)` (config →
/// local git identity → the anodizer default), reusing the same
/// `resolve_commit_opts` resolution the tap/winget/krew publishers apply.
pub(crate) fn resolve_commit_identity(
    ctx: &Context,
    cfg: &HomebrewCoreConfig,
    log: &StageLogger,
) -> Result<Option<(String, String)>> {
    let Some(ca) = cfg.commit_author.as_ref() else {
        return Ok(None);
    };
    let opts = crate::util::resolve_commit_opts(ctx, Some(ca), log)?;
    if opts.use_github_app_token {
        return Ok(None);
    }
    Ok(opts.author_name.zip(opts.author_email))
}

/// The bump branch name for one formula + version.
pub(crate) fn bump_branch(formula: &str, version: &str) -> String {
    format!("bump-{}-{}", formula, version)
}

/// The default commit message / PR title: `<formula> <version>` — the form
/// homebrew-core's CI expects for version bumps.
pub(crate) fn resolve_commit_message(
    ctx: &Context,
    cfg: &HomebrewCoreConfig,
    formula: &str,
    version: &str,
) -> Result<String> {
    match cfg.commit_msg_template.as_deref().filter(|t| !t.is_empty()) {
        Some(raw) => ctx
            .render_template(raw)
            .context("homebrew-core: render commit_msg_template"),
        None => Ok(format!("{} {}", formula, version)),
    }
}
