//! SchemaStore rollback: close the registration PRs [`super::publish::run_publish`]
//! opened against `SchemaStore/schemastore`.
//!
//! Mirrors krew's PR-close rollback (`crate::krew::rollback`): decode the
//! recorded PR targets from evidence, dedup, resolve the close-PR token at
//! rollback time (never from evidence), find the open PR number for each
//! `fork_owner:branch` head, and `PATCH state=closed` it. A per-target failure
//! warns and the sweep goes on; the targets left open fail the row, and a
//! merged pull request, which closing cannot undo, is left in place by design.

use anodizer_core::context::Context;
use anodizer_core::{PublishEvidence, PublishEvidenceExtra};

use anodizer_core::publish_evidence::SchemastoreTargetSnapshot;

use super::publish::TOKEN_ENV_VAR;

/// Decode the `schemastore_targets` array from
/// [`anodizer_core::PublishEvidence::extra`]. Returns an empty vec for any
/// other evidence variant (a foreign publisher's evidence, or the empty
/// `PublishEvidence::new("schemastore")` written when no PR was opened).
fn decode_schemastore_targets(extra: &PublishEvidenceExtra) -> Vec<SchemastoreTargetSnapshot> {
    match extra {
        PublishEvidenceExtra::Schemastore(s) => s.schemastore_targets.clone(),
        _ => Vec::new(),
    }
}

/// Collapse targets that name the same PR head. A re-run of the publish path
/// can record the same `(upstream_owner, upstream_repo, fork_owner, branch)`
/// twice; closing the resolved PR once is sufficient, so dedup before any
/// network work. Order of first appearance is preserved.
fn dedup_targets(targets: Vec<SchemastoreTargetSnapshot>) -> Vec<SchemastoreTargetSnapshot> {
    let mut seen: std::collections::BTreeSet<(String, String, String, String)> =
        std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(targets.len());
    for t in targets {
        let key = (
            t.upstream_owner.clone(),
            t.upstream_repo.clone(),
            t.fork_owner.clone(),
            t.branch.clone(),
        );
        if seen.insert(key) {
            out.push(t);
        }
    }
    out
}

/// The token each recorded pull request of `evidence` would be closed with,
/// for the rollback credential gate.
pub(crate) fn rollback_credentials(
    ctx: &Context,
    evidence: &PublishEvidence,
) -> Vec<anyhow::Result<Option<String>>> {
    decode_schemastore_targets(&evidence.extra)
        .iter()
        .map(|t| rollback_pr_token(ctx, t))
        .collect()
}

/// The token a rollback closes the pull request of `t` with: the one the
/// publish opened it with, read from the one `schemastore.repository` block
/// through [`crate::util::resolve_pr_token`].
fn rollback_pr_token(
    ctx: &Context,
    t: &SchemastoreTargetSnapshot,
) -> anyhow::Result<Option<String>> {
    crate::util::resolve_pr_token(
        ctx,
        ctx.config.schemastore.repository.as_ref(),
        Some(publisher_variable(t)),
    )
}

/// The publisher variable `t` recorded, or [`TOKEN_ENV_VAR`].
fn publisher_variable(t: &SchemastoreTargetSnapshot) -> &str {
    t.token_env_var.as_deref().unwrap_or(TOKEN_ENV_VAR)
}

/// The warning a rollback prints when no token closes the pull request of
/// `t`: the sources [`rollback_pr_token`] read, in its order.
fn rollback_no_token_warning(ctx: &Context, t: &SchemastoreTargetSnapshot) -> String {
    format!(
        "skipped rollback for head {}:{} — no schemastore token resolvable for {}/{} (the \
         rollback read {})",
        t.fork_owner,
        t.branch,
        t.upstream_owner,
        t.upstream_repo,
        crate::util::token_order_hint(
            ctx,
            crate::util::PR_TOKEN_ORDER,
            "schemastore",
            &[publisher_variable(t)],
        ),
    )
}

