#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use anodizer_core::config::{ForceTokenKind, PrereleaseConfig};
use anodizer_core::context::Context;
use anodizer_core::git;
use anodizer_core::log::{StageLogger, Verbosity};
use anodizer_core::scm::ScmTokenType;
use anyhow::{Context as _, Result};

/// Module-level logger for warnings emitted from helpers (and async upload
/// retry loops) that don't have runtime access to the stage's
/// `ctx.logger("release")`. Carries the `release` stage context so these
/// lines render under the release section header (the per-line tag is gone —
/// format B), keeping them consistent with the rest of the stage's output.
pub(crate) fn release_log() -> StageLogger {
    StageLogger::new("release", Verbosity::Normal)
}

mod forge;
mod forge_rollback;
mod gitea;
mod github;
pub use forge_rollback::in_crate_scope_at;
pub use github::{PublishedAsset, fetch_published_assets};
mod gitlab;
mod live;
mod promote;
pub use promote::{GithubReleasePromoter, preflight as github_promote_preflight};
mod dry_run;
mod entries;
mod flags;
pub use flags::lockstep_latest_owner;
mod preflight;
pub mod publisher;
mod release_body;
mod run;
mod shared;
pub use entries::collect_release_upload_candidates;
pub use preflight::release_preflight;
pub use run::derive_release_urls;

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod tests;

// classify_asset_conflict — shared release-asset overwrite decision

/// The decision for a release asset whose name already exists (or may exist)
/// on the remote, derived from a byte-size probe plus the user's
/// `replace_existing_artifacts` setting.
///
/// This is the single source of truth for the immutable-releases invariant
/// shared by every SCM backend: a **byte-identical** remote asset is a no-op,
/// not an overwrite, so it is skipped REGARDLESS of `replace_existing_artifacts`
/// — the user's flag guards against replacing *different* bytes, never against
/// re-uploading the same bytes. The shared upload loop
/// ([`forge::run_upload_loop`]) acts on these variants directly for the
/// proactive-probe forges (Gitea, GitLab); GitHub applies the same rule
/// reactively via its post-422 `AlreadyExistsAction` projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssetConflict {
    /// Remote asset is present and byte-identical to the local file: skip the
    /// upload (idempotent no-op), independent of the replace flag.
    IdenticalSkip,
    /// Remote asset is present, differs from the local file, and the user
    /// opted into overwrites (`replace_existing_artifacts: true`): delete the
    /// stale asset, then upload.
    ReplaceDiffering,
    /// Remote asset is present, differs from the local file, and overwrites are
    /// forbidden (`replace_existing_artifacts: false`): report the conflict
    /// instead of mutating published bytes.
    ConflictForbidden,
    /// No conflicting remote asset to reconcile: upload as-is.
    NoConflict,
}

/// Classify a release-asset upload against any same-named remote asset.
///
/// `remote_present` is whether a remote asset with the target name exists at
/// all; `remote_size` is its byte size when known (`None` = present but size
/// unreadable). `local_size` is the local file's byte count.
///
/// Pure (no I/O) so the overwrite decision is unit-testable without a live
/// API client. The same-size idempotent skip fires regardless of
/// `replace_existing_artifacts`; a differing remote routes to overwrite when
/// the flag is set and to a forbidden-conflict otherwise. An unknown remote
/// size on a present asset is treated as a mismatch (better to bail/replace
/// than silently keep possibly-wrong bytes).
pub(crate) fn classify_asset_conflict(
    replace_existing_artifacts: bool,
    remote_present: bool,
    remote_size: Option<u64>,
    local_size: u64,
) -> AssetConflict {
    if !remote_present {
        return AssetConflict::NoConflict;
    }
    if remote_size == Some(local_size) {
        return AssetConflict::IdenticalSkip;
    }
    if replace_existing_artifacts {
        AssetConflict::ReplaceDiffering
    } else {
        AssetConflict::ConflictForbidden
    }
}

// retry_upload — shared exponential-backoff retry for upload operations

