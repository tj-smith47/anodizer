use std::path::PathBuf;

use anodizer_core::config::{ReleaseConfig, ScmRepoConfig};
use anodizer_core::context::ContextOptions;
use anodizer_core::log::LogCapture;
use anodizer_core::stage::Stage;
use anodizer_core::test_helpers::TestContextBuilder;
use anodizer_core::test_helpers::tag_families::{
    SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
};

use super::{CrateAssets, merge_release_assets};

fn repo() -> Option<ScmRepoConfig> {
    Some(ScmRepoConfig {
        owner: "o".to_string(),
        name: "r".to_string(),
        token: None,
    })
}

/// Two crates of one tag whose release blocks set `draft` and
/// `name_template` differently are refused before any release, naming both
/// crates and both fields; their own `ids:` and `skip_upload:` differ
/// without a refusal. One crate, and crates under their own tags, release.
#[test]
fn crates_sharing_a_release_whose_blocks_disagree_are_refused_in_every_config_mode() {
    for differ in [true, false] {
        for mode in SCOPE_MODES {
            let repo_dir = two_family_repo();
            let config = scope_mode_config(mode, |c| {
                let app = c.name == "app";
                c.release = Some(ReleaseConfig {
                    github: repo(),
                    draft: (differ && app).then_some(true),
                    name_template: (differ && app).then(|| "{{ .Tag }} app".to_string()),
                    ids: app.then(|| vec!["app".to_string()]),
                    skip_upload: app.then_some(anodizer_core::config::StringOrBool::Bool(true)),
                    ..Default::default()
                });
            });
            let options = ContextOptions {
                dry_run: true,
                ..Default::default()
            };
            let mut ctx = scope_mode_ctx(repo_dir.path(), config, options);
            let capture = LogCapture::new();
            ctx.with_log_capture(capture.clone());
            let result = crate::ReleaseStage.run(&mut ctx);
            if differ && mode == "lockstep" {
                let err = format!("{:#}", result.expect_err(mode));
                assert_eq!(
                    err,
                    "release: crates 'core' and 'app' share the release v1.0.0, but their \
                     release blocks set release.draft, release.name_template differently \
                     (release.draft: core leaves it unset, app renders 'true'; \
                     release.name_template: core leaves it unset, app renders 'v1.0.0 app'); one \
                     release takes one value for each, so write the same in both (each crate \
                     keeps its own ids, exclude, extra_files, templated_extra_files, \
                     include_meta, skip_upload, skip)"
                );
                assert!(
                    !capture
                        .all_messages()
                        .iter()
                        .any(|(_, m)| m.starts_with("(dry-run) release notes")),
                    "{mode}: no release is made"
                );
            } else {
                result.unwrap_or_else(|e| panic!("{mode} differ={differ}: {e:#}"));
            }
        }
    }
}

/// The blocks of one release are compared as each renders in its own
/// crate's scope: `make_latest: true` beside `make_latest: "true"`, and
/// `{{ .Tag }}` beside `{{ Tag }}`, are one value; one template that
/// renders each crate's own name is two.
#[test]
fn crates_sharing_a_release_are_compared_by_what_their_blocks_render_in_every_config_mode() {
    use anodizer_core::config::MakeLatestConfig;
    for (case, template) in [("agree", None), ("differ", Some("{{ CrateName }}"))] {
        for mode in SCOPE_MODES {
            let repo_dir = two_family_repo();
            let config = scope_mode_config(mode, |c| {
                let app = c.name == "app";
                c.release = Some(ReleaseConfig {
                    github: repo(),
                    make_latest: Some(if app {
                        MakeLatestConfig::String("true".to_string())
                    } else {
                        MakeLatestConfig::Bool(true)
                    }),
                    name_template: Some(template.map_or_else(
                        || if app { "{{ .Tag }}" } else { "{{ Tag }}" }.to_string(),
                        str::to_string,
                    )),
                    ..Default::default()
                });
            });
            let options = ContextOptions {
                dry_run: true,
                ..Default::default()
            };
            let mut ctx = scope_mode_ctx(repo_dir.path(), config, options);
            let result = crate::ReleaseStage.run(&mut ctx);
            if template.is_some() && mode == "lockstep" {
                let err = format!("{:#}", result.expect_err(mode));
                assert!(
                    err.contains(
                        "release blocks set release.name_template differently \
                         (release.name_template: core renders 'core', app renders 'app')"
                    ),
                    "{mode}: {err}"
                );
            } else {
                result.unwrap_or_else(|e| panic!("{mode} {case}: {e:#}"));
            }
        }
    }
}