/// Roll back a SchemaStore publish by closing the registration PRs it opened.
///
/// Closing a PR does not undo a merge, so a merged PR is left in place by
/// design with a warning asking for a revert PR, and a PR already closed
/// counts as closed. Per-target failures (no resolvable token, query error,
/// close error) warn, continue, and fail the row.
pub(crate) fn rollback_publish(
    ctx: &mut Context,
    evidence: &PublishEvidence,
) -> anyhow::Result<()> {
    let log = ctx.logger("publish");
    let targets = dedup_targets(decode_schemastore_targets(&evidence.extra));

    // No targets means the publish opened no PR (every schema already current,
    // dry-run, or the in-flight idempotency path) — nothing to close.
    if targets.is_empty() {
        log.warn(&anodizer_core::rollback_empty_warning_msg(
            ctx,
            "schemastore",
            "PR targets",
        ));
        return Ok(());
    }

    // Resolve the close-PR token at rollback time — evidence never persists
    // it. The publish opened the pull request with the token of the one
    // `schemastore.repository` block, so the rollback reads the same chain.
    let env = ctx.env_source();

    let (mut closed, mut already_closed) = (0usize, 0usize);
    let mut outcome = anodizer_core::RollbackOutcome::new("schemastore");
    for t in &targets {
        let label = format!("{}/{}", t.upstream_owner, t.upstream_repo);
        let env_hint = publisher_variable(t);

        let token = match rollback_pr_token(ctx, t) {
            Ok(token) => token,
            Err(e) => {
                log.warn(&format!(
                    "skipped rollback for head {}:{} — {e:#}; manual cleanup required",
                    t.fork_owner, t.branch
                ));
                outcome.left_in_place(label.clone());
                continue;
            }
        };
        let Some(token) = token else {
            log.warn(&rollback_no_token_warning(ctx, t));
            outcome.left_in_place(label.clone());
            continue;
        };

        let pr_numbers = match crate::util::find_open_pr_numbers_for_head_with_env(
            &t.upstream_owner,
            &t.upstream_repo,
            &t.fork_owner,
            &t.branch,
            Some(&token),
            &format!("${env_hint}"),
            env,
        ) {
            Ok(v) => v,
            Err(e) => {
                log.warn(&format!(
                    "failed to query schemastore upstream {label} for open PRs (head {}:{}): \
                     {e:#}; manual cleanup required",
                    t.fork_owner, t.branch
                ));
                outcome.left_in_place(label.clone());
                continue;
            }
        };

        // No open pull request: either it was closed, which is the state the
        // rollback wants, or merged, which a close cannot undo.
        if pr_numbers.is_empty() {
            match crate::util::find_merged_prs_for_head_with_env(
                &t.upstream_owner,
                &t.upstream_repo,
                &t.fork_owner,
                &t.branch,
                Some(&token),
                &format!("${env_hint}"),
                env,
            ) {
                Ok(merged) if merged.is_empty() => {
                    already_closed += 1;
                    log.status(&format!(
                        "no open schemastore PR for head {}:{} against {label}; nothing to close",
                        t.fork_owner, t.branch
                    ));
                }
                Ok(merged) => {
                    log.warn(&format!(
                        "schemastore PR {} for head {}:{} was merged; closing cannot undo it — \
                         open a revert PR against {label}",
                        merged.join(", "),
                        t.fork_owner,
                        t.branch
                    ));
                    outcome.left_by_design(format!("{label} ({})", merged.join(", ")));
                }
                Err(e) => {
                    log.warn(&format!(
                        "failed to query schemastore upstream {label} for merged PRs (head \
                         {}:{}): {e:#}; manual cleanup required",
                        t.fork_owner, t.branch
                    ));
                    outcome.left_in_place(label.clone());
                }
            }
            continue;
        }

        for n in pr_numbers {
            let pr_url = format!(
                "{}/{label}/pull/{n}",
                anodizer_core::github_host::GITHUB_WEB
            );
            log.status(&format!("closing schemastore PR {label} ({pr_url})"));
            match crate::util::close_pr_via_api_with_env(
                &t.upstream_owner,
                &t.upstream_repo,
                n,
                &token,
                env,
            ) {
                crate::util::CloseOutcome::Closed => closed += 1,
                crate::util::CloseOutcome::AlreadyClosed => {
                    already_closed += 1;
                    log.status(&format!(
                        "schemastore PR {label} ({pr_url}) already closed/deleted upstream — \
                         rollback noticed the existing state"
                    ));
                }
                crate::util::CloseOutcome::Failed(err) => {
                    outcome.left_in_place(label.clone());
                    log.warn(&crate::publisher_helpers::rollback_failure_warning_msg(
                        "schemastore",
                        &label,
                        &pr_url,
                        &err,
                        Some(env_hint),
                    ));
                }
            }
        }
    }

    log.status(&format!(
        "schemastore rollback closed {}, {} already closed, {} left in place by design, {}",
        anodizer_core::text::count_noun(closed, "pull request", "pull requests"),
        anodizer_core::text::count_noun(already_closed, "pull request", "pull requests"),
        anodizer_core::text::count_noun(outcome.by_design_count(), "pull request", "pull requests"),
        outcome.failure_tally()
    ));
    outcome.into_result()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anodizer_core::publish_evidence::{KrewExtra, KrewTargetSnapshot, SchemastoreExtra};

    fn target(branch: &str) -> SchemastoreTargetSnapshot {
        SchemastoreTargetSnapshot {
            pr_url: None,
            upstream_owner: "SchemaStore".to_string(),
            upstream_repo: "schemastore".to_string(),
            fork_owner: "acme".to_string(),
            branch: branch.to_string(),
            token_env_var: Some(TOKEN_ENV_VAR.to_string()),
        }
    }

    #[test]
    fn decode_extracts_schemastore_targets() {
        let extra = PublishEvidenceExtra::Schemastore(SchemastoreExtra {
            schemastore_targets: vec![target("schemastore-v1.0.0")],
        });
        let got = decode_schemastore_targets(&extra);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].branch, "schemastore-v1.0.0");
    }

    #[test]
    fn decode_returns_empty_for_other_variants() {
        assert!(decode_schemastore_targets(&PublishEvidenceExtra::Empty).is_empty());
        let krew = PublishEvidenceExtra::Krew(KrewExtra {
            krew_targets: vec![KrewTargetSnapshot {
                pr_url: None,
                target: "foo".to_string(),
                upstream_owner: "kubernetes-sigs".to_string(),
                upstream_repo: "krew-index".to_string(),
                fork_owner: "acme".to_string(),
                branch: "foo-v1.0.0".to_string(),
                token_env_var: None,
            }],
        });
        assert!(decode_schemastore_targets(&krew).is_empty());
    }

    #[test]
    fn dedup_collapses_identical_heads() {
        let dup = vec![
            target("schemastore-v1.0.0"),
            target("schemastore-v1.0.0"),
            target("schemastore-v2.0.0"),
        ];
        let out = dedup_targets(dup);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].branch, "schemastore-v1.0.0");
        assert_eq!(out[1].branch, "schemastore-v2.0.0");
    }

    // Rollback HTTP path — driven through the scripted responder.
    //
    // The find-open-PR (GET …/pulls) and close-PR (PATCH …/pulls/<n>) calls
    // resolve their GitHub API base through the injected env source's
    // `ANODIZER_GITHUB_API_BASE` override, so these tests redirect the whole
    // flow at an in-process responder WITHOUT mutating the process env — no
    // `#[serial]` / env_mutex needed (the override is per-`Context`, not global).
    // Credentials come from the same injected `MapEnvSource`.

    use anodizer_core::log::LogCapture;
    use anodizer_core::test_helpers::TestContextBuilder;
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder,
    };

    /// Build a single-target evidence whose head is `acme:<branch>` against
    /// `SchemaStore/schemastore`, the coordinates the wire routes key on.
    fn evidence_with_target(branch: &str) -> PublishEvidence {
        let mut ev = PublishEvidence::new("schemastore");
        ev.extra = PublishEvidenceExtra::Schemastore(SchemastoreExtra {
            schemastore_targets: vec![target(branch)],
        });
        ev
    }

    /// A `Context` whose env source carries the API-base override (pointing at
    /// `addr`) plus a resolvable `SCHEMASTORE_TOKEN`, and a log capture so the
    /// per-target summary/warn lines can be asserted.
    fn ctx_pointing_at(
        addr: std::net::SocketAddr,
        capture: &LogCapture,
    ) -> anodizer_core::context::Context {
        let mut ctx = TestContextBuilder::new()
            .env("ANODIZER_GITHUB_API_BASE", format!("http://{addr}"))
            .env("SCHEMASTORE_TOKEN", "sekret-token")
            .build();
        ctx.with_log_capture(capture.clone());
        ctx
    }

    /// Happy path: a single open PR is found for the head, then closed via a
    /// `PATCH …/pulls/<n>` carrying `{"state":"closed"}` and bearer auth. The
    /// summary reports exactly one close.
    #[test]
    fn rollback_finds_then_closes_open_pr() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let capture = LogCapture::new();
        let (addr, log) = spawn_scripted_responder(vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/SchemaStore/schemastore/pulls?state=open&head=acme:schemastore-v1.0.0&per_page=100",
                response: "HTTP/1.1 200 OK\r\nContent-Length: 14\r\n\r\n[{\"number\":7}]",
                times: None,
            },
            ScriptedRoute {
                method: "PATCH",
                path_pattern: "/repos/SchemaStore/schemastore/pulls/7",
                response: "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
                times: None,
            },
        ]);
        let mut ctx = ctx_pointing_at(addr, &capture);

        rollback_publish(&mut ctx, &evidence_with_target("schemastore-v1.0.0"))
            .expect("rollback returns Ok even on success");

        let entries = log.lock().unwrap();
        assert_eq!(entries.len(), 2, "one list GET then one close PATCH");

        let list = &entries[0];
        assert_eq!(list.method, "GET");
        assert!(
            list.path.contains("head=acme:schemastore-v1.0.0"),
            "{}",
            list.path
        );
        assert_eq!(list.header("authorization"), Some("Bearer sekret-token"));

        let close = &entries[1];
        assert_eq!(close.method, "PATCH");
        assert_eq!(close.path, "/repos/SchemaStore/schemastore/pulls/7");
        assert_eq!(close.header("authorization"), Some("Bearer sekret-token"));
        assert!(
            close.body.contains("\"state\":\"closed\""),
            "close payload must set state=closed: {}",
            close.body
        );

        let all = capture.all_messages();
        assert!(
            all.iter().any(|(_, m)| m == "schemastore rollback closed 1 pull request, 0 pull requests already closed, 0 pull requests left in place by design, 0 failures"),
            "summary must report exactly one close; got: {all:?}"
        );
    }

    /// No open pull request and none merged: the pull request was already
    /// closed, so the rollback converges and fires no PATCH.
    #[test]
    fn rollback_of_a_closed_pr_converges_without_a_close() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let capture = LogCapture::new();
        let (addr, log) = spawn_scripted_responder(vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/SchemaStore/schemastore/pulls?state=open&head=acme:schemastore-v2.0.0&per_page=100",
                response: "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]",
                times: None,
            },
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/SchemaStore/schemastore/pulls?state=closed&head=acme:schemastore-v2.0.0&per_page=100",
                response: "HTTP/1.1 200 OK\r\nContent-Length: 31\r\n\r\n[{\"number\":3,\"merged_at\":null}]",
                times: None,
            },
        ]);
        let mut ctx = ctx_pointing_at(addr, &capture);

        rollback_publish(&mut ctx, &evidence_with_target("schemastore-v2.0.0"))
            .expect("a closed pull request is the state the rollback wants");

        let entries = log.lock().unwrap();
        assert_eq!(entries.len(), 2, "two list GETs and no PATCH: {entries:?}");
        assert!(
            capture.warn_messages().is_empty(),
            "{:?}",
            capture.warn_messages()
        );
        let all = capture.all_messages();
        assert!(
            all.iter().any(|(_, m)| m == "schemastore rollback closed 0 pull requests, 1 pull request already closed, 0 pull requests left in place by design, 0 failures"),
            "{all:?}"
        );
    }

    /// A merged pull request cannot be undone by a close: the row is left in
    /// place by design, with a warning asking for a revert PR.
    #[test]
    fn rollback_of_a_merged_pr_leaves_it_in_place_by_design() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let capture = LogCapture::new();
        let (addr, log) = spawn_scripted_responder(vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/SchemaStore/schemastore/pulls?state=open&head=acme:schemastore-v2.0.0&per_page=100",
                response: "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]",
                times: None,
            },
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/SchemaStore/schemastore/pulls?state=closed&head=acme:schemastore-v2.0.0&per_page=100",
                response: concat!(
                    "HTTP/1.1 200 OK\r\nContent-Length: 112\r\n\r\n",
                    r#"[{"number":4,"html_url":"https://github.com/SchemaStore/schemastore/pull/4","merged_at":"2026-01-01T00:00:00Z"}]"#
                ),
                times: None,
            },
        ]);
        let mut ctx = ctx_pointing_at(addr, &capture);

        let err = rollback_publish(&mut ctx, &evidence_with_target("schemastore-v2.0.0"))
            .expect_err("a merged pull request is left in place by design");
        let by_design = err
            .downcast_ref::<anodizer_core::LeftInPlaceByDesign>()
            .expect("the row is left in place by design");
        assert_eq!(
            by_design.targets,
            ["SchemaStore/schemastore (https://github.com/SchemaStore/schemastore/pull/4)"]
        );
        assert_eq!(log.lock().unwrap().len(), 2, "no PATCH");
        let warns = capture.warn_messages();
        assert!(
            warns.iter().any(
                |m| m.contains("https://github.com/SchemaStore/schemastore/pull/4")
                    && m.contains("was merged")
                    && m.contains("revert PR")
            ),
            "{warns:?}"
        );
    }

    /// A non-2xx on the list query (here a 500) is a per-target failure: it
    /// warns with the upstream label and the PR counts as left in place.
    #[test]
    fn rollback_warns_on_list_query_error_and_reports_the_pr_left_open() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let capture = LogCapture::new();
        let (addr, _log) = spawn_scripted_responder(vec![ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/SchemaStore/schemastore/pulls?state=open&head=acme:schemastore-v3.0.0&per_page=100",
            response: "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\n\r\noops!",
            times: None,
        }]);
        let mut ctx = ctx_pointing_at(addr, &capture);

        let err = rollback_publish(&mut ctx, &evidence_with_target("schemastore-v3.0.0"))
            .expect_err("a PR the query could not find is left open");
        assert!(
            format!("{err:#}").starts_with(
                "schemastore rollback left 1 target in place: SchemaStore/schemastore; "
            ),
            "{err:#}"
        );

        let warns = capture.warn_messages();
        assert!(
            warns
                .iter()
                .any(|m| m.contains("failed to query schemastore upstream")
                    && m.contains("SchemaStore/schemastore")),
            "a list-query failure must warn naming the upstream; got: {warns:?}"
        );
    }

    /// A `404` on the close PATCH is the "desired end-state already true"
    /// signal (the PR is gone): it buckets as already-closed, not failed.
    #[test]
    fn rollback_close_404_buckets_as_already_closed() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let capture = LogCapture::new();
        let (addr, _log) = spawn_scripted_responder(vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/SchemaStore/schemastore/pulls?state=open&head=acme:schemastore-v4.0.0&per_page=100",
                response: "HTTP/1.1 200 OK\r\nContent-Length: 15\r\n\r\n[{\"number\":42}]",
                times: None,
            },
            ScriptedRoute {
                method: "PATCH",
                path_pattern: "/repos/SchemaStore/schemastore/pulls/42",
                response: "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                times: None,
            },
        ]);
        let mut ctx = ctx_pointing_at(addr, &capture);

        rollback_publish(&mut ctx, &evidence_with_target("schemastore-v4.0.0"))
            .expect("rollback Ok");

        let all = capture.all_messages();
        assert!(
            all.iter().any(|(_, m)| m == "schemastore rollback closed 0 pull requests, 1 pull request already closed, 0 pull requests left in place by design, 0 failures"),
            "a 404 close must count as already-closed; got: {all:?}"
        );
    }

    /// A `500` on the close PATCH is a genuine failure: it buckets as failed
    /// (with a per-failure warn) but the function still returns Ok.
    #[test]
    fn rollback_close_500_is_counted_failed_and_reported() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let capture = LogCapture::new();
        let (addr, _log) = spawn_scripted_responder(vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/SchemaStore/schemastore/pulls?state=open&head=acme:schemastore-v5.0.0&per_page=100",
                response: "HTTP/1.1 200 OK\r\nContent-Length: 14\r\n\r\n[{\"number\":9}]",
                times: None,
            },
            ScriptedRoute {
                method: "PATCH",
                path_pattern: "/repos/SchemaStore/schemastore/pulls/9",
                response: "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 6\r\n\r\nboom!!",
                times: None,
            },
        ]);
        let mut ctx = ctx_pointing_at(addr, &capture);

        let err = rollback_publish(&mut ctx, &evidence_with_target("schemastore-v5.0.0"))
            .expect_err("a PR the close left open fails the row");
        assert!(
            format!("{err:#}").starts_with("schemastore rollback left 1 target in place: "),
            "{err:#}"
        );

        let all = capture.all_messages();
        assert!(
            all.iter().any(|(_, m)| m == "schemastore rollback closed 0 pull requests, 0 pull requests already closed, 0 pull requests left in place by design, 1 failure"),
            "a 500 close must count as failed; got: {all:?}"
        );
        let warns = capture.warn_messages();
        assert!(
            warns.iter().any(|m| m.contains("schemastore")),
            "a close failure must log a per-failure warn; got: {warns:?}"
        );
    }

    /// With a recorded target but NO token resolvable from the injected env,
    /// the per-target loop warns (naming the env var) and skips WITHOUT firing
    /// any network call — guarding against a credential-less GitHub request.
    #[test]
    fn rollback_skips_target_when_no_token_resolvable() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let capture = LogCapture::new();
        // An address that refuses connections proves the skip arm makes no
        // request (a connect would show up as a query-failure warn).
        let dead_addr = anodizer_core::test_helpers::refusing_addr::refusing_addr();

        // env carries the API base but NONE of SCHEMASTORE_TOKEN /
        // ANODIZER_GITHUB_TOKEN / GITHUB_TOKEN.
        let mut ctx = TestContextBuilder::new()
            .sealed_env()
            .env("ANODIZER_GITHUB_API_BASE", format!("http://{dead_addr}"))
            .build();
        ctx.with_log_capture(capture.clone());

        let err = rollback_publish(&mut ctx, &evidence_with_target("schemastore-v6.0.0"))
            .expect_err("a PR left open for want of a token fails the row");
        assert!(
            format!("{err:#}").starts_with(
                "schemastore rollback left 1 target in place: SchemaStore/schemastore; "
            ),
            "{err:#}"
        );

        let warns = capture.warn_messages();
        assert!(
            warns
                .iter()
                .any(|m| m.contains("no schemastore token resolvable")
                    && m.contains("SCHEMASTORE_TOKEN")),
            "no-token skip must warn naming the env var; got: {warns:?}"
        );
        let all = capture.all_messages();
        assert!(
            all.iter().any(|(_, m)| m == "schemastore rollback closed 0 pull requests, 0 pull requests already closed, 0 pull requests left in place by design, 1 failure"),
            "a PR left open for want of a token counts as failed; got: {all:?}"
        );
    }

    /// The rollback's no-token warning lists the sources
    /// [`rollback_pr_token`] reads, in its order, on a GitHub run and on a
    /// GitLab run.
    #[test]
    fn the_rollback_no_token_warning_lists_the_sources_the_rollback_reads() {
        use anodizer_core::scm::ScmTokenType;
        let t = target("schemastore-v6.0.0");
        for token_type in [ScmTokenType::GitHub, ScmTokenType::GitLab] {
            let order =
                crate::util::hint_probe::read_order(token_type, &[TOKEN_ENV_VAR], &|ctx, repo| {
                    ctx.config.schemastore.repository = Some(repo);
                    rollback_pr_token(ctx, &t)
                });
            let mut ctx = TestContextBuilder::new().sealed_env().build();
            ctx.token_type = token_type;
            let warning = rollback_no_token_warning(&ctx, &t);
            let hint = warning
                .split_once("(the rollback read ")
                .and_then(|(_, rest)| rest.strip_suffix(')'))
                .unwrap_or_else(|| panic!("the warning states the order: {warning}"));
            crate::util::hint_probe::assert_hint_lists(
                "schemastore rollback",
                token_type,
                hint,
                &order,
                "schemastore",
            );
        }
    }
}
