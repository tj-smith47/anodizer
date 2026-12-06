use super::*;
use anodizer_core::artifact::Artifact;
use anodizer_core::config::{Config, GitHubConfig};
use anodizer_core::context::Context;
use anodizer_core::git;
use anodizer_core::log::StageLogger;
use anodizer_core::scm::{self, ScmTokenType};
use anyhow::{Context as _, Result};
use std::path::{Path, PathBuf};

/// Auto-infer `project_name` from the `Cargo.toml` in `root`, the
/// repository the config belongs to ([`config_root`]), when the config sets
/// none.
///
/// Every pipeline command (release, build, check, continue) resolves the
/// project name through this one reader, so a run started from another
/// directory names the project it releases.
pub fn infer_project_name(config: &mut Config, log: &StageLogger, root: &Path) {
    if !config.project_name.is_empty() {
        return;
    }
    if let Ok(cargo_toml) = std::fs::read_to_string(root.join("Cargo.toml"))
        && let Ok(doc) = cargo_toml.parse::<toml_edit::DocumentMut>()
        && let Some(name) = doc
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
    {
        config.project_name = name.to_string();
        log.verbose(&format!("inferred project_name '{}' from Cargo.toml", name));
    }
}

/// The repository a config file belongs to: its directory (canonicalized),
/// or the current directory for a bare file name. Every git read a command
/// makes before its context exists (the origin remote, the tags at HEAD)
/// reads this directory, so a run started from another directory, or from
/// inside another repository, reads the repository it releases.
pub(crate) fn config_root(config_path: &Path) -> std::path::PathBuf {
    crate::commands::release::resolve_project_root(config_path)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// Make a `-f` run behave as if it were started in its config's directory.
///
/// When `config` names a file that exists, the process moves into the
/// file's directory and the path comes back absolute, so every relative
/// path the config names (its `dist:`, crate paths, globs) is read against
/// the repository the config belongs to. A path flag was already made
/// absolute against the directory the command was typed in when it was
/// parsed ([`anodizer_core::path_util::absolute_from_caller`]), so it still
/// names the file the operator meant. A path that does not exist is returned unchanged, so
/// the command that needs it fails on it with its own message.
pub fn enter_config_root(config: Option<std::path::PathBuf>) -> Result<Option<std::path::PathBuf>> {
    let Some(path) = config else {
        return Ok(None);
    };
    if !path.is_file() {
        return Ok(Some(path));
    }
    let absolute = std::path::absolute(&path).with_context(|| {
        format!(
            "resolve the config path {}",
            anodizer_core::path_util::display_as_typed(&path)
        )
    })?;
    // `other/../s1/.anodizer.yaml` enters `s1`, never `other/../s1`, so every
    // path printed under the config's directory reads without the detour. A
    // `..` past a symlink names another directory by text than on disk; then
    // the path the filesystem resolves is entered.
    let normal = anodizer_core::path_util::lexically_normal(&absolute);
    let same_file = |a: &Path, b: &Path| matches!((anodizer_core::path_util::canonicalize(a), anodizer_core::path_util::canonicalize(b)), (Ok(x), Ok(y)) if x == y);
    let absolute = if same_file(&normal, &absolute) {
        normal
    } else {
        anodizer_core::path_util::canonicalize(&absolute).with_context(|| {
            format!(
                "resolve the config path {}",
                anodizer_core::path_util::display_as_typed(&path)
            )
        })?
    };
    if let Some(dir) = absolute.parent() {
        anodizer_core::path_util::record_caller_dir();
        anodizer_core::path_util::record_entered_dir(dir);
        std::env::set_current_dir(dir).with_context(|| {
            format!(
                "enter the config's directory {}",
                anodizer_core::path_util::display_as_typed(dir)
            )
        })?;
    }
    Ok(Some(absolute))
}

/// Build a command's context rooted at the repository its config belongs to.
///
/// Every command's context is built here, so `Context::project_dir` names
/// the config's directory for every command, not only `release`.
pub(crate) fn command_context(
    config: Config,
    mut opts: anodizer_core::context::ContextOptions,
    root: &Path,
) -> Context {
    if opts.project_root.is_none() {
        opts.project_root = Some(root.to_path_buf());
    }
    Context::new(config, opts)
}

/// [`config_root`] of the config `config_override` names, or of the one the
/// search finds; the current directory when there is none, since the
/// command that needs the config then fails on it with its own message.
pub(crate) fn config_root_for(config_override: Option<&Path>) -> std::path::PathBuf {
    crate::pipeline::find_config_with_logger(config_override, None)
        .map(|path| config_root(&path))
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
}

/// Fill the repository identity of every crate's `release:` block from the
/// `origin` git remote.
///
/// An absent `github:` block is created from a github.com remote, or from a
/// remote on the host `github_urls.api` names. A `github:` / `gitlab:` /
/// `gitea:` block that names only `token` (or leaves `owner` / `name` empty)
/// has the empty fields filled from the remote and keeps its token, but only
/// from a remote whose host belongs to that forge: github.com (or the
/// `github_urls.api` host), gitlab.com (or the `gitlab_urls.api` host), the
/// `gitea_urls.api` host. A `gitlab:` block with an empty owner and a numeric
/// project id or a full path as its name has no namespace to infer and is
/// left as written. A block that still has
/// an empty field is refused; under `snapshot` nothing publishes, so the
/// block is tolerated with a warning and an offline snapshot build still
/// runs.
///
/// The remote is read in `root`, the repository the config belongs to
/// ([`config_root`]), whichever directory the command was started from.
pub fn auto_detect_github(
    config: &mut Config,
    log: &StageLogger,
    snapshot: bool,
    root: &Path,
) -> Result<()> {
    let origin_host = git::detect_origin_remote_host_in(root);
    let forge_hosts = ForgeHosts::from_config(config);
    // Resolved once each: the host-agnostic parse keeps a nested
    // `group/subgroup` owner for gitlab / gitea and reads an Enterprise
    // remote for the `github:` block; the github.com-only parse is what an
    // absent `github:` block has always been filled from.
    let any_slug = git::resolve_repo_slug_in(None, None, root).ok();
    let slug_for = |forge: &str| -> Option<&git::RepoSlug> {
        let expected = forge_hosts.host(forge)?;
        (origin_host.as_deref() == Some(expected)).then_some(any_slug.as_ref()?)
    };
    let slugs = RemoteSlugs {
        github: if forge_hosts.github_is_enterprise {
            slug_for("github").cloned()
        } else {
            git::resolve_github_slug_in(None, None, root).ok()
        },
        gitlab: slug_for("gitlab").cloned(),
        gitea: slug_for("gitea").cloned(),
    };
    // Raw chained iteration: this is a mutation pass and `crate_universe()`
    // only hands out shared borrows. Filling every entry
    // as written (shadowed ones included) is also correct here since dedup
    // happens at read time.
    let crates_iter = config.crates.iter_mut().chain(
        config
            .workspaces
            .iter_mut()
            .flatten()
            .flat_map(|w| w.crates.iter_mut()),
    );
    for crate_cfg in crates_iter {
        let Some(ref mut release) = crate_cfg.release else {
            continue;
        };
        if release.github.is_none()
            && slugs.github.is_none()
            && release.gitlab.is_none()
            && release.gitea.is_none()
        {
            log.warn("could not auto-detect GitHub repo from git remote");
        }
        slugs.fill(release);
        for (forge, block) in [
            ("github", release.github.as_ref()),
            ("gitlab", release.gitlab.as_ref()),
            ("gitea", release.gitea.as_ref()),
        ] {
            let Some(block) = block else {
                continue;
            };
            if anodizer_core::download_url::is_gitlab_project_id(forge, &block.owner, &block.name) {
                continue;
            }
            // A remote on the forge's own host that the slug parser could not
            // read is a remote that could not supply the fields, so the
            // refusal names the host only when it is another forge's.
            let foreign_host = origin_host
                .as_deref()
                .filter(|host| Some(*host) != forge_hosts.host(forge));
            let Some(message) = unfilled_block_refusal(
                &crate_cfg.name,
                forge,
                &block.owner,
                &block.name,
                foreign_host,
            ) else {
                continue;
            };
            if snapshot {
                log.warn(&message);
                continue;
            }
            anyhow::bail!(message);
        }
    }
    // A workspace overlay applied before this pass recorded the repository's
    // crates with their blocks as written. The record decides which tracks
    // share a release repository, so a track that leaves `github:` to the
    // remote must carry the detected repository there too. Each of these
    // crates is either in `crates` above, where it was reported, or outside
    // this run, so the record is filled without a second report.
    for crate_cfg in config.repository_crates.iter_mut().flatten() {
        if let Some(release) = crate_cfg.release.as_mut() {
            slugs.fill(release);
        }
    }
    Ok(())
}

/// The repository each forge's block is filled from, read from the `origin`
/// remote when its host is that forge's.
struct RemoteSlugs {
    github: Option<git::RepoSlug>,
    gitlab: Option<git::RepoSlug>,
    gitea: Option<git::RepoSlug>,
}

impl RemoteSlugs {
    /// Create an absent `github:` block from the remote and fill the empty
    /// `owner` / `name` of every forge block that names a repository.
    fn fill(&self, release: &mut anodizer_core::config::ReleaseConfig) {
        if release.github.is_none()
            && let Some(slug) = &self.github
        {
            release.github = Some(GitHubConfig {
                owner: slug.owner().to_string(),
                name: slug.name().to_string(),
                token: None,
            });
        }
        for (forge, block, slug) in [
            ("github", release.github.as_mut(), self.github.as_ref()),
            ("gitlab", release.gitlab.as_mut(), self.gitlab.as_ref()),
            ("gitea", release.gitea.as_mut(), self.gitea.as_ref()),
        ] {
            let Some(block) = block else {
                continue;
            };
            if anodizer_core::download_url::is_gitlab_project_id(forge, &block.owner, &block.name) {
                continue;
            }
            fill_empty_repo_fields(block, slug);
        }
    }
}

/// The host each forge's block may be filled from. `None` for gitea without
/// `gitea_urls.api`: gitea has no canonical public host.
struct ForgeHosts {
    github: String,
    github_is_enterprise: bool,
    gitlab: String,
    gitea: Option<String>,
}

impl ForgeHosts {
    fn from_config(config: &Config) -> Self {
        let api_host = |api: Option<&str>| api.and_then(git::remote_host);
        let github_api = api_host(config.github_urls.as_ref().and_then(|u| u.api.as_deref()))
            .filter(|host| !anodizer_core::github_host::is_github_com(host));
        Self {
            github_is_enterprise: github_api.is_some(),
            github: github_api
                .unwrap_or_else(|| anodizer_core::github_host::GITHUB_HOST.to_string()),
            gitlab: api_host(config.gitlab_urls.as_ref().and_then(|u| u.api.as_deref()))
                .unwrap_or_else(|| "gitlab.com".to_string()),
            gitea: api_host(config.gitea_urls.as_ref().and_then(|u| u.api.as_deref())),
        }
    }

    fn host(&self, forge: &str) -> Option<&str> {
        match forge {
            "github" => Some(&self.github),
            "gitlab" => Some(&self.gitlab),
            _ => self.gitea.as_deref(),
        }
    }
}

/// The refusal for a block whose `owner` / `name` the remote could not fill,
/// naming the fields that are empty; `None` when both are set. Given the
/// host of an `origin` remote that is not this forge's, the sentence names
/// that host and the `<forge>_urls.api` override that would make it this
/// forge's.
fn unfilled_block_refusal(
    crate_name: &str,
    forge: &str,
    owner: &str,
    name: &str,
    origin_host: Option<&str>,
) -> Option<String> {
    let (missing, pronoun, remedy) = match (owner.trim().is_empty(), name.trim().is_empty()) {
        (false, false) => return None,
        (true, true) => (
            "owner and name",
            "them",
            format!("release.{forge}.owner and release.{forge}.name"),
        ),
        (true, false) => ("owner", "it", format!("release.{forge}.owner")),
        (false, true) => ("name", "it", format!("release.{forge}.name")),
    };
    Some(match origin_host {
        Some(host) => format!(
            "crate '{crate_name}': release.{forge} leaves {missing} empty and the `origin` \
             remote's host '{host}' is not the {forge} host: set {remedy}, or set \
             {forge}_urls.api to the remote's host"
        ),
        None => format!(
            "crate '{crate_name}': release.{forge} leaves {missing} empty and the `origin` \
             remote could not supply {pronoun}: set {remedy} or add an `origin` remote"
        ),
    })
}

fn fill_empty_repo_fields(block: &mut GitHubConfig, slug: Option<&git::RepoSlug>) {
    let Some(slug) = slug else {
        return;
    };
    if block.owner.trim().is_empty() {
        block.owner = slug.owner().to_string();
    }
    if block.name.trim().is_empty() {
        block.name = slug.name().to_string();
    }
}

/// Perform the standard context setup sequence shared by all pipeline commands.
///
/// This encapsulates the boilerplate that every pipeline entry point
/// (release, publish, announce, continue) must run after constructing a
/// `Context`:
///   1. Resolve SCM token type from config/environment
///   2. Populate time template variables
///   3. Populate runtime template variables (host OS/arch + rustc version)
///   4. Load environment variables and `.env` files
///   5. Resolve git context (tag discovery, git info)
pub fn setup_context(ctx: &mut Context, config: &Config, log: &StageLogger) -> Result<()> {
    resolve_scm_token_type(ctx, config)?;
    ctx.populate_time_vars()?;
    ctx.populate_runtime_vars();
    // Default the `IsPrepare` template var to `"false"` for every
    // command that flows through `setup_context`. The release command
    // overrides this when `--prepare` is passed (see
    // `commands/release/mod.rs`). Setting it unconditionally avoids a
    // "missing key" footgun in user templates that branch on
    // `{{ if IsPrepare }}`.
    ctx.template_vars_mut().set_bool("IsPrepare", false);
    setup_env(ctx, config, log)?;
    resolve_git_context(ctx, config, log)?;
    Ok(())
}

/// The forge a run releases to, in the order the release docs give:
/// `release.provider`, `force_token`, `ANODIZER_FORCE_TOKEN` /
/// `GORELEASER_FORCE_TOKEN`, a GitLab token, a Gitea token, then the release
/// blocks, then GitHub. `file_tokens` holds the tokens the config's token
/// files carry ([`anodizer_core::config::token_file_tokens`]); a token there
/// counts as the variable it stands for. A token line in a listed env file
/// is not read here.
///
/// The release blocks decide only when no forge variable or token file holds
/// a token: a config whose release blocks name only `gitlab:` (or only
/// `gitea:`) releases there, so a missing token is reported for that forge.
pub(crate) fn detect_forge<E: anodizer_core::env_source::EnvSource + ?Sized>(
    config: &Config,
    env: &E,
    file_tokens: &std::collections::HashMap<String, String>,
) -> ScmTokenType {
    let is_set = |name: &str| {
        env.var(name)
            .as_deref()
            .and_then(anodizer_core::git::non_blank_token)
            .is_some()
            || file_tokens.contains_key(name)
    };
    let env_hint = if is_set("GITLAB_TOKEN") {
        Some("gitlab")
    } else if is_set("GITEA_TOKEN") {
        Some("gitea")
    } else if git::GITHUB_TOKEN_ENV_LADDER.iter().any(|name| is_set(name)) {
        None
    } else {
        release_block_forge(config)
    };

    // Resolution priority: explicit `release.provider:` (cross-platform
    // publishing) > top-level `force_token:` > env-var detection. A project
    // that lives on GitLab but publishes to GitHub declares `provider:
    // github`, and the detection honours it without the user clearing
    // `GITLAB_TOKEN`.
    let provider_force = config.owner_release().and_then(|r| r.provider.clone());
    let force_token = provider_force.or_else(|| resolve_force_token_with_env(config, env));
    scm::resolve_token_type(force_token.as_ref(), env_hint)
}

/// `gitlab` or `gitea` when every release block that names a forge, the
/// top-level one and each crate's, names that one forge only.
fn release_block_forge(config: &Config) -> Option<&'static str> {
    let mut forges = std::collections::BTreeSet::new();
    let universe = config.crate_universe();
    let blocks = config
        .release
        .iter()
        .chain(universe.iter().filter_map(|c| c.release.as_ref()));
    for block in blocks {
        if block.github.is_some() {
            forges.insert("github");
        }
        if block.gitlab.is_some() {
            forges.insert("gitlab");
        }
        if block.gitea.is_some() {
            forges.insert("gitea");
        }
    }
    match forges.into_iter().collect::<Vec<_>>().as_slice() {
        [only @ ("gitlab" | "gitea")] => Some(*only),
        _ => None,
    }
}

