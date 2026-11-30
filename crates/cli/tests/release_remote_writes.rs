//! The writes `tag` and `tag rollback` make to a remote go to the release
//! remote: the remote naming the repository `release.github` names, which a
//! fork checkout holds beside an `origin` naming the fork.
#![cfg(unix)]
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

const FORK_URL: &str = "https://github.com/me/fork";
const UPSTREAM_URL: &str = "https://github.com/acme/proj";

#[derive(Clone, Copy, Debug)]
enum Mode {
    Single,
    Lockstep,
    PerCrate,
}

impl Mode {
    /// The tag the fixture starts from and the one the next patch cuts.
    fn tags(self) -> (&'static str, &'static str) {
        match self {
            Mode::PerCrate => ("core-v0.1.0", "core-v0.1.1"),
            _ => ("v0.1.0", "v0.1.1"),
        }
    }
}

fn anodizer() -> anodizer_core::test_helpers::network_guard::Offline {
    anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
}

fn git_raw(dir: &Path, args: &[&str]) -> std::process::Output {
    anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir).args(args);
            cmd
        },
        "git",
    )
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_raw(dir, args);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn bare() -> TempDir {
    let dir = TempDir::new().unwrap();
    git(dir.path(), &["init", "--bare", "-q", "-b", "master"]);
    dir
}

/// The commit `refspec` names in a bare repository, `None` when it does not.
fn resolved(bare: &Path, refspec: &str) -> Option<String> {
    let out = git_raw(bare, &["rev-parse", "--verify", "--quiet", refspec]);
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn write(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
}

/// A repository in `mode` whose `origin` names the fork and whose `upstream`
/// names the release repository, each answered by a bare repository through
/// `insteadOf`, the starting tag pushed to both. Returns the work tree and
/// the fork's and upstream's bare repositories.
fn fork_checkout(mode: Mode, extra_config: &str) -> (TempDir, TempDir, TempDir) {
    fork_checkout_releasing(mode, PLAIN_RELEASE, extra_config)
}

const PLAIN_RELEASE: &str = "release:\n  github:\n    owner: acme\n    name: proj\n";

/// A release block whose owner renders from `RELEASE_ORG` (set to `acme`
/// on each run), so no remote URL spells it as written.
const TEMPLATED_RELEASE: &str =
    "release:\n  github:\n    owner: \"{{ .Env.RELEASE_ORG }}\"\n    name: proj\n";

/// [`fork_checkout`] with the `release:` block written as `release`.
fn fork_checkout_releasing(
    mode: Mode,
    release: &str,
    extra_config: &str,
) -> (TempDir, TempDir, TempDir) {
    let work = TempDir::new().unwrap();
    let root = work.path();
    match mode {
        Mode::Single => {
            write(
                &root.join("Cargo.toml"),
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            );
            write(&root.join("src/lib.rs"), "");
            write(
                &root.join(".anodizer.yaml"),
                &format!("project_name: app\n{release}{extra_config}"),
            );
        }
        Mode::Lockstep => {
            write(
                &root.join("Cargo.toml"),
                "[workspace]\nmembers = [\"crates/a\"]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"0.1.0\"\n",
            );
            write(
                &root.join("crates/a/Cargo.toml"),
                "[package]\nname = \"a\"\nversion.workspace = true\nedition = \"2024\"\n",
            );
            write(&root.join("crates/a/src/lib.rs"), "");
            write(
                &root.join(".anodizer.yaml"),
                &format!("project_name: proj\n{release}{extra_config}"),
            );
        }
        Mode::PerCrate => {
            write(
                &root.join("Cargo.toml"),
                "[workspace]\nmembers = [\"crates/core\", \"crates/cli\"]\nresolver = \"2\"\n",
            );
            for name in ["core", "cli"] {
                write(
                    &root.join(format!("crates/{name}/Cargo.toml")),
                    &format!(
                        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"
                    ),
                );
                write(&root.join(format!("crates/{name}/src/lib.rs")), "");
            }
            write(
                &root.join(".anodizer.yaml"),
                &format!(
                    "project_name: proj\n{release}{extra_config}crates:\n  - name: core\n    path: crates/core\n    tag_template: \"core-v{{{{ .Version }}}}\"\n  - name: cli\n    path: crates/cli\n    tag_template: \"cli-v{{{{ .Version }}}}\"\n"
                ),
            );
        }
    }
    let fork = bare();
    let upstream = bare();
    git(root, &["init", "-q", "-b", "master"]);
    git(root, &["config", "user.email", "t@t.com"]);
    git(root, &["config", "user.name", "t"]);
    git(root, &["remote", "add", "origin", FORK_URL]);
    git(root, &["remote", "add", "upstream", UPSTREAM_URL]);
    for (dir, url) in [(&fork, FORK_URL), (&upstream, UPSTREAM_URL)] {
        let key = format!("url.{}.insteadOf", dir.path().display());
        git(root, &["config", "--add", &key, url]);
    }
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "initial"]);
    let (first, _) = mode.tags();
    git(root, &["tag", first]);
    for remote in ["origin", "upstream"] {
        git(root, &["push", "-q", remote, "master", first]);
    }
    (work, fork, upstream)
}

