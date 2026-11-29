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

/// A crate's homebrew formula gated with `if:` on a version is published
/// when the gate names the crate's own version and reported skipped by
/// config otherwise, in every config mode: per crate, `app` releases
/// `2.0.0` while the run's root scope is `core`'s `1.0.0`, so a gate on
/// `1.0.0` must skip `app` and a gate on `2.0.0` must not.
#[test]
fn a_crates_if_gate_on_its_own_version_decides_its_row_in_every_config_mode() {
    use anodizer_core::config::{HomebrewConfig, PublishConfig, RepositoryConfig};
    use anodizer_core::publish_report::SkipReason;
    use anodizer_core::test_helpers::tag_families::scope_mode_version;

    for mode in SCOPE_MODES {
        let own = scope_mode_version(mode, "app");
        for gate in ["1.0.0", "2.0.0"] {
            let repo = two_family_repo();
            let dist = tempfile::tempdir().expect("dist");
            let mut config = scope_mode_config(mode, |c| {
                if c.name == "app" {
                    c.publish = Some(PublishConfig {
                        homebrew: Some(HomebrewConfig {
                            repository: Some(RepositoryConfig {
                                owner: Some("o".to_string()),
                                name: Some("tap".to_string()),
                                ..Default::default()
                            }),
                            if_condition: Some(format!(r#"{{{{ eq .Version "{gate}" }}}}"#)),
                            ..Default::default()
                        }),
                        ..Default::default()
                    });
                }
            });
            config.dist = dist.path().to_path_buf();
            let mut ctx = scope_mode_ctx(
                repo.path(),
                config,
                ContextOptions {
                    dry_run: true,
                    ..Default::default()
                },
            );
            ctx.artifacts.add(artifact("app", "app-a.tar.gz"));
            if mode != "single" {
                ctx.artifacts.add(artifact("core", "core-a.tar.gz"));
            }
            let publishers: Vec<Box<dyn Publisher>> = vec![Box::new(
                crate::homebrew::publisher::HomebrewPublisher::new(),
            )];
            let log = ctx.logger("publish-test");
            let _ = PublishStage::run_publish_pipeline(&mut ctx, &log, &publishers);
            let report = ctx.publish_report().expect("report");
            let row = report
                .results
                .iter()
                .find(|r| r.crate_name.as_deref().is_none_or(|c| c == "app"))
                .unwrap_or_else(|| panic!("{mode}: no row for app: {:?}", report.results));
            let skipped = matches!(
                row.outcome,
                PublisherOutcome::Skipped(SkipReason::ConfigSkipped)
            );
            assert_eq!(
                skipped,
                gate != own,
                "{mode}: gate {gate} for app at {own}: {:?}",
                row.outcome
            );
        }
    }
}

/// A publisher whose rollback records the `CrateName` and `Version` it sees.
struct RollbackRecording {
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

impl Publisher for RollbackRecording {
    fn name(&self) -> &str {
        "assets"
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
    fn run(&self, _ctx: &mut Context) -> anyhow::Result<PublishEvidence> {
        Ok(PublishEvidence::new("assets"))
    }
    fn rollback(&self, ctx: &mut Context, _evidence: &PublishEvidence) -> anyhow::Result<()> {
        let var = |k: &str| ctx.template_vars().get(k).cloned().unwrap_or_default();
        self.seen
            .lock()
            .expect("lock")
            .push((var("CrateName"), var("Version")));
        Ok(())
    }
}

#[test]
fn each_rollback_row_renders_under_its_crates_version_in_every_config_mode() {
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let dist = tempfile::tempdir().expect("dist");
        let mut ctx = mode_ctx(mode, repo.path(), dist.path());
        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let publishers: Vec<Box<dyn Publisher>> =
            vec![Box::new(RollbackRecording { seen: seen.clone() })];
        let log = ctx.logger("publish-test");
        PublishStage::run_publish_pipeline(&mut ctx, &log, &publishers).expect("publish");
        let run_id = crate::derive_run_id(&ctx);
        let root_version = ctx.version();
        crate::rollback::pass_for_crates(&mut ctx, &run_id, &publishers, None)
            .unwrap_or_else(|e| panic!("{mode}: {e:#}"));
        let mut seen = seen.lock().expect("lock").clone();
        seen.sort();
        if mode == "per-crate" {
            assert_eq!(
                seen,
                vec![
                    ("app".to_string(), "2.0.0".to_string()),
                    ("core".to_string(), "1.0.0".to_string()),
                ],
                "{mode}"
            );
        } else {
            assert_eq!(seen.len(), 1, "{mode}: {seen:?}");
            assert_eq!(seen[0].1, root_version, "{mode}");
        }
        assert_eq!(ctx.version(), root_version, "{mode}: the root is restored");
    }
}

/// Records the pass every run happened in, and owns its entries through
/// `owners`, the way a repository-level publisher does.
struct OwnedBy {
    owners: Vec<String>,
    runs: Arc<Mutex<Vec<Option<String>>>>,
}

impl Publisher for OwnedBy {
    fn name(&self) -> &str {
        "mcp"
    }
    fn group(&self) -> PublisherGroup {
        PublisherGroup::Manager
    }
    fn required(&self) -> bool {
        false
    }
    fn skips_on_nightly(&self) -> bool {
        false
    }
    fn repository_level_owners(&self, _ctx: &Context) -> Option<Vec<String>> {
        Some(self.owners.clone())
    }
    fn run(&self, ctx: &mut Context) -> anyhow::Result<PublishEvidence> {
        self.runs
            .lock()
            .expect("lock")
            .push(anodizer_core::crate_scope::publish_pass_crate(ctx));
        Ok(PublishEvidence::new("mcp"))
    }
    fn rollback(&self, _ctx: &mut Context, _evidence: &PublishEvidence) -> anyhow::Result<()> {
        Ok(())
    }
}

#[test]
fn a_repository_level_publisher_runs_once_under_its_owner_and_only_the_owners_rollback_unwinds_it()
{
    for mode in SCOPE_MODES {
        for owner in ["core", "app"] {
            let repo = two_family_repo();
            let dist = tempfile::tempdir().expect("dist");
            let mut ctx = mode_ctx(mode, repo.path(), dist.path());
            let runs: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
            let publishers: Vec<Box<dyn Publisher>> = vec![Box::new(OwnedBy {
                owners: vec![owner.to_string()],
                runs: runs.clone(),
            })];
            let log = ctx.logger("publish-test");
            PublishStage::run_publish_pipeline(&mut ctx, &log, &publishers)
                .unwrap_or_else(|e| panic!("{mode}: {e:#}"));
            let runs = runs.lock().expect("lock").clone();
            let rows: Vec<(Option<String>, PublisherOutcome)> = ctx
                .publish_report()
                .expect("report")
                .results
                .iter()
                .map(|r| (r.crate_name.clone(), r.outcome.clone()))
                .collect();
            if mode != "per-crate" {
                assert_eq!(
                    runs,
                    vec![None],
                    "{mode}/{owner}: published once, as before"
                );
                assert_eq!(
                    rows,
                    vec![(None, PublisherOutcome::Succeeded)],
                    "{mode}/{owner}"
                );
                continue;
            }
            let other = if owner == "core" { "app" } else { "core" };
            assert_eq!(
                runs,
                vec![Some(owner.to_string())],
                "{mode}: published once, in {owner}'s pass"
            );
            let row_of = |rows: &[(Option<String>, PublisherOutcome)], krate: &str| {
                rows.iter()
                    .find(|(c, _)| c.as_deref() == Some(krate))
                    .map(|(_, o)| o.clone())
                    .unwrap_or_else(|| panic!("{mode}: no row for {krate}: {rows:?}"))
            };
            assert_eq!(row_of(&rows, owner), PublisherOutcome::Succeeded);
            assert_eq!(
                row_of(&rows, other),
                PublisherOutcome::Skipped(anodizer_core::SkipReason::NotApplicable),
                "{mode}: {other}'s pass leaves it to {owner}"
            );

            let run_id = crate::derive_run_id(&ctx);
            let only_other = vec![other.to_string()];
            let pass =
                crate::rollback::pass_for_crates(&mut ctx, &run_id, &publishers, Some(&only_other))
                    .expect("rollback of the other tag");
            assert!(
                pass.report
                    .results
                    .iter()
                    .all(|r| r.outcome != PublisherOutcome::RolledBack),
                "{mode}: rolling back {other} leaves {owner}'s entry: {:?}",
                pass.report.results
            );
            let only_owner = vec![owner.to_string()];
            let pass =
                crate::rollback::pass_for_crates(&mut ctx, &run_id, &publishers, Some(&only_owner))
                    .expect("rollback of the owner's tag");
            let unwound: Vec<Option<String>> = pass
                .report
                .results
                .iter()
                .filter(|r| r.outcome == PublisherOutcome::RolledBack)
                .map(|r| r.crate_name.clone())
                .collect();
            assert_eq!(
                unwound,
                vec![Some(owner.to_string())],
                "{mode}: rolling back {owner} unwinds it: {:?}",
                pass.report.results
            );
        }
    }
}

/// The top-level blocks of every repository-level publisher, each owned by
/// one crate: the MCP server and the schemastore PR by the release owner
/// (`core`, the first crate, as no crate has a `release:` block), the Docker
/// Hub description by the crate pushing its image, and the npm, PyPI and
/// homebrew-core entries and the Iru Custom App by the crate their `ids`
/// name.
const REPOSITORY_LEVEL_BLOCKS: &str = r#"
mcp:
  name: io.github.o/demo
schemastore:
  schemas:
    - name: Demo
      file_match: [demo.yaml]
      url: https://example.com/demo.json
dockerhub:
  - username: u
    images: ["o/app"]
npms:
  - name: demo-app
    ids: [app]
pypis:
  - name: demo-core
homebrew_cores:
  - name: demo
    ids: [app]
iru:
  url: https://iru.example.com/api
  library_item_id: item-1
  ids: [app]
"#;

#[test]
fn every_repository_level_publisher_is_published_only_in_its_owners_pass_in_every_config_mode() {
    let blocks: anodizer_core::config::Config =
        serde_yaml_ng::from_str(REPOSITORY_LEVEL_BLOCKS).expect("blocks");
    let expected = [
        ("mcp", "core"),
        ("schemastore", "core"),
        ("dockerhub", "app"),
        ("npm", "app"),
        ("pypi", "core"),
        ("homebrew-core", "app"),
        ("iru", "app"),
    ];
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let mut config = scope_mode_config(mode, |c| {
            c.dockers_v2 = Some(vec![anodizer_core::config::DockerV2Config {
                images: vec![format!("o/{}:{{{{ .Version }}}}", c.name)],
                ..Default::default()
            }]);
        });
        config.mcp = blocks.mcp.clone();
        config.schemastore = blocks.schemastore.clone();
        config.dockerhub = blocks.dockerhub.clone();
        config.npms = blocks.npms.clone();
        config.pypis = blocks.pypis.clone();
        config.homebrew_cores = blocks.homebrew_cores.clone();
        config.iru = blocks.iru.clone();
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        let publishers = crate::registry::configured_publishers(&ctx);
        let mut passes: Vec<(Option<String>, Vec<String>)> = Vec::new();
        anodizer_core::crate_scope::for_each_publish_pass(&mut ctx, |ctx| {
            let published: Vec<String> = publishers
                .iter()
                .filter(|p| {
                    let owners = p.repository_level_owners(ctx).unwrap_or_default();
                    owners
                        .iter()
                        .any(|o| anodizer_core::crate_scope::publishes_owned_entry(ctx, o))
                        && !p.config_fully_inactive(ctx)
                })
                .map(|p| p.name().to_string())
                .collect();
            passes.push((
                anodizer_core::crate_scope::publish_pass_crate(ctx),
                published,
            ));
            Ok(())
        })
        .expect("passes");
        let mut names: Vec<&str> = expected.iter().map(|(n, _)| *n).collect();
        names.sort_unstable();
        if mode != "per-crate" {
            assert_eq!(passes.len(), 1, "{mode}");
            let mut published = passes[0].1.clone();
            published.sort();
            assert_eq!(published, names, "{mode}: every publisher runs, as before");
            continue;
        }
        for (pass, published) in &passes {
            let pass = pass.as_deref().expect("a pass names its crate");
            let mut want: Vec<&str> = expected
                .iter()
                .filter(|(_, owner)| *owner == pass)
                .map(|(n, _)| *n)
                .collect();
            want.sort_unstable();
            let mut published = published.clone();
            published.sort();
            assert_eq!(
                published, want,
                "{mode}: the publishers {pass}'s pass publishes"
            );
        }
        assert_eq!(passes.len(), 2, "{mode}");
    }
}

#[test]
fn each_repository_level_entry_is_active_only_in_its_owners_pass_while_its_siblings_follow_theirs()
{
    let blocks: anodizer_core::config::Config = serde_yaml_ng::from_str(
        r#"
dockerhub:
  - username: u
    description: core
    images: ["o/core"]
  - username: u
    description: app
    images: ["o/app"]
npms:
  - name: core
    ids: [core]
  - name: app
    ids: [app]
pypis:
  - name: core
    ids: [core]
  - name: app
    ids: [app]
homebrew_cores:
  - name: core
  - name: app
    ids: [app]
"#,
    )
    .expect("blocks");
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let mut config = scope_mode_config(mode, |c| {
            c.dockers_v2 = Some(vec![anodizer_core::config::DockerV2Config {
                images: vec![format!("o/{}", c.name)],
                ..Default::default()
            }]);
        });
        config.dockerhub = blocks.dockerhub.clone();
        config.npms = blocks.npms.clone();
        config.pypis = blocks.pypis.clone();
        config.homebrew_cores = blocks.homebrew_cores.clone();
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        let mut seen: Vec<(Option<String>, [Vec<String>; 4])> = Vec::new();
        anodizer_core::crate_scope::for_each_publish_pass(&mut ctx, |ctx| {
            seen.push((
                anodizer_core::crate_scope::publish_pass_crate(ctx),
                [
                    crate::dockerhub::active_dockerhub_configs(ctx)
                        .iter()
                        .filter_map(|e| e.description.clone())
                        .collect(),
                    crate::npm::publisher::active_npm_configs(ctx)
                        .iter()
                        .filter_map(|e| e.name.clone())
                        .collect(),
                    crate::pypi::publisher::active_pypi_configs(ctx)
                        .iter()
                        .filter_map(|e| e.name.clone())
                        .collect(),
                    crate::homebrew_core::publisher::active_homebrew_core_configs(ctx)
                        .iter()
                        .filter_map(|e| e.name.clone())
                        .collect(),
                ],
            ));
            Ok(())
        })
        .expect("passes");
        let both = || vec!["core".to_string(), "app".to_string()];
        let only = |k: &str| vec![k.to_string()];
        if mode == "per-crate" {
            assert_eq!(
                seen,
                vec![
                    (
                        Some("app".into()),
                        [only("app"), only("app"), only("app"), only("app")]
                    ),
                    (
                        Some("core".into()),
                        [only("core"), only("core"), only("core"), only("core")]
                    ),
                ],
                "{mode}"
            );
        } else {
            assert_eq!(
                seen,
                vec![(None, [both(), both(), both(), both()])],
                "{mode}"
            );
        }
    }
}

#[test]
fn the_top_level_aur_sources_are_left_to_the_release_owners_pass() {
    let blocks: anodizer_core::config::Config = serde_yaml_ng::from_str(
        r#"
aur_sources:
  - name: demo
    url_template: "https://example.com/demo-{{ .Version }}.tar.gz"
"#,
    )
    .expect("blocks");
    let repo = two_family_repo();
    let mut config = scope_mode_config("per-crate", |_| {});
    config.aur_sources = blocks.aur_sources;
    let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
    ctx.options.selected_crates = vec!["app".to_string()];
    let log = ctx.logger("publish-test");
    let mut pushed = Vec::new();
    crate::aur_source::publish::publish_top_level_aur_sources_into(&mut ctx, &log, &mut pushed)
        .expect("app's run leaves the entry to core");
    assert!(pushed.is_empty(), "{pushed:?}");
    let skips = ctx.skip_memento.snapshot();
    assert!(skips.is_empty(), "no entry was attempted: {skips:?}");
}

/// In a run that spans several workspaces, the pass of a crate whose
/// workspace lists `publish`, or a publisher, in its `skip:` publishes
/// nothing, and the next pass runs with the run's own skip list. A single
/// crate and a lockstep workspace publish in one run for every crate, so
/// the release command applies an entry only when every workspace lists it
/// (`a_workspace_skip_is_applied_or_named_in_every_config_mode`).
#[test]
fn a_pass_whose_workspace_skips_publish_or_the_publisher_publishes_nothing_in_every_config_mode() {
    use anodizer_core::config::WorkspaceConfig;
    for token in ["publish", "uploads"] {
        for mode in SCOPE_MODES {
            let repo = two_family_repo();
            let dist = tempfile::tempdir().expect("dist");
            let mut ctx = mode_ctx(mode, repo.path(), dist.path());
            let crates = std::mem::take(&mut ctx.config.crates);
            ctx.config.workspaces = Some(
                crates
                    .into_iter()
                    .map(|c| WorkspaceConfig {
                        name: format!("ws-{}", c.name),
                        skip: if c.name == "core" {
                            vec![token.to_string()]
                        } else {
                            vec![]
                        },
                        crates: vec![c],
                        ..Default::default()
                    })
                    .collect(),
            );
            let seen: Seen = Arc::default();
            let publishers: Vec<Box<dyn Publisher>> =
                vec![Box::new(Recording { seen: seen.clone() })];
            let log = ctx.logger("publish-test");
            PublishStage::run_publish_pipeline(&mut ctx, &log, &publishers)
                .unwrap_or_else(|e| panic!("{mode} {token}: {e:#}"));

            let seen = seen.lock().expect("lock").clone();
            let selections: Vec<Vec<String>> = seen.into_iter().map(|(s, _)| s).collect();
            let expected: Vec<Vec<String>> = match mode {
                "per-crate" => vec![vec!["app".to_string()]],
                _ => vec![vec![]],
            };
            assert_eq!(selections, expected, "{mode} {token}");
            assert!(
                ctx.options.skip_stages.is_empty(),
                "{mode} {token}: skip restored"
            );
        }
    }
}

/// A run whose every pass is left out by its workspace's `skip: [publish]`
/// dispatches nothing, and the summary reads the publish stage as not run;
/// a run with one pass that dispatches keeps it attempted.
#[test]
fn a_run_whose_every_pass_skips_publish_reads_as_not_run_in_every_config_mode() {
    use anodizer_core::config::WorkspaceConfig;
    for mode in SCOPE_MODES {
        for (selection, dispatches) in [(vec!["core".to_string()], false), (vec![], true)] {
            let repo = two_family_repo();
            let dist = tempfile::tempdir().expect("dist");
            let mut ctx = mode_ctx(mode, repo.path(), dist.path());
            let crates = std::mem::take(&mut ctx.config.crates);
            ctx.config.workspaces = Some(
                crates
                    .into_iter()
                    .map(|c| WorkspaceConfig {
                        name: format!("ws-{}", c.name),
                        skip: if c.name == "core" {
                            vec!["publish".to_string()]
                        } else {
                            vec![]
                        },
                        crates: vec![c],
                        ..Default::default()
                    })
                    .collect(),
            );
            ctx.options.selected_crates = selection.clone();
            ctx.set_publish_attempted();
            let seen: Seen = Arc::default();
            let publishers: Vec<Box<dyn Publisher>> =
                vec![Box::new(Recording { seen: seen.clone() })];
            let log = ctx.logger("publish-test");
            PublishStage::run_publish_pipeline(&mut ctx, &log, &publishers)
                .unwrap_or_else(|e| panic!("{mode} {selection:?}: {e:#}"));
            let ran = !seen.lock().expect("lock").is_empty();
            let expect_ran = dispatches || mode != "per-crate";
            assert_eq!(ran, expect_ran, "{mode} {selection:?}: dispatched");
            assert_eq!(
                ctx.publish_attempted(),
                expect_ran,
                "{mode} {selection:?}: attempted"
            );
        }
    }
}

/// A publisher named by its token, recording the crate selection of each
/// run.
struct Named {
    name: &'static str,
    seen: Arc<Mutex<Vec<Vec<String>>>>,
}

impl Publisher for Named {
    fn name(&self) -> &str {
        self.name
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
        self.seen
            .lock()
            .expect("lock")
            .push(ctx.options.selected_crates.clone());
        Ok(PublishEvidence::new(self.name))
    }
}

/// A workspace's `skip:` list (`core`'s workspace skips `publish`, `cargo`,
/// a publisher whose work is one object per crate, or `uploads`, one that
/// runs once for the repository) in every run shape that applies no
/// overlay:
///
/// - per crate, both crates tagged at HEAD: core's pass publishes nothing;
/// - per crate, `--crate core`, and a push that tagged `core` alone with no
///   `--crate`: nothing runs, and the row names core and its workspace;
/// - per crate, `--crate app`: app publishes;
/// - lockstep (two workspaces, one tag): `cargo` runs for app alone,
///   `publish` and `uploads` run once for both (the release names them at
///   setup, `a_workspace_skip_is_applied_or_named_in_every_config_mode`).
///
/// A single crate is one workspace, whose whole list is in the run's
/// `--skip`.
#[test]
fn a_workspace_skip_reaches_every_run_shape_of_the_publish_stage() {
    use anodizer_core::log::{LogCapture, LogLevel};
    use anodizer_core::publish_report::SkipReason;
    use anodizer_core::test_helpers::tag_families::{in_workspaces, one_tagged_crate_repo};
    let shapes: [(&str, &str, &[&str], bool); 5] = [
        ("per-crate", "passes", &[], false),
        ("per-crate", "--crate core", &["core"], false),
        ("per-crate", "core tagged alone", &[], true),
        ("per-crate", "--crate app", &["app"], false),
        ("lockstep", "one tag", &[], false),
    ];
    for token in ["publish", "cargo", "uploads"] {
        for (mode, shape, selected, core_alone) in shapes {
            let repo = if core_alone {
                one_tagged_crate_repo()
            } else {
                two_family_repo()
            };
            let dist = tempfile::tempdir().expect("dist");
            let mut config = in_workspaces(scope_mode_config(mode, |_| {}), "core", &[token]);
            config.dist = dist.path().to_path_buf();
            let mut ctx = scope_mode_ctx(
                repo.path(),
                config,
                ContextOptions {
                    selected_crates: selected.iter().map(|s| s.to_string()).collect(),
                    ..Default::default()
                },
            );
            let capture = LogCapture::new();
            ctx.with_log_capture(capture.clone());
            let seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
            let name = if token == "publish" { "cargo" } else { token };
            let publishers: Vec<Box<dyn Publisher>> = vec![Box::new(Named {
                name,
                seen: seen.clone(),
            })];
            let log = ctx.logger("publish-test");
            let label = format!("{token}: {mode} {shape}");
            PublishStage::run_publish_pipeline(&mut ctx, &log, &publishers)
                .unwrap_or_else(|e| panic!("{label}: {e:#}"));

            let runs = seen.lock().expect("lock").clone();
            let core_skipped = shape != "--crate app";
            let expected: Vec<Vec<String>> = match (mode, shape) {
                ("lockstep", _) if token == "cargo" => vec![vec!["app".to_string()]],
                ("lockstep", _) => vec![vec![]],
                (_, "passes") | (_, "--crate app") => vec![vec!["app".to_string()]],
                _ => vec![],
            };
            assert_eq!(runs, expected, "{label}");
            let line = format!("skipped {token} for crate 'core' — workspace 'core' skips {token}");
            let printed = capture.printed_messages(LogLevel::Status);
            let lockstep_run_once = mode == "lockstep" && token != "cargo";
            assert_eq!(
                printed.iter().any(|l| l == &line),
                core_skipped && !lockstep_run_once,
                "{label}: {printed:#?}"
            );
            if token != "publish" && core_skipped && !lockstep_run_once && mode == "per-crate" {
                let rows: Vec<(Option<String>, PublisherOutcome)> = ctx
                    .publish_report()
                    .expect("report")
                    .results
                    .iter()
                    .filter(|r| r.name == token)
                    .map(|r| (r.crate_name.clone(), r.outcome.clone()))
                    .collect();
                assert!(
                    rows.contains(&(
                        Some("core".to_string()),
                        PublisherOutcome::Skipped(SkipReason::WorkspaceSkipped)
                    )),
                    "{label}: {rows:?}"
                );
            }
            assert_eq!(
                ctx.options.selected_crates,
                selected.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                "{label}: selection restored"
            );
            assert!(ctx.options.skip_stages.is_empty(), "{label}: skip restored");
            assert!(
                ctx.workspace_skip.is_none(),
                "{label}: no workspace skip left"
            );
        }
    }
}

/// Every top-level field of `Config`, sorted by what a run that tags its
/// crates separately does with it. A field added to `Config` fails
/// [`every_top_level_config_field_is_classified_by_its_publish_pass`] until
/// it is put in one of these lists.
///
/// Repository-level: one remote object for the whole repository, published
/// once, in the pass of the crate that owns it.
const REPOSITORY_LEVEL_FIELDS: &[(&str, &str)] = &[
    (
        "mcp",
        "one server version; owned by the crate whose image it names",
    ),
    (
        "schemastore",
        "one catalog pull request; owned by the release owner",
    ),
    (
        "dockerhub",
        "one description per entry; owned by the crate pushing its image",
    ),
    (
        "npms",
        "one package per entry; owned by the crate whose archives it packs",
    ),
    (
        "pypis",
        "one project per entry; owned by the crate whose binaries it packs",
    ),
    (
        "homebrew_cores",
        "one formula bump per entry; owned by the crate whose binaries it packs",
    ),
    (
        "aur_sources",
        "one source package per entry; owned by the release owner",
    ),
    (
        "homebrew_casks",
        "one cask per entry; owned by the crate whose macOS downloads it packs",
    ),
    (
        "iru",
        "one Custom App when library_item_id names it; owned by the crate whose macOS downloads it uploads",
    ),
];

/// Per pass: each pass publishes the artifacts of its own crate, so every
/// pass runs the entry.
const PER_PASS_FIELDS: &[(&str, &str)] = &[
    ("artifactories", "uploads the pass's artifacts"),
    ("cloudsmiths", "uploads the pass's packages"),
    ("uploads", "uploads the pass's artifacts"),
    ("gemfury", "pushes the pass's packages"),
    (
        "publishers",
        "a custom publisher runs over the pass's artifacts",
    ),
    ("release", "the release of the pass's crate tag"),
    (
        "crates",
        "each crate's own publisher blocks run in its own pass",
    ),
    (
        "workspaces",
        "each workspace's crates run in their own passes",
    ),
];

/// Not a publisher entry: read by the build, the config loader or another
/// stage, never published in a pass.
const NOT_A_PUBLISHER_FIELDS: &[(&str, &str)] = &[
    ("version", "the config schema version"),
    ("project_name", "the project's name"),
    ("dist", "the output directory"),
    ("includes", "config files merged at load"),
    ("env_files", "token files read at load"),
    ("defaults", "values folded into each crate at load"),
    ("before", "hooks run before the pipeline"),
    ("after", "hooks run after the pipeline"),
    ("on_error", "hooks run on a failure"),
    ("always", "hooks run at the end of every run"),
    ("before_publish", "hooks run before the publish stage"),
    ("changelog", "the changelog stage"),
    ("signs", "the sign stage"),
    ("binary_signs", "the sign stage"),
    ("docker_signs", "the docker sign stage"),
    ("upx", "the upx stage"),
    ("snapshot", "snapshot naming"),
    ("nightly", "nightly naming"),
    ("announce", "the announce stage, after every pass"),
    ("report_sizes", "the size report"),
    ("env", "environment for templates and hooks"),
    ("variables", "template variables"),
    ("version_files", "files rewritten by the tag command"),
    ("tag", "the tag command"),
    ("git", "tag discovery"),
    ("partial", "split builds"),
    (
        "source",
        "the source archive stage (repository-level artifact)",
    ),
    ("sboms", "the sbom stage"),
    ("attestations", "the attestation stage"),
    ("github_urls", "the forge's addresses"),
    ("gitlab_urls", "the forge's addresses"),
    ("gitea_urls", "the forge's addresses"),
    ("force_token", "which forge token a run uses"),
    ("notarize", "the notarize stage"),
    ("metadata", "project metadata for templates"),
    (
        "template_files",
        "the templated files stage (repository-level artifact)",
    ),
    ("monorepo", "tag prefix and directory of a monorepo"),
    ("makeselfs", "the makeself stage"),
    (
        "install_scripts",
        "the install script stage (repository-level artifact)",
    ),
    ("appimages", "the appimage stage"),
    ("verify_release", "the landing checks after publish"),
    ("preflight", "the preflight engine"),
    ("srpms", "the source RPM stage (repository-level artifact)"),
    ("milestones", "the milestone close after the release"),
    ("retry", "the retry policy"),
    ("derived_metadata", "filled at load from Cargo metadata"),
    ("derived_tag_template", "filled at load"),
    ("filled_from_defaults", "filled at load"),
    ("release_from_top_level", "filled at load"),
    ("hook_keys", "filled at load"),
    ("repository_crates", "filled by the workspace overlay"),
    ("repository_workspaces", "filled by the workspace overlay"),
];

#[test]
fn every_top_level_config_field_is_classified_by_its_publish_pass() {
    let source = anodizer_core::test_helpers::test_sources::production_corpus()
        .iter()
        .find(|s| s.path.ends_with("crates/core/src/config/mod.rs"))
        .expect("the config module is in the corpus");
    let start = source
        .text
        .find("pub struct Config {")
        .expect("struct Config");
    let body = &source.text[start..];
    let body = &body[..body.find("\n}").expect("end of struct Config")];
    let fields: Vec<&str> = body
        .lines()
        .filter_map(|l| l.strip_prefix("    pub "))
        .filter_map(|l| l.split(':').next())
        .collect();
    assert!(fields.len() > 60, "read {} fields", fields.len());
    let lists = [
        REPOSITORY_LEVEL_FIELDS,
        PER_PASS_FIELDS,
        NOT_A_PUBLISHER_FIELDS,
    ];
    let classified: Vec<&str> = lists
        .iter()
        .flat_map(|l| l.iter().map(|(f, _)| *f))
        .collect();
    let unclassified: Vec<&&str> = fields.iter().filter(|f| !classified.contains(f)).collect();
    assert!(
        unclassified.is_empty(),
        "classify these Config fields as repository-level, per pass or not a publisher: {unclassified:?}"
    );
    let stale: Vec<&&str> = classified.iter().filter(|f| !fields.contains(f)).collect();
    assert!(
        stale.is_empty(),
        "no Config field has these names: {stale:?}"
    );
    let mut sorted = classified.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), classified.len(), "a field is in two lists");
}

