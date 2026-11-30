//! Single-asset upload with bounded transient retry.
//!
//! [`upload_release_asset`] is the body of the per-asset task spawned by
//! `run_github_backend`'s parallel upload loop, lifted out of `backend.rs`
//! so the retry/recovery state machine is unit-testable against a scripted
//! HTTP responder (octocrab's `upload_asset(...).send()` issues a real
//! `GET /releases/{id}` + upload POST per attempt, both of which a loopback
//! responder can serve).
//!
//! The retry classes (see [`classify_upload_attempt`]):
//!
//! - `TransientRetry` (5xx / 401 / transport / decode) and `NotFound`
//!   (post-create read-after-write 404) sleep an exponential-backoff slot
//!   and retry, bounded by `max(policy.max_attempts,`
//!   [`MIN_UPLOAD_TRANSIENT_ATTEMPTS`]`)`.
//! - `AlreadyExists` (422) probes the remote asset's size + state and
//!   dispatches skip / bail / delete-and-re-upload (inside the same attempt) via
//!   [`classify_already_exists`]. The re-upload is classified like the first
//!   POST, and a delete that fails is `Fatal`: the release would otherwise
//!   carry another release's bytes under this tag. A PARTIAL asset (GitHub state not
//!   `"uploaded"` — debris from an interrupted prior attempt, e.g. one of
//!   the transient failures above) is always deleted and re-uploaded,
//!   regardless of `replace_existing_artifacts`.
//! - `SecondaryRateLimited` sleeps the dedicated secondary-RL delay;
//!   `PrimaryRateLimited` probes `/rate_limit` and waits for quota.
//! - `Fatal` (remaining 4xx, unknown variants) returns immediately.

use std::sync::Arc;

use anodizer_core::retry::{RetryPolicy, jitter_duration};
use anyhow::{Context as _, Result};

use super::secondary_rate_limit::{RetryAfterCapture, secondary_rl_delay_with_env};
use super::spec::{AlreadyExistsAction, classify_already_exists, upload_retry_locals};
use super::upload_outcome::{UploadAttemptOutcome, classify_upload_attempt};
use super::{
    check_github_rate_limit_with_env, delete_release_asset_by_name, find_release_asset_probe,
    octocrab_retry_cause,
};
use crate::forge::AssetPresence;
use crate::release_log;

/// The GitHub face of the shared upload loop
/// ([`crate::forge::run_upload_loop`]).
///
/// GitHub reconciles same-named assets *reactively*: octocrab's upload POST
/// returns a 422 `already_exists`, and [`upload_release_asset`] probes the
/// size and partial-upload state to skip / bail / delete-and-retry. The probe hook
/// therefore reports [`AssetPresence::Reactive`] so the driver issues no
/// pre-upload HTTP of its own, keeping the historical request sequence
/// byte-for-byte.
pub(crate) struct GithubAssetClient {
    pub octo: Arc<octocrab::Octocrab>,
    pub owner: String,
    pub repo: String,
    pub release_id: u64,
    pub tag: String,
    pub replace_existing_artifacts: bool,
    pub policy: RetryPolicy,
    pub deadline: Option<std::time::Instant>,
    pub retry_after: RetryAfterCapture,
    /// Token forwarded to the primary-rate-limit `/rate_limit` probe.
    pub token: String,
    /// The run's one `/rate_limit` client
    /// ([`rate_limit_client`](super::rate_limit_client)), shared by every
    /// asset.
    pub rate_limit_client: reqwest::Client,
    /// The configured GitHub hosts, so the `/rate_limit` probe asks the API
    /// the assets go to.
    pub github_urls: Option<anodizer_core::config::GitHubUrlsConfig>,
    pub env_source: Arc<dyn anodizer_core::EnvSource>,
    pub log: anodizer_core::log::StageLogger,
}

impl crate::forge::ForgeAssetClient for GithubAssetClient {
    fn forge(&self) -> &'static str {
        "github"
    }

    /// Readiness guard: octocrab's `upload_asset(...).send()` issues a
    /// `GET /releases/{id}` before each upload POST, and right after the
    /// create POST those reads can hit a replica that has not yet observed
    /// the new release. Block once until the release is readable so the
    /// common case never enters that race; a persistent miss returns
    /// `Ok(false)` and the loop proceeds (the per-upload bounded-404 retry
    /// is the backstop).
    async fn before_uploads(&self, _entry_count: usize) -> Result<()> {
        super::lookup::wait_for_release_readable(
            &self.octo,
            &self.owner,
            &self.repo,
            self.release_id,
            &self.log,
        )
        .await
        .map(|_| ())
    }

    async fn probe_asset(&self, _file_name: &str) -> Result<AssetPresence> {
        Ok(AssetPresence::Reactive)
    }

    async fn delete_asset(&self, file_name: &str) -> Result<()> {
        delete_release_asset_by_name(
            &self.octo,
            &self.owner,
            &self.repo,
            self.release_id,
            file_name,
            &self.policy,
            Some(&self.retry_after),
        )
        .await
        .map(|_| ())
    }

    async fn upload_asset(
        &self,
        path: &std::path::Path,
        file_name: &str,
    ) -> Result<crate::forge::UploadOutcome> {
        upload_release_asset(UploadAssetRequest {
            octo: &self.octo,
            owner: &self.owner,
            repo: &self.repo,
            release_id: self.release_id,
            tag: &self.tag,
            path,
            file_name,
            replace_existing_artifacts: self.replace_existing_artifacts,
            policy: &self.policy,
            deadline: self.deadline,
            retry_after: Some(&self.retry_after),
            token: &self.token,
            rate_limit_client: &self.rate_limit_client,
            github_urls: self.github_urls.as_ref(),
            env_source: self.env_source.as_ref(),
        })
        .await
    }
}

/// Guaranteed minimum number of upload attempts for the transient /
/// read-after-write-404 classes, even when the resolved [`RetryPolicy`]
/// caps `max_attempts` at 1 (as stateful modes like `--publish-only` do).
///
/// A 404 from `upload_asset` immediately after the release was created is
/// GitHub's post-create read-after-write replication lag, not a missing
/// release — the asset definitively was not created, so re-issuing the
/// upload is idempotent-safe. Genuinely-missing releases still fail once
/// this minimum is exhausted.
///
/// The minimum is applied as `max(configured_attempts, this)` on the SHARED
/// upload retry loop's iteration cap, so it raises the bound for the whole
/// loop, not just the transient/404 classes. It is the per-class fast-fail
/// arms inside the loop (Fatal / 422-bail) that still terminate on
/// the first attempt — those outcomes never consume the extra iterations
/// this minimum makes available.
///
/// Sourced from the shared [`anodizer_core::retry::IDEMPOTENT_PUT_ATTEMPTS`]
/// so the "3 total attempts" guarantee is single-sourced across every
/// idempotent-upload publisher. This bespoke loop raises an integer cap
/// rather than rebuilding a [`RetryPolicy`], so it cannot use
/// [`RetryPolicy::with_idempotent_minimum`] directly.
pub(crate) const MIN_UPLOAD_TRANSIENT_ATTEMPTS: u32 = anodizer_core::retry::IDEMPOTENT_PUT_ATTEMPTS;