/// Two crates of one release whose checksum algorithms differ are refused
/// before any release, naming both crates and both algorithms: the release
/// holds one combined checksums file for both. A crate on its own release
/// keeps its own algorithm.
#[test]
fn crates_sharing_a_release_with_different_checksum_algorithms_are_refused_in_every_config_mode() {
    for mode in SCOPE_MODES {
        let repo_dir = two_family_repo();
        let config = scope_mode_config(mode, |c| {
            c.release = Some(ReleaseConfig {
                github: repo(),
                ..Default::default()
            });
            if c.name == "app" {
                c.checksum = Some(anodizer_core::config::ChecksumConfig {
                    algorithm: Some("sha512".to_string()),
                    ..Default::default()
                });
            }
        });
        let options = ContextOptions {
            dry_run: true,
            ..Default::default()
        };
        let mut ctx = scope_mode_ctx(repo_dir.path(), config, options);
        let result = crate::ReleaseStage.run(&mut ctx);
        if mode == "lockstep" {
            assert_eq!(
                format!("{:#}", result.expect_err(mode)),
                "release: crates 'core' and 'app' share the release v1.0.0, but \
                 checksum.algorithm is 'sha256' for core and 'sha512' for app; the release \
                 holds one combined checksums file for both, so set the same algorithm for \
                 both crates"
            );
        } else {
            result.unwrap_or_else(|e| panic!("{mode}: {e:#}"));
        }
    }
}

fn assets(name: &str, skip_upload: bool, entries: Vec<(PathBuf, Option<String>)>) -> CrateAssets {
    CrateAssets {
        crate_name: name.to_string(),
        skip_upload,
        entries,
        rendered: Default::default(),
    }
}