/// Where each repository-level field is held to its owner's pass: a
/// publisher's `repository_level_owners` impl, which the dispatch reads, or
/// a body that asks `publishes_owned_entry` before it publishes (the
/// top-level casks and AUR sources run outside the publisher dispatch).
const REPOSITORY_LEVEL_GATES: &[(&str, &str, &str)] = &[
    (
        "mcp",
        "crates/stage-publish/src/mcp/publisher.rs",
        "fn repository_level_owners",
    ),
    (
        "schemastore",
        "crates/stage-publish/src/schemastore/mod.rs",
        "fn repository_level_owners",
    ),
    (
        "dockerhub",
        "crates/stage-publish/src/dockerhub/mod.rs",
        "fn repository_level_owners",
    ),
    (
        "npms",
        "crates/stage-publish/src/npm/publisher.rs",
        "fn repository_level_owners",
    ),
    (
        "pypis",
        "crates/stage-publish/src/pypi/publisher.rs",
        "fn repository_level_owners",
    ),
    (
        "homebrew_cores",
        "crates/stage-publish/src/homebrew_core/publisher.rs",
        "fn repository_level_owners",
    ),
    (
        "iru",
        "crates/stage-publish/src/iru/publisher.rs",
        "fn repository_level_owners",
    ),
    (
        "aur_sources",
        "crates/stage-publish/src/aur_source/publish.rs",
        "publishes_owned_entry(",
    ),
    (
        "homebrew_casks",
        "crates/stage-publish/src/homebrew/publish_top.rs",
        "publishes_owned_entry(",
    ),
];