/// Retry an async upload operation with exponential backoff.
/// 10 attempts, 50ms initial delay, 30s cap.
///
/// # Layering note
///
/// The gitlab/gitea publishers themselves call `retry_http_async_deadline`
/// internally with the user's `Config.retry` policy. Wrapping those
/// already-retrying calls in `retry_upload` (here) produces nested-retry
/// behavior: the inner helper exhausts its policy first, then this outer
/// loop retries up to its own 10 attempts. This is intentional — the
/// per-publisher inner policy gives the user a configurable setting, and the
/// outer loop stays as the safety net — but the two ladders MULTIPLY, so
/// `deadline` (the invocation's wall-clock budget, the same value the inner
/// calls thread) bounds the product. Without it a wedged forge would spend
/// the inner ladder ten times over.
///
/// # Classifier alignment with the inner helpers
///
/// The inner `retry_http_async_deadline` already classifies via
/// [`is_retriable`](anodizer_core::retry::is_retriable)
/// (5xx / 429 / network-substring → retry, 4xx → fast-fail). The outer
/// loop here MUST honor the same classification: blindly retrying every
/// `Err` would amplify a 4xx fast-fail by 10×, defeating the inner's
/// decision. The outer loop re-runs
/// [`is_retriable`](anodizer_core::retry::is_retriable) on the bubbled-up error and
/// `Break` on non-retriable failures, matching the inner's policy and
/// the intended retry envelope.
pub(crate) async fn retry_upload<F, Fut>(
    operation_name: &str,
    deadline: Option<std::time::Instant>,
    log: &anodizer_core::log::StageLogger,
    mut f: F,
) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    use anodizer_core::retry::{RetryLog, RetryPolicy, is_retriable, retry_async_deadline};
    use std::ops::ControlFlow;
    retry_async_deadline(
        RetryLog::new(operation_name, log),
        &RetryPolicy::UPLOAD,
        deadline,
        |_attempt| {
            let fut = f();
            async move {
                match fut.await {
                    Ok(()) => Ok(()),
                    Err(e) if is_retriable(e.as_ref()) => Err(ControlFlow::Continue(e)),
                    Err(e) => Err(ControlFlow::Break(e)),
                }
            }
        },
    )
    .await
    .with_context(|| format!("{operation_name}: retry exhausted"))
}

// download-URL derivation — shared with emission-validate via core

// Moved to `anodizer_core::download_url` so the emission-validate pass
// (stage-publish) can seed the identical derivation before the publisher
// renders run; re-exported here so stage-release call sites keep their paths.
pub(crate) use anodizer_core::download_url::{
    populate_artifact_download_urls, resolve_release_repo,
};

/// The token of a crate's release repository, before the run token: the
/// `token` of its own repository block selected by [`resolve_release_repo`]
/// (`release.github` / `release.gitlab` / `release.gitea`, honoring the
/// `provider` override), else the `token` of another crate whose release
/// block names the same repository on the same forge, the first in
/// [`Config::repository_universe`] order. `Ok(None)` lets the caller fall
/// back to the run token ([`release_run_token`]); [`repository_token`] is
/// the whole order.
///
/// The value may be templated (`{{ .Env.RELEASE_TOKEN }}`) and is rendered
/// through [`release_repo_token`]: the crate's own token that does not render
/// is an error. Another crate's token that does not render is passed over,
/// since that crate's own release reports it.
///
/// [`Config::repository_universe`]: anodizer_core::config::Config::repository_universe
pub(crate) fn resolve_release_token(
    ctx: &Context,
    release_cfg: &anodizer_core::config::ReleaseConfig,
) -> Result<Option<String>> {
    repository_block_token(ctx, release_cfg, ctx.token_type)
}

/// [`repository_token`]'s order for GitHub, as the GitHub Releases and
/// Promote pages list it and the rollback remedy names it.
#[cfg(test)]
pub(crate) use anodizer_core::git::REPOSITORY_TOKEN_ORDER;

