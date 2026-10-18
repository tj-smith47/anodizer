//! Restoring a Docker Hub repository's descriptions on rollback.

use super::{DockerhubTarget, dockerhub_api_base};
use anodizer_core::log::StageLogger;
use anodizer_core::redact::redact_bearer_tokens;
use anodizer_core::retry::{
    RetryLog, RetryPolicy, SuccessClass, retry_http_blocking_best_effort_deadline,
    retry_http_blocking_deadline,
};
use anyhow::{Context as _, Result, anyhow};

/// Re-authenticate to DockerHub and PATCH a single target back to its
/// snapshotted `description` / `full_description`. Used exclusively by
/// `DockerhubPublisher`'s [`Publisher::rollback`](anodizer_core::Publisher::rollback).
///
/// Credentials are re-resolved at rollback time from the injected env
/// source — production wires up [`anodizer_core::ProcessEnvSource`];
/// tests inject a [`anodizer_core::MapEnvSource`] so the missing-env
/// branch can be exercised without mutating the process env. The
/// password value never crosses
/// [`PublishEvidence::extra`](anodizer_core::PublishEvidence::extra). A target
/// whose snapshot was entirely `None` (rare — neither field was
/// readable at publish time) sends nothing and is
/// [`RestoreOutcome::Unrecorded`]: no run can tell what to restore. A repository
/// that answers the PATCH with 404 no longer exists, so the description the
/// release set is gone with it ([`RestoreOutcome::RepositoryGone`]), when
/// [`repository_absence`] can show it.
pub(super) fn restore_dockerhub_target_with_env<E: anodizer_core::EnvSource + ?Sized>(
    client: &reqwest::blocking::Client,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    target: &DockerhubTarget,
    env: &E,
    log: &StageLogger,
) -> Result<RestoreOutcome> {
    let mut patch_body = serde_json::Map::new();
    if let Some(ref d) = target.snapshot_description {
        patch_body.insert(
            "description".to_string(),
            serde_json::Value::String(d.clone()),
        );
    }
    if let Some(ref fd) = target.snapshot_full_description {
        patch_body.insert(
            "full_description".to_string(),
            serde_json::Value::String(fd.clone()),
        );
    }
    if patch_body.is_empty() {
        return Ok(RestoreOutcome::Unrecorded);
    }

    let password = env
        .var(&target.secret_env_var)
        .as_deref()
        .and_then(anodizer_core::git::non_blank_token)
        .ok_or_else(|| {
            anyhow!(
                "dockerhub: env var '{}' is unset or blank; cannot re-authenticate to restore '{}'",
                // not-a-credential: the name of the environment variable the secret is read from
                target.secret_env_var,
                target.target
            )
        })?;

    let login_body = serde_json::json!({
        "username": &target.username,
        "password": password,
    });
    let login_url = format!("{}/v2/users/login/", dockerhub_api_base(env));
    let (_, login_body_text) = retry_http_blocking_deadline(
        RetryLog::new("dockerhub: rollback authenticate", log),
        policy,
        deadline,
        SuccessClass::Strict,
        |_| client.post(&login_url).json(&login_body).send(),
        |status, body| {
            format!(
                "dockerhub: rollback authentication failed (HTTP {status}): {}",
                redact_bearer_tokens(body)
            )
        },
    )?;
    let login_json: serde_json::Value = serde_json::from_str(&login_body_text)
        .context("dockerhub: failed to parse rollback login response")?;
    let token = login_json["token"]
        .as_str()
        .ok_or_else(|| anyhow!("dockerhub: no token in rollback login response"))?;

    let label = format!("dockerhub: rollback PATCH {}", target.target);
    let patched = retry_http_blocking_best_effort_deadline(
        RetryLog::new(&label, log),
        policy,
        deadline,
        SuccessClass::Strict,
        |_| {
            client
                .patch(&target.repo_url)
                .bearer_auth(token)
                .json(&patch_body)
                .send()
        },
        |status, body| {
            format!(
                "dockerhub: rollback PATCH {} failed (HTTP {}): {}",
                target.target,
                status,
                redact_bearer_tokens(body)
            )
        },
    );
    match patched {
        Ok(_) => Ok(RestoreOutcome::Restored),
        Err(e) if anodizer_core::retry::http_status(&e) == 404 => repository_absence(
            client,
            policy,
            deadline,
            target,
            token,
            &dockerhub_api_base(env),
            log,
        ),
        Err(e) => Err(e),
    }
}