/// Everything one asset upload needs, borrowed from the backend's
/// per-task captures. Grouped so the call site stays readable and the
/// function signature doesn't trip `too_many_arguments`.
pub(crate) struct UploadAssetRequest<'a> {
    pub octo: &'a Arc<octocrab::Octocrab>,
    pub owner: &'a str,
    pub repo: &'a str,
    pub release_id: u64,
    pub tag: &'a str,
    pub path: &'a std::path::Path,
    pub file_name: &'a str,
    pub replace_existing_artifacts: bool,
    pub policy: &'a RetryPolicy,
    pub deadline: Option<std::time::Instant>,
    pub retry_after: Option<&'a RetryAfterCapture>,
    /// Token forwarded to the primary-rate-limit `/rate_limit` probe.
    pub token: &'a str,
    /// The client the `/rate_limit` probe goes through.
    pub rate_limit_client: &'a reqwest::Client,
    /// The configured GitHub hosts the `/rate_limit` probe resolves its API from.
    pub github_urls: Option<&'a anodizer_core::config::GitHubUrlsConfig>,
    pub env_source: &'a dyn anodizer_core::EnvSource,
}

/// Compute the local sha256 digest for the 422 `already_exists` comparison,
/// but ONLY when [`classify_already_exists`] can actually use it: it
/// consults `local_digest` exclusively inside the `remote_size ==
/// Some(local_size)` branch, and only when the remote side ALSO exposes a
/// digest — every other case (`remote_digest_available == false`, or a size
/// mismatch) falls back to the size-only rule and never looks at the
/// digest. Hashing the artifact off disk in those cases is pure waste, and
/// it needlessly widens the Fatal cases: a transient read/permission
/// error while hashing would abort an upload that a size-only comparison
/// would have resolved cleanly.
fn hash_for_already_exists_comparison(
    path: &std::path::Path,
    remote_digest_available: bool,
    remote_size: Option<u64>,
    local_size: u64,
) -> Result<Option<String>> {
    if !remote_digest_available || remote_size != Some(local_size) {
        return Ok(None);
    }
    anodizer_core::hashing::sha256_file(path).map(Some)
}