/// The token for `release_cfg`'s repository on the forge `token_type`
/// names: its own block's token, else a sibling crate's token for the same
/// repository ([`resolve_release_token`]), else the run token
/// ([`release_run_token`]). The release stage, its preflight, the
/// verify-release lookup and `anodizer promote` all read it.
pub(crate) fn repository_token(
    ctx: &Context,
    release_cfg: &anodizer_core::config::ReleaseConfig,
    token_type: ScmTokenType,
) -> Result<Option<String>> {
    Ok(repository_block_token(ctx, release_cfg, token_type)?
        .or_else(|| release_run_token(ctx, token_type)))
}

/// The token for the GitHub release of `crate_name` on `owner/repo`, in
/// [`anodizer_core::git::REPOSITORY_TOKEN_ORDER`]: the crate's own
/// `release.github.token`, then that of another crate naming the same
/// repository, then the run token. A crate the config no longer names
/// takes the token of any crate releasing to `owner/repo`. A token that
/// does not render is no token here; the release preflight reports it.
pub fn github_release_token(
    ctx: &Context,
    crate_name: &str,
    owner: &str,
    repo: &str,
) -> Option<String> {
    release_token(ctx, ScmTokenType::GitHub, crate_name, owner, repo)
}

/// The token for the `forge` release of `crate_name` on `owner/repo`, in
/// the order [`github_release_token`] reads it on GitHub.
pub(crate) fn release_token(
    ctx: &Context,
    forge: ScmTokenType,
    crate_name: &str,
    owner: &str,
    repo: &str,
) -> Option<String> {
    let forge_key = match forge {
        ScmTokenType::GitHub => "github",
        ScmTokenType::GitLab => "gitlab",
        ScmTokenType::Gitea => "gitea",
    };
    let universe = ctx.config.repository_universe();
    let own = universe
        .iter()
        .find(|c| c.name == crate_name)
        .and_then(|c| c.release.as_ref());
    let naming = || {
        universe
            .iter()
            .filter_map(|c| c.release.as_ref())
            .find(|cfg| {
                release_repo_and_forge(ctx, cfg, forge).is_some_and(|(r, named)| {
                    named == forge_key
                        && r.owner.eq_ignore_ascii_case(owner)
                        && r.name.eq_ignore_ascii_case(repo)
                })
            })
    };
    match own.or_else(naming) {
        Some(cfg) => repository_token(ctx, cfg, forge).ok().flatten(),
        None => release_run_token(ctx, forge),
    }
    .or_else(|| release_run_token(ctx, forge))
}

/// The run token for a release on the forge `token_type` names: `--token`
/// (or the token the run resolved) when the run's forge is that forge, then,
/// for GitHub, `ANODIZER_GITHUB_TOKEN` / `GITHUB_TOKEN` / `GH_TOKEN`. A GitLab
/// or Gitea run token is never sent to GitHub.
pub(crate) fn release_run_token(ctx: &Context, token_type: ScmTokenType) -> Option<String> {
    match token_type {
        ScmTokenType::GitHub => ctx.github_run_or_env_token(),
        _ => (ctx.token_type == token_type)
            .then_some(ctx.options.token.as_deref())
            .flatten()
            .and_then(git::non_blank_token),
    }
}

fn repository_block_token(
    ctx: &Context,
    release_cfg: &anodizer_core::config::ReleaseConfig,
    token_type: ScmTokenType,
) -> Result<Option<String>> {
    let Some((repo, forge)) = release_repo_and_forge(ctx, release_cfg, token_type) else {
        return Ok(None);
    };
    if let Some(token) = release_repo_token(ctx, forge, repo.token.as_deref())? {
        return Ok(Some(token));
    }
    Ok(ctx
        .config
        .repository_universe()
        .into_iter()
        .filter_map(|c| c.release.as_ref())
        .filter_map(|other| release_repo_and_forge(ctx, other, token_type))
        .filter(|(other, other_forge)| {
            *other_forge == forge && other.owner == repo.owner && other.name == repo.name
        })
        .find_map(|(other, other_forge)| {
            release_repo_token(ctx, other_forge, other.token.as_deref())
                .ok()
                .flatten()
        }))
}