/// Read a PATCH's 404 against a GET of the repository with the same token.
/// Docker Hub answers 404 for a private repository the token cannot see as
/// well, so the repository counts as gone only when the GET answers 404 too
/// and the token sees every repository of the namespace: the namespace is
/// the login user's own, or an organization the same token lists the user
/// in as an `Owner` or `Editor` ([`org_role_sees_every_repository`]). A GET
/// that finds the repository is an error.
///
/// Both checks read the user, not the token: Docker Hub's API reports no
/// scope for a personal access token, so a token whose scope reads only
/// public repositories, held by the namespace's user or by an `Owner` or
/// `Editor`, still counts as seeing every repository, and a private
/// repository it cannot see reads as deleted. Restore with a token scoped
/// to read private repositories (Read & Write, or the password) when the
/// namespace holds private repositories.
fn repository_absence(
    client: &reqwest::blocking::Client,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    target: &DockerhubTarget,
    token: &str,
    api_base: &str,
    log: &StageLogger,
) -> Result<RestoreOutcome> {
    let label = format!("dockerhub: rollback GET {}", target.target);
    let read = retry_http_blocking_best_effort_deadline(
        RetryLog::new(&label, log),
        policy,
        deadline,
        SuccessClass::Strict,
        |_| client.get(&target.repo_url).bearer_auth(token).send(),
        |status, body| {
            format!(
                "dockerhub: rollback GET {} failed (HTTP {}): {}",
                target.target,
                status,
                redact_bearer_tokens(body)
            )
        },
    );
    match read {
        Ok(_) => Err(anyhow!(
            "dockerhub: the rollback PATCH of {} answered 404, yet a GET of the repository with \
             the same token finds it",
            target.target
        )),
        Err(e) if anodizer_core::retry::http_status(&e) == 404 => {
            if target.namespace.eq_ignore_ascii_case(&target.username) {
                return Ok(RestoreOutcome::RepositoryGone);
            }
            match org_role_sees_every_repository(
                client, policy, deadline, target, token, api_base, log,
            ) {
                Ok(()) => Ok(RestoreOutcome::RepositoryGone),
                Err(why) => Ok(RestoreOutcome::Unproven(format!(
                    "the namespace '{}' is not the login user '{}', and {why}",
                    target.namespace, target.username
                ))),
            }
        }
        Err(e) => Ok(RestoreOutcome::Unproven(format!(
            "reading the repository with the same token failed ({e:#})"
        ))),
    }
}

/// The organization roles that see every repository of the organization:
/// an `Owner` manages the organization, an `Editor` manages its
/// repositories. A `Member` sees only the repositories its teams grant.
const ORG_ROLES_SEEING_EVERY_REPOSITORY: &[&str] = &["Owner", "Editor"];

/// The most pages of an organization's members read before giving up.
const MAX_MEMBER_PAGES: usize = 100;

/// Proof that the login user sees every repository of the organization
/// `target.namespace`: `GET /v2/orgs/{org}/members` read with the same token
/// to its last page lists the user with a role in
/// [`ORG_ROLES_SEEING_EVERY_REPOSITORY`]. The error says why it could not.
fn org_role_sees_every_repository(
    client: &reqwest::blocking::Client,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    target: &DockerhubTarget,
    token: &str,
    api_base: &str,
    log: &StageLogger,
) -> std::result::Result<(), String> {
    let base = api_base.trim_end_matches('/');
    let mut url = format!(
        "{base}/v2/orgs/{}/members?search={}&page_size=100",
        target.namespace, target.username
    );
    for _ in 0..MAX_MEMBER_PAGES {
        let label = format!("dockerhub: rollback list members of {}", target.namespace);
        let (_, body) = retry_http_blocking_deadline(
            RetryLog::new(&label, log),
            policy,
            deadline,
            SuccessClass::Strict,
            |_| client.get(&url).bearer_auth(token).send(),
            |status, body| {
                format!(
                    "GET /v2/orgs/{}/members answered HTTP {status}: {}",
                    target.namespace,
                    redact_bearer_tokens(body)
                )
            },
        )
        .map_err(|e| {
            format!("reading the organization's members with the same token failed ({e:#})")
        })?;
        let page: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
            format!(
                "GET /v2/orgs/{}/members did not answer JSON ({e})",
                target.namespace
            )
        })?;
        let listed = page["results"].as_array().into_iter().flatten().find(|m| {
            m["username"]
                .as_str()
                .is_some_and(|u| u.eq_ignore_ascii_case(&target.username))
        });
        if let Some(member) = listed {
            let role = member["role"].as_str().unwrap_or("no role");
            return if ORG_ROLES_SEEING_EVERY_REPOSITORY.contains(&role) {
                Ok(())
            } else {
                Err(format!(
                    "the organization lists the user as {role}, which sees only the repositories \
                     its teams grant"
                ))
            };
        }
        match page["next"].as_str() {
            Some(next) if next.starts_with(&format!("{base}/")) => url = next.to_string(),
            Some(_) => {
                return Err(format!(
                    "GET /v2/orgs/{}/members named a next page on another host",
                    target.namespace
                ));
            }
            None => {
                return Err(format!(
                    "GET /v2/orgs/{}/members with the same token does not list the user",
                    target.namespace
                ));
            }
        }
    }
    Err(format!(
        "GET /v2/orgs/{}/members still had pages after {MAX_MEMBER_PAGES}",
        target.namespace
    ))
}

/// What restoring one Docker Hub target did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RestoreOutcome {
    /// The recorded descriptions were written back.
    Restored,
    /// The repository no longer exists, and the release's description with it.
    RepositoryGone,
    /// The PATCH and a GET of the repository answered 404, which cannot
    /// tell a deleted repository from one the token cannot see; the reason.
    Unproven(String),
    /// The record holds no earlier description to write back.
    Unrecorded,
}