/// Every repository-level field names the place its owner gate is read,
/// that place still holds the gate, and every production
/// `repository_level_owners` impl belongs to one of the fields, so a new
/// repository-level publisher, or a gate moved or dropped, fails here.
#[test]
fn every_repository_level_field_maps_to_an_owner_impl_or_a_named_gate() {
    let fields: Vec<&str> = REPOSITORY_LEVEL_FIELDS.iter().map(|(f, _)| *f).collect();
    let gated: Vec<&str> = REPOSITORY_LEVEL_GATES.iter().map(|(f, _, _)| *f).collect();
    let mut a = fields.clone();
    let mut b = gated.clone();
    a.sort_unstable();
    b.sort_unstable();
    assert_eq!(
        a, b,
        "REPOSITORY_LEVEL_GATES must name each repository-level field once"
    );
    let corpus = anodizer_core::test_helpers::test_sources::production_corpus();
    let file = |suffix: &str| {
        corpus
            .iter()
            .find(|s| s.path.ends_with(suffix))
            .unwrap_or_else(|| panic!("{suffix} is in the corpus"))
    };
    for (field, path, needle) in REPOSITORY_LEVEL_GATES {
        assert!(
            file(path).bodies.iter().any(|b| b.contains(needle)),
            "{field}: no body of {path} holds `{needle}`"
        );
    }
    let impls: Vec<String> = corpus
        .iter()
        .filter(|s| {
            s.bodies
                .iter()
                .any(|b| b.contains("fn repository_level_owners"))
        })
        // The trait's own default, which answers `None`.
        .filter(|s| !s.path.ends_with("crates/core/src/publisher.rs"))
        .map(|s| s.path.to_string_lossy().replace('\\', "/"))
        .collect();
    for path in &impls {
        assert!(
            REPOSITORY_LEVEL_GATES
                .iter()
                .any(|(_, p, n)| path.ends_with(p) && *n == "fn repository_level_owners"),
            "{path} implements repository_level_owners for no field in REPOSITORY_LEVEL_GATES"
        );
    }
}

