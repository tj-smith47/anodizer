use super::*;
use std::path::Path;
use std::process::Command;

mod delete_tag_tests {
    use super::*;

    /// Build a `<bare-repo>` + working clone pair so `delete_remote_tag_in`
    /// can be driven against a real "origin" without hitting the
    /// network. Returns `(bare, work)`; the working clone has `origin`
    /// pointing at the bare repo.
    fn init_clone_pair() -> (tempfile::TempDir, tempfile::TempDir) {
        let bare = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let run = |dir: &Path, args: &[&str]| {
            let out = anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(args)
                        .current_dir(dir)
                        .env("GIT_AUTHOR_NAME", "t")
                        .env("GIT_AUTHOR_EMAIL", "t@t.com")
                        .env("GIT_COMMITTER_NAME", "t")
                        .env("GIT_COMMITTER_EMAIL", "t@t.com");
                    cmd
                },
                "git",
            );
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(bare.path(), &["init", "--bare", "-b", "master"]);
        run(work.path(), &["init", "-b", "master"]);
        run(work.path(), &["config", "user.email", "t@t.com"]);
        run(work.path(), &["config", "user.name", "t"]);
        run(
            work.path(),
            &[
                "remote",
                "add",
                "origin",
                bare.path().to_str().expect("tempdir path utf-8"),
            ],
        );
        std::fs::write(work.path().join("a"), "0").unwrap();
        run(work.path(), &["add", "."]);
        run(work.path(), &["commit", "-m", "initial"]);
        run(work.path(), &["push", "origin", "master"]);
        (bare, work)
    }

    /// B-R3: deleting a remote tag that doesn't exist must succeed
    /// (idempotent). The git output for that case contains
    /// `"remote ref does not exist"`; the helper must absorb it.
    #[test]
    fn delete_remote_tag_in_is_idempotent_when_remote_tag_missing() {
        let (_bare, work) = init_clone_pair();
        // Tag was never created on the remote — first delete must succeed.
        delete_remote_tag_in(work.path(), "origin", "v0.0.0-never-existed")
            .expect("missing remote tag must be treated as already-deleted");
    }

    /// B-R3 follow-on: a real delete still works, and a second delete
    /// of the same tag remains idempotent.
    #[test]
    fn delete_remote_tag_in_succeeds_then_is_idempotent_on_second_call() {
        let (_bare, work) = init_clone_pair();
        let run = |args: &[&str]| {
            let out = anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(args)
                        .current_dir(work.path())
                        .env("GIT_AUTHOR_NAME", "t")
                        .env("GIT_AUTHOR_EMAIL", "t@t.com")
                        .env("GIT_COMMITTER_NAME", "t")
                        .env("GIT_COMMITTER_EMAIL", "t@t.com");
                    cmd
                },
                "git",
            );
            assert!(out.status.success(), "git {args:?} failed");
        };
        run(&["tag", "v1.2.3"]);
        run(&["push", "origin", "v1.2.3"]);
        delete_remote_tag_in(work.path(), "origin", "v1.2.3")
            .expect("first remote delete must succeed");
        delete_remote_tag_in(work.path(), "origin", "v1.2.3")
            .expect("second remote delete must be a no-op (idempotent)");
    }
}

mod create_tag_local_only_tests {
    use super::*;

    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(args)
                        .current_dir(dir.path())
                        .env("GIT_AUTHOR_NAME", "t")
                        .env("GIT_AUTHOR_EMAIL", "t@t.com")
                        .env("GIT_COMMITTER_NAME", "t")
                        .env("GIT_COMMITTER_EMAIL", "t@t.com");
                    cmd
                },
                "git",
            );
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-b", "master"]);
        run(&["config", "user.email", "t@t.com"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(dir.path().join("a"), "0").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "initial"]);
        dir
    }

    fn commit_change(dir: &Path) {
        let run = |args: &[&str]| {
            let out = anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(args)
                        .current_dir(dir)
                        .env("GIT_AUTHOR_NAME", "t")
                        .env("GIT_AUTHOR_EMAIL", "t@t.com")
                        .env("GIT_COMMITTER_NAME", "t")
                        .env("GIT_COMMITTER_EMAIL", "t@t.com");
                    cmd
                },
                "git",
            );
            assert!(out.status.success(), "git {args:?} failed");
        };
        std::fs::write(dir.join("a"), "1").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "next"]);
    }

    #[test]
    fn recreating_tag_at_same_head_is_idempotent() {
        let repo = init_repo();
        let log = crate::log::StageLogger::new("test", crate::log::Verbosity::Quiet);
        create_tag_local_only(
            repo.path(),
            "v1.0.0",
            "Release v1.0.0",
            "origin",
            false,
            false,
            &log,
        )
        .expect("first create must succeed");
        // Same tag, same HEAD — the leftover-from-failed-push case.
        create_tag_local_only(
            repo.path(),
            "v1.0.0",
            "Release v1.0.0",
            "origin",
            false,
            false,
            &log,
        )
        .expect("re-creating a tag that already points at HEAD must be idempotent");
    }

    #[test]
    fn recreating_tag_at_different_commit_fails_actionably() {
        let repo = init_repo();
        let log = crate::log::StageLogger::new("test", crate::log::Verbosity::Quiet);
        create_tag_local_only(
            repo.path(),
            "v1.0.0",
            "Release v1.0.0",
            "origin",
            false,
            false,
            &log,
        )
        .expect("first create must succeed");
        commit_change(repo.path());
        let err = create_tag_local_only(
            repo.path(),
            "v1.0.0",
            "Release v1.0.0",
            "upstream",
            false,
            false,
            &log,
        )
        .expect_err("stale tag at a different commit must fail");
        let msg = err.to_string();
        assert!(msg.contains("v1.0.0"), "error must name the tag: {msg}");
        assert!(
            msg.contains("at a commit other than HEAD"),
            "error must name the conflict: {msg}"
        );
        assert!(
            msg.contains("anodizer tag rollback") && msg.contains("git tag -d v1.0.0"),
            "error must suggest a remedy: {msg}"
        );
        assert!(
            msg.contains("push it (git push upstream v1.0.0)") && !msg.contains("<remote>"),
            "the push remedy names the remote the run pushes to: {msg}"
        );
    }

    #[test]
    fn tag_create_flag_selects_signed_or_annotated() {
        assert_eq!(tag_create_flag(true), "-s");
        assert_eq!(tag_create_flag(false), "-a");
    }

    /// Run a git command against `dir`, asserting success.
    fn git_in(dir: &Path, args: &[&str]) {
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(args)
                    .current_dir(dir)
                    .env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@t.com")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@t.com");
                cmd
            },
            "git",
        );
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The raw annotated-tag object body for `tag` in `dir`.
    fn cat_file_tag(dir: &Path, tag: &str) -> String {
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(["cat-file", "tag", tag]).current_dir(dir);
                cmd
            },
            "git",
        );
        assert!(out.status.success(), "git cat-file tag {tag} failed");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Configure ephemeral SSH tag-signing on `dir` and return the key dir so it
    /// outlives the repo. No gpg-agent involved: a throwaway ed25519 key drives
    /// `git tag -s` end to end.
    fn configure_ssh_signing(dir: &Path) -> tempfile::TempDir {
        let keydir = tempfile::tempdir().unwrap();
        let key_path = keydir.path().join("sign_key");
        let keygen = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("ssh-keygen");
                cmd.args(["-t", "ed25519", "-N", "", "-C", "anodizer-test", "-f"])
                    .arg(&key_path);
                cmd
            },
            "ssh-keygen",
        );
        assert!(
            keygen.status.success(),
            "ssh-keygen failed: {}",
            String::from_utf8_lossy(&keygen.stderr)
        );
        let pub_path = format!("{}.pub", key_path.display());
        git_in(dir, &["config", "gpg.format", "ssh"]);
        git_in(dir, &["config", "user.signingkey", &pub_path]);
        keydir
    }

    #[test]
    fn signed_tag_carries_ssh_signature_block() {
        let repo = init_repo();
        let _keydir = configure_ssh_signing(repo.path());
        let log = crate::log::StageLogger::new("test", crate::log::Verbosity::Quiet);
        create_tag_local_only(
            repo.path(),
            "v2.0.0",
            "Release v2.0.0",
            "origin",
            false,
            true,
            &log,
        )
        .expect("signed tag creation must succeed");
        let body = cat_file_tag(repo.path(), "v2.0.0");
        assert!(
            body.contains("-----BEGIN SSH SIGNATURE-----"),
            "signed tag must embed an SSH signature block, got:\n{body}"
        );
    }

    #[test]
    fn unsigned_tag_has_no_signature_block() {
        let repo = init_repo();
        // Signing is configured but NOT requested — the tag must stay unsigned.
        let _keydir = configure_ssh_signing(repo.path());
        let log = crate::log::StageLogger::new("test", crate::log::Verbosity::Quiet);
        create_tag_local_only(
            repo.path(),
            "v2.0.0",
            "Release v2.0.0",
            "origin",
            false,
            false,
            &log,
        )
        .expect("unsigned tag creation must succeed");
        let body = cat_file_tag(repo.path(), "v2.0.0");
        assert!(
            !body.contains("-----BEGIN SSH SIGNATURE-----"),
            "unsigned tag must NOT embed a signature block, got:\n{body}"
        );
    }
}