/// The assets of a shared release: one upload for a name both crates
/// produce with the same bytes, a refusal naming both crates and the name
/// when the bytes differ, and each crate's `skip_upload` keeping only its
/// own assets off.
#[test]
fn a_shared_release_takes_each_name_once_and_each_crates_own_skip_upload() {
    let tmp = tempfile::tempdir().unwrap();
    let file = |name: &str, body: &str| {
        let path = tmp.path().join(name);
        std::fs::write(&path, body).unwrap();
        path
    };
    let core_archive = file("core.tar.gz", "core");
    let app_archive = file("app.tar.gz", "app");
    let notes_a = file("notes-a.md", "same notes");
    let notes_b = file("notes-b.md", "same notes");
    let notes_c = file("notes-c.md", "other notes");
    let mut ctx = TestContextBuilder::new().build();
    let capture = LogCapture::new();
    ctx.with_log_capture(capture.clone());
    let log = ctx.logger("release");
    let notes = Some("NOTES.md".to_string());

    let (entries, uploading) = merge_release_assets(
        &log,
        "v1.0.0",
        vec![
            assets(
                "core",
                false,
                vec![
                    (core_archive.clone(), None),
                    (notes_a.clone(), notes.clone()),
                ],
            ),
            assets(
                "app",
                false,
                vec![
                    (app_archive.clone(), None),
                    (notes_b.clone(), notes.clone()),
                ],
            ),
        ],
    )
    .unwrap();
    assert_eq!(
        entries,
        vec![
            (core_archive.clone(), None),
            (notes_a.clone(), notes.clone()),
            (app_archive.clone(), None)
        ]
    );
    assert_eq!(uploading, vec!["core".to_string(), "app".to_string()]);

    let err = merge_release_assets(
        &log,
        "v1.0.0",
        vec![
            assets("core", false, vec![(notes_a.clone(), notes.clone())]),
            assets("app", false, vec![(notes_c.clone(), notes.clone())]),
        ],
    )
    .unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        format!(
            "release: crates 'core' and 'app' both put an asset named 'NOTES.md' on the release \
             v1.0.0 from different files ({} and {}); a release holds one asset per name, so \
             rename one (its `name_template` or `dst`) or list it in one crate's release only",
            anodizer_core::path_util::display_path(&notes_a),
            anodizer_core::path_util::display_path(&notes_c),
        )
    );

    // Two crates rendering one `dst` write one path, so the texts they
    // rendered are compared, not the file both wrote.
    let shared_dst = file("NOTES.md", "app");
    let rendered = |name: &str, text: &str| {
        let mut a = assets(name, false, vec![(shared_dst.clone(), notes.clone())]);
        a.rendered.insert(shared_dst.clone(), text.to_string());
        a
    };
    let (entries, _) = merge_release_assets(
        &log,
        "v1.0.0",
        vec![rendered("core", "same"), rendered("app", "same")],
    )
    .unwrap();
    assert_eq!(entries, vec![(shared_dst.clone(), notes.clone())]);
    let err = merge_release_assets(
        &log,
        "v1.0.0",
        vec![rendered("core", "core"), rendered("app", "app")],
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains(&format!(
            "both put an asset named 'NOTES.md' on the release v1.0.0 rendered to different \
             text at {}",
            anodizer_core::path_util::display_path(&shared_dst)
        )),
        "{err:#}"
    );

    for (core_skips, app_skips) in [(false, true), (true, false), (true, true)] {
        let (entries, uploading) = merge_release_assets(
            &log,
            "v1.0.0",
            vec![
                assets("core", core_skips, vec![(core_archive.clone(), None)]),
                assets("app", app_skips, vec![(app_archive.clone(), None)]),
            ],
        )
        .unwrap();
        let (want, up): (Vec<_>, Vec<&str>) = match (core_skips, app_skips) {
            (false, true) => (vec![(core_archive.clone(), None)], vec!["core"]),
            (true, false) => (vec![(app_archive.clone(), None)], vec!["app"]),
            _ => (vec![(core_archive.clone(), None)], vec![]),
        };
        assert_eq!(entries, want, "core={core_skips} app={app_skips}");
        assert_eq!(uploading, up, "core={core_skips} app={app_skips}");
    }
    assert!(
        capture
            .all_messages()
            .iter()
            .any(|(_, m)| m
                == "crate 'app' sets skip_upload, so its assets stay off the release v1.0.0"),
        "{:?}",
        capture.all_messages()
    );

    // One crate's own list is passed on as it is.
    let (entries, _) = merge_release_assets(
        &log,
        "v1.0.0",
        vec![assets(
            "app",
            false,
            vec![
                (notes_a.clone(), notes.clone()),
                (notes_c.clone(), notes.clone()),
            ],
        )],
    )
    .unwrap();
    assert_eq!(entries.len(), 2);
}

/// The combined checksums are refreshed and re-signed in one body, which
/// the release runs once per release, never once per crate of it.
#[test]
fn the_combined_checksums_are_refreshed_and_resigned_once_per_release() {
    let fn_name = anodizer_core::test_helpers::test_sources::cached_regex(r"fn\s+([A-Za-z0-9_]+)");
    let mut refreshers = Vec::new();
    let mut callers = Vec::new();
    for source in anodizer_core::test_helpers::test_sources::production_corpus() {
        if !source.path.to_string_lossy().contains("stage-release") {
            continue;
        }
        for body in &source.bodies {
            let name = fn_name
                .captures(body)
                .map(|c| c[1].to_string())
                .unwrap_or_default();
            if body.contains("refresh_combined_checksums(")
                || body.contains("resign_combined_checksums(")
            {
                refreshers.push(name.clone());
            }
            if name != "refresh_release_checksums" {
                for _ in body.matches("refresh_release_checksums(") {
                    callers.push(name.clone());
                }
            }
        }
    }
    assert_eq!(refreshers, vec!["refresh_release_checksums".to_string()]);
    assert_eq!(callers, vec!["release_one_crate".to_string()]);
}