/// A top-level cask is one remote file, published in the pass of the crate
/// whose macOS downloads it packs: the crate its `ids` name, else the crate
/// that built a darwin download. The entry here has no `repository`, so the
/// pass that owns it records a skip for it and every other pass leaves it
/// alone without one.
#[test]
fn a_top_level_cask_is_published_only_in_the_pass_of_the_crate_whose_downloads_it_packs() {
    for (ids, owner) in [(None, "app"), (Some(vec!["core".to_string()]), "core")] {
        for mode in SCOPE_MODES {
            let repo = two_family_repo();
            let mut config = scope_mode_config(mode, |_| {});
            config.homebrew_casks = Some(vec![anodizer_core::config::HomebrewCaskConfig {
                name: Some("demo".to_string()),
                ids: ids.clone(),
                ..Default::default()
            }]);
            let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
            let core = if mode == "single" { "app" } else { "core" };
            let mut linux = artifact(core, "core-linux.tar.gz");
            linux.target = Some("x86_64-unknown-linux-gnu".to_string());
            let mut darwin = artifact("app", "app-darwin.tar.gz");
            darwin.target = Some("aarch64-apple-darwin".to_string());
            ctx.artifacts.add(linux);
            ctx.artifacts.add(darwin);
            let mut attempts: Vec<(Option<String>, usize)> = Vec::new();
            anodizer_core::crate_scope::for_each_publish_pass(&mut ctx, |ctx| {
                let before = ctx.skip_memento.snapshot().len();
                let log = ctx.logger("publish-test");
                crate::homebrew::publish_top_level_homebrew_casks(ctx, &log).expect("the cask run");
                attempts.push((
                    anodizer_core::crate_scope::publish_pass_crate(ctx),
                    ctx.skip_memento.snapshot().len() - before,
                ));
                Ok(())
            })
            .expect("passes");
            if mode == "per-crate" {
                for (pass, attempted) in &attempts {
                    let pass = pass.as_deref().expect("a pass names its crate");
                    assert_eq!(
                        *attempted,
                        usize::from(pass == owner),
                        "{mode}, ids {ids:?}: {pass}'s pass and the owner {owner}"
                    );
                }
                assert_eq!(attempts.len(), 2, "{mode}");
            } else {
                assert_eq!(attempts, vec![(None, 1)], "{mode}, ids {ids:?}");
            }
        }
    }
}

