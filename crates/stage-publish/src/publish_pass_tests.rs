//! A run whose crates tag separately publishes each crate in a pass of its
//! own, so every row names the crate it published for, and a rollback
//! limited to some crates unwinds only their rows.

use crate::PublishStage;
use crate::testing::{FakeOutcome, fake};
use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::context::{Context, ContextOptions};
use anodizer_core::test_helpers::tag_families::{
    SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
};
use anodizer_core::{PublishEvidence, Publisher, PublisherGroup, PublisherOutcome};
use std::sync::{Arc, Mutex};

/// What one run of [`Recording`] saw: the crate selection and the crate of
/// every artifact.
type Seen = Arc<Mutex<Vec<(Vec<String>, Vec<String>)>>>;

struct Recording {
    seen: Seen,
}

impl Publisher for Recording {
    fn name(&self) -> &str {
        "uploads"
    }
    fn group(&self) -> PublisherGroup {
        PublisherGroup::Assets
    }
    fn required(&self) -> bool {
        false
    }
    fn skips_on_nightly(&self) -> bool {
        false
    }
    fn run(&self, ctx: &mut Context) -> anyhow::Result<PublishEvidence> {
        self.seen.lock().expect("lock").push((
            ctx.options.selected_crates.clone(),
            ctx.artifacts
                .all()
                .iter()
                .map(|a| a.crate_name.clone())
                .collect(),
        ));
        Ok(PublishEvidence::new("uploads"))
    }
}

fn artifact(crate_name: &str, file: &str) -> Artifact {
    Artifact {
        kind: ArtifactKind::Archive,
        path: std::path::PathBuf::from(format!("dist/{file}")),
        name: file.to_string(),
        target: None,
        crate_name: crate_name.to_string(),
        metadata: Default::default(),
        size: None,
    }
}

fn mode_ctx(mode: &str, root: &std::path::Path, dist: &std::path::Path) -> Context {
    let mut config = scope_mode_config(mode, |_| {});
    config.dist = dist.to_path_buf();
    let mut ctx = scope_mode_ctx(root, config, ContextOptions::default());
    let core = if mode == "single" { "app" } else { "core" };
    ctx.artifacts.add(artifact(core, "core-a.tar.gz"));
    ctx.artifacts.add(artifact("app", "app-a.tar.gz"));
    ctx.artifacts.add(artifact(core, "core-b.tar.gz"));
    ctx
}

#[test]
fn each_crate_of_a_run_that_tags_separately_is_published_in_a_pass_of_its_own() {
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let dist = tempfile::tempdir().expect("dist");
        let mut ctx = mode_ctx(mode, repo.path(), dist.path());
        let seen: Seen = Arc::default();
        let publishers: Vec<Box<dyn Publisher>> = vec![Box::new(Recording { seen: seen.clone() })];
        let log = ctx.logger("publish-test");
        PublishStage::run_publish_pipeline(&mut ctx, &log, &publishers)
            .unwrap_or_else(|e| panic!("{mode}: {e:#}"));

        let seen = seen.lock().expect("lock").clone();
        let rows: Vec<Option<String>> = ctx
            .publish_report()
            .expect("report")
            .results
            .iter()
            .map(|r| r.crate_name.clone())
            .collect();
        if mode == "per-crate" {
            assert_eq!(
                seen,
                vec![
                    (vec!["app".to_string()], vec!["app".to_string()]),
                    (
                        vec!["core".to_string()],
                        vec!["core".to_string(), "core".to_string()]
                    ),
                ],
                "{mode}: each pass, in dependency order, sees its own crate and artifacts"
            );
            assert_eq!(
                rows,
                vec![Some("app".into()), Some("core".into())],
                "{mode}"
            );
        } else {
            assert_eq!(seen.len(), 1, "{mode}: one run: {seen:?}");
            assert_eq!(seen[0].0, Vec::<String>::new(), "{mode}");
            assert_eq!(seen[0].1.len(), 3, "{mode}: every artifact: {seen:?}");
            assert_eq!(rows, vec![None], "{mode}");
        }
        assert!(
            ctx.options.selected_crates.is_empty(),
            "{mode}: selection restored"
        );
        assert!(ctx.publish_pass.is_none(), "{mode}: no pass left open");
        let names: Vec<&str> = ctx
            .artifacts
            .all()
            .iter()
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["core-a.tar.gz", "app-a.tar.gz", "core-b.tar.gz"],
            "{mode}: the artifacts are restored in their order"
        );

        let run_dir = crate::run_dir(&ctx, &crate::derive_run_id(&ctx));
        let report = std::fs::read_to_string(run_dir.join("report.json")).expect("report.json");
        let summary = std::fs::read_to_string(run_dir.join("summary.json")).expect("summary.json");
        let summary = crate::run_summary::parse_run_summary_lenient(&summary).expect("summary");
        if mode == "per-crate" {
            assert!(report.contains(r#""crate_name": "app""#), "{report}");
            assert_eq!(summary.tags, vec!["app-v2.0.0", "core-v1.0.0"]);
            let crates: Vec<Option<String>> = summary
                .results
                .iter()
                .map(|r| r.crate_name.clone())
                .collect();
            assert_eq!(crates, vec![Some("app".into()), Some("core".into())]);
        } else {
            assert!(!report.contains("crate_name"), "{mode}: {report}");
            assert!(summary.tags.is_empty(), "{mode}");
        }
    }
}