/// Upload one artifact to the release, retrying transient failures and
/// recovering 422 `already_exists` conflicts (idempotent skip, partial-
/// asset delete-and-retry, or opted-in overwrite).
///
/// Immutable-releases policy: never pre-emptively delete a published
/// asset. The 422 `already_exists` arm probes the asset's size + state
/// and dispatches Skip / Bail / DeleteAndRetry via
/// [`classify_already_exists`] — that is the only delete site for an
/// already-published asset.
///
/// Returns the [`crate::forge::UploadOutcome`] so the shared drain can log
/// an idempotent skip as a skip rather than an upload.
pub(crate) async fn upload_release_asset(
    req: UploadAssetRequest<'_>,
) -> Result<crate::forge::UploadOutcome> {
    let UploadAssetRequest {
        octo,
        owner,
        repo,
        release_id,
        tag,
        path,
        file_name,
        replace_existing_artifacts,
        policy,
        deadline,
        retry_after,
        token,
        rate_limit_client: rate_limit_probe,
        github_urls,
        env_source,
    } = req;

    // Retry parameters come from the resolved policy: `attempts` caps the
    // loop, `delay`/`max_delay` shape the exponential backoff. The loop
    // body is bespoke (resume-stream + 422 already-exists handling); only
    // the knobs are user-configurable. The `>= 1` clamp lives at
    // `RetryConfig::to_policy` (see `RetryPolicy::max_attempts` rustdoc);
    // no additional clamp is needed here.
    let (configured_attempts, initial_retry_delay, max_retry_delay) = upload_retry_locals(policy);
    // The transient / read-after-write-404 classes get a guaranteed minimum
    // of attempts even when stateful modes (e.g. `--publish-only`) resolve
    // `max_attempts` to 1: a single post-create 404 or upload flake is
    // recoverable and must not kill the whole release. The Fatal /
    // 422-bail arms still fast-fail regardless of this minimum.
    let max_upload_attempts = std::cmp::max(configured_attempts, MIN_UPLOAD_TRANSIENT_ATTEMPTS);

    // Terminal failure carried out of the step engine. `Fatal` already holds
    // its fully-contexted error and propagates verbatim (a 422-bail, a 403
    // denial, a failed probe/partial-delete); `Transient` is the last retriable
    // error on an exhausted ladder and picks up the "failed after N attempts"
    // summary at the call site.
    enum UploadFailure {
        Fatal(anyhow::Error),
        Transient(anyhow::Error),
    }

    let desc = format!("upload of '{file_name}'");
    let log = release_log();
    let result = anodizer_core::retry::retry_steps_async(
        anodizer_core::retry::RetryLog::new(&desc, &log),
        max_upload_attempts,
        deadline,
        |attempt| {
            async move {
                use anodizer_core::retry::RetryStep;
                type Step = RetryStep<crate::forge::UploadOutcome, UploadFailure>;

                // Exponential-backoff slot for this attempt (jittered, capped),
                // shared by the transient / read-after-write-404 / delete-retry
                // arms. Routed through `RetryPolicy::delay_for` so the exponent
                // uses the engine's saturating math — a large operator-set
                // `retry.attempts` cannot overflow `2^(attempt-1)` into a panic.
                let exp_backoff = || {
                    jitter_duration(
                        RetryPolicy {
                            max_attempts: max_upload_attempts,
                            base_delay: initial_retry_delay,
                            max_delay: max_retry_delay,
                        }
                        .delay_for(attempt + 1),
                    )
                };

                let data = match std::fs::read(path) {
                    Ok(d) => d,
                    Err(e) => {
                        return Step::Fail(UploadFailure::Fatal(anyhow::Error::new(e).context(
                            format!("release: read artifact {}", anodizer_core::path_util::display_path(path)),
                        )));
                    }
                };
                let local_size = data.len() as u64;

                // The file is re-read per POST rather than cloned: the second
                // POST (after a delete) is rare, and holding two copies of a
                // large artifact doubles the peak memory of every upload task.
                let post = |data: Vec<u8>| async move {
                    octo.repos(owner, repo)
                        .releases()
                        .upload_asset(release_id, file_name, data.into())
                        .send()
                        .await
                };

                let mut result = post(data).await;
                let mut replaced = false;
                loop {
                    break match classify_upload_attempt(&result) {
                    UploadAttemptOutcome::Success => {
                        Step::Done(crate::forge::UploadOutcome::Uploaded(file_name.to_string()))
                    }
                    UploadAttemptOutcome::AlreadyExists => {
                        let err = result.expect_err("AlreadyExists outcome guarantees Err variant");
                        // The re-upload after a delete is classified like the
                        // first POST (a fatal 4xx fails at once, a rate limit
                        // waits its own slot), and `replaced` bounds it to one
                        // per attempt: a second `already_exists` is the asset
                        // reappearing behind an eventually consistent delete,
                        // and the next attempt deletes it again.
                        if replaced {
                            const REAPPEARED: &str = "asset reappeared after its delete and re-upload";
                            return Step::Retry {
                                error: UploadFailure::Transient(
                                    anyhow::anyhow!(err).context(REAPPEARED),
                                ),
                                delay: exp_backoff(),
                                cause: REAPPEARED.to_string(),
                            };
                        }

                        // Probe the remote asset's size + state to distinguish
                        // "same bytes uploaded earlier" (idempotent no-op),
                        // "partial from an interrupted attempt" (always delete +
                        // retry), and "different bytes, user opted out of
                        // overwrites" (unrecoverable). [`classify_already_exists`]
                        // encodes the 422 decision rule.
                        let probe = match find_release_asset_probe(
                            octo, owner, repo, release_id, file_name, policy, retry_after,
                        )
                        .await
                        {
                            Ok(p) => p,
                            Err(e) => {
                                return Step::Fail(UploadFailure::Fatal(e.context(format!(
                                    "release: look up existing asset '{}' on release '{}'",
                                    file_name, tag
                                ))));
                            }
                        };
                        let partial = probe.as_ref().is_some_and(|p| !p.uploaded);

                        // `data` was already moved into the upload request, so
                        // the digest is computed lazily here (re-read from
                        // disk) rather than eagerly on every attempt — only
                        // the 422-already-exists branch ever needs it, and
                        // only when the comparison can actually consult it
                        // (see [`hash_for_already_exists_comparison`]): a
                        // digest-unavailable or size-mismatched probe never
                        // reaches the digest check in
                        // [`classify_already_exists`], so hashing there would
                        // be wasted work AND would needlessly Fatal-fail a
                        // case a size-only comparison could have resolved.
                        let remote_digest_available =
                            probe.as_ref().and_then(|p| p.digest.as_deref()).is_some();
                        let remote_size = probe.as_ref().map(|p| p.size);
                        let local_digest = match hash_for_already_exists_comparison(
                            path,
                            remote_digest_available,
                            remote_size,
                            local_size,
                        ) {
                            Ok(d) => d,
                            Err(e) => {
                                return Step::Fail(UploadFailure::Fatal(e.context(format!(
                                    "release: hash artifact {} for already-exists comparison",
                                    anodizer_core::path_util::display_path(path)
                                ))));
                            }
                        };

                        match classify_already_exists(
                            replace_existing_artifacts,
                            probe,
                            local_size,
                            local_digest.as_deref(),
                        ) {
                            AlreadyExistsAction::SkipIdempotent => {
                                // A prior attempt in this same release already
                                // uploaded byte-identical content. Pure no-op,
                                // regardless of `replace_existing_artifacts`.
                                if remote_digest_available {
                                    release_log().verbose(&format!(
                                        "skipped re-upload of '{file_name}' on release '{tag}' \
                                         (digest verified) — byte-identical content already \
                                         published"
                                    ));
                                } else {
                                    release_log().verbose(&format!(
                                        "skipped re-upload of '{file_name}' on release '{tag}' \
                                         (size-only; remote digest unavailable) — sizes match, \
                                         content not digest-verified"
                                    ));
                                }
                                return Step::Done(crate::forge::UploadOutcome::SkippedIdentical(
                                    file_name.to_string(),
                                ));
                            }
                            AlreadyExistsAction::BailReplaceForbidden => {
                                // `replace_existing_artifacts: false` and the
                                // bytes differ: report the conflict and keep
                                // the existing asset. Unrecoverable.
                                return Step::Fail(UploadFailure::Fatal(
                                    anyhow::anyhow!(err).context(format!(
                                        "release: artifact '{}' already exists on release '{}' \
                                         with different bytes and \
                                         `replace_existing_artifacts: false` forbids overwriting \
                                         (set `release.replace_existing_artifacts: true` to permit \
                                         overwrites)",
                                        file_name, tag
                                    )),
                                ));
                            }
                            AlreadyExistsAction::DeleteAndRetry => {
                                // Fall through to the delete-retry below: either
                                // a partial from an interrupted attempt (always
                                // recoverable) or a size mismatch the user opted
                                // into overwriting via
                                // `replace_existing_artifacts: true`.
                            }
                        }

                        // Delete the conflicting asset and upload again. A
                        // delete that fails is a hard error either way: a
                        // published asset left in place would carry the
                        // previous release's bytes under this tag, and a
                        // partial one is not downloadable at all.
                        match delete_release_asset_by_name(
                            octo, owner, repo, release_id, file_name, policy, retry_after,
                        )
                        .await
                        {
                            Ok(_) => {
                                // Re-upload inside this attempt: the delete is
                                // not a failed upload, so it must not spend one
                                // of the attempts and must still replace the
                                // asset when this attempt is the last one.
                                let data = match std::fs::read(path) {
                                    Ok(d) => d,
                                    Err(e) => {
                                        return Step::Fail(UploadFailure::Fatal(
                                            anyhow::Error::new(e).context(format!(
                                                "release: read artifact {}",
                                                anodizer_core::path_util::display_path(path)
                                            )),
                                        ));
                                    }
                                };
                                result = post(data).await;
                                replaced = true;
                                continue;
                            }
                            Err(del_err) if partial => Step::Fail(UploadFailure::Fatal(
                                del_err.context(format!(
                                    "release: delete partial asset '{}' on release '{}' left by \
                                     an interrupted upload",
                                    file_name, tag
                                )),
                            )),
                            Err(del_err) => Step::Fail(UploadFailure::Fatal(del_err.context(
                                format!(
                                    "release: delete existing asset '{}' on release '{}' before \
                                     replacing it (`replace_existing_artifacts: true`)",
                                    file_name, tag
                                ),
                            ))),
                        }
                    }
                    UploadAttemptOutcome::SecondaryRateLimited => {
                        // Secondary rate-limit (403/429 with GitHub's
                        // secondary-RL body): retry after the dedicated RL slot
                        // (with ±20 % jitter), read through the request-scoped
                        // `env_source` so the
                        // `ANODIZER_GITHUB_SECONDARY_RL_DELAY_SECS` override is
                        // honored without a global-env race between parallel
                        // callers. NOT the primary `check_github_rate_limit`
                        // path — secondary limits are transient burst guards,
                        // not quota exhaustion.
                        let err = result
                            .expect_err("SecondaryRateLimited outcome guarantees Err variant");
                        Step::Retry {
                            error: UploadFailure::Transient(anyhow::anyhow!(err)),
                            delay: jitter_duration(secondary_rl_delay_with_env(
                                retry_after,
                                env_source,
                            )),
                            cause: "GitHub secondary rate limit".to_string(),
                        }
                    }
                    UploadAttemptOutcome::PrimaryRateLimited => {
                        // Primary rate-limit (403/429 without the secondary-RL
                        // body): probe `/rate_limit` and wait for quota inline.
                        // The wait happens inside the probe, so the engine sleep
                        // is zero — just re-attempt once quota is back.
                        let err =
                            result.expect_err("PrimaryRateLimited outcome guarantees Err variant");
                        release_log().status(&format!(
                            "rate limited on upload of '{file_name}', checking rate limits..."
                        ));
                        check_github_rate_limit_with_env(
                            rate_limit_probe,
                            token,
                            100,
                            github_urls,
                            env_source,
                        )
                        .await;
                        Step::Retry {
                            error: UploadFailure::Transient(anyhow::anyhow!(err)),
                            delay: std::time::Duration::ZERO,
                            cause: "primary rate limit (waited for quota reset)".to_string(),
                        }
                    }
                    UploadAttemptOutcome::NotFound => {
                        // octocrab's `upload_asset(...).send()` does a
                        // `GET /releases/{id}` (to read `upload_url`) before the
                        // POST; right after the create that read can hit a GitHub
                        // replica lagging the create, yielding a transient 404.
                        // The asset was definitively not created, so retrying is
                        // idempotent-safe, bounded by `max_upload_attempts` so a
                        // genuinely missing release still fails once exhausted.
                        let err = result.expect_err("NotFound outcome guarantees Err variant");
                        Step::Retry {
                            error: UploadFailure::Transient(anyhow::anyhow!(err)),
                            delay: exp_backoff(),
                            // NotFound is by construction a 404.
                            cause: octocrab_retry_cause(404),
                        }
                    }
                    UploadAttemptOutcome::TransientRetry => {
                        // Transient transport / proxy / auth-flake during upload.
                        // Serde / Json here means GitHub returned a non-JSON body
                        // (typically an nginx/HAProxy 502/503 HTML page) while the
                        // error-mapping expected JSON; 401 is the uploads-endpoint
                        // "Bad credentials" flake: always transient, safe to retry
                        // bounded.
                        let err =
                            result.expect_err("TransientRetry outcome guarantees Err variant");
                        let status = match &err {
                            octocrab::Error::GitHub { source, .. } => source.status_code.as_u16(),
                            _ => 0,
                        };
                        Step::Retry {
                            error: UploadFailure::Transient(anyhow::anyhow!(err)),
                            delay: exp_backoff(),
                            cause: octocrab_retry_cause(status),
                        }
                    }
                    UploadAttemptOutcome::Fatal => {
                        // Non-retryable error: fail immediately. A 403 reaching
                        // this arm carries no rate-limit signal (the classifier
                        // routes rate-limited 403s to the RL arms), so it is an
                        // authorization denial — name the scope the token needs.
                        let status = match &result {
                            Err(octocrab::Error::GitHub { source, .. }) => {
                                source.status_code.as_u16()
                            }
                            _ => 0,
                        };
                        let err = result.expect_err("Fatal outcome guarantees Err variant");
                        Step::Fail(UploadFailure::Fatal(anyhow::anyhow!(err).context(
                            if status == 403 {
                                format!(
                                    "release: upload artifact '{}' to release '{}' — GitHub denied \
                                     the upload (403); verify the token has contents:write on {}/{}",
                                    file_name, tag, owner, repo
                                )
                            } else if (300..400).contains(&status) {
                                // GitHub answers an upload for a renamed or
                                // transferred repository with a redirect
                                // carrying no Location, which reads as a bare
                                // "307 Temporary Redirect" otherwise.
                                format!(
                                    "release: upload artifact '{}' to release '{}' — GitHub \
                                     redirected the upload ({}); the repository {}/{} may have been \
                                     renamed or transferred, update the git remote or \
                                     release.github to its current location",
                                    file_name, tag, status, owner, repo
                                )
                            } else {
                                format!(
                                    "release: upload artifact '{}' to release '{}'",
                                    file_name, tag
                                )
                            },
                        )))
                    }
                    };
                }
            }
        },
    )
    .await;

    match result {
        Ok(disposition) => Ok(disposition),
        // `Fatal` is already fully contexted; propagate verbatim.
        Err(UploadFailure::Fatal(err)) => Err(err),
        // An exhausted transient ladder gets the multi-attempt summary.
        Err(UploadFailure::Transient(err)) => Err(err).with_context(|| {
            format!(
                "release: upload artifact '{}' to release '{}' failed after {} attempts",
                file_name, tag, max_upload_attempts
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    //! Drive the full per-asset retry loop end-to-end against a scripted
    //! loopback responder. octocrab's `upload_asset(...).send()` performs a
    //! real `GET /releases/{id}` (to read `upload_url`) followed by the
    //! upload POST, so each "attempt" consumes two scripted responses; the
    //! GET's release fixture points `upload_url` back at the responder.
    //!
    //! Scripted statuses deliberately avoid 429/5xx so octocrab's internal
    //! tower retry middleware (which transparently retries those) cannot
    //! consume responses out from under the loop-level assertions.
    use super::*;
    use crate::test_support::{build_test_octocrab, test_retry_policy};
    use anodizer_core::test_helpers::responder::spawn_oneshot_http_responder_with;
    use std::net::SocketAddr;
    use std::sync::atomic::Ordering;

    /// Minimal env source for the request struct; the rate-limit arms are
    /// never reached by these scripts.
    struct EmptyEnv;
    impl anodizer_core::EnvSource for EmptyEnv {
        fn var(&self, _key: &str) -> Option<String> {
            None
        }
        fn vars(&self) -> Vec<(String, String)> {
            Vec::new()
        }
    }

    fn http(status_line: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    /// `GET /releases/{id}` fixture whose `upload_url` targets the
    /// responder itself, so the follow-up POST reaches the next scripted
    /// response.
    fn release_json(addr: SocketAddr) -> String {
        let body = format!(
            r#"{{
                "url": "http://{addr}/repos/o/r/releases/7",
                "html_url": "http://{addr}/o/r/releases/tag/v1",
                "assets_url": "http://{addr}/repos/o/r/releases/7/assets",
                "upload_url": "http://{addr}/repos/o/r/releases/7/assets{{?name,label}}",
                "id": 7,
                "node_id": "RE_kwDO",
                "tag_name": "v1",
                "target_commitish": "master",
                "name": "v1",
                "body": null,
                "draft": false,
                "prerelease": false,
                "created_at": "2026-01-01T00:00:00Z",
                "published_at": null,
                "author": null,
                "assets": []
            }}"#
        );
        http("200 OK", &body)
    }

    fn asset_json(addr: SocketAddr, name: &str, size: u64, state: &str) -> String {
        format!(
            r#"{{
                "url": "http://{addr}/repos/o/r/releases/assets/99",
                "browser_download_url": "http://{addr}/o/r/releases/download/v1/{name}",
                "id": 99,
                "node_id": "RA_kwDO",
                "name": "{name}",
                "label": null,
                "state": "{state}",
                "content_type": "application/octet-stream",
                "size": {size},
                "download_count": 0,
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z",
                "uploader": null
            }}"#
        )
    }

    fn uploaded_asset_response(addr: SocketAddr, name: &str, size: u64) -> String {
        http("201 Created", &asset_json(addr, name, size, "uploaded"))
    }

    const BODY_401: &str =
        r#"{"message":"Bad credentials","documentation_url":"https://docs.github.com/rest"}"#;
    const BODY_404: &str = r#"{"message":"Not Found"}"#;
    const BODY_422_ALREADY_EXISTS: &str = r#"{"message":"Validation Failed","errors":[{"resource":"ReleaseAsset","code":"already_exists","field":"name"}]}"#;

    fn write_artifact(dir: &std::path::Path, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, bytes).expect("write artifact fixture");
        p
    }

    async fn run_upload(
        addr: SocketAddr,
        path: &std::path::Path,
        replace_existing_artifacts: bool,
    ) -> Result<crate::forge::UploadOutcome> {
        run_upload_with_env(addr, path, replace_existing_artifacts, &EmptyEnv).await
    }

    /// Like [`run_upload`] but with a caller-supplied [`EnvSource`], so a test
    /// can drive `ANODIZER_GITHUB_SECONDARY_RL_DELAY_SECS` through an injected
    /// [`MapEnvSource`](anodizer_core::MapEnvSource) instead of mutating the
    /// global process env (which races parallel tests).
    async fn run_upload_with_env(
        addr: SocketAddr,
        path: &std::path::Path,
        replace_existing_artifacts: bool,
        env_source: &dyn anodizer_core::EnvSource,
    ) -> Result<crate::forge::UploadOutcome> {
        run_upload_with_policy(
            addr,
            path,
            replace_existing_artifacts,
            env_source,
            test_retry_policy(),
        )
        .await
    }

    async fn run_upload_with_policy(
        addr: SocketAddr,
        path: &std::path::Path,
        replace_existing_artifacts: bool,
        env_source: &dyn anodizer_core::EnvSource,
        policy: anodizer_core::retry::RetryPolicy,
    ) -> Result<crate::forge::UploadOutcome> {
        let octo = build_test_octocrab(addr);
        upload_release_asset(UploadAssetRequest {
            octo: &octo,
            owner: "o",
            repo: "r",
            release_id: 7,
            tag: "v1",
            path,
            file_name: "app.tar.gz",
            replace_existing_artifacts,
            policy: &policy,
            deadline: None,
            retry_after: None,
            token: "test-token",
            rate_limit_client: &crate::github::rate_limit_client().expect("rate-limit client"),
            github_urls: None,
            env_source,
        })
        .await
    }

    // hash_for_already_exists_comparison — the 422-branch hash gate

    #[test]
    fn hash_gate_skips_hashing_when_remote_digest_unavailable() {
        // GitHub served no digest for the existing asset, so
        // `classify_already_exists` can never consult a local digest —
        // hashing would be pure waste AND would needlessly Fatal-fail this
        // case if the read failed. A nonexistent path proves no hash is
        // attempted: the old unconditional `sha256_file` call would return
        // `Err` here.
        let result = hash_for_already_exists_comparison(
            std::path::Path::new("/nonexistent/does-not-exist.tar.gz"),
            false,
            Some(10),
            10,
        );
        assert_eq!(
            result.expect("no hash should be attempted when remote digest is unavailable"),
            None
        );
    }

    #[test]
    fn hash_gate_skips_hashing_when_sizes_differ() {
        // Even with a remote digest available, `classify_already_exists`
        // only consults it inside the `remote_size == local_size` branch —
        // a size mismatch never reaches the digest comparison, so hashing
        // is wasted work (and, on a read failure, a needless Fatal).
        let result = hash_for_already_exists_comparison(
            std::path::Path::new("/nonexistent/does-not-exist.tar.gz"),
            true,
            Some(4),
            10,
        );
        assert_eq!(
            result.expect("no hash should be attempted when sizes differ"),
            None
        );
    }

    #[test]
    fn hash_gate_hashes_when_digest_available_and_sizes_match() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"same-bytes");
        let expected = anodizer_core::hashing::sha256_file(&path).expect("hash fixture");

        let result = hash_for_already_exists_comparison(&path, true, Some(10), 10)
            .expect("hash must succeed when it is actually needed");
        assert_eq!(result, Some(expected));
    }

    #[test]
    fn hash_gate_propagates_read_failure_when_hash_is_actually_needed() {
        // When the comparison genuinely depends on the digest (available +
        // sizes match), a hash-read failure must still be returned — the gate
        // must not silently swallow a real need for the hash.
        let result = hash_for_already_exists_comparison(
            std::path::Path::new("/nonexistent/does-not-exist.tar.gz"),
            true,
            Some(10),
            10,
        );
        assert!(
            result.is_err(),
            "a hash-read failure must propagate when the classification needs the digest"
        );
    }

    #[tokio::test]
    async fn transient_401_then_success_retries_and_succeeds() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // Attempt 1: GET release OK, POST upload -> 401 (the v0.9.0
        // incident's flake). Attempt 2: GET release OK, POST -> 201.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"bytes");
        let (addr, calls) = spawn_oneshot_http_responder_with(|addr| {
            vec![
                release_json(addr),
                http("401 Unauthorized", BODY_401),
                release_json(addr),
                uploaded_asset_response(addr, "app.tar.gz", 5),
            ]
        });

        let result = run_upload(addr, &path, false).await;

        assert_eq!(
            result.expect("401 must retry to success"),
            crate::forge::UploadOutcome::Uploaded("app.tar.gz".to_string()),
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "expected 2 attempts x (GET release + POST upload)"
        );
    }

    #[tokio::test]
    async fn partial_asset_422_deletes_then_reuploads() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // Attempt 1 leaves a partial server-side (401 flake mid-upload);
        // attempt 2's POST is rejected 422 already_exists by the partial.
        // Recovery must: probe (list -> state "starter"), delete (list +
        // DELETE), then re-upload to success inside attempt 2 — all WITHOUT
        // `replace_existing_artifacts`, because a partial is never
        // published content.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"full-content");
        let partial_list = |addr| {
            http(
                "200 OK",
                &format!("[{}]", asset_json(addr, "app.tar.gz", 4, "starter")),
            )
        };
        let (addr, calls) = spawn_oneshot_http_responder_with(|addr| {
            vec![
                // attempt 1
                release_json(addr),
                http("401 Unauthorized", BODY_401),
                // attempt 2
                release_json(addr),
                http("422 Unprocessable Entity", BODY_422_ALREADY_EXISTS),
                // probe list (find_release_asset_probe)
                partial_list(addr),
                // delete: list + DELETE
                partial_list(addr),
                http("204 No Content", ""),
                // re-upload, still attempt 2
                release_json(addr),
                uploaded_asset_response(addr, "app.tar.gz", 12),
            ]
        });

        let result = run_upload(addr, &path, false).await;

        assert_eq!(
            result.expect("partial-asset 422 must delete + re-upload to success"),
            crate::forge::UploadOutcome::Uploaded("app.tar.gz".to_string()),
            "a real re-upload must report Uploaded"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            9,
            "expected 2 attempts (2 GET+POST pairs) + probe list + delete list + DELETE + re-upload GET+POST"
        );
    }

    /// A differing published asset met on the LAST attempt is still replaced:
    /// the delete and the re-upload happen inside that attempt, so the
    /// replacement does not depend on an attempt being left to spend. Two
    /// transient 500s burn attempts 1 and 2 of the 3-attempt minimum; attempt 3
    /// meets the 422, deletes the stale asset and re-uploads to 201.
    #[tokio::test]
    async fn a_differing_asset_is_replaced_inside_the_attempt_that_met_it() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"new-content");
        let stale_list = |addr| {
            http(
                "200 OK",
                &format!("[{}]", asset_json(addr, "app.tar.gz", 4, "uploaded")),
            )
        };
        let (addr, calls) = spawn_oneshot_http_responder_with(|addr| {
            vec![
                // attempt 1
                release_json(addr),
                http("500 Internal Server Error", r#"{"message":"try again"}"#),
                // attempt 2
                release_json(addr),
                http("500 Internal Server Error", r#"{"message":"try again"}"#),
                // attempt 3: the last one the minimum allows
                release_json(addr),
                http("422 Unprocessable Entity", BODY_422_ALREADY_EXISTS),
                // probe list (find_release_asset_probe)
                stale_list(addr),
                // delete: list + DELETE
                stale_list(addr),
                http("204 No Content", ""),
                // re-upload, still attempt 3
                release_json(addr),
                uploaded_asset_response(addr, "app.tar.gz", 11),
            ]
        });
        let policy = anodizer_core::retry::RetryPolicy {
            max_attempts: MIN_UPLOAD_TRANSIENT_ATTEMPTS,
            ..test_retry_policy()
        };

        let result = run_upload_with_policy(addr, &path, true, &EmptyEnv, policy).await;

        assert_eq!(
            result.expect("the replacement on the last attempt must succeed"),
            crate::forge::UploadOutcome::Uploaded("app.tar.gz".to_string()),
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            11,
            "3 GET+POST pairs + probe list + delete list + DELETE + re-upload GET+POST"
        );
    }

    /// The re-upload after a delete is classified like any POST: a 403 with
    /// no rate-limit signal is a denial, so the upload fails on that attempt
    /// with the scope hint and no attempt is spent re-asking.
    #[tokio::test]
    async fn a_fatal_re_upload_fails_at_once_instead_of_retrying() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"new-content");
        let stale_list = |addr| {
            http(
                "200 OK",
                &format!("[{}]", asset_json(addr, "app.tar.gz", 4, "uploaded")),
            )
        };
        let (addr, calls) = spawn_oneshot_http_responder_with(|addr| {
            vec![
                release_json(addr),
                http("422 Unprocessable Entity", BODY_422_ALREADY_EXISTS),
                stale_list(addr),
                stale_list(addr),
                http("204 No Content", ""),
                // re-upload: denied
                release_json(addr),
                http(
                    "403 Forbidden",
                    r#"{"message":"Resource not accessible by integration"}"#,
                ),
            ]
        });

        let err = run_upload(addr, &path, true)
            .await
            .expect_err("a denied re-upload fails the upload");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("GitHub denied the upload (403)") && !msg.contains("failed after"),
            "the denial is reported once, with no retry summary; got: {msg}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            7,
            "nothing is asked after the denied re-upload"
        );
    }

    /// A delete that fails leaves the previous release's bytes under this
    /// tag, so the upload fails instead of continuing past it.
    #[tokio::test]
    async fn a_failed_delete_of_a_differing_asset_fails_the_upload() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"new-content");
        let stale_list = |addr| {
            http(
                "200 OK",
                &format!("[{}]", asset_json(addr, "app.tar.gz", 4, "uploaded")),
            )
        };
        let (addr, calls) = spawn_oneshot_http_responder_with(|addr| {
            vec![
                release_json(addr),
                http("422 Unprocessable Entity", BODY_422_ALREADY_EXISTS),
                stale_list(addr),
                stale_list(addr),
                http(
                    "403 Forbidden",
                    r#"{"message":"Resource not accessible by integration"}"#,
                ),
            ]
        });

        let err = run_upload(addr, &path, true)
            .await
            .expect_err("a failed delete fails the upload");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("delete existing asset 'app.tar.gz' on release 'v1' before replacing it"),
            "the error names the delete; got: {msg}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 5, "no re-upload is attempted");
    }

    /// A published asset that reappears behind an eventually consistent
    /// delete is deleted again on the next attempt, never kept: attempt 1
    /// deletes and re-posts into a second `already_exists`, attempt 2 meets
    /// the asset again, deletes it and uploads.
    #[tokio::test]
    async fn a_reappeared_asset_is_deleted_again_on_the_next_attempt() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"new-content");
        let stale_list = |addr| {
            http(
                "200 OK",
                &format!("[{}]", asset_json(addr, "app.tar.gz", 4, "uploaded")),
            )
        };
        let (addr, calls) = spawn_oneshot_http_responder_with(|addr| {
            vec![
                // attempt 1: POST, probe, delete, re-POST meets the asset again
                release_json(addr),
                http("422 Unprocessable Entity", BODY_422_ALREADY_EXISTS),
                stale_list(addr),
                stale_list(addr),
                http("204 No Content", ""),
                release_json(addr),
                http("422 Unprocessable Entity", BODY_422_ALREADY_EXISTS),
                // attempt 2: the same ladder, and the re-POST is accepted
                release_json(addr),
                http("422 Unprocessable Entity", BODY_422_ALREADY_EXISTS),
                stale_list(addr),
                stale_list(addr),
                http("204 No Content", ""),
                release_json(addr),
                uploaded_asset_response(addr, "app.tar.gz", 11),
            ]
        });

        let result = run_upload(addr, &path, true).await;

        assert_eq!(
            result.expect("the second attempt replaces the reappeared asset"),
            crate::forge::UploadOutcome::Uploaded("app.tar.gz".to_string()),
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            14,
            "two full delete-and-re-upload ladders"
        );
    }

    /// An asset that reappears on every attempt exhausts the budget, and the
    /// terminal error says so: three deletes went through, so a bare
    /// `already_exists` would read as if none had.
    #[tokio::test]
    async fn an_asset_that_keeps_reappearing_fails_naming_the_reappearance() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"new-content");
        let stale_list = |addr| {
            http(
                "200 OK",
                &format!("[{}]", asset_json(addr, "app.tar.gz", 4, "uploaded")),
            )
        };
        let (addr, calls) = spawn_oneshot_http_responder_with(|addr| {
            let mut responses = Vec::new();
            for _ in 0..3 {
                responses.extend([
                    release_json(addr),
                    http("422 Unprocessable Entity", BODY_422_ALREADY_EXISTS),
                    stale_list(addr),
                    stale_list(addr),
                    http("204 No Content", ""),
                    release_json(addr),
                    http("422 Unprocessable Entity", BODY_422_ALREADY_EXISTS),
                ]);
            }
            responses
        });
        let policy = anodizer_core::retry::RetryPolicy {
            max_attempts: MIN_UPLOAD_TRANSIENT_ATTEMPTS,
            ..test_retry_policy()
        };

        let err = run_upload_with_policy(addr, &path, true, &EmptyEnv, policy)
            .await
            .expect_err("the budget runs out");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("failed after 3 attempts")
                && msg.contains("asset reappeared after its delete and re-upload"),
            "the terminal error names the reappearance; got: {msg}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 21, "three full ladders");

        // github.md quotes this error, for its own asset, tag and attempt count.
        let page = anodizer_core::test_helpers::docs_pages::read_docs_page("publish/github.md");
        let quoted = page
            .lines()
            .find(|l| l.contains("asset reappeared after its delete and re-upload"))
            .expect("github.md quotes the reappeared-asset error");
        let expected = quoted
            .trim_end_matches('…')
            .replace("'myapp_1.2.3_linux_amd64.tar.gz'", "'app.tar.gz'")
            .replace("'v1.2.3'", "'v1'")
            .replace("after 10 attempts", "after 3 attempts");
        assert!(
            msg.starts_with(&expected),
            "github.md quotes {quoted}; the upload returns {msg}"
        );
    }

    /// `replace_existing_artifacts: false` deletes nothing: the first 422 on a
    /// differing published asset is the end of the upload, with one POST made.
    #[tokio::test]
    async fn no_replace_makes_one_post_and_deletes_nothing() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"different-content");
        let (addr, calls) = spawn_oneshot_http_responder_with(|addr| {
            vec![
                release_json(addr),
                http("422 Unprocessable Entity", BODY_422_ALREADY_EXISTS),
                http(
                    "200 OK",
                    &format!("[{}]", asset_json(addr, "app.tar.gz", 4, "uploaded")),
                ),
            ]
        });
        let policy = anodizer_core::retry::RetryPolicy {
            max_attempts: MIN_UPLOAD_TRANSIENT_ATTEMPTS,
            ..test_retry_policy()
        };

        let result = run_upload_with_policy(addr, &path, false, &EmptyEnv, policy).await;

        result.expect_err("a differing asset with replace=false must fail");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "one GET + one POST + the probe list; no DELETE and no second POST"
        );
    }

    #[tokio::test]
    async fn identical_published_asset_422_reports_skipped_identical() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // A byte-identical published asset (size matches local) is the
        // idempotent-skip arm: no delete, no re-upload, and the outcome must
        // say "skipped", not "uploaded" — the drain logs it verbatim.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"same-bytes");
        let (addr, calls) = spawn_oneshot_http_responder_with(|addr| {
            vec![
                release_json(addr),
                http("422 Unprocessable Entity", BODY_422_ALREADY_EXISTS),
                // probe list: published asset, size == local (10 bytes)
                http(
                    "200 OK",
                    &format!("[{}]", asset_json(addr, "app.tar.gz", 10, "uploaded")),
                ),
            ]
        });

        let result = run_upload(addr, &path, false).await;

        assert_eq!(
            result.expect("byte-identical 422 must skip idempotently"),
            crate::forge::UploadOutcome::SkippedIdentical("app.tar.gz".to_string()),
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "skip must not delete or re-upload (1 GET + 1 POST + 1 probe list)"
        );
    }

    #[tokio::test]
    async fn fatal_403_names_contents_write_remediation() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // A 403 with no rate-limit signal is an authorization denial: the
        // error must tell the operator which scope to check, on which repo.
        let body_403 = r#"{"message":"Resource not accessible by integration","documentation_url":"https://docs.github.com/rest"}"#;
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"bytes");
        let (addr, calls) = spawn_oneshot_http_responder_with(|addr| {
            vec![release_json(addr), http("403 Forbidden", body_403)]
        });

        let result = run_upload(addr, &path, false).await;

        let err = result.expect_err("signal-less 403 must fail fast");
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("GitHub denied the upload (403)"),
            "403 context must name the denial: {rendered}"
        );
        assert!(
            rendered.contains("verify the token has contents:write on o/r"),
            "403 context must name the missing scope and repo: {rendered}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "fatal 403 must not retry (1 GET + 1 POST)"
        );
    }

    #[tokio::test]
    async fn fatal_307_names_the_moved_repository_and_does_not_retry() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // A renamed or transferred repository answers the upload POST with a
        // 307 carrying no Location and no body. The error must name the
        // repository and the remedy, and the redirect must not be retried.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"bytes");
        let (addr, calls) = spawn_oneshot_http_responder_with(|addr| {
            vec![release_json(addr), http("307 Temporary Redirect", "")]
        });

        let result = run_upload(addr, &path, false).await;

        let err = result.expect_err("a redirected upload must fail fast");
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("GitHub redirected the upload (307)"),
            "307 context must name the redirect: {rendered}"
        );
        assert!(
            rendered.contains(
                "the repository o/r may have been renamed or transferred, update the git \
                 remote or release.github to its current location"
            ),
            "307 context must name the repository and the remedy: {rendered}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a redirect must not retry (1 GET + 1 POST)"
        );
    }

    #[tokio::test]
    async fn a_307_with_a_location_is_not_followed_and_names_the_moved_repository() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // The client's redirect policy does not clone a non-empty request
        // body, so a 307 is handed back unfollowed; one that carries a
        // Location reaches the same arm as one that does not, and is not
        // retried either.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"bytes");
        let (addr, calls) = spawn_oneshot_http_responder_with(|addr| {
            vec![
                release_json(addr),
                format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{addr}/elsewhere\r\nContent-Length: 0\r\n\r\n"
                ),
            ]
        });

        let result = run_upload(addr, &path, false).await;

        let err = result.expect_err("a redirected upload must fail fast");
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("GitHub redirected the upload (307)"),
            "307 context must name the redirect: {rendered}"
        );
        assert!(
            rendered.contains("the repository o/r may have been renamed or transferred"),
            "307 context must name the repository: {rendered}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a redirect with a Location must be neither followed nor retried (1 GET + 1 POST)"
        );
    }

    #[tokio::test]
    async fn published_asset_422_still_bails_when_replace_forbidden() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // A fully-uploaded asset with different bytes and
        // `replace_existing_artifacts: false` must keep failing fast —
        // the partial-asset recovery must NOT erode the immutable-assets
        // guarantee.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"different-content");
        let (addr, calls) = spawn_oneshot_http_responder_with(|addr| {
            vec![
                release_json(addr),
                http("422 Unprocessable Entity", BODY_422_ALREADY_EXISTS),
                // probe list: published asset, size differs from local
                http(
                    "200 OK",
                    &format!("[{}]", asset_json(addr, "app.tar.gz", 4, "uploaded")),
                ),
            ]
        });

        let result = run_upload(addr, &path, false).await;

        let err = result.expect_err("differing published asset + replace=false must bail");
        assert!(
            format!("{err:#}").contains("replace_existing_artifacts"),
            "error must point at the replace_existing_artifacts knob: {err:#}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "bail must not delete or re-upload (1 GET + 1 POST + 1 probe list)"
        );
    }

    /// Secondary-rate-limit EXHAUSTION: every upload attempt's POST returns a
    /// 403 secondary-rate-limit response. The loop must back off between
    /// attempts (honoring the env-tuned delay), exhaust the bounded budget,
    /// and return an actionable error that BOTH reports the attempt budget
    /// AND names the secondary rate limit (so an operator knows the cause is a
    /// burst guard, not a bare 403 auth failure or a transient 5xx).
    ///
    /// `test_retry_policy` resolves max_attempts=5 (> the minimum of 3), so
    /// 5 attempts x (GET release + POST 403) = 10 scripted responses are
    /// consumed before the loop gives up. `ANODIZER_GITHUB_SECONDARY_RL_DELAY_SECS=1`
    /// caps each inter-attempt sleep at ~1 s (×0.8–1.2 jitter) so the test
    /// proves the backoff fires without paying the real 60 s fallback.
    #[tokio::test]
    async fn secondary_rate_limit_exhaustion_returns_actionable_error() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let body_403 = r#"{"message":"You have exceeded a secondary rate limit and have been temporarily blocked from content creation. Please retry your request again later.","documentation_url":"https://docs.github.com/rest/overview/resources-in-the-rest-api#secondary-rate-limits"}"#;
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"bytes");
        let (addr, calls) = spawn_oneshot_http_responder_with(|addr| {
            // 5 attempts: each is a GET release (200) then a POST upload (403
            // secondary-RL).
            let mut v = Vec::new();
            for _ in 0..5 {
                v.push(release_json(addr));
                v.push(http("403 Forbidden", body_403));
            }
            v
        });

        // Keep the per-attempt secondary-RL backoff at ~1 s instead of the
        // real 60 s fallback so the test stays fast. Injected through a
        // `MapEnvSource` rather than the global process env so parallel tests
        // never race the override window.
        let env =
            anodizer_core::MapEnvSource::new().with("ANODIZER_GITHUB_SECONDARY_RL_DELAY_SECS", "1");
        let result = run_upload_with_env(addr, &path, false, &env).await;

        let err = result.expect_err("persistent secondary-RL 403 must fail after bounded attempts");
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("failed after 5 attempts"),
            "error must report the exhausted attempt budget: {rendered}"
        );
        assert!(
            rendered.to_lowercase().contains("secondary rate limit"),
            "error must name the secondary rate limit (actionable, not a bare 403): {rendered}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            10,
            "expected 5 attempts x (GET release + POST 403)"
        );
    }

    #[tokio::test]
    async fn permanent_404_fails_after_bounded_attempts() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // A genuinely missing release (404 on every GET) must exhaust the
        // bounded attempts and fail, without spinning forever or succeeding.
        // `test_retry_policy` resolves max_attempts=5 (> the minimum of 3),
        // so 5 GETs are consumed before the loop gives up.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write_artifact(tmp.path(), "app.tar.gz", b"bytes");
        let (addr, calls) =
            spawn_oneshot_http_responder_with(|_addr| vec![http("404 Not Found", BODY_404); 5]);

        let result = run_upload(addr, &path, false).await;

        let err = result.expect_err("persistent 404 must fail after bounded attempts");
        assert!(
            format!("{err:#}").contains("failed after 5 attempts"),
            "error must report the exhausted attempt budget: {err:#}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            5,
            "each attempt's GET /releases/{{id}} 404s before any POST"
        );
    }
}