/// The repository block `release_cfg` releases to on `token_type`'s forge,
/// and that forge's name as the block's key spells it.
fn release_repo_and_forge(
    ctx: &Context,
    release_cfg: &anodizer_core::config::ReleaseConfig,
    token_type: ScmTokenType,
) -> Option<(anodizer_core::config::ScmRepoConfig, &'static str)> {
    let repo = resolve_release_repo(release_cfg, token_type, ctx)
        .ok()
        .flatten()?;
    let forge = match (&release_cfg.provider, token_type) {
        (Some(ForceTokenKind::GitLab), _) => "gitlab",
        (Some(ForceTokenKind::Gitea), _) => "gitea",
        (None, ScmTokenType::GitLab) if release_cfg.gitlab.is_some() => "gitlab",
        (None, ScmTokenType::Gitea) if release_cfg.gitea.is_some() => "gitea",
        _ => "github",
    };
    Some((repo, forge))
}

/// Render the `token` of the `release.<forge>` block, trimmed.
///
/// The render goes through [`anodizer_core::git::render_secret`]: a template
/// that does not render is an error naming the field in every mode, so the
/// literal template never becomes the bearer credential. A value that renders
/// empty or only whitespace is `None`.
pub(crate) fn release_repo_token(
    ctx: &Context,
    forge: &str,
    raw: Option<&str>,
) -> Result<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let token = anodizer_core::git::render_secret(&format!("release.{forge}.token"), raw, &|s| {
        ctx.render_template(s)
    })?;
    Ok((!token.is_empty()).then_some(token))
}

/// Compose the public release HTML URL for the active SCM provider.
///
/// GitLab omits the `/{owner}` segment when `owner` is empty (a top-level
/// project with no namespace), matching the authoritative
/// [`gitlab::gitlab_release_url`] path. Without this, an empty owner would
/// emit a double-slash `{base}//{repo}/-/releases/{tag}` that diverges from
/// the URL the live create returns. GitHub / Gitea always include the owner
/// segment, mirroring their authoritative composers.
pub(crate) fn compose_release_url(
    token_type: ScmTokenType,
    download_base: &str,
    owner: &str,
    repo: &str,
    tag: &str,
) -> String {
    let base = download_base.trim_end_matches('/');
    match token_type {
        ScmTokenType::GitHub | ScmTokenType::Gitea => {
            format!("{}/{}/{}/releases/tag/{}", base, owner, repo, tag)
        }
        ScmTokenType::GitLab => {
            if owner.is_empty() {
                format!("{}/{}/-/releases/{}", base, repo, tag)
            } else {
                format!("{}/{}/{}/-/releases/{}", base, owner, repo, tag)
            }
        }
    }
}

/// Build the compare URL between two tags on the release forge.
///
/// The web-UI counterpart of [`compose_release_url`], with the same
/// `(token_type, download_base, owner, repo, …)` inputs, so the release page
/// and the release body's `**Full Changelog**` link can never disagree about a
/// host. GitLab omits the `/{owner}` segment when `owner` is empty, matching
/// [`compose_release_url`].
///
/// - GitHub / Gitea: `{base}/{owner}/{repo}/compare/{from}...{to}`
/// - GitLab: `{base}/{owner}/{repo}/-/compare/{from}...{to}`
///
/// Refs are inserted verbatim, not percent-encoded: a monorepo tag
/// (`subproject1/v1.2.3`) must keep its `/` for the forge to resolve the ref,
/// and `+` in a build-metadata tag is a literal in a URL path.
pub(crate) fn compose_compare_url(
    token_type: ScmTokenType,
    download_base: &str,
    owner: &str,
    repo: &str,
    from: &str,
    to: &str,
) -> String {
    let base = download_base.trim_end_matches('/');
    match token_type {
        ScmTokenType::GitHub | ScmTokenType::Gitea => {
            format!("{}/{}/{}/compare/{}...{}", base, owner, repo, from, to)
        }
        ScmTokenType::GitLab => {
            if owner.is_empty() {
                format!("{}/{}/-/compare/{}...{}", base, repo, from, to)
            } else {
                format!("{}/{}/{}/-/compare/{}...{}", base, owner, repo, from, to)
            }
        }
    }
}

