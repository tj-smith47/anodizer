//! Whether a rollback of the GitHub release publisher can reach a credential
//! for the releases it deletes, read in the order the rollback reads it.

use anodizer_core::context::Context;
use anodizer_core::git::{gh_holds_a_login, gh_token_vars, non_blank_token};
use anodizer_core::scm::ScmTokenType;

use super::{GithubReleaseTarget, collect_release_targets};

/// The credentials each target's rollback reaches, one answer per target:
/// the token the release read (`release.<forge>.token`, another crate's
/// for the same repository, then the run token: `--token`, the forge's
/// variables, the token file). A GitHub release is deleted through gh,
/// which also reads its own variables for the host
/// ([`gh_token_vars`]) and the login `gh auth login` stored.
struct Reach {
    gh: anodizer_core::git::GhCli,
    gh_login: Option<bool>,
}

/// The label when the rollback of a release the config would make has no
/// credential for every target. A target list that does not render leaves
/// the rollback nothing to delete with, so it counts as missing.
pub(super) fn missing_for_config(
    ctx: &Context,
    label: &'static str,
    gh: anodizer_core::git::GhCli,
) -> Option<&'static str> {
    let Ok(targets) = collect_release_targets(ctx) else {
        return Some(label);
    };
    let mut reach = Reach::new(gh);
    (!targets.iter().all(|t| reach.reaches(ctx, t))).then_some(label)
}

/// The label when the rollback of the recorded releases reaches no
/// credential for any of them.
pub(super) fn missing_for_record(
    ctx: &mut Context,
    label: &'static str,
    targets: &[GithubReleaseTarget],
    gh: anodizer_core::git::GhCli,
) -> Option<&'static str> {
    let mut reach = Reach::new(gh);
    // Each target's token is read in the scope of the crate and tag it
    // records, as the rollback reads it; a scope that cannot be entered
    // leaves the rollback no token either.
    let reached = targets.iter().any(|t| {
        crate::forge_rollback::in_recorded_scope(ctx, t, |c| reach.reaches(c, t)).unwrap_or(false)
    });
    (!targets.is_empty() && !reached).then_some(label)
}

impl Reach {
    fn new(gh: anodizer_core::git::GhCli) -> Self {
        Self { gh, gh_login: None }
    }

    /// Whether the rollback of `t` has a credential.
    fn reaches(&mut self, ctx: &Context, t: &GithubReleaseTarget) -> bool {
        let forge = t.forge.unwrap_or(ScmTokenType::GitHub);
        if crate::release_token(ctx, forge, &t.crate_name, &t.owner, &t.repo).is_some() {
            return true;
        }
        if forge != ScmTokenType::GitHub {
            return false;
        }
        let in_gh_variable = gh_token_vars(Some(self.gh.host_name())).iter().any(|v| {
            ctx.env_var(v)
                .as_deref()
                .and_then(non_blank_token)
                .is_some()
        });
        // `gh auth token` is asked once per run of the gate: every GitHub
        // target is on the one host the config names.
        in_gh_variable
            || *self
                .gh_login
                .get_or_insert_with(|| gh_holds_a_login(&self.gh))
    }
}

#[cfg(test)]
mod tests;