mod tag_family_tests {
    use crate::git::{
        tag_family_glob, tag_family_prefix, tag_in_family, tag_in_family_excluding_siblings,
    };

    fn families(templates: &[&str]) -> Vec<String> {
        templates.iter().map(|t| t.to_string()).collect()
    }

    /// A bare `v` family "contains" every tag that merely starts with the
    /// letter. Deleting `vault-v1.0.0-nightly` as if it were a `v` release
    /// takes another track's release AND the git ref behind it.
    #[test]
    fn a_bare_v_family_does_not_swallow_a_sibling_tracks_tag() {
        let siblings = families(&["vault-v{{ Version }}"]);
        assert!(
            tag_in_family("vault-v1.0.0-nightly", "v{{ Version }}", None),
            "the two-argument prefix test alone cannot tell them apart",
        );
        assert!(
            !tag_in_family_excluding_siblings(
                "vault-v1.0.0-nightly",
                "v{{ Version }}",
                None,
                &siblings
            ),
            "the narrower sibling family must claim its own tag back",
        );
        assert!(tag_in_family_excluding_siblings(
            "v1.0.0-nightly",
            "v{{ Version }}",
            None,
            &siblings
        ));
    }

    /// A prefixed literal (`v` + `nightly`) carries no version at all, and it
    /// still belongs to the family whose prefix was glued onto it — that
    /// prefixing is exactly what keeps the tracks apart.
    #[test]
    fn a_prefixed_literal_stays_inside_its_own_family() {
        let siblings = families(&["operator-v{{ Version }}", "csi-v{{ Version }}"]);
        assert!(tag_in_family_excluding_siblings(
            "vnightly",
            "v{{ Version }}",
            None,
            &siblings
        ));
        assert!(!tag_in_family_excluding_siblings(
            "operator-vnightly",
            "v{{ Version }}",
            None,
            &siblings
        ));
        assert!(tag_in_family_excluding_siblings(
            "operator-vnightly",
            "operator-v{{ Version }}",
            None,
            &siblings
        ));
    }

    /// The prefix a literal tag is glued onto comes from the SAME scope the
    /// matcher tests membership against, monorepo namespace included.
    #[test]
    fn family_prefix_matches_the_scope_the_matcher_uses() {
        assert_eq!(
            tag_family_prefix("operator-v{{ Version }}", None).as_deref(),
            Some("operator-v")
        );
        assert_eq!(
            tag_family_prefix("{{ Version }}", Some("sub/")).as_deref(),
            Some("sub/")
        );
        assert_eq!(tag_family_prefix("nightly", None), None);
        let glued = format!(
            "{}edge",
            tag_family_prefix("{{ Version }}", Some("sub/")).unwrap()
        );
        assert!(tag_in_family(&glued, "{{ Version }}", Some("sub/")));
    }

    /// A monorepo namespace and a per-crate track are two coordinates of the
    /// same tag, not alternatives: dropping either one makes the family span a
    /// neighbouring subproject or a neighbouring crate. Tested on both halves
    /// — the matcher that tests membership and the prefix the tag builder glues a
    /// literal tag onto — because a drift between them creates a tag outside the
    /// family that is later swept for it.
    #[test]
    fn monorepo_prefix_composes_with_the_template_prefix() {
        assert_eq!(
            tag_family_prefix("core-v{{ Version }}", Some("sub/")).as_deref(),
            Some("sub/core-v")
        );
        assert_eq!(
            tag_family_glob("core-v{{ Version }}", Some("sub/")).as_deref(),
            Some("sub/core-v*")
        );
        assert!(tag_in_family(
            "sub/core-v1.2.3",
            "core-v{{ Version }}",
            Some("sub/")
        ));
        // The namespace alone must not claim a sibling crate's track, and the
        // track alone must not claim a sibling subproject's tag.
        assert!(!tag_in_family(
            "sub/cli-v1.2.3",
            "core-v{{ Version }}",
            Some("sub/")
        ));
        assert!(!tag_in_family(
            "other/core-v1.2.3",
            "core-v{{ Version }}",
            Some("sub/")
        ));
        // An operator who spelled the namespace out in the template gets it
        // once, not twice.
        assert_eq!(
            tag_family_prefix("sub/core-v{{ Version }}", Some("sub/")).as_deref(),
            Some("sub/core-v")
        );
        // Builder half: the prefix a rolling nightly tag is glued onto ends up
        // inside the family the matcher tests.
        let built = format!(
            "{}edge",
            tag_family_prefix("core-v{{ Version }}", Some("sub/")).unwrap()
        );
        assert_eq!(built, "sub/core-vedge");
        assert!(tag_in_family(&built, "core-v{{ Version }}", Some("sub/")));
    }
}

mod repository_unreadable_tests {
    use super::*;
    use crate::git::tags::position::{RepositoryUnreadable, get_tags_at_sha_in};