#[test]
fn a_rollback_limited_to_some_crates_unwinds_only_their_rows_in_both_directions() {
    for (only, touched) in [(["app"], "app"), (["core"], "core")] {
        let repo = two_family_repo();
        let dist = tempfile::tempdir().expect("dist");
        let mut ctx = mode_ctx("per-crate", repo.path(), dist.path());
        let publishers = vec![fake(
            "assets",
            PublisherGroup::Assets,
            false,
            FakeOutcome::Succeed,
        )];
        let log = ctx.logger("publish-test");
        PublishStage::run_publish_pipeline(&mut ctx, &log, &publishers).expect("publish");
        let run_id = crate::derive_run_id(&ctx);

        let only: Vec<String> = only.iter().map(|s| s.to_string()).collect();
        let pass = crate::rollback::pass_for_crates(&mut ctx, &run_id, &publishers, Some(&only))
            .expect("rollback");
        for row in &pass.report.results {
            let krate = row
                .crate_name
                .as_deref()
                .expect("a row of a pass names its crate");
            if krate == touched {
                assert_eq!(
                    row.outcome,
                    PublisherOutcome::RolledBack,
                    "{only:?}: {row:?}"
                );
            } else {
                assert_eq!(
                    row.outcome,
                    PublisherOutcome::Succeeded,
                    "{only:?}: {row:?}"
                );
            }
        }

        let all = ["core".to_string(), "app".to_string()];
        let pass = crate::rollback::pass_for_crates(&mut ctx, &run_id, &publishers, Some(&all))
            .expect("rollback of every crate");
        assert!(
            pass.report
                .results
                .iter()
                .all(|r| r.outcome == PublisherOutcome::RolledBack),
            "{:?}",
            pass.report.results
        );
    }
}

#[test]
fn a_rollback_of_the_whole_run_unwinds_every_row_in_every_mode() {
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let dist = tempfile::tempdir().expect("dist");
        let mut ctx = mode_ctx(mode, repo.path(), dist.path());
        let publishers = vec![fake(
            "assets",
            PublisherGroup::Assets,
            false,
            FakeOutcome::Succeed,
        )];
        let log = ctx.logger("publish-test");
        PublishStage::run_publish_pipeline(&mut ctx, &log, &publishers).expect("publish");
        let run_id = crate::derive_run_id(&ctx);
        let pass = crate::rollback::pass_for_crates(&mut ctx, &run_id, &publishers, None)
            .expect("rollback");
        assert!(
            pass.report
                .results
                .iter()
                .all(|r| r.outcome == PublisherOutcome::RolledBack),
            "{mode}: {:?}",
            pass.report.results
        );
    }
}

#[test]
fn a_row_left_in_place_is_named_with_its_crate_in_a_per_crate_run() {
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let dist = tempfile::tempdir().expect("dist");
        let mut ctx = mode_ctx(mode, repo.path(), dist.path());
        let publishers = vec![crate::testing::fake_with_rollback(
            "assets",
            PublisherGroup::Assets,
            false,
            FakeOutcome::Succeed,
            crate::testing::FakeRollback::Fail("refused".into()),
        )];
        let log = ctx.logger("publish-test");
        PublishStage::run_publish_pipeline(&mut ctx, &log, &publishers).expect("publish");
        let run_id = crate::derive_run_id(&ctx);
        let pass = crate::rollback::pass_for_crates(&mut ctx, &run_id, &publishers, None)
            .expect("rollback");
        let expected: Vec<String> = if mode == "per-crate" {
            let mut rows: Vec<String> = pass
                .report
                .results
                .iter()
                .map(|r| {
                    format!(
                        "'assets ({})' (rollback failed)",
                        r.crate_name.as_deref().expect("a pass row names its crate")
                    )
                })
                .collect();
            rows.sort();
            assert_eq!(rows.len(), 2, "{mode}: one row per crate");
            rows
        } else {
            vec!["'assets' (rollback failed)".to_string()]
        };
        let mut got = pass.left_in_place.clone();
        got.sort();
        assert_eq!(got, expected, "{mode}");
    }
}
