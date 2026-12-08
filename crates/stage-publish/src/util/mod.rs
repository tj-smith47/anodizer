//! Shared helpers for the per-publisher modules in `stage-publish`.
//!
//! Each submodule groups one concern:
//!
//! - [`config`] — config / context lookups & resolution helpers.
//! - [`formats`] — package-format defaults + filename matching.
//! - [`cmd`] — the `run_git_in` git subprocess helpers.
//! - [`clone`] — repo cloning (HTTPS-token + SSH variants + dispatcher).
//! - [`commit`] — `CommitOptions` + `commit_and_push_with_opts`.
//! - [`branch`] — branch resolution + GitHub default-branch lookup.
//! - [`pr`] — PR submission flows (gh CLI + REST API).
//! - [`pr_token`] — the configured pull request token, rendered before the push.
//! - [`attribution`] — published-content attribution strings (PR footers,
//!   generated-file headers).
//! - [`artifacts`] — OS/arch inference + `OsArtifact` + filtering helpers.
//! - [`template`] — `render_url_template` and `render_or_warn`.
//! - [`parallelism`] — shared `ROLLBACK_PARALLELISM` cap for publishers
//!   that fan out per-target rollback work.
//!
//! Per-publisher modules reach these helpers through the `crate::util::IDENT`
//! paths re-exported below.

mod artifacts;
mod attribution;
mod branch;
mod clone;
mod cmd;
mod commit;
mod config;
mod disambiguate;
mod formats;
mod git_revert;
mod github_pr;
mod parallelism;
mod pr;
mod pr_reconcile;
mod pr_submission;
mod pr_token;
#[cfg(test)]
pub(crate) use pr_token::hint_probe;
mod template;

#[cfg(test)]
mod tests;

// External re-export: every caller in this crate that previously wrote
// `crate::util::matches_id_filter` continues to work.
pub(crate) use anodizer_core::artifact::matches_id_filter;
pub(crate) use attribution::{GENERATED_FILE_HEADER, SUBMITTED_BY_FOOTER};

// Public API preserved for external callers. Items with no current
// out-of-`util/` caller are intentionally NOT re-exported here — they
// remain `pub(crate)` inside their submodule and are reachable via
// `crate::util::<submod>::IDENT` if a future caller needs them. Adding
// a re-export trips `unused_imports` warnings under `-D warnings` so
// only the living API is exported.
pub(crate) use artifacts::{
    OsArtifact, filter_by_ids, find_all_platform_artifacts_with_variant,
    find_artifacts_by_os_with_variant,
};
pub(crate) use branch::{resolve_branch, resolve_branch_or_versioned};
pub(crate) use clone::{
    aur_push_git_url, aur_push_git_url_or_else, clone_repo, clone_repo_ssh, clone_repo_with_auth,
    ssh_auth_probe,
};
pub(crate) use cmd::{run_git_in, run_git_in_timeout};
pub(crate) use commit::{CommitOutcome, commit_and_push_with_opts, resolve_commit_opts};
pub(crate) use config::{
    find_crate_in_universe, get_publish_config, render_secret, resolve_artifact_kind,
    resolve_env_token_tracked, resolve_pr_token, resolve_repo_owner_name, resolve_repo_token,
    resolve_secret_name, run_github_token, should_skip_publisher_with_if, should_skip_upload,
    skip_upload_line,
};
pub(crate) use disambiguate::{DisambiguateConfig, disambiguate_by_format};
#[cfg(test)]
pub(crate) use disambiguate::{
    InnerConfig as DisambiguateInnerConfig, disambiguate_by_format_with_sink,
};
pub(crate) use formats::{default_package_formats, format_matches};
pub(crate) use git_revert::RevertTarget;
// `FindPrError` is reached through its `Display` impl only — krew's
// rollback formats `{e}` directly without naming variants. Keeping it
// out of the re-exports honours the "only living API" rule
// in the module rustdoc above.
pub(crate) use github_pr::{
    CloseOutcome, close_pr_via_api_with_env, find_merged_prs_for_head_with_env,
    find_open_pr_numbers_for_head_with_env, find_open_prs_for_head_with_env,
};
pub(crate) use parallelism::{
    fan_out_rollback_jobs, lock_recover, revert_label, revert_summary_line,
    run_revert_targets_parallel, run_token_revert_rollback, token_revert_credentials,
};
pub(crate) use pr::{
    PR_TOKEN_REMEDY, PrOrigin, PrReconcileTarget, PrSubmission, SubmitPrOpts, maybe_submit_pr,
    maybe_submit_pr_with_env, reconcile_open_prs, resolve_upstream_coords,
    submit_pr_via_gh_with_opts, submit_pr_via_gh_with_opts_with_env,
};
pub(crate) use pr_token::{
    PR_TOKEN_ORDER, PUSH_TOKEN_ORDER, TokenSource, configured_pr_token_tracked,
    configured_push_token_tracked, token_order_hint,
};
pub(crate) use template::{
    UrlTarget, guard_no_unrendered, render_or_warn, render_or_warn_with_vars, render_url_template,
    render_url_template_with_ctx, render_url_template_with_ctx_and_artifact,
    render_url_template_with_vars,
};