    /// A repository with one empty commit, so `git tag --points-at` has a
    /// revision to answer about.
    fn init_repo(dir: &Path) {
        let run = |args: &[&str]| {
            let out = anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(args)
                        .current_dir(dir)
                        .env("GIT_AUTHOR_NAME", "test")
                        .env("GIT_AUTHOR_EMAIL", "test@test.com")
                        .env("GIT_COMMITTER_NAME", "test")
                        .env("GIT_COMMITTER_EMAIL", "test@test.com");
                    cmd
                },
                "git",
            );
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init"]);
        run(&["commit", "--allow-empty", "-m", "initial"]);
    }

    #[test]
    #[serial_test::serial(tracing)]
    fn tags_at_fails_when_git_refuses_the_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let err = get_tags_at_sha_in(tmp.path(), "HEAD")
            .expect_err("a repository git cannot read is not an empty tag list");
        let unreadable = err
            .downcast_ref::<RepositoryUnreadable>()
            .unwrap_or_else(|| panic!("expected RepositoryUnreadable, got {err:#}"));
        assert!(
            unreadable.message.contains("not a git repository"),
            "git's own text must reach the caller: {unreadable}"
        );
    }

    #[test]
    #[serial_test::serial(tracing)]
    fn tags_at_reports_git_stderr_on_a_non_zero_exit() {
        let tmp = tempfile::tempdir().unwrap();
        init_repo(tmp.path());
        let captured = crate::test_helpers::tracing_capture::capture_tracing_warnings(|| {
            let tags = get_tags_at_sha_in(tmp.path(), "--badflag")
                .expect("a revision question git answered is still the empty case");
            assert!(tags.is_empty(), "got {tags:?}");
        });
        assert!(
            captured.contains("exited non-zero"),
            "the non-zero exit must be reported: {captured}"
        );
        assert!(
            captured.contains("malformed object name"),
            "git's own stderr must reach the log: {captured}"
        );
    }
}

mod per_crate_family {
    use crate::config::CrateConfig;

    /// The prefix helper's fallback and the accessor's fallback template are
    /// two views of one convention: the prefix must be exactly the template
    /// with the version placeholder stripped, or a crate creates tags under a
    /// family nothing else scans.
    #[test]
    fn the_fallback_family_and_the_fallback_prefix_agree() {
        let crate_cfg = CrateConfig {
            name: "core".to_string(),
            ..Default::default()
        };
        let family = crate_cfg.tag_family_template();
        assert_eq!(family, "core-v{{ Version }}");
        assert_eq!(
            crate::git::per_crate_tag_prefix(&crate_cfg.name, ""),
            crate::git::extract_tag_prefix(&family).expect("fallback family carries a placeholder")
        );
    }
}

mod family_tag_version_tests {
    use crate::git::{family_tag_version, family_tag_versions_in};

    fn version(tag: &str, template: &str, monorepo: Option<&str>) -> Option<String> {
        family_tag_version(tag, template, monorepo, &[]).map(|v| v.version_string())
    }

    /// The text after the version placeholder is part of the template, so a
    /// suffixed family's stable tag reads as stable and its prerelease keeps
    /// only its own prerelease.
    #[test]
    fn a_suffixed_template_reads_the_version_between_its_prefix_and_suffix() {
        let t = "v{{ Version }}-linux";
        assert_eq!(version("v1.2.0-linux", t, None).as_deref(), Some("1.2.0"));
        assert_eq!(
            version("v1.3.0-rc.1-linux", t, None).as_deref(),
            Some("1.3.0-rc.1")
        );
        assert!(
            !family_tag_version("v1.2.0-linux", t, None, &[])
                .unwrap()
                .is_prerelease()
        );
        // A tag of the unsuffixed family is no tag of the suffixed one.
        assert_eq!(version("v1.2.0", t, None), None);
        assert_eq!(
            version("v1.2.0-linux-musl", "v{{ Version }}-linux-musl", None).as_deref(),
            Some("1.2.0")
        );
        // The namespace is read off the tag first, as for an unsuffixed family.
        assert_eq!(
            version("sub/v1.2.0-linux", t, Some("sub/")).as_deref(),
            Some("1.2.0")
        );
        assert_eq!(version("v1.2.0-linux", t, Some("sub/")), None);
    }

    /// The version text is read by the one parser, as GoReleaser's
    /// Masterminds semver reads it: a zero-padded or missing numeric part
    /// orders as its number, the text is kept as written, and a zero-padded
    /// prerelease identifier or text that is not a version is no tag of the
    /// family.
    #[test]
    fn the_version_text_is_read_by_the_one_parser() {
        for tag in [
            "vv1.2.3",
            "v1.2.3-",
            "v1.2.3-rc_1",
            "v1.2.3-01",
            "v1.3.0-rc.01",
        ] {
            assert_eq!(version(tag, "v{{ Version }}", None), None, "{tag}");
        }
        for (tag, read, parts) in [
            ("v01.2.3", "01.2.3", (1, 2, 3)),
            ("v1.02.3", "1.02.3", (1, 2, 3)),
            ("v2024.01.15", "2024.01.15", (2024, 1, 15)),
            ("v1.2", "1.2", (1, 2, 0)),
            ("v3", "3", (3, 0, 0)),
        ] {
            let sv = family_tag_version(tag, "v{{ Version }}", None, &[])
                .unwrap_or_else(|| panic!("{tag} is a tag of the family"));
            assert_eq!(sv.version_string(), read, "{tag}");
            assert_eq!((sv.major, sv.minor, sv.patch), parts, "{tag}");
        }
        assert_eq!(version("app-v1.2.3", "app-{{ Version }}", None), None);
        assert_eq!(
            version("01.2.3", "{{ Version }}", None).as_deref(),
            Some("01.2.3")
        );
        assert_eq!(
            version("v1.2.3+build.5", "v{{ Version }}", None).as_deref(),
            Some("1.2.3+build.5")
        );
        assert_eq!(
            version("1.2.3", "{{ Version }}", None).as_deref(),
            Some("1.2.3")
        );
    }