// should_mark_prerelease

/// Decide whether the GitHub Release should be marked as a pre-release.
///
/// - `Auto`     – inspect the tag for common pre-release suffixes.
/// - `Bool(b)`  – use the explicit value regardless of the tag.
/// - `None`     – default to `false`.
///
/// # Design note
///
/// A prerelease decision could be made once at config-load time by inspecting
/// the parsed semver's prerelease segment and storing a single flag for the
/// whole release run, so every release in the run shares that one decision.
///
/// Anodizer evaluates per-tag at run time. Each crate in a workspace can
/// have an independent tag with its own prerelease suffix, so a single
/// global decision doesn't translate to the workspace model. For example,
/// a workspace release that bumps `core` to `v1.2.3` and `cli` to
/// `v0.4.0-rc.1` should mark only the `cli` release as prerelease — which
/// only works when the decision is per-tag, not per-run.
pub(crate) fn should_mark_prerelease(config: &Option<PrereleaseConfig>, tag: &str) -> bool {
    match config {
        Some(PrereleaseConfig::Auto) => git::parse_semver_tag(tag)
            .map(|sv| sv.is_prerelease())
            .unwrap_or(false),
        Some(PrereleaseConfig::Bool(b)) => *b,
        None => false,
    }
}

// build_release_body, collect_extra_files, resolve_make_latest,
// resolve_content_source, compose_body_for_mode, build_release_json,
// resolve_release_tag live in `release_body.rs`. Mode-resolution is on
// `ReleaseConfig::resolved_mode` (lazy-defaults policy).

// populate_checksums_var

/// Populate the `{{ .Checksums }}` template variable from the registered
/// `ArtifactKind::Checksum` artifacts.
///
/// # Mode selection
///
/// The release-body description emits two shapes:
///
/// - 0 artifacts → unset / empty string
/// - 1 artifact  → string with the combined file's contents
/// - ≥2 artifacts (split-mode sidecars) → `map[ChecksumOf]contents` so a
///   Tera template can do `{% for k, v in Checksums %}…{% endfor %}`
///
/// Anodizer's workspace model adds a third case:
/// **multiple combined-mode sidecars**, one per crate. The checksum stage
/// marks those with `metadata["combined"] = "true"` (and leaves
/// `ChecksumOf` unset). Without aggregation, the ≥2-artifact branch above
/// would collide every combined file on an empty `ChecksumOf` key, leaking
/// the build host's filesystem layout into release notes and dropping
/// every crate's content except the last. Instead, when every checksum
/// artifact is a combined-mode sidecar, this helper UNIONS all per-crate
/// content lines into a single SHA256SUMS-style block, deduplicated and
/// sorted alphabetically by filename (matching the per-crate sort the
/// checksum stage already applies, and following the convention so a
/// release body templated with `{{ .Checksums }}` renders the full
/// workspace inventory).
///
/// Mixed mode (some combined + some split sidecars) falls back to a map keyed
/// by `ChecksumOf` for every artifact, with the
/// combined files keyed by their artifact `name` since they have no
/// `ChecksumOf`. Mixed mode is unusual but the map shape stays consistent
/// for templates that already iterate with `{% for k, v in Checksums %}`.
/// Read a checksum artifact's contents for the `{{ .Checksums }}` release-body
/// variable. Returns `Ok(None)` ONLY in `--dry-run` when the file is absent:
/// the checksum stage registers the artifact but skips writing it in dry-run
/// (the `(dry-run) combined checksums → …` line), so a missing file there is
/// expected and simply contributes nothing to the preview. In a real run the
/// file must exist and be readable — a `NotFound` (the stage didn't produce
/// what it registered) OR any other read error is a defect that must fail the
/// release, never silently blank the checksums body.
fn read_checksum_artifact(dry_run: bool, path: &std::path::Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if dry_run && e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::Error::new(e)).with_context(|| {
            format!(
                "release: reading checksum artifact {} for the {{{{ .Checksums }}}} release-body variable",
                anodizer_core::path_util::display_path(path)
            )
        }),
    }
}