/// A top-level cask and the top-level `aur_sources` belong to one crate, so
/// the `skip:` of that crate's workspace leaves them out in every mode: in
/// the crate's own pass when the crates tag separately, in the one run of
/// the publisher when they share a tag (where the other crate's work still
/// runs), and for the whole run with a single crate, whose workspace's list
/// is the run's `--skip`.
#[test]
fn a_workspace_skip_leaves_out_its_crates_top_level_cask_and_aur_sources_in_every_config_mode() {
    use anodizer_core::log::LogLevel;
    use anodizer_core::test_helpers::tag_families::in_workspaces;
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let mut config = scope_mode_config(mode, |c| c.release = Some(Default::default()));
        let owner = config.release_owner_crate_name().to_string();
        config.homebrew_casks = Some(vec![anodizer_core::config::HomebrewCaskConfig {
            name: Some("demo".to_string()),
            ids: Some(vec![owner.clone()]),
            ..Default::default()
        }]);
        config.aur_sources = Some(vec![anodizer_core::config::AurSourceConfig {
            description: Some("a thing".to_string()),
            ..Default::default()
        }]);
        let config = in_workspaces(config, &owner, &["homebrew", "upstream-aur"]);
        let mut ctx = scope_mode_ctx(
            repo.path(),
            config,
            ContextOptions {
                dry_run: true,
                ..Default::default()
            },
        );
        if mode == "single" {
            ctx.options.skip_stages = ctx.config.workspace_skip_shared();
            assert!(
                ctx.publisher_deselected("homebrew") && ctx.publisher_deselected("upstream-aur"),
                "{mode}"
            );
            continue;
        }
        let mut darwin = artifact(&owner, "demo-darwin.tar.gz");
        darwin.target = Some("aarch64-apple-darwin".to_string());
        ctx.artifacts.add(darwin);
        let capture = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(capture.clone());
        let mut attempts = 0;
        let mut pushed = Vec::new();
        anodizer_core::crate_scope::for_each_publish_pass(&mut ctx, |ctx| {
            let log = ctx.logger("publish-test");
            let before = ctx.skip_memento.snapshot().len();
            if !ctx.publisher_deselected("homebrew") {
                crate::homebrew::publish_top_level_homebrew_casks(ctx, &log).expect("casks");
            }
            if !ctx.publisher_deselected("upstream-aur") {
                pushed.extend(
                    crate::aur_source::publish_top_level_aur_sources(ctx, &log).expect("aur"),
                );
            }
            attempts += ctx.skip_memento.snapshot().len() - before;
            Ok(())
        })
        .expect("passes");
        assert_eq!((attempts, pushed.len()), (0, 0), "{mode}");
        if mode == "lockstep" {
            let status = capture.printed_messages(LogLevel::Status);
            for line in [
                "skipped homebrew for crate 'core' — workspace 'core' skips homebrew",
                "skipped upstream-aur for crate 'core' — workspace 'core' skips upstream-aur",
            ] {
                assert!(status.iter().any(|m| m == line), "{mode}: {status:?}");
            }
        }
    }
}