    /// The family listing and the latest-tag search read a template the same
    /// way: over one checkout, the latest tag a release reads is the family's
    /// highest version, and an rc of that version on an earlier commit ranks
    /// below it.
    #[test]
    fn the_family_listing_and_the_latest_tag_search_agree_on_a_suffixed_template() {
        let repo = tempfile::tempdir().unwrap();
        crate::test_helpers::init_git_repo_with_commits(repo.path(), &["initial"]);
        crate::test_helpers::git_test_ok(repo.path(), &["tag", "v1.2.0-rc.1-linux"]);
        crate::test_helpers::git_test_ok(
            repo.path(),
            &["commit", "-q", "--allow-empty", "-m", "release"],
        );
        for t in [
            "v1.1.5-linux",
            "v1.2.0-linux",
            "v2.0.0",
            "v1.9.0-darwin",
            "v1.x-linux",
        ] {
            crate::test_helpers::git_test_ok(repo.path(), &["tag", t]);
        }
        let template = "v{{ Version }}-linux";
        let mut listed: Vec<String> = family_tag_versions_in(
            repo.path(),
            &crate::git::RemoteTags::NoRemote,
            template,
            None,
            &[],
        )
        .unwrap()
        .into_iter()
        .map(|t| t.tag)
        .collect();
        listed.sort();
        assert_eq!(
            listed,
            vec!["v1.1.5-linux", "v1.2.0-linux", "v1.2.0-rc.1-linux"]
        );
        let latest = crate::git::find_latest_tag_matching_with_prefix_in(
            repo.path(),
            template,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(latest.as_deref(), Some("v1.2.0-linux"));
    }

    /// A family's tags are this clone's and the remote's together: a tag only
    /// this clone holds counts, one only the remote holds counts and is not
    /// fetched, and with no remote listing the clone's tags stand alone. A
    /// remote that cannot be listed is read as no listing, with its warning.
    #[test]
    fn a_familys_tags_are_the_clones_and_the_remotes_together() {
        use crate::git::{FamilyTag, RemoteTags, family_tag_versions_among};
        let remote: std::collections::HashSet<String> = ["v0.1.0", "v0.4.0", "tools-v0.9.0"]
            .into_iter()
            .map(String::from)
            .collect();
        let local = ["v0.1.0", "v0.3.0", "tools-v0.2.0"];
        let siblings = ["tools-v{{ Version }}".to_string()];
        let read = |remote: Option<&std::collections::HashSet<String>>| {
            let mut tags: Vec<FamilyTag> =
                family_tag_versions_among(local, remote, "v{{ Version }}", None, &siblings)
                    .unwrap();
            tags.sort_by(|a, b| a.tag.cmp(&b.tag));
            tags.into_iter()
                .map(|t| (t.tag, t.fetched, t.pushed))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            read(Some(&remote)),
            vec![
                ("v0.1.0".to_string(), true, Some(true)),
                ("v0.3.0".to_string(), true, Some(false)),
                ("v0.4.0".to_string(), false, Some(true)),
            ]
        );
        assert_eq!(
            read(None),
            vec![
                ("v0.1.0".to_string(), true, None),
                ("v0.3.0".to_string(), true, None),
            ]
        );
        let unreadable = RemoteTags::Unreadable {
            remote: "origin".into(),
            error: "exit 128".into(),
        };
        assert!(unreadable.names().is_none());
        assert_eq!(
            unreadable.unreadable_warning().as_deref(),
            Some(
                "could not list tags on remote 'origin' (exit 128); tags are read from this \
                 clone alone, so a tag only the remote holds is not counted and a tag \
                 deleted on the remote still is"
            )
        );
        assert!(RemoteTags::NoRemote.unreadable_warning().is_none());
        assert!(
            RemoteTags::Listed {
                remote: "origin".into(),
                names: remote,
                commits: Default::default(),
            }
            .unreadable_warning()
            .is_none()
        );
    }

    /// `anodizer tag`'s base listing and the latest-tag search break a SemVer
    /// tie the same way: of `v1.2.3` and `v1.2.3+b` the tag without build
    /// metadata, of two build tags of one version the greater name.
    #[test]
    fn the_base_listing_and_the_latest_tag_search_break_a_build_metadata_tie_alike() {
        use crate::git::{find_latest_tag_matching_with_prefix_in, get_all_semver_tags_in};
        // `v` is the family of a single crate or a lockstep workspace,
        // `core-v` one crate's family in a per-crate workspace.
        for prefix in ["v", "core-v"] {
            for (versions, newest) in [
                (&["1.2.3+b", "1.2.3", "1.2.2"][..], "1.2.3"),
                (&["1.2.3", "1.2.3+b"][..], "1.2.3"),
                (&["1.2.4+a", "1.2.4+b", "1.2.3"][..], "1.2.4+b"),
            ] {
                let repo = tempfile::tempdir().unwrap();
                crate::test_helpers::init_git_repo_with_commits(repo.path(), &["initial"]);
                for v in versions {
                    crate::test_helpers::git_test_ok(
                        repo.path(),
                        &["tag", &format!("{prefix}{v}")],
                    );
                }
                let newest = format!("{prefix}{newest}");
                let base = get_all_semver_tags_in(repo.path(), prefix, None, None).unwrap();
                assert_eq!(base.first(), Some(&newest), "{prefix} {versions:?}");
                // The default Rust-side sort, and a prerelease suffix, which
                // hands the order to git's version sort.
                for gc in [
                    None,
                    Some(crate::config::GitConfig {
                        prerelease_suffix: Some("-".to_string()),
                        ..Default::default()
                    }),
                ] {
                    let latest = find_latest_tag_matching_with_prefix_in(
                        repo.path(),
                        &crate::git::prefix_tag_template(prefix),
                        gc.as_ref(),
                        None,
                        None,
                    )
                    .unwrap();
                    assert_eq!(
                        latest.as_ref(),
                        Some(&newest),
                        "{prefix} {versions:?} {gc:?}"
                    );
                }
            }
        }
    }

    /// A zero-padded part is read without its zeros by every reader: the
    /// base listing and the latest-tag search name `v2024.02.03` the newest
    /// of the CalVer family, and `v1.3.0-rc.01` ranks above `v1.2.0`, for the
    /// family of a single crate or a lockstep workspace (`v`) and one crate's
    /// family in a per-crate workspace (`core-v`).
    #[test]
    fn a_zero_padded_tag_is_listed_and_ranked_by_its_normalized_version() {
        use crate::git::{find_latest_tag_matching_with_prefix_in, get_all_semver_tags_in};
        for prefix in ["v", "core-v"] {
            for (versions, newest) in [
                (&["2024.01.15", "2024.02.03"][..], "2024.02.03"),
                (&["1.2.0", "1.3.0-rc.01"][..], "1.2.0"),
                (&["1.1.9", "1.2"][..], "1.2"),
            ] {
                let repo = tempfile::tempdir().unwrap();
                crate::test_helpers::init_git_repo_with_commits(repo.path(), &["initial"]);
                for v in versions {
                    crate::test_helpers::git_test_ok(
                        repo.path(),
                        &["tag", &format!("{prefix}{v}")],
                    );
                }
                let newest = format!("{prefix}{newest}");
                let base = get_all_semver_tags_in(repo.path(), prefix, None, None).unwrap();
                assert_eq!(base.first(), Some(&newest), "{prefix} {versions:?}");
                let latest = find_latest_tag_matching_with_prefix_in(
                    repo.path(),
                    &crate::git::prefix_tag_template(prefix),
                    None,
                    None,
                    None,
                )
                .unwrap();
                assert_eq!(latest.as_ref(), Some(&newest), "{prefix} {versions:?}");
            }
        }
    }

    /// Under the creation-date sort git names the newest-created tag first;
    /// when a tag of equal precedence was created later (`v1.2.3+b` after
    /// `v1.2.3`) the shared tie-break still picks the tag the base listing
    /// picks.
    #[test]
    fn the_creation_date_sort_breaks_a_build_metadata_tie_like_the_base_listing() {
        use crate::git::{find_latest_tag_matching_with_prefix_in, get_all_semver_tags_in};
        let tag_at = |dir: &std::path::Path, tag: &str, date: &str| {
            let out = crate::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = crate::git::git_command();
                    cmd.args(["tag", "-a", tag, "-m", tag])
                        .current_dir(dir)
                        .env("GIT_COMMITTER_DATE", date);
                    cmd
                },
                "git",
            );
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let gc = crate::config::GitConfig {
            tag_sort: Some("-version:creatordate".to_string()),
            ..Default::default()
        };
        for prefix in ["v", "core-v"] {
            let repo = tempfile::tempdir().unwrap();
            crate::test_helpers::init_git_repo_with_commits(repo.path(), &["initial"]);
            crate::test_helpers::git_test_ok(repo.path(), &["tag", "-d", "v0.1.0"]);
            tag_at(repo.path(), &format!("{prefix}1.2.2"), "1700000000 +0000");
            tag_at(repo.path(), &format!("{prefix}1.2.3"), "1700000100 +0000");
            tag_at(repo.path(), &format!("{prefix}1.2.3+b"), "1700000200 +0000");
            let newest = format!("{prefix}1.2.3");
            let base = get_all_semver_tags_in(repo.path(), prefix, Some(&gc), None).unwrap();
            let latest = find_latest_tag_matching_with_prefix_in(
                repo.path(),
                &crate::git::prefix_tag_template(prefix),
                Some(&gc),
                None,
                None,
            )
            .unwrap();
            assert_eq!(base.first(), Some(&newest), "{prefix}");
            assert_eq!(latest.as_ref(), Some(&newest), "{prefix}");
        }
    }