pub(crate) fn populate_checksums_var(ctx: &mut Context) -> anyhow::Result<()> {
    use anodizer_core::artifact::ArtifactKind;

    let dry_run = ctx.is_dry_run();
    let checksum_artifacts = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    if checksum_artifacts.is_empty() {
        ctx.template_vars_mut().set("Checksums", "");
        return Ok(());
    }

    let is_combined = |a: &&anodizer_core::artifact::Artifact| {
        a.metadata.get("combined").map(|s| s.as_str()) == Some("true")
    };
    let all_combined = checksum_artifacts.iter().all(is_combined);
    let any_split = checksum_artifacts.iter().any(|a| {
        a.metadata
            .contains_key(anodizer_core::dist::CHECKSUM_OF_META)
    });

    if all_combined && !any_split {
        let mut lines: Vec<String> = Vec::new();
        for artifact in &checksum_artifacts {
            let Some(content) = read_checksum_artifact(dry_run, &artifact.path)? else {
                continue;
            };
            for line in content.lines() {
                if !line.is_empty() {
                    lines.push(line.to_string());
                }
            }
        }
        lines.sort_by(|a, b| {
            let name_a = a.split_once("  ").map(|(_, n)| n).unwrap_or(a);
            let name_b = b.split_once("  ").map(|(_, n)| n).unwrap_or(b);
            name_a.cmp(name_b)
        });
        lines.dedup();
        ctx.template_vars_mut().set("Checksums", &lines.join("\n"));
        return Ok(());
    }

    let mut map = serde_json::Map::new();
    for artifact in &checksum_artifacts {
        let key = artifact
            .metadata
            .get(anodizer_core::dist::CHECKSUM_OF_META)
            .cloned()
            .unwrap_or_else(|| artifact.name.clone());
        let Some(content) = read_checksum_artifact(dry_run, &artifact.path)? else {
            continue;
        };
        map.insert(key, serde_json::Value::String(content));
    }
    ctx.template_vars_mut()
        .set_structured("Checksums", serde_json::Value::Object(map));
    Ok(())
}

// ReleaseStage

pub struct ReleaseStage;

#[cfg(test)]
mod asset_conflict_tests {
    //! The shared overwrite classifier consumed by both the GitHub and Gitea
    //! backends. The byte-identical-skip invariant lives here once; the
    //! per-backend projection tests (`spec.rs` / `gitea.rs`) test the mapping
    //! onto their own action enums.
    use super::{AssetConflict, classify_asset_conflict};

    #[test]
    fn absent_remote_is_no_conflict_regardless_of_flag() {
        assert_eq!(
            classify_asset_conflict(false, false, None, 100),
            AssetConflict::NoConflict
        );
        assert_eq!(
            classify_asset_conflict(true, false, None, 100),
            AssetConflict::NoConflict
        );
    }

    #[test]
    fn identical_bytes_skip_regardless_of_flag() {
        // The cardinal invariant: same size = idempotent no-op even when
        // `replace_existing_artifacts: false`.
        assert_eq!(
            classify_asset_conflict(false, true, Some(100), 100),
            AssetConflict::IdenticalSkip
        );
        assert_eq!(
            classify_asset_conflict(true, true, Some(100), 100),
            AssetConflict::IdenticalSkip
        );
    }

    #[test]
    fn differing_bytes_with_replace_allowed_overwrites() {
        assert_eq!(
            classify_asset_conflict(true, true, Some(100), 200),
            AssetConflict::ReplaceDiffering
        );
        // Unknown remote size on a present asset is treated as a mismatch.
        assert_eq!(
            classify_asset_conflict(true, true, None, 200),
            AssetConflict::ReplaceDiffering
        );
    }

    #[test]
    fn differing_bytes_with_replace_forbidden_is_conflict() {
        assert_eq!(
            classify_asset_conflict(false, true, Some(100), 200),
            AssetConflict::ConflictForbidden
        );
        // Present-but-unreadable size + no opt-in: bail rather than mutate.
        assert_eq!(
            classify_asset_conflict(false, true, None, 200),
            AssetConflict::ConflictForbidden
        );
    }
}