fn touch_crate(mode: Mode, root: &Path, message: &str) {
    let file = match mode {
        Mode::Single => "src/lib.rs",
        Mode::Lockstep => "crates/a/src/lib.rs",
        Mode::PerCrate => "crates/core/src/lib.rs",
    };
    write(&root.join(file), &format!("// {message}\n"));
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", message]);
}

/// A directory holding only `git` and `cargo`, so a run on it finds no `gh`.
fn path_without_gh() -> TempDir {
    let dir = TempDir::new().unwrap();
    for tool in ["git", "cargo"] {
        let found = std::env::var_os("PATH")
            .into_iter()
            .flat_map(|p| std::env::split_paths(&p).collect::<Vec<PathBuf>>())
            .map(|d| d.join(tool))
            .find(|p| p.is_file())
            .unwrap_or_else(|| panic!("{tool} on PATH"));
        std::os::unix::fs::symlink(found, dir.path().join(tool)).unwrap();
    }
    dir
}

fn shown(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn the_api_tagging_fallback_pushes_the_tag_to_the_release_remote_in_every_config_mode() {
    // Per-crate tagging refuses git_api_tagging, so the API path is reached
    // only by a single crate and a lockstep workspace.
    for mode in [Mode::Single, Mode::Lockstep] {
        let (work, fork, upstream) = fork_checkout(mode, "tag:\n  git_api_tagging: true\n");
        let root = work.path();
        touch_crate(mode, root, "fix: a deref issue");
        let fork_master = resolved(fork.path(), "refs/heads/master");
        let bin = path_without_gh();

        let out = anodizer()
            .current_dir(root)
            .args(["tag", "--push"])
            .env("PATH", bin.path())
            .output()
            .unwrap();
        let text = shown(&out);
        assert!(out.status.success(), "{mode:?}: tag --push failed:\n{text}");
        assert!(
            text.contains("gh CLI not found, falling back to local git tag + push"),
            "{mode:?}: the run did not take the fallback:\n{text}"
        );
        let (_, next) = mode.tags();
        let head = git(root, &["rev-parse", "HEAD"]);
        assert_eq!(
            resolved(upstream.path(), &format!("refs/tags/{next}^{{commit}}")).as_deref(),
            Some(head.as_str()),
            "{mode:?}: the release remote must hold the tag at the bump commit"
        );
        assert_eq!(
            resolved(upstream.path(), "refs/heads/master").as_deref(),
            Some(head.as_str()),
            "{mode:?}: the release remote's branch must reach the bump commit"
        );
        assert_eq!(
            resolved(fork.path(), &format!("refs/tags/{next}")),
            None,
            "{mode:?}: the fork must not receive the tag"
        );
        assert_eq!(
            resolved(fork.path(), "refs/heads/master"),
            fork_master,
            "{mode:?}: the fork's branch must not move"
        );
    }
}

#[test]
fn tag_rollback_deletes_the_tag_and_pushes_the_revert_on_the_release_remote_in_every_config_mode() {
    for mode in [Mode::Single, Mode::Lockstep, Mode::PerCrate] {
        let (work, fork, upstream) = fork_checkout(mode, "");
        let root = work.path();
        let (_, next) = mode.tags();
        let manifest = match mode {
            Mode::PerCrate => root.join("crates/core/Cargo.toml"),
            _ => root.join("Cargo.toml"),
        };
        let bumped = fs::read_to_string(&manifest)
            .unwrap()
            .replace("version = \"0.1.0\"", "version = \"0.1.1\"");
        fs::write(&manifest, bumped).unwrap();
        git(root, &["add", "-A"]);
        git(
            root,
            &["commit", "-q", "-m", &format!("chore(release): {next}")],
        );
        git(root, &["tag", next]);
        for remote in ["origin", "upstream"] {
            git(root, &["push", "-q", remote, "master", next]);
        }
        let fork_master = resolved(fork.path(), "refs/heads/master");

        // A gh that finds no release, recording what it was asked.
        let stub = TempDir::new().unwrap();
        let calls = stub.path().join("calls.log");
        anodizer_core::test_helpers::fake_tool::write_executable_script(
            &stub.path().join("gh"),
            "echo \"$*\" >> \"$GH_CALLS\"\necho 'gh: Not Found (HTTP 404)' >&2\nexit 1\n",
        );
        let path = format!(
            "{}:{}",
            stub.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );

        let out = anodizer()
            .current_dir(root)
            .args(["tag", "rollback", "--force"])
            .env("PATH", path)
            .env("GH_CALLS", &calls)
            .output()
            .unwrap();
        let text = shown(&out);
        assert!(
            out.status.success(),
            "{mode:?}: tag rollback failed:\n{text}"
        );
        assert!(
            text.contains("pushed revert to upstream/master"),
            "{mode:?}: the revert must be pushed to the release remote:\n{text}"
        );
        let head = git(root, &["rev-parse", "HEAD"]);
        assert_eq!(
            resolved(upstream.path(), &format!("refs/tags/{next}")),
            None,
            "{mode:?}: the release remote's tag must be deleted"
        );
        assert_eq!(
            resolved(upstream.path(), "refs/heads/master").as_deref(),
            Some(head.as_str()),
            "{mode:?}: the release remote's branch must reach the revert"
        );
        assert!(
            resolved(fork.path(), &format!("refs/tags/{next}")).is_some(),
            "{mode:?}: the fork's tag must be left alone"
        );
        assert_eq!(
            resolved(fork.path(), "refs/heads/master"),
            fork_master,
            "{mode:?}: the fork's branch must not move"
        );
        let asked = fs::read_to_string(&calls).unwrap_or_default();
        assert!(
            asked.contains(&format!("/repos/acme/proj/releases/tags/{next}")),
            "{mode:?}: the release must be looked up on the release repository:\n{asked}"
        );
        assert!(
            !asked.contains("me/fork"),
            "{mode:?}: nothing may be asked of the fork:\n{asked}"
        );
    }
}

/// A gh that records every call and answers each `gh api` POST with a tag
/// object, so the API tagger runs past both requests.
fn recording_gh() -> (TempDir, PathBuf) {
    let stub = TempDir::new().unwrap();
    let calls = stub.path().join("calls.log");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &stub.path().join("gh"),
        "cat >/dev/null\necho \"$*\" >> \"$GH_CALLS\"\necho '{\"sha\":\"abc123\"}'\n",
    );
    (stub, calls)
}