    /// The tag at HEAD is chosen among the family's tags there by the same
    /// `git.tag_sort` and `git.prerelease_suffix` as the latest-tag search,
    /// as GoReleaser's `git tag --points-at HEAD --sort` does.
    #[test]
    fn the_tag_at_head_honours_the_tag_sort_and_the_prerelease_suffix() {
        use crate::git::{find_family_tag_at_head_in, find_latest_tag_matching_with_prefix_in};
        let tag_at = |dir: &std::path::Path, tag: &str, date: &str| {
            let out = crate::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = crate::git::git_command();
                    cmd.args(["tag", "-a", tag, "-m", tag])
                        .current_dir(dir)
                        .env("GIT_COMMITTER_DATE", date);
                    cmd
                },
                "git",
            );
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let by_date = crate::config::GitConfig {
            tag_sort: Some("-version:creatordate".to_string()),
            ..Default::default()
        };
        let suffix = crate::config::GitConfig {
            prerelease_suffix: Some("-beta".to_string()),
            ..Default::default()
        };
        let dash = crate::config::GitConfig {
            prerelease_suffix: Some("-".to_string()),
            ..Default::default()
        };
        // `v` is a single crate's or a lockstep workspace's family, `core-v`
        // one crate's family in a per-crate workspace.
        for prefix in ["v", "core-v"] {
            let template = crate::git::prefix_tag_template(prefix);
            let repo = tempfile::tempdir().unwrap();
            crate::test_helpers::init_git_repo_with_commits(repo.path(), &["initial"]);
            crate::test_helpers::git_test_ok(repo.path(), &["tag", "-d", "v0.1.0"]);
            tag_at(repo.path(), &format!("{prefix}1.1.0"), "1700000000 +0000");
            tag_at(repo.path(), &format!("{prefix}1.0.0"), "1700000100 +0000");
            tag_at(repo.path(), &format!("{prefix}1.2.0"), "1700000050 +0000");
            tag_at(
                repo.path(),
                &format!("{prefix}1.2.0-rc.1"),
                "1699999000 +0000",
            );
            let at_head = |gc: Option<&crate::config::GitConfig>| {
                find_family_tag_at_head_in(repo.path(), &template, gc, None, None, &[]).unwrap()
            };
            let latest = |gc: Option<&crate::config::GitConfig>| {
                find_latest_tag_matching_with_prefix_in(repo.path(), &template, gc, None, None)
                    .unwrap()
            };
            let want = |v: &str| Some(format!("{prefix}{v}"));
            // git's version sort, as GoReleaser reads it, puts an rc above
            // its release when no suffix is configured.
            assert_eq!(at_head(None), want("1.2.0-rc.1"), "{prefix}: by version");
            assert_eq!(at_head(Some(&by_date)), want("1.0.0"), "{prefix}: by date");
            // An unrelated suffix leaves git's own order.
            assert_eq!(
                at_head(Some(&suffix)),
                want("1.2.0-rc.1"),
                "{prefix}: suffix"
            );
            assert_eq!(at_head(Some(&dash)), want("1.2.0"), "{prefix}: suffix -");
            for gc in [None, Some(&by_date), Some(&suffix), Some(&dash)] {
                assert_eq!(at_head(gc), latest(gc), "{prefix}: {gc:?}");
            }
        }
    }

    /// Under the default sort the highest version picks the commit: an rc
    /// on an earlier commit than its release is not the latest tag, and an
    /// rc on the release's own commit is, as `git tag --points-at` orders
    /// that commit's tags.
    #[test]
    fn the_default_sort_orders_only_the_tags_of_one_commit_by_git() {
        use crate::git::find_latest_tag_matching_with_prefix_in;
        for prefix in ["v", "core-v"] {
            let template = crate::git::prefix_tag_template(prefix);
            let repo = tempfile::tempdir().unwrap();
            crate::test_helpers::init_git_repo_with_commits(repo.path(), &["initial"]);
            crate::test_helpers::git_test_ok(repo.path(), &["tag", &format!("{prefix}1.2.0-rc.1")]);
            crate::test_helpers::git_test_ok(
                repo.path(),
                &["commit", "-q", "--allow-empty", "-m", "release"],
            );
            crate::test_helpers::git_test_ok(repo.path(), &["tag", &format!("{prefix}1.2.0")]);
            let latest = || {
                find_latest_tag_matching_with_prefix_in(repo.path(), &template, None, None, None)
                    .unwrap()
            };
            assert_eq!(
                latest(),
                Some(format!("{prefix}1.2.0")),
                "{prefix}: rc earlier"
            );
            crate::test_helpers::git_test_ok(repo.path(), &["tag", &format!("{prefix}1.2.0-rc.2")]);
            assert_eq!(
                latest(),
                Some(format!("{prefix}1.2.0-rc.2")),
                "{prefix}: rc on the release"
            );
            // An annotated tag is peeled to its commit, and a tag on an object
            // lists itself rather than failing the search (a tree here).
            crate::test_helpers::git_test_ok(
                repo.path(),
                &["commit", "-q", "--allow-empty", "-m", "next"],
            );
            crate::test_helpers::git_test_ok(
                repo.path(),
                &["tag", "-a", "-m", "m", &format!("{prefix}1.3.0")],
            );
            crate::test_helpers::git_test_ok(repo.path(), &["tag", &format!("{prefix}1.3.0-rc.1")]);
            assert_eq!(
                latest(),
                Some(format!("{prefix}1.3.0-rc.1")),
                "{prefix}: annotated release"
            );
            let tree =
                crate::test_helpers::git_test_stdout(repo.path(), &["rev-parse", "HEAD^{tree}"]);
            crate::test_helpers::git_test_ok(
                repo.path(),
                &["tag", &format!("{prefix}2.0.0"), tree.trim()],
            );
            assert_eq!(
                latest(),
                Some(format!("{prefix}2.0.0")),
                "{prefix}: tag on a tree"
            );
        }
    }

    /// The base listing reads `<prefix><version>` as a template: a tag that
    /// only starts with the prefix, or another family's tag under an empty
    /// prefix, is not a base.
    #[test]
    fn the_base_listing_lists_only_the_prefix_family() {
        use crate::git::get_all_semver_tags_in;
        let repo = tempfile::tempdir().unwrap();
        crate::test_helpers::init_git_repo_with_commits(repo.path(), &["initial"]);
        for t in ["v1.0.0", "vendor-v9.0.0", "v1.5", "2.0.0", "core-v3.0.0"] {
            crate::test_helpers::git_test_ok(repo.path(), &["tag", t]);
        }
        assert_eq!(
            get_all_semver_tags_in(repo.path(), "v", None, None).unwrap(),
            // `v0.1.0` is the fixture's own first tag; `v1.5` reads as 1.5.0.
            vec!["v1.5", "v1.0.0", "v0.1.0"]
        );
        assert_eq!(
            get_all_semver_tags_in(repo.path(), "", None, None).unwrap(),
            vec!["2.0.0"]
        );
        assert_eq!(
            get_all_semver_tags_in(repo.path(), "core-v", None, None).unwrap(),
            vec!["core-v3.0.0"]
        );
    }

    /// The `smartsemver` previous-tag search reads a suffixed family's tags by
    /// the whole template: in every config mode the release `v1.2.0-linux`
    /// skips the rc before it.
    #[test]
    fn the_smartsemver_previous_tag_reads_a_suffixed_template_in_every_mode() {
        use crate::test_helpers::tag_families::{
            ModeFixture, suffixed_family_configs, suffixed_family_repo,
        };
        let repo = suffixed_family_repo();
        let gc = crate::config::GitConfig {
            tag_sort: Some("smartsemver".to_string()),
            ..Default::default()
        };
        for ModeFixture {
            mode,
            config,
            latest,
        } in suffixed_family_configs()
        {
            let templates: Vec<String> = config
                .crates
                .iter()
                .map(|c| c.tag_family_template())
                .collect();
            for (krate, tag) in &latest {
                let template = config
                    .crates
                    .iter()
                    .find(|c| &c.name == krate)
                    .unwrap()
                    .tag_family_template();
                let previous = crate::git::find_previous_tag_in_family_in(
                    repo.path(),
                    tag,
                    &template,
                    Some(&gc),
                    None,
                    None,
                    &templates,
                )
                .unwrap();
                let expected = tag.replace("1.2.0", "1.1.0");
                assert_eq!(
                    previous.as_deref(),
                    Some(expected.as_str()),
                    "{mode}/{krate}"
                );
            }
        }
    }
}