/// Resolve the SCM token type and token value from config and environment.
///
/// `ctx.token_type` is [`detect_forge`]: highest first,
/// 1. `release.provider` — the forge the release is published to
/// 2. `config.force_token` — explicit user config (`force_token: gitlab`)
/// 3. `ANODIZER_FORCE_TOKEN` env var — e.g. `github`, `gitlab`, `gitea`
/// 4. `GORELEASER_FORCE_TOKEN` env var — compat fallback
/// 5. Token presence — `GITLAB_TOKEN` → GitLab, `GITEA_TOKEN` → Gitea
/// 6. The release blocks, when no forge token is set anywhere — only
///    `gitlab:` blocks → GitLab, only `gitea:` blocks → Gitea
/// 7. Default — GitHub
///
/// A token file (`env_files.github_token` / `gitlab_token` / `gitea_token`,
/// or the default `~/.config/anodizer/<forge>_token` then
/// `~/.config/goreleaser/<forge>_token`) counts as the variable it stands
/// for in the detection above. A token line in a listed `.env` file does
/// not count there: it never picks the forge.
///
/// It also resolves the token value into `ctx.options.token` (if not already
/// set by a CLI flag), the first that holds a value of:
/// - GitLab: `GITLAB_TOKEN`, the GitLab token file, then a `GITLAB_TOKEN`
///   line in a listed env file
/// - Gitea: `GITEA_TOKEN`, the Gitea token file, then a `GITEA_TOKEN` line
///   in a listed env file
/// - GitHub: `ANODIZER_GITHUB_TOKEN`, `GITHUB_TOKEN`, `GH_TOKEN`, the GitHub
///   token file, then one of those variables as a line in a listed env file
///
/// A line for another forge is ignored. A token file or env file that exists
/// but cannot be read is an error.
pub fn resolve_scm_token_type(ctx: &mut Context, config: &Config) -> Result<()> {
    let file_tokens =
        anodizer_core::config::token_file_tokens(config.env_files.as_ref(), ctx.env_source())
            .map_err(anyhow::Error::msg)?;
    let from_file = |var: &str| file_tokens.get(var).cloned();
    ctx.token_type = detect_forge(config, ctx.env_source(), &file_tokens);

    // Resolve the token value if not already provided via CLI flag. Every
    // source is trimmed here, once, so a blank `--token ""` or `GITLAB_TOKEN=""`
    // (the shape GH Actions gives a missing secret) counts as unset and a
    // pasted trailing newline is never sent.
    ctx.options.token = ctx
        .options
        .token
        .as_deref()
        .and_then(anodizer_core::git::non_blank_token);
    if ctx.options.token.is_none() {
        let env = |var: &str| {
            ctx.env_var(var)
                .as_deref()
                .and_then(anodizer_core::git::non_blank_token)
        };
        ctx.options.token = match ctx.token_type {
            ScmTokenType::GitLab => env("GITLAB_TOKEN").or_else(|| from_file("GITLAB_TOKEN")),
            ScmTokenType::Gitea => env("GITEA_TOKEN").or_else(|| from_file("GITEA_TOKEN")),
            // Route through the canonical resolver so an empty
            // `GITHUB_TOKEN=""` (the shape GH Actions gives a missing secret)
            // falls through to the next source. A GitHub token from a file is
            // held under `GITHUB_TOKEN` and is read only when the whole ladder
            // is unset or blank, so it comes last.
            ScmTokenType::GitHub => {
                anodizer_core::git::resolve_github_token_with_env(None, &|key| ctx.env_var(key))
                    .or_else(|| from_file("GITHUB_TOKEN"))
            }
        };
    }
    if ctx.options.token.is_none() {
        ctx.options.token =
            anodizer_core::config::env_file_token(config.env_files.as_ref(), ctx.token_type)
                .map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

/// Load config, auto-detect GitHub, build a `Context`, and rehydrate
/// artifacts from `dist/` — the shared prelude for the `publish`,
/// `announce`, and (no-`--merge` branch of) `continue` commands.
///
/// Returns `(config, ctx, dist)` so the caller can drive the publish /
/// announce pipeline. `ctx_opts` is assembled by the caller so each
/// command supplies its own `skip_stages` / `merge` / `token` overlay.
///
/// Side effect: emits a `log.status("loaded N artifacts from <dist>")`
/// line after rehydration so the operator sees the artifact count at
/// the same point in every "resume from dist" command.
pub fn init_publish_stage_ctx(
    config_override: Option<&Path>,
    ctx_opts: anodizer_core::context::ContextOptions,
    dist_override: Option<&Path>,
    infer_project: bool,
    log: &StageLogger,
) -> Result<(Config, Context, std::path::PathBuf)> {
    let config_path = crate::pipeline::find_config_with_logger(config_override, Some(log))?;
    // Bare load: the submitter advisories are emitted below once `ctx` carries
    // the `--skip` / `--publishers` selection, so a deselected publisher's
    // advisory is suppressed.
    let mut config = crate::pipeline::load_config(&config_path)?;
    let root = config_root(&config_path);
    if infer_project {
        infer_project_name(&mut config, log, &root);
    }
    auto_detect_github(&mut config, log, false, &root)?;

    let mut ctx = command_context(config.clone(), ctx_opts, &root);
    crate::pipeline::emit_config_advisories_filtered(&config, log, |name| {
        ctx.publisher_deselected(name)
    });
    setup_context(&mut ctx, &config, log)?;

    let dist = dist_override.unwrap_or(&config.dist).to_path_buf();
    load_artifacts_from_dist(&mut ctx, &dist)?;
    log.status(&format!(
        "loaded {} from {}",
        anodizer_core::text::count_noun(ctx.artifacts.all().len(), "artifact", "artifacts"),
        anodizer_core::path_util::display_as_typed(&dist)
    ));

    Ok((config, ctx, dist))
}

/// Build the context for a `--merge`-mode command (`publish --merge`,
/// `announce --merge`, `continue --merge`).
///
/// Merge mode has no `dist/artifacts.json` yet — the per-shard loader
/// (`load_split_contexts_into` / `run_merge`) populates the artifact set
/// from `dist/<subdir>/context.json` files afterward. So the prelude can't
/// reuse [`init_publish_stage_ctx`] (which loads `dist/artifacts.json`);
/// it builds the context manually: find + load config, infer project name,
/// auto-detect GitHub, construct the context, resolve git, and populate the
/// metadata var. Returns `(config, ctx)` for the caller to drive into its
/// merge-specific loader.
pub fn init_merge_stage_ctx(
    config_override: Option<&Path>,
    ctx_opts: anodizer_core::context::ContextOptions,
    log: &StageLogger,
) -> Result<(Config, Context)> {
    let config_path = crate::pipeline::find_config_with_logger(config_override, Some(log))?;
    // Bare load: advisories emitted below once `ctx` carries the selection
    // (see `init_publish_stage_ctx`).
    let mut config = crate::pipeline::load_config(&config_path)?;
    let root = config_root(&config_path);
    infer_project_name(&mut config, log, &root);
    auto_detect_github(&mut config, log, false, &root)?;
    let mut ctx = command_context(config.clone(), ctx_opts, &root);
    crate::pipeline::emit_config_advisories_filtered(&config, log, |name| {
        ctx.publisher_deselected(name)
    });
    setup_context(&mut ctx, &config, log)?;
    ctx.populate_metadata_var()?;
    Ok((config, ctx))
}

/// Load artifacts from dist/artifacts.json into the context's artifact registry.
/// Used by `publish` and `announce` commands that run from a completed dist/.
pub fn load_artifacts_from_dist(ctx: &mut Context, dist: &Path) -> Result<()> {
    let artifacts_path = dist.join(anodizer_core::dist::ARTIFACTS_JSON);
    load_artifacts_from_manifest(ctx, dist, &artifacts_path)
}

/// Load artifacts from an explicitly-named manifest path under `dist/`.
/// Split from [`load_artifacts_from_dist`] so a sharded matrix can fold
/// in `artifacts-<shard>.json` files one at a time. `dist` is carried
/// only for the error message (caller-meaningful location).
pub fn load_artifacts_from_manifest(
    ctx: &mut Context,
    dist: &Path,
    manifest_path: &Path,
) -> Result<()> {
    if !manifest_path.exists() {
        anyhow::bail!(
            "no artifacts manifest found at {} (under {}). Run a full release or merge first.",
            anodizer_core::path_util::display_path(manifest_path),
            anodizer_core::path_util::display_as_typed(dist)
        );
    }

    let content = std::fs::read_to_string(manifest_path).with_context(|| {
        format!(
            "read {}",
            anodizer_core::path_util::display_path(manifest_path)
        )
    })?;

    let artifacts = anodizer_core::artifact::ArtifactRegistry::from_artifacts_json(&content)
        .with_context(|| {
            format!(
                "parse {}",
                anodizer_core::path_util::display_path(manifest_path)
            )
        })?;

    // A `--dist` flag arrives absolute while a rewritten manifest names its
    // paths from the project root, so the dist is compared in that form too.
    let project =
        std::path::absolute(ctx.project_dir()).unwrap_or_else(|_| ctx.project_dir().to_path_buf());
    let dist_in_project = dist.strip_prefix(&project).unwrap_or(dist);

    for a in artifacts {
        // Re-anchor `./dist/<rel>` / `dist/<rel>` paths onto the caller-
        // supplied `dist` root. Stored paths reflect the harness worktree's
        // `dist/<file>` shape; per-crate publish-only consumes from
        // `./dist/<crate>/` and would otherwise hit the manifest path
        // verbatim (`./dist/<file>`), missing the `./dist/<crate>/` prefix, and
        // trip `detect_missing_files`. Flat callers (`publish`, `announce`,
        // single-crate `publish-only`) pass `dist=./dist`, so the rewrite
        // is a no-op for them. Paths outside the dist root (raw
        // `.det-tmp/target/...` binaries registered as Binary artifacts) are
        // left alone.
        //
        // A manifest a publish-only run rewrote already names its paths
        // under `dist` itself (`./dist/<crate>/<file>`); those keep their
        // place, or a second run over the same dist would look for
        // `./dist/<crate>/<crate>/<file>`.
        let path_str = a.path.to_string_lossy();
        let rewritten = if let Some(rel) = anodizer_core::dist::under_dist(&a.path, dist)
            .or_else(|| anodizer_core::dist::under_dist(&a.path, dist_in_project))
        {
            dist.join(rel)
        } else if let Some(rel) = anodizer_core::dist::under_dist_resolved(&a.path, dist) {
            // An absolute path that reaches the dist through a symlink (on
            // macOS `/var` and `/tmp`) takes the dist's own spelling, so every
            // later comparison with a path joined onto the dist holds.
            dist.join(rel)
        } else if let Some(rel) = path_str
            .strip_prefix("./dist/")
            .or_else(|| path_str.strip_prefix("dist/"))
        {
            dist.join(rel)
        } else {
            a.path.clone()
        };
        // Cross-shard cross-target artifacts (source archive, install.sh,
        // metadata.json — all `target: None`) appear in every shard's
        // manifest by design and are byte-deduped on disk by
        // `download-artifact merge-multiple`. Adding all N shard entries
        // here would emit N-1 "already registered" warnings per artifact
        // before `dedupe_targetless_duplicates` cleaned them up — noise
        // that doesn't reflect a real problem. Skip-add when the same
        // path is already in the registry and the entry is targetless.
        if a.target.is_none()
            && ctx
                .artifacts
                .all()
                .iter()
                .any(|existing| existing.target.is_none() && existing.path == rewritten)
        {
            continue;
        }
        ctx.artifacts.add(Artifact {
            path: rewritten,
            ..a
        });
    }

    Ok(())
}

/// The directory a version command (`bump`, `tag`, `changelog`,
/// `check version-files`, the release's crate selection) reads its config's
/// paths against: the config's directory ([`config_root_for`]: the
/// `--config` file's directory, else the directory the search finds the
/// config in), absolute.
///
/// Crate `path:` values, `version_files` and changelog paths join to it, as
/// they do for `release`. The Cargo workspace the version writeback rewrites
/// is found from it ([`crate::commands::bump::cargo_edit::load_workspace`]),
/// so a config below its workspace (`crates/.anodizer.yaml`) still bumps the
/// workspace manifest one level up.
pub(crate) fn project_root_for(config_override: Option<&Path>) -> Result<PathBuf> {
    std::path::absolute(config_root_for(config_override))
        .context("failed to resolve the config's directory")
}