#[test]
fn api_tagging_creates_the_tag_on_the_rendered_release_repository_in_every_config_mode() {
    // Per-crate tagging refuses git_api_tagging, so the API path is reached
    // only by a single crate and a lockstep workspace.
    for mode in [Mode::Single, Mode::Lockstep] {
        let (work, fork, _upstream) =
            fork_checkout_releasing(mode, TEMPLATED_RELEASE, "tag:\n  git_api_tagging: true\n");
        let root = work.path();
        touch_crate(mode, root, "fix: a deref issue");
        let fork_master = resolved(fork.path(), "refs/heads/master");
        let (stub, calls) = recording_gh();
        let path = format!(
            "{}:{}",
            stub.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );

        let out = anodizer()
            .current_dir(root)
            .args(["tag", "--push"])
            .env("PATH", path)
            .env("GH_CALLS", &calls)
            .env("RELEASE_ORG", "acme")
            .output()
            .unwrap();
        let text = shown(&out);
        assert!(out.status.success(), "{mode:?}: tag --push failed:\n{text}");
        let asked = fs::read_to_string(&calls).unwrap_or_default();
        assert!(
            asked.contains("/repos/acme/proj/git/tags")
                && asked.contains("/repos/acme/proj/git/refs"),
            "{mode:?}: the tag must be created on the rendered release repository:\n{asked}"
        );
        assert!(
            !asked.contains("me/fork") && !asked.contains("{{"),
            "{mode:?}: nothing may be asked of the fork or of an unrendered owner:\n{asked}"
        );
        assert_eq!(
            resolved(fork.path(), "refs/heads/master"),
            fork_master,
            "{mode:?}: the fork's branch must not move"
        );
    }
}