#[test]
fn the_points_at_session_quoted_in_the_git_docs_is_what_git_prints() {
    let page = crate::test_helpers::docs_pages::read_docs_page("general/git.md");
    let block = page
        .split_once("all read `v1.2.0-rc.1`:")
        .and_then(|(_, rest)| rest.split_once("```bash\n"))
        .and_then(|(_, rest)| rest.split_once("```"))
        .expect("the tag-at-HEAD session")
        .0;
    let mut steps: Vec<(Vec<&str>, Vec<&str>)> = Vec::new();
    for line in block.lines() {
        match line.strip_prefix("$ ") {
            Some(cmd) => steps.push((vec![cmd.split('#').next().unwrap().trim()], vec![])),
            None => steps
                .last_mut()
                .expect("output after a command")
                .1
                .push(line),
        }
    }
    assert_eq!(steps.len(), 3, "the session runs three commands");

    let repo = tempfile::tempdir().unwrap();
    crate::test_helpers::init_git_repo_with_commits(repo.path(), &["initial"]);
    crate::test_helpers::git_test_ok(repo.path(), &["tag", "-d", "v0.1.0"]);
    for (cmds, output) in &steps {
        let mut printed = String::new();
        for cmd in cmds[0].split("&&") {
            let args: Vec<&str> = cmd.split_whitespace().collect();
            assert_eq!(args[0], "git", "{cmd}");
            printed.push_str(&crate::test_helpers::git_test_stdout(
                repo.path(),
                &args[1..],
            ));
        }
        assert_eq!(printed, output.join("\n"), "{}", cmds[0]);
    }

    let at_head = |gc: Option<&crate::config::GitConfig>| {
        crate::git::find_family_tag_at_head_in(repo.path(), "v{{ Version }}", gc, None, None, &[])
            .unwrap()
    };
    let dash = crate::config::GitConfig {
        prerelease_suffix: Some("-".to_string()),
        ..Default::default()
    };
    assert_eq!(at_head(None).as_deref(), Some("v1.2.0-rc.1"));
    assert_eq!(at_head(Some(&dash)).as_deref(), Some("v1.2.0"));
}

/// A tag family's tags are listed by one reader,
/// [`crate::git::family_tag_versions_in`] over
/// [`crate::git::family_tag_versions_among`], which takes this clone's tags
/// and the remote's together. A production body that calls it is one of the
/// readers named here (the family-ahead check `anodizer tag` and
/// `check config` share, and `TagFamily::newest_stable`, which the Latest
/// decision and promote read); a body that lists tags and reads a family
/// version itself is a second listing and fails unless it is named in
/// `OTHER_LISTINGS` with its reason, and the remote is listed only by
/// `RemoteTags::read` and the entries of `REMOTE_LISTINGS`.
#[test]
fn a_familys_tags_are_listed_by_the_one_reader() {
    const READERS: &[(&str, usize)] = &[
        ("cli/src/commands/tag/family_ahead.rs", 1),
        ("stage-release/src/flags.rs", 1),
    ];
    const OTHER_LISTINGS: &[(&str, usize, &str)] = &[(
        "cli/src/commands/changelog.rs",
        1,
        "the changelog range's previous tag, the predecessor in the bump base listing",
    )];
    const REMOTE_LISTINGS: &[(&str, usize, &str)] = &[(
        "cli/src/commands/preflight/standalone.rs",
        1,
        "whether a shallow checkout's remote holds any planned family tag, not a family's newest tag",
    )];
    const LISTS_TAGS: &[&str] = &[
        "\"tag\", \"--list\"",
        "list_tags_with_prefix(",
        "get_all_semver_tags_in(",
        "get_branch_semver_tags_in(",
        "list_remote_tag_names_in(",
    ];
    let count = |needle: &dyn Fn(&str) -> bool| {
        let mut found: std::collections::BTreeMap<String, usize> = Default::default();
        for source in crate::test_helpers::test_sources::production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            if path.ends_with("core/src/git/tags/discover.rs") {
                continue;
            }
            for body in &source.bodies {
                if needle(body) {
                    let key = path.split("crates/").last().unwrap_or(&path).to_string();
                    *found.entry(key).or_default() += 1;
                }
            }
        }
        found
    };
    let expect = |listed: &[(&str, usize)]| -> std::collections::BTreeMap<String, usize> {
        listed.iter().map(|(p, n)| (p.to_string(), *n)).collect()
    };
    let readers = count(&|b| {
        b.contains("family_tag_versions_in(") || b.contains("family_tag_versions_among(")
    });
    assert_eq!(
        readers,
        expect(READERS),
        "the bodies that read a family's tags through the one reader"
    );
    let listings = count(&|b| {
        LISTS_TAGS.iter().any(|l| b.contains(l))
            && (b.contains("family_tag_version(") || b.contains("family_tag_version_by("))
    });
    assert_eq!(
        listings,
        expect(
            &OTHER_LISTINGS
                .iter()
                .map(|(p, n, _)| (*p, *n))
                .collect::<Vec<_>>()
        ),
        "a body lists tags and reads a family version itself: read the family through \
         family_tag_versions_in, or name the body in OTHER_LISTINGS with its reason"
    );
    let remote = count(&|b| b.contains("list_remote_tag_names_in("));
    assert_eq!(
        remote,
        expect(
            &REMOTE_LISTINGS
                .iter()
                .map(|(p, n, _)| (*p, *n))
                .collect::<Vec<_>>()
        ),
        "the remote's tags are listed through RemoteTags::read"
    );
}