/// An npm, PyPI or homebrew-core entry with no `ids` belongs to the crate
/// whose artifacts it packs. Here `core` is a library whose build is skipped
/// and `app` builds the binary, so `app`'s pass publishes every entry,
/// `core`'s pass none, and a single crate or a lockstep workspace publishes
/// them in its one pass, as before.
#[test]
fn an_entry_without_ids_is_owned_by_the_crate_whose_artifacts_it_packs_in_every_config_mode() {
    let blocks: anodizer_core::config::Config = serde_yaml_ng::from_str(
        "npms:\n  - name: demo-cli\npypis:\n  - name: demo\nhomebrew_cores:\n  - name: demo\n",
    )
    .expect("blocks");
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let mut config = scope_mode_config(mode, |c| {
            if c.name == "core" {
                c.builds = Some(vec![anodizer_core::config::BuildConfig {
                    skip: Some(anodizer_core::config::StringOrBool::Bool(true)),
                    ..Default::default()
                }]);
            }
        });
        config.npms = blocks.npms.clone();
        config.pypis = blocks.pypis.clone();
        config.homebrew_cores = blocks.homebrew_cores.clone();
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        for (kind, file) in [
            (ArtifactKind::Archive, "app-linux.tar.gz"),
            (ArtifactKind::Binary, "app"),
        ] {
            let mut a = artifact("app", file);
            a.kind = kind;
            a.target = Some("x86_64-unknown-linux-gnu".to_string());
            ctx.artifacts.add(a);
        }
        let publishers = crate::registry::configured_publishers(&ctx);
        let mut seen: Vec<(Option<String>, Vec<String>)> = Vec::new();
        anodizer_core::crate_scope::for_each_publish_pass(&mut ctx, |ctx| {
            let mut active: Vec<String> = Vec::new();
            if !crate::npm::publisher::active_npm_configs(ctx).is_empty() {
                active.push("npm".to_string());
            }
            if !crate::pypi::publisher::active_pypi_configs(ctx).is_empty() {
                active.push("pypi".to_string());
            }
            if !crate::homebrew_core::publisher::active_homebrew_core_configs(ctx).is_empty() {
                active.push("homebrew-core".to_string());
            }
            for p in &publishers {
                if let Some(owners) = p.repository_level_owners(ctx) {
                    assert!(
                        owners.iter().all(|o| o == "app"),
                        "{mode}: {} is owned by {owners:?}",
                        p.name()
                    );
                }
            }
            seen.push((anodizer_core::crate_scope::publish_pass_crate(ctx), active));
            Ok(())
        })
        .expect("passes");
        let all = || {
            vec![
                "npm".to_string(),
                "pypi".to_string(),
                "homebrew-core".to_string(),
            ]
        };
        if mode == "per-crate" {
            assert_eq!(
                seen,
                vec![(Some("app".into()), all()), (Some("core".into()), vec![])],
                "{mode}"
            );
        } else {
            assert_eq!(seen, vec![(None, all())], "{mode}");
        }
    }
}