#[test]
fn tag_rollback_reads_a_templated_release_owner_for_the_remote_and_the_release_in_every_config_mode()
 {
    for mode in [Mode::Single, Mode::Lockstep, Mode::PerCrate] {
        let (work, fork, upstream) = fork_checkout_releasing(mode, TEMPLATED_RELEASE, "");
        let root = work.path();
        let (_, next) = mode.tags();
        let manifest = match mode {
            Mode::PerCrate => root.join("crates/core/Cargo.toml"),
            _ => root.join("Cargo.toml"),
        };
        let bumped = fs::read_to_string(&manifest)
            .unwrap()
            .replace("version = \"0.1.0\"", "version = \"0.1.1\"");
        fs::write(&manifest, bumped).unwrap();
        git(root, &["add", "-A"]);
        git(
            root,
            &["commit", "-q", "-m", &format!("chore(release): {next}")],
        );
        git(root, &["tag", next]);
        for remote in ["origin", "upstream"] {
            git(root, &["push", "-q", remote, "master", next]);
        }
        let fork_master = resolved(fork.path(), "refs/heads/master");

        let stub = TempDir::new().unwrap();
        let calls = stub.path().join("calls.log");
        anodizer_core::test_helpers::fake_tool::write_executable_script(
            &stub.path().join("gh"),
            "echo \"$*\" >> \"$GH_CALLS\"\necho 'gh: Not Found (HTTP 404)' >&2\nexit 1\n",
        );
        let path = format!(
            "{}:{}",
            stub.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );

        let out = anodizer()
            .current_dir(root)
            .args(["tag", "rollback", "--force"])
            .env("PATH", path)
            .env("GH_CALLS", &calls)
            .env("RELEASE_ORG", "acme")
            .output()
            .unwrap();
        let text = shown(&out);
        assert!(
            out.status.success(),
            "{mode:?}: tag rollback failed:\n{text}"
        );
        assert!(
            text.contains("pushed revert to upstream/master"),
            "{mode:?}: the revert must be pushed to the release remote:\n{text}"
        );
        assert_eq!(
            resolved(upstream.path(), &format!("refs/tags/{next}")),
            None,
            "{mode:?}: the release remote's tag must be deleted"
        );
        assert!(
            resolved(fork.path(), &format!("refs/tags/{next}")).is_some(),
            "{mode:?}: the fork's tag must be left alone"
        );
        assert_eq!(
            resolved(fork.path(), "refs/heads/master"),
            fork_master,
            "{mode:?}: the fork's branch must not move"
        );
        let asked = fs::read_to_string(&calls).unwrap_or_default();
        assert!(
            asked.contains(&format!("/repos/acme/proj/releases/tags/{next}")),
            "{mode:?}: the release must be looked up on the rendered release repository:\n{asked}"
        );
        assert!(
            !asked.contains("me/fork"),
            "{mode:?}: nothing may be asked of the fork:\n{asked}"
        );
    }
}