/// Every production reader of a family's newest tag goes through
/// `find_latest_tag_matching_among_in` handed the release remote's listing,
/// so a tag withdrawn on the remote for a re-cut is the base of no snapshot,
/// nightly, changelog range, change detection or release tag. The
/// clone-only searches stay for the tests that read a repository without a
/// remote.
#[test]
fn every_newest_tag_reader_takes_the_release_remotes_listing() {
    const HANDED_THE_LISTING: &[(&str, &str)] = &[(
        "cli/src/commands/release/crate_select.rs",
        "change detection: its callers hand it the listing as a parameter (`release`'s crate \
         selection reads `RemoteTags::read` over `release_remote_choice_in`, `tag` its own one \
         listing)",
    )];
    const READERS: &[&str] = &[
        "cli/src/commands/helpers/git_context.rs",
        "cli/src/commands/helpers/git_context.rs",
        "cli/src/commands/release/crate_select.rs",
        "cli/src/commands/release/run.rs",
        "core/src/crate_scope.rs",
        "core/src/release_tag.rs",
        "stage-changelog/src/run.rs",
    ];
    let mut clone_only = Vec::new();
    let mut among = Vec::new();
    let mut unlisted = Vec::new();
    for source in crate::test_helpers::test_sources::production_corpus() {
        let path = source.path.to_string_lossy().replace('\\', "/");
        if path.contains("core/src/git/tags/") {
            continue;
        }
        let key = path.split("crates/").last().unwrap_or(&path).to_string();
        for body in &source.bodies {
            if body.contains("find_latest_tag_matching_in(")
                || body.contains("find_latest_tag_matching_with_prefix_in(")
            {
                clone_only.push(key.clone());
            }
            let body = crate::test_helpers::test_sources::without_comments(body);
            let needle = "find_latest_tag_matching_among_in(";
            for (at, _) in body.match_indices(needle) {
                among.push(key.clone());
                let listing = last_call_argument(&body[at + needle.len()..]);
                let handed = HANDED_THE_LISTING.iter().any(|(p, _)| *p == key);
                if !listing_reaches_the_call(&body, &listing, handed) {
                    unlisted.push(format!("{key}: {listing}"));
                }
            }
        }
    }
    assert!(
        clone_only.is_empty(),
        "these read a family's newest tag from the clone alone: {clone_only:?}"
    );
    assert!(
        unlisted.is_empty(),
        "these search a family's newest tag without handing it the release remote's \
         listing: {unlisted:?}"
    );
    among.sort();
    assert_eq!(
        among, READERS,
        "the newest-tag readers changed: list a new one in READERS once it is handed the \
         release remote's listing"
    );
}

/// The last top-level argument of a call whose text starts right after its
/// opening parenthesis, trimmed.
fn last_call_argument(after_open: &str) -> String {
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, c) in after_open.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' if depth == 0 => {
                return after_open[start..i]
                    .trim()
                    .trim_end_matches(',')
                    .trim()
                    .to_string();
            }
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 && !after_open[i + 1..].trim_start().starts_with(')') => {
                start = i + 1;
            }
            _ => {}
        }
    }
    String::new()
}

/// Whether the listing handed to the search is the release remote's names:
/// `….remote_tags(…).names()`, the `.names()` of a binding made from
/// `remote_tags(`, or, for a body listed as handed the listing, one of its
/// own parameters.
fn listing_reaches_the_call(body: &str, listing: &str, handed: bool) -> bool {
    if let Some(receiver) = listing.strip_suffix(".names()") {
        if receiver.contains("remote_tags(") {
            return true;
        }
        let binding = format!("let {receiver} = ");
        return body
            .lines()
            .any(|l| l.trim_start().starts_with(&binding) && l.contains("remote_tags("));
    }
    let signature = body.split('{').next().unwrap_or_default();
    handed && signature.contains(&format!("{listing}:"))
}

#[test]
fn the_newest_tag_reader_scan_follows_the_listing_to_the_call() {
    let call = |arg: &str| {
        format!("fn f() {{\n    let r = ctx.remote_tags(\"x\");\n    find(a, b, {arg},\n    )\n}}")
    };
    let reads = |body: &str, handed| {
        let at = body.find("find(").unwrap() + "find(".len();
        listing_reaches_the_call(body, &last_call_argument(&body[at..]), handed)
    };
    assert!(reads(&call("ctx.remote_tags(\"release\").names()"), false));
    assert!(reads(&call("r.names()"), false));
    assert!(!reads(&call("None"), false));
    assert!(!reads(&call("other.names()"), false));
    let param = "fn g(remote: Option<&HashSet<String>>) {\n    find(a, remote)\n}";
    assert!(reads(param, true));
    assert!(!reads(param, false));
}

mod remote_listing {
    use crate::git::RemoteTags;
    use crate::log::{LogLevel, StageLogger, Verbosity};
    use std::path::Path;