/// Each packed entry's row records the crate the run made the owner of
/// that entry, in the report and in the summary, for every kind
/// `packed_entries` lists: `core` builds only a bare binary and `app` a
/// macOS archive and binary, so the npm, cask and Iru entries pack `app`'s
/// archive and the PyPI and homebrew-core entries pack `core`'s binary
/// where `core` exists.
#[test]
fn every_packed_entry_row_records_the_owner_the_run_chose_in_every_config_mode() {
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let dist = tempfile::tempdir().expect("dist");
        let mut config = scope_mode_config(mode, |c| {
            if c.name == "core" {
                c.archives = anodizer_core::config::ArchivesConfig::Configs(
                    serde_yaml_ng::from_str("- formats: [binary]").expect("archives"),
                );
            }
        });
        config.dist = dist.path().to_path_buf();
        let blocks: anodizer_core::config::Config = serde_yaml_ng::from_str(
            "npms:\n  - name: demo-cli\npypis:\n  - name: demo\nhomebrew_cores:\n  - name: demo\n\
             homebrew_casks:\n  - name: demo\niru:\n  url: https://iru.example.com\n  \
             library_item_id: item-1\n",
        )
        .expect("blocks");
        config.npms = blocks.npms;
        config.pypis = blocks.pypis;
        config.homebrew_cores = blocks.homebrew_cores;
        config.homebrew_casks = blocks.homebrew_casks;
        config.iru = blocks.iru;
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        if mode != "single" {
            let mut core = artifact("core", "core");
            core.kind = ArtifactKind::Binary;
            ctx.artifacts.add(core);
        }
        for (kind, file) in [
            (ArtifactKind::Archive, "app.tar.gz"),
            (ArtifactKind::Binary, "app"),
        ] {
            let mut a = artifact("app", file);
            a.kind = kind;
            a.target = Some("aarch64-apple-darwin".to_string());
            ctx.artifacts.add(a);
        }
        let binary_owner = if mode == "single" { "app" } else { "core" };
        let want: Vec<(&str, &str, &str)> = vec![
            (crate::npm::NpmPublisher::PUBLISHER_NAME, "npms[0]", "app"),
            (
                crate::pypi::PypiPublisher::PUBLISHER_NAME,
                "pypis[0]",
                binary_owner,
            ),
            (
                crate::homebrew_core::publisher::HomebrewCorePublisher::PUBLISHER_NAME,
                "homebrew_cores[0]",
                binary_owner,
            ),
            (
                crate::homebrew::publisher::HomebrewPublisher::PUBLISHER_NAME,
                "homebrew_casks[0]",
                "app",
            ),
            (crate::iru::IruPublisher::PUBLISHER_NAME, "iru", "app"),
        ];
        let listed: Vec<(&str, String)> = crate::packed_entries::packed_entries(&ctx.config)
            .into_iter()
            .map(|e| (e.publisher, e.key))
            .collect();
        assert_eq!(
            listed,
            want.iter()
                .map(|(p, k, _)| (*p, k.to_string()))
                .collect::<Vec<_>>(),
            "{mode}: every packed kind is in the fixture"
        );
        let publishers: Vec<_> = want
            .iter()
            .map(|(p, _, _)| fake(p, PublisherGroup::Submitter, true, FakeOutcome::Succeed))
            .collect();
        let log = ctx.logger("publish-test");
        PublishStage::run_publish_pipeline(&mut ctx, &log, &publishers)
            .unwrap_or_else(|e| panic!("{mode}: {e:#}"));
        let report = ctx.publish_report().expect("report");
        let run_dir = crate::run_dir(&ctx, &crate::derive_run_id(&ctx));
        let summary = std::fs::read_to_string(run_dir.join("summary.json")).expect("summary.json");
        let summary = crate::run_summary::parse_run_summary_lenient(&summary).expect("summary");
        for (publisher, key, owner) in &want {
            let rows: Vec<_> = report
                .results
                .iter()
                .filter(|r| r.name == *publisher)
                .collect();
            assert!(!rows.is_empty(), "{mode}: no {publisher} row");
            let expected: std::collections::BTreeMap<String, String> =
                [(key.to_string(), owner.to_string())].into();
            for row in rows {
                assert_eq!(row.entry_owners, expected, "{mode}: {row:?}");
            }
            assert_eq!(
                summary.recorded_entry_owners(publisher, key),
                vec![owner.to_string()],
                "{mode}: {publisher}"
            );
        }
    }
}

