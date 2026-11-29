//! The reconcile probe of a PR-mode publisher: whether every entry already
//! has an open pull request for its exact version, or, on a public index, a
//! merged one.

use anodizer_core::log::StageLogger;

/// One PR-mode entry's open-PR coordinates for [`reconcile_open_prs`].
pub(crate) struct PrReconcileTarget {
    /// Publisher name, used only to label the probe's log lines and errors.
    pub publisher: String,
    /// The API base the upstream lives on ([`crate::preflight::OpenPrQuery::api_base`]).
    pub api_base: String,
    /// The EXACT pull-request title this publisher's submitter would open
    /// for `package` at `version`. Source it by calling the submitter's own
    /// title-building code rather than re-deriving the format here: a probe
    /// that re-derives what the submitter already knows drifts silently, and
    /// a drifted probe reports `Complete` for a PR that was never opened.
    pub title: String,
    pub upstream_owner: String,
    pub upstream_repo: String,
    pub package: String,
    pub version: String,
    pub token: Option<String>,
    /// Whether a merged pull request for the version means the upstream
    /// holds it. True for a public index (krew-index, homebrew-core), whose
    /// maintainers alone change a merged manifest. False for a tap, bucket
    /// or nix repository of the user's own, where the merged file may have
    /// been edited or reverted since, so the run submits again.
    pub merged_means_published: bool,
}

/// Reconcile a PR-mode publisher against its upstream index: `Complete` only
/// when EVERY target already has an open PR for its exact package+version,
/// or, for a target whose `merged_means_published` is set, a merged one.
///
/// All-or-nothing by design — a publisher that skipped its `run()` on mixed
/// state would never submit the missing entries. On mixed state the caller
/// falls through to `run()`, which owns the per-entry duplicate-PR self-skip.
/// A search failure is `Unknown` (fail toward publishing) rather than a false
/// "no PR", which would open a duplicate.
pub(crate) fn reconcile_open_prs(
    targets: &[PrReconcileTarget],
    policy: &anodizer_core::retry::RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> anodizer_core::ReconcileState {
    use crate::preflight::{
        OpenPrLookup, OpenPrQuery, query_merged_version_pr, query_open_version_pr,
    };
    use anodizer_core::ReconcileState;

    if targets.is_empty() {
        return ReconcileState::Absent;
    }
    let mut notes: Vec<String> = Vec::new();
    for t in targets {
        let query = OpenPrQuery {
            publisher: &t.publisher,
            api_base: &t.api_base,
            expect_title: Some(&t.title),
            upstream_owner: &t.upstream_owner,
            upstream_repo: &t.upstream_repo,
            package: &t.package,
            version: &t.version,
        };
        match query_open_version_pr(&query, t.token.as_deref(), policy, deadline, log) {
            Ok(OpenPrLookup::Found(url)) => {
                notes.push(format!("open PR for {} {}: {url}", t.package, t.version));
            }
            Ok(OpenPrLookup::NotFound) if !t.merged_means_published => {
                return ReconcileState::Absent;
            }
            Ok(OpenPrLookup::NotFound) => {
                match query_merged_version_pr(&query, t.token.as_deref(), policy, deadline, log) {
                    Ok(OpenPrLookup::Found(url)) => {
                        notes.push(format!("merged PR for {} {}: {url}", t.package, t.version));
                    }
                    Ok(OpenPrLookup::NotFound) => return ReconcileState::Absent,
                    Ok(OpenPrLookup::ItemWithoutUrl) => {
                        return ReconcileState::Unknown {
                            reason: format!(
                                "merged PR search for {} {} returned a row without html_url",
                                t.package, t.version
                            ),
                        };
                    }
                    Err(e) => {
                        return ReconcileState::Unknown {
                            reason: format!(
                                "merged PR search failed for {} {}: {e:#}",
                                t.package, t.version
                            ),
                        };
                    }
                }
            }
            Ok(OpenPrLookup::ItemWithoutUrl) => {
                return ReconcileState::Unknown {
                    reason: format!(
                        "PR search for {} {} returned a row without html_url",
                        t.package, t.version
                    ),
                };
            }
            Err(e) => {
                return ReconcileState::Unknown {
                    reason: format!("PR search failed for {} {}: {e:#}", t.package, t.version),
                };
            }
        }
    }
    ReconcileState::Complete {
        note: notes.join(", "),
    }
}