    fn git(dir: &Path, args: &[&str]) {
        let out = crate::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = std::process::Command::new("git");
                cmd.args(args)
                    .current_dir(dir)
                    .env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@t.com")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@t.com");
                cmd
            },
            "git",
        );
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn clone_with_origin(origin: &str) -> tempfile::TempDir {
        let work = tempfile::tempdir().unwrap();
        git(work.path(), &["init", "-q", "-b", "master"]);
        git(work.path(), &["remote", "add", "origin", origin]);
        work
    }

    /// One process lists a remote once: a second read of the same remote in
    /// the same repository returns the first listing, even after the remote
    /// is gone, until the remote names another URL.
    #[test]
    fn a_remote_is_listed_once_per_process() {
        let bare = tempfile::tempdir().unwrap();
        git(bare.path(), &["init", "-q", "--bare", "-b", "master"]);
        let work = clone_with_origin(bare.path().to_str().unwrap());
        std::fs::write(work.path().join("a"), "0").unwrap();
        git(work.path(), &["add", "a"]);
        git(work.path(), &["commit", "-q", "-m", "a"]);
        git(work.path(), &["tag", "v1.0.0"]);
        git(work.path(), &["push", "-q", "origin", "master", "v1.0.0"]);
        let first = RemoteTags::read(work.path(), "origin");
        assert!(
            first.names().is_some_and(|n| n.contains("v1.0.0")),
            "{first:?}"
        );
        drop(bare);
        assert_eq!(RemoteTags::read(work.path(), "origin"), first);
        assert_eq!(RemoteTags::read_rehearsal(work.path(), "origin"), first);
        let other = tempfile::tempdir().unwrap();
        git(other.path(), &["init", "-q", "--bare", "-b", "master"]);
        git(
            work.path(),
            &[
                "remote",
                "set-url",
                "origin",
                other.path().to_str().unwrap(),
            ],
        );
        assert_eq!(
            RemoteTags::read(work.path(), "origin"),
            RemoteTags::Listed {
                remote: "origin".into(),
                names: Default::default(),
                commits: Default::default()
            },
            "a remote pointed at another repository is listed again"
        );
    }

    /// A push or a remote delete this process makes drops the repository's
    /// listings, so a later read sees the tag the run itself wrote or removed.
    #[test]
    fn a_push_or_delete_this_process_makes_lists_the_remote_again() {
        let bare = tempfile::tempdir().unwrap();
        git(bare.path(), &["init", "-q", "--bare", "-b", "master"]);
        let work = clone_with_origin(bare.path().to_str().unwrap());
        std::fs::write(work.path().join("a"), "0").unwrap();
        git(work.path(), &["add", "a"]);
        git(work.path(), &["commit", "-q", "-m", "a"]);
        git(work.path(), &["push", "-q", "origin", "master"]);
        let held = |tag: &str| {
            RemoteTags::read(work.path(), "origin")
                .names()
                .is_some_and(|n| n.contains(tag))
        };
        assert!(!held("v1.0.0"));
        let (log, _capture) = StageLogger::with_capture("tag", Verbosity::Normal);
        crate::git::create_and_push_tag_in(
            work.path(),
            "origin",
            "v1.0.0",
            "m",
            false,
            false,
            &log,
            true,
        )
        .unwrap();
        assert!(held("v1.0.0"), "a tag this process pushed is listed");
        crate::git::delete_remote_tag_in(work.path(), "origin", "v1.0.0").unwrap();
        assert!(!held("v1.0.0"), "a tag this process deleted is gone");
        git(work.path(), &["tag", "v1.1.0"]);
        crate::git::push_branch_and_tags_atomic_in(
            work.path(),
            &crate::git::AtomicPushSpec {
                remote: "origin",
                branch: Some("master"),
                tags: &["v1.1.0".to_string()],
                dry_run: false,
                strict: true,
            },
            &log,
        )
        .unwrap();
        assert!(held("v1.1.0"), "an atomic push is listed");
    }

    /// `anodizer tag` facing a remote that does not answer asks again, then
    /// stops before any write with an error that names the remote and the
    /// caller's way on; a remote that refuses for good (no repository at
    /// the address) stops at the first answer; a dry run reads the clone's
    /// tags and warns once however often it is reported.
    #[test]
    fn a_tag_run_stops_on_an_unlistable_remote_and_a_dry_run_warns_once() {
        let missing = tempfile::tempdir().unwrap();
        let gone = missing.path().join("gone.git");
        let refused = clone_with_origin(gone.to_str().unwrap());
        let (log, capture) = StageLogger::with_capture("tag", Verbosity::Normal);
        let started = std::time::Instant::now();
        let err = RemoteTags::read_for_a_tag_run(refused.path(), "origin", &log, false, "REMEDY")
            .expect_err("a refused listing stops a real tag run");
        let text = format!("{err:#}");
        assert!(
            text.contains("does not appear to be a git repository")
                && text.contains(
                    "; fix the access or the remote's URL, REMEDY, or preview with --dry-run"
                ),
            "{text}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "a refusal is not retried: {:?}",
            started.elapsed()
        );
        assert!(
            !capture
                .printed_messages(LogLevel::Warn)
                .iter()
                .any(|m| m.contains("attempt")),
            "no retry line for a refusal"
        );

        let upstream = tempfile::tempdir().unwrap();
        git(upstream.path(), &["init", "--bare", "-q"]);
        let work = clone_with_origin(upstream.path().to_str().unwrap());
        git(
            work.path(),
            &[
                "config",
                "remote.origin.uploadpack",
                "/nonexistent/upload-pack",
            ],
        );
        let (log, capture) = StageLogger::with_capture("tag", Verbosity::Normal);
        let err = RemoteTags::read_for_a_tag_run(work.path(), "origin", &log, false, "REMEDY")
            .expect_err("an unlistable remote stops a real tag run");
        let text = format!("{err:#}");
        assert!(
            text.starts_with("could not list tags on remote 'origin' (")
                && text.contains("nothing was written")
                && text.contains(
                    "; run again once the remote answers, REMEDY, or preview with --dry-run"
                ),
            "{text}"
        );
        assert!(
            !crate::error_class::is_deterministic(&err),
            "a remote that does not answer is a transient failure: {text}"
        );
        let retries = capture
            .printed_messages(LogLevel::Warn)
            .into_iter()
            .chain(capture.printed_messages(LogLevel::Status))
            .filter(|m| m.contains("list tags on remote 'origin'"))
            .count();
        assert!(retries >= 1, "the retry says it asks again");

        let dry = clone_with_origin(gone.to_str().unwrap());
        let (log, capture) = StageLogger::with_capture("tag", Verbosity::Normal);
        let listed = RemoteTags::read_for_a_tag_run(dry.path(), "origin", &log, true, "REMEDY")
            .expect("a dry run reads the clone's tags");
        assert!(
            matches!(listed, RemoteTags::Unreadable { .. }),
            "{listed:?}"
        );
        listed.report_unreadable(&log, false);
        listed.report_unreadable(&log, false);
        let warned: Vec<_> = capture
            .printed_messages(LogLevel::Warn)
            .into_iter()
            .filter(|m| m.contains("could not list tags on remote 'origin'"))
            .collect();
        assert_eq!(warned.len(), 1, "{warned:?}");
    }

    /// The listing runs ssh with `BatchMode=yes` added to the command git
    /// would run, so a prompt nobody answers fails at once.
    #[test]
    fn the_listing_adds_batch_mode_to_the_ssh_command_git_would_run() {
        use super::super::discover::batch_mode_ssh_command_from;
        let work = clone_with_origin("ssh://git@example.invalid/acme/proj.git");
        assert_eq!(
            batch_mode_ssh_command_from(work.path(), None, None).as_deref(),
            Some("ssh -o BatchMode=yes")
        );
        assert_eq!(
            batch_mode_ssh_command_from(work.path(), Some("ssh -i k".into()), None).as_deref(),
            Some("ssh -i k -o BatchMode=yes")
        );
        assert_eq!(
            batch_mode_ssh_command_from(work.path(), None, Some("plink".into())),
            None,
            "GIT_SSH names a program that takes no -o option"
        );
        git(
            work.path(),
            &["config", "core.sshCommand", "/usr/local/bin/ssh -p 2"],
        );
        assert_eq!(
            batch_mode_ssh_command_from(work.path(), None, None).as_deref(),
            Some("/usr/local/bin/ssh -p 2 -o BatchMode=yes")
        );
        for other in [
            "myssh -p 2",
            "plink -batch",
            "C:\\PuTTY\\plink.exe",
            "tortoiseplink",
        ] {
            assert_eq!(
                batch_mode_ssh_command_from(work.path(), Some(other.into()), None),
                None,
                "{other}: git reads it as another ssh variant"
            );
        }
        assert_eq!(
            batch_mode_ssh_command_from(work.path(), Some("C:\\OpenSSH\\ssh.EXE".into()), None)
                .as_deref(),
            Some("C:\\OpenSSH\\ssh.EXE -o BatchMode=yes")
        );
        let quoted = "\"C:\\Program Files\\Git\\usr\\bin\\ssh.exe\" -p 2";
        assert_eq!(
            batch_mode_ssh_command_from(work.path(), Some(quoted.into()), None).as_deref(),
            Some(format!("{quoted} -o BatchMode=yes").as_str()),
            "a quoted path with a space is read to its closing quote"
        );
        assert_eq!(
            batch_mode_ssh_command_from(
                work.path(),
                Some("'C:\\Program Files\\PuTTY\\plink.exe' -batch".into()),
                None
            ),
            None,
            "a quoted plink stays another variant"
        );
    }

    /// Through a real `ls-remote`: the ssh program git starts is handed
    /// `-o BatchMode=yes`.
    #[cfg(unix)]
    #[test]
    fn the_ssh_git_starts_for_the_listing_is_handed_batch_mode() {
        if std::env::var_os("GIT_SSH_COMMAND").is_some() || std::env::var_os("GIT_SSH").is_some() {
            return;
        }
        // A program named `plink` is git's PuTTY variant, which has no `-o`.
        for (name, batch_mode) in [("ssh", true), ("plink", false)] {
            let tools = tempfile::tempdir().unwrap();
            let record = tools.path().join("args");
            let ssh = tools.path().join(name);
            crate::test_helpers::fake_tool::write_executable_script(
                &ssh,
                &format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 1\n",
                    record.display()
                ),
            );
            let work = clone_with_origin(&format!("ssh://git@{name}.invalid/acme/proj.git"));
            git(
                work.path(),
                &["config", "core.sshCommand", ssh.to_str().unwrap()],
            );
            let listed = RemoteTags::read(work.path(), "origin");
            assert!(
                matches!(listed, RemoteTags::Unreadable { .. }),
                "{name}: {listed:?}"
            );
            let args = std::fs::read_to_string(&record).expect("git started the ssh program");
            let args: Vec<&str> = args.lines().collect();
            assert_eq!(
                args.windows(2).any(|w| w == ["-o", "BatchMode=yes"]),
                batch_mode,
                "{name}: {args:?}"
            );
        }
    }
}