/// A publisher that publishes each crate, whose only work belongs to the
/// crate a workspace's `skip:` leaves out (a crate-level block, a top-level
/// cask or the top-level `aur_sources`), records `skipped-workspace` and
/// prints the skip line once: the narrowing that leaves the crate out and
/// the top-level path that leaves its entry out name the same line. A run
/// whose crates tag separately leaves the crate's pass out by its skip set.
/// A single crate puts its workspace's list in the run's `--skip`
/// (`a_workspace_skip_leaves_out_its_crates_top_level_cask_and_aur_sources_in_every_config_mode`).
#[test]
fn a_publisher_whose_only_work_a_workspace_skips_reads_skipped_workspace_and_says_so_once_in_every_config_mode()
 {
    use anodizer_core::SkipReason;
    use anodizer_core::log::LogLevel;
    use anodizer_core::test_helpers::tag_families::in_workspaces;
    let cases: [(&str, &str, &str); 11] = [
        ("cargo", "cargo", "crate"),
        ("homebrew", "homebrew", "crate"),
        ("homebrew", "homebrew_casks", "top"),
        ("scoop", "scoop", "crate"),
        ("chocolatey", "chocolatey", "crate"),
        ("winget", "winget", "crate"),
        ("aur", "aur", "crate"),
        ("upstream-aur", "aur_source", "crate"),
        ("upstream-aur", "aur_sources", "top"),
        ("krew", "krew", "crate"),
        ("nix", "nix", "crate"),
    ];
    for (token, key, level) in cases {
        for mode in ["lockstep", "per-crate"] {
            let repo = two_family_repo();
            let dist = tempfile::tempdir().expect("dist");
            let mut config = scope_mode_config(mode, |c| {
                if c.name == "core" && level == "crate" {
                    c.publish = Some(
                        serde_yaml_ng::from_str(&format!("{key}: {{}}"))
                            .unwrap_or_else(|e| panic!("{key}: {e}")),
                    );
                }
            });
            config.dist = dist.path().to_path_buf();
            if level == "top" {
                let top: anodizer_core::config::Config = serde_yaml_ng::from_str(&format!(
                    "{key}:\n  - name: demo\n    ids: [core]\n    description: a thing\n"
                ))
                .unwrap_or_else(|e| panic!("{key}: {e}"));
                config.homebrew_casks = top.homebrew_casks;
                config.aur_sources = top.aur_sources;
            }
            let config = in_workspaces(config, "core", &[token]);
            let mut ctx = scope_mode_ctx(
                repo.path(),
                config,
                ContextOptions {
                    dry_run: true,
                    ..Default::default()
                },
            );
            let mut darwin = artifact("core", "core-darwin.tar.gz");
            darwin.target = Some("aarch64-apple-darwin".to_string());
            ctx.artifacts.add(darwin);
            let capture = anodizer_core::log::LogCapture::new();
            ctx.with_log_capture(capture.clone());
            let publishers = crate::registry::configured_publishers(&ctx);
            assert!(
                publishers.iter().any(|p| p.name() == token),
                "{token} {key} {mode}: registered"
            );
            let log = ctx.logger("publish-test");
            PublishStage::run_publish_pipeline(&mut ctx, &log, &publishers)
                .unwrap_or_else(|e| panic!("{token} {key} {mode}: {e:#}"));
            let rows: Vec<(Option<String>, PublisherOutcome)> = ctx
                .publish_report()
                .expect("report")
                .results
                .iter()
                .filter(|r| r.name == token)
                .map(|r| (r.crate_name.clone(), r.outcome.clone()))
                .collect();
            let core_row = rows
                .iter()
                .find(|(c, _)| mode == "lockstep" || c.as_deref() == Some("core"))
                .unwrap_or_else(|| panic!("{token} {key} {mode}: a row for core: {rows:?}"));
            assert_eq!(
                core_row.1,
                PublisherOutcome::Skipped(SkipReason::WorkspaceSkipped),
                "{token} {key} {mode}: {rows:?}"
            );
            let line = format!("skipped {token} for crate 'core' — workspace 'core' skips {token}");
            let status = capture.printed_messages(LogLevel::Status);
            assert_eq!(
                status.iter().filter(|m| **m == line).count(),
                1,
                "{token} {key} {mode}: {status:#?}"
            );
        }
    }
}
