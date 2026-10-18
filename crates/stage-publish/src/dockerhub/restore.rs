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
/// [`repository_absence`] can show it from the repository's visibility: as a
/// GET with the rollback token reads it before the PATCH, else as the run
/// recorded it.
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

    let visibility = live_visibility(client, policy, deadline, target, token, log);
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
        Err(e) if anodizer_core::retry::http_status(&e) == 404 => {
            repository_absence(client, policy, deadline, target, token, visibility, log)
        }
        Err(e) => Err(e),
    }
}

/// Where the visibility a 404 is read against came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Visibility {
    /// A GET with the rollback token, before the PATCH, read `is_private`.
    Live(bool),
    /// The token could not read the repository; the run record's answer.
    Recorded(Option<bool>),
}

/// The repository's visibility now, read with the rollback token before the
/// PATCH: a 200 carrying `is_private` is the live answer, so a repository
/// made private since the release is not counted gone; anything else (a
/// 404 or 403 the token cannot get past, a failed read) falls back to what
/// the run recorded.
fn live_visibility(
    client: &reqwest::blocking::Client,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    target: &DockerhubTarget,
    token: &str,
    log: &StageLogger,
) -> Visibility {
    let label = format!("dockerhub: rollback visibility GET {}", target.target);
    let read = retry_http_blocking_deadline(
        RetryLog::new(&label, log),
        policy,
        deadline,
        SuccessClass::Strict,
        |_| client.get(&target.repo_url).bearer_auth(token).send(),
        |status, body| {
            format!(
                "dockerhub: rollback visibility GET {} failed (HTTP {}): {}",
                target.target,
                status,
                redact_bearer_tokens(body)
            )
        },
    );
    read.ok()
        .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(&body).ok())
        .and_then(|json| json.get("is_private").and_then(serde_json::Value::as_bool))
        .map_or(
            Visibility::Recorded(target.repository_private),
            Visibility::Live,
        )
}

/// Read a PATCH's 404 against a GET of the repository with the same token.
/// Docker Hub answers 404 for a private repository the token cannot see as
/// well as for a deleted one, so the repository counts as gone only when the
/// GET answers 404 too and the repository was public: as the GET before the
/// PATCH read it, or, when the token could not read it, as the run record
/// says the release read it (`repository_private: Some(false)`): any token
/// sees a public repository. A repository private by either answer, or a
/// record written before anodizer kept the visibility, leaves absence
/// unproven. A GET that finds the repository is an error.
fn repository_absence(
    client: &reqwest::blocking::Client,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    target: &DockerhubTarget,
    token: &str,
    visibility: Visibility,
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
        Err(e) if anodizer_core::retry::http_status(&e) == 404 => Ok(match visibility {
            Visibility::Live(false) | Visibility::Recorded(Some(false)) => {
                RestoreOutcome::RepositoryGone
            }
            Visibility::Live(true) => RestoreOutcome::Unproven(
                "a GET with the same token before the PATCH read the repository as private, \
                     and Docker Hub answers a GET of a private repository the token cannot see \
                     with 404 as well"
                    .to_string(),
            ),
            Visibility::Recorded(Some(true)) => RestoreOutcome::Unproven(
                "the release recorded the repository as private, and Docker Hub answers a \
                     GET of a private repository the token cannot see with 404 as well"
                    .to_string(),
            ),
            Visibility::Recorded(None) => RestoreOutcome::Unproven(
                "the run record holds no visibility for the repository (written before \
                     anodizer recorded it), so the 404 may be a private repository the token \
                     cannot see"
                    .to_string(),
            ),
        }),
        Err(e) => Ok(RestoreOutcome::Unproven(format!(
            "reading the repository with the same token failed ({e:#})"
        ))),
    }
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
