//! The gh a rollback runs for the GitHub release at a tag.

use anodizer_core::config::Config;
use anodizer_core::context::Context;
use anodizer_core::git::{GhCli, ReleaseRemote};
use std::path::Path;

/// Where a rollback's gh for a tag's release comes from.
///
/// A bare [`Path`] is a gh for github.com that reads its own token. A
/// [`RollbackGh`] is the gh for the repository the config names: pointed
/// at the host of `github_urls.api` and handed the token the release took
/// ([`anodizer_core::git::REPOSITORY_TOKEN_ORDER`]).
pub(super) trait TagGh {
    /// The gh for the release at `tag` on `owner/repo`.
    fn for_tag(&self, owner: &str, repo: &str, tag: &str) -> GhCli;
    /// Whether the releases live on a GitHub Enterprise Server, whose
    /// remote is read by its own host.
    fn enterprise(&self) -> bool {
        false
    }
    /// The release remote and repository the config names, resolved once
    /// for the tag delete, the revert push and the release lookup.
    fn release_remote(&self) -> Option<&ReleaseRemote> {
        None
    }
}

impl TagGh for Path {
    fn for_tag(&self, _owner: &str, _repo: &str, _tag: &str) -> GhCli {
        GhCli::for_urls(self, None)
    }
}

impl TagGh for std::path::PathBuf {
    fn for_tag(&self, owner: &str, repo: &str, tag: &str) -> GhCli {
        self.as_path().for_tag(owner, repo, tag)
    }
}

/// The gh for the releases of the repository a rollback's config names.
pub(super) struct RollbackGh<'a> {
    program: &'a Path,
    config: &'a Config,
    ctx: std::cell::RefCell<Option<Context>>,
    remote: ReleaseRemote,
}

impl<'a> RollbackGh<'a> {
    /// The gh `program` for `config`'s releases. The run token is read as a
    /// release reads it, token files included; a token file that cannot be
    /// read leaves gh to its own token.
    pub(super) fn new(program: &'a Path, config: &'a Config, root: &Path) -> Self {
        let mut ctx = crate::commands::helpers::command_context(
            config.clone(),
            anodizer_core::context::ContextOptions::default(),
            root,
        );
        let ctx = crate::commands::helpers::resolve_scm_token_type(&mut ctx, config)
            .ok()
            .map(|()| ctx);
        Self {
            program,
            config,
            ctx: std::cell::RefCell::new(ctx),
            remote: anodizer_core::git::release_remote_choice_in(root, config),
        }
    }
}

impl TagGh for RollbackGh<'_> {
    fn for_tag(&self, owner: &str, repo: &str, tag: &str) -> GhCli {
        let gh = GhCli::for_urls(self.program, self.config.github_urls.as_ref());
        let mut slot = self.ctx.borrow_mut();
        let Some(ctx) = slot.as_mut() else {
            return gh;
        };
        let crate_name = super::registry_probe::crates_versioned_by_tag(self.config, tag)
            .first()
            .map(|(c, _)| c.name.clone())
            .unwrap_or_default();
        // The token templates render as they did for the release: in the
        // crate's scope at the tag. A tag that is no version of the crate
        // leaves gh to its own token.
        let token = anodizer_stage_release::in_crate_scope_at(ctx, &crate_name, tag, |ctx| {
            anodizer_stage_release::github_release_token(ctx, &crate_name, owner, repo)
        })
        .ok()
        .flatten();
        gh.with_token(token.as_deref())
    }

    fn enterprise(&self) -> bool {
        anodizer_core::git::gh_host_is_enterprise(
            GhCli::for_urls(self.program, self.config.github_urls.as_ref()).host_name(),
        )
    }

    fn release_remote(&self) -> Option<&ReleaseRemote> {
        Some(&self.remote)
    }
}

/// The repository the tag's releases live on, as `(owner, repo)`: the one
/// the config's `release.github` names (rendered), else the `origin`
/// remote's (a github.com remote, or, for releases on an Enterprise Server,
/// a remote on any host). The tags are deleted on the remote the same
/// resolution names, so the release probed and removed is the one on the
/// same repository.
pub(super) fn release_repository<G: TagGh + ?Sized>(
    gh: &G,
    cwd: &Path,
) -> anyhow::Result<(String, String)> {
    let slug = match gh.release_remote() {
        Some(remote) => remote.github_slug_in(cwd, gh.enterprise())?,
        None => ReleaseRemote::named("origin", None).github_slug_in(cwd, gh.enterprise())?,
    };
    Ok((slug.owner().to_string(), slug.name().to_string()))
}
