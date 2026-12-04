//! `anodizer publish` and `anodizer continue` upload a dist without the
//! `package-sign` stage, so they refuse a dist the determinism check preserved whose
//! packages a `release --publish-only` run has not signed with the release
//! key. Driven through the binary against a loopback upload server, in a
//! single crate, a lockstep pair, per-crate tags (`dist/<crate>/`) and a
//! `workspaces:` group.
#![cfg(unix)]
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

#[macro_use]
mod common;

use anodizer_core::test_helpers::package_signing::{package_fixture, tools_present};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

const PACKAGE_FORMATS: [&str; 3] = ["deb", "rpm", "apk"];
const PUBLISH_ONLY: &str = "`anodizer release --publish-only`";

struct Layout {
    label: &'static str,
    /// (crate, tag template, tag)
    crates: &'static [(&'static str, &'static str, &'static str)],
    /// The crates sit under one `workspaces:` entry named `ws`.
    workspace: bool,
    /// The workspace manifest holds the one version every crate takes.
    lockstep: bool,
    /// Each crate has its dist under `dist/<crate>/`.
    crate_dists: bool,
}

const OWN_TAGS: &[(&str, &str, &str)] = &[
    ("core", "core-v{{ Version }}", "core-v1.0.0"),
    ("app", "app-v{{ Version }}", "app-v1.0.0"),
];

static LAYOUTS: [Layout; 4] = [
    Layout {
        label: "single",
        crates: &[("app", "v{{ Version }}", "v1.0.0")],
        workspace: false,
        lockstep: false,
        crate_dists: false,
    },
    Layout {
        label: "lockstep",
        crates: &[
            ("core", "v{{ Version }}", "v1.0.0"),
            ("app", "v{{ Version }}", "v1.0.0"),
        ],
        workspace: false,
        lockstep: true,
        crate_dists: false,
    },
    Layout {
        label: "per_crate",
        crates: OWN_TAGS,
        workspace: false,
        lockstep: false,
        crate_dists: true,
    },
    Layout {
        label: "workspaces",
        crates: OWN_TAGS,
        workspace: true,
        lockstep: false,
        crate_dists: false,
    },
];

fn layouts() -> Vec<(String, &'static Layout)> {
    LAYOUTS.iter().map(|l| (l.label.to_string(), l)).collect()
}

fn package_name(crate_name: &str, ext: &str) -> String {
    format!("{crate_name}_1.0.0_linux_amd64.{ext}")
}

impl Layout {
    /// Each dist root, as a `--dist` value, with the crates whose packages
    /// it holds.
    fn roots(&self) -> Vec<(String, Vec<&'static str>)> {
        let names = self.crates.iter().map(|(name, ..)| *name);
        if self.crate_dists {
            names
                .map(|name| (format!("dist/{name}"), vec![name]))
                .collect()
        } else {
            vec![("dist".to_string(), names.collect())]
        }
    }

    fn publish_only(&self) -> Vec<&'static str> {
        let mut args = vec!["release"];
        if self.workspace {
            args.extend(["--workspace", "ws"]);
        }
        args.extend([
            "--publish-only",
            "--publishers",
            "uploads",
            "--skip=preflight,announce,verify-release",
        ]);
        args
    }
}

/// Every request line a loopback server received. It answers `201` to an
/// upload and `404` to a read, so a publisher finds nothing there and every
/// upload is accepted.
fn upload_server() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let seen = Arc::clone(&seen);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let request = line.trim_end().to_string();
                    let mut length = 0usize;
                    loop {
                        let mut header = String::new();
                        if reader.read_line(&mut header).unwrap_or(0) == 0 {
                            return;
                        }
                        let header = header.trim_end().to_ascii_lowercase();
                        if header.is_empty() {
                            break;
                        }
                        if let Some(value) = header.strip_prefix("content-length:") {
                            length = value.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = vec![0u8; length];
                    if reader.read_exact(&mut body).is_err() {
                        return;
                    }
                    let status = if request.starts_with("PUT ") || request.starts_with("POST ") {
                        "201 Created"
                    } else {
                        "404 Not Found"
                    };
                    seen.lock().unwrap().push(request);
                    let answer = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
                    if reader.get_mut().write_all(answer.as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
    });
    (addr, requests)
}

/// What built a fixture dist, which decides the `context.json` it holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Built {
    /// `anodizer release`: no context.
    Plain,
    /// `anodizer release --prepare`, or the determinism check of an
    /// anodizer older than the marker: a context without it.
    Prepared,
    /// `anodizer check determinism --preserve-dist`: a context carrying
    /// `determinism_build`.
    ByTheDeterminismCheck,
}

/// A gpg home holding the release key, the key exported to a file, and an
/// RSA key for the apk.
struct ReleaseKeys {
    home: TempDir,
    gnupg: String,
    files: TempDir,
}

impl ReleaseKeys {
    fn new() -> Self {
        let home = TempDir::new().unwrap();
        let gnupg = anodizer_core::harness_signing::path_for_subprocess_env(home.path());
        let gpg = |args: &[&str]| {
            let out = anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("gpg");
                    cmd.env("GNUPGHOME", &gnupg)
                        .args(["--batch", "--no-tty", "--pinentry-mode", "loopback"])
                        .args(["--passphrase", ""])
                        .args(args);
                    cmd
                },
                "gpg",
            );
            assert!(
                out.status.success(),
                "gpg {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
        };
        gpg(&[
            "--quick-gen-key",
            "release-test@example.invalid",
            "rsa2048",
            "sign",
            "never",
        ]);
        let files = TempDir::new().unwrap();
        std::fs::write(
            files.path().join("release.asc"),
            gpg(&["--armor", "--export-secret-keys"]),
        )
        .unwrap();
        let out = Command::new("openssl")
            .current_dir(files.path())
            .args(["genrsa", "-out", "apk.pem", "2048"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "openssl genrsa: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Self { home, gnupg, files }
    }

    /// The variables a run that holds the release keys reads.
    fn envs(&self) -> Vec<(&'static str, PathBuf)> {
        vec![
            ("GNUPGHOME", PathBuf::from(&self.gnupg)),
            ("PKG_GPG_KEY", self.files.path().join("release.asc")),
            ("PKG_APK_KEY", self.files.path().join("apk.pem")),
        ]
    }
}

impl Drop for ReleaseKeys {
    fn drop(&mut self) {
        let _ = Command::new("gpgconf")
            .env("GNUPGHOME", self.home.path())
            .args(["--kill", "gpg-agent"])
            .output();
    }
}

/// A tagged repository of `layout`'s crates at 1.0.0, each packing a deb,
/// an rpm and an apk signed with the keys `PKG_GPG_KEY` and `PKG_APK_KEY`
/// name, uploading to the loopback server at `server`; and a dist holding
/// each package as a determinism build left it, signed by another key, with
/// the `context.json` `built` names.
fn repository(dir: &Path, layout: &Layout, server: SocketAddr, built: Built) {
    let members: Vec<String> = layout
        .crates
        .iter()
        .map(|(name, ..)| format!("\"crates/{name}\""))
        .collect();
    let mut manifest = format!(
        "[workspace]\nresolver = \"2\"\nmembers = [{}]\n",
        members.join(", ")
    );
    if layout.lockstep {
        manifest.push_str("[workspace.package]\nversion = \"1.0.0\"\n");
    }
    std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    let host = common::host_triple();
    let indent = if layout.workspace { "    " } else { "" };
    let mut yaml = format!(
        "project_name: demo\nretry:\n  attempts: 1\n  delay: 1ms\n  max_delay: 5ms\n\
         github_urls:\n  api: http://{server}/\n  upload: http://{server}/\n\
         defaults:\n  targets:\n    - {host}\n\
         uploads:\n  - name: mirror\n    target: \"http://{server}/up/\"\n"
    );
    yaml.push_str(if layout.workspace {
        "workspaces:\n  - name: ws\n    crates:\n"
    } else {
        "crates:\n"
    });
    for (name, template, _) in layout.crates {
        std::fs::create_dir_all(dir.join(format!("crates/{name}/src"))).unwrap();
        std::fs::write(
            dir.join(format!("crates/{name}/src/main.rs")),
            "fn main() {}\n",
        )
        .unwrap();
        let version = if layout.lockstep {
            "version.workspace = true"
        } else {
            "version = \"1.0.0\""
        };
        std::fs::write(
            dir.join(format!("crates/{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\n{version}\nedition = \"2021\"\n"),
        )
        .unwrap();
        yaml.push_str(&format!(
            "{indent}  - name: {name}\n\
             {indent}    path: crates/{name}\n\
             {indent}    tag_template: \"{template}\"\n\
             {indent}    nfpms:\n\
             {indent}      - id: pkgs\n\
             {indent}        formats: [deb, rpm, apk]\n\
             {indent}        deb: {{ signature: {{ key_file: \"{{{{ .Env.PKG_GPG_KEY }}}}\" }} }}\n\
             {indent}        rpm: {{ signature: {{ key_file: \"{{{{ .Env.PKG_GPG_KEY }}}}\" }} }}\n\
             {indent}        apk: {{ signature: {{ key_file: \"{{{{ .Env.PKG_APK_KEY }}}}\", key_name: release }} }}\n"
        ));
    }
    std::fs::write(dir.join(".anodizer.yaml"), yaml).unwrap();
    std::fs::write(dir.join(".gitignore"), "target\ndist\nCargo.lock\n").unwrap();
    let git = |args: &[&str]| anodizer_core::test_helpers::git_test_ok(dir, args);
    git(&["init", "-q"]);
    git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/acme/widget.git",
    ]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "chore(release): bump to 1.0.0"]);
    let mut tags: Vec<&str> = layout.crates.iter().map(|(.., tag)| *tag).collect();
    tags.dedup();
    for tag in tags {
        git(&["tag", "-a", tag, "-m", tag]);
    }
    // The run lists the release remote's tags; reading the checkout in place
    // of github.com keeps that listing on the machine.
    git(&[
        "config",
        &format!("url.{}.insteadOf", dir.display()),
        "https://github.com/acme/widget.git",
    ]);
    let head = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir).args(["rev-parse", "HEAD"]);
            cmd
        },
        "git",
    );
    let head = String::from_utf8(head.stdout).unwrap();
    for (root, crates) in layout.roots() {
        let root = dir.join(root);
        std::fs::create_dir_all(root.join("linux")).unwrap();
        let mut artifacts = Vec::new();
        let mut entries = Vec::new();
        for name in crates {
            for ext in PACKAGE_FORMATS {
                let file = package_name(name, ext);
                let bytes = package_fixture(&format!("signed.{ext}"));
                let path = root.join("linux").join(&file);
                std::fs::write(&path, &bytes).unwrap();
                artifacts.push(serde_json::json!({
                    "kind": "linux_package",
                    "name": file,
                    "path": path,
                    "target": host,
                    "crate_name": name,
                    "metadata": { "format": ext, "id": "pkgs" },
                }));
                entries.push(serde_json::json!({
                    "name": file,
                    "path": format!("linux/{file}"),
                    "sha256": common::sha256_file(&path),
                    "size": bytes.len(),
                }));
            }
        }
        std::fs::write(
            root.join("artifacts.json"),
            serde_json::Value::Array(artifacts).to_string(),
        )
        .unwrap();
        if built != Built::Plain {
            let mut context = serde_json::json!({
                "artifacts": entries,
                "targets": [host],
                "version": "1.0.0",
                "commit": head.trim(),
            });
            if built == Built::ByTheDeterminismCheck {
                context["determinism_build"] = true.into();
            }
            std::fs::write(root.join("context.json"), context.to_string()).unwrap();
        }
    }
}

/// The binary run in `dir` with `envs` set, behind the guard that fails a
/// request to any host but loopback: whether it succeeded, and what it
/// printed.
fn run(dir: &Path, args: &[&str], envs: &[(&'static str, PathBuf)]) -> (bool, String) {
    let home = TempDir::new().unwrap();
    let mut cmd =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .git_remotes_refused();
    cmd.args(args)
        .current_dir(dir)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("NO_COLOR", "1")
        .env(
            "ANODIZER_GITHUB_TOKEN",
            "github_pat_PRESERVEDrefusal0123456789",
        );
    for name in [
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "GITLAB_TOKEN",
        "GITEA_TOKEN",
        "ANODIZER_FORCE_TOKEN",
        "ANODIZER_GITHUB_API_BASE",
        "GITHUB_STEP_SUMMARY",
        "GNUPGHOME",
        "PKG_GPG_KEY",
        "PKG_APK_KEY",
    ] {
        cmd.env_remove(name);
    }
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let out = cmd.output().unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// `command` over each dist root of `layout`, as `(root, packages, ok,
/// output)`.
fn over_each_dist(
    dir: &Path,
    layout: &Layout,
    command: &[&str],
    envs: &[(&'static str, PathBuf)],
) -> Vec<(String, Vec<String>, bool, String)> {
    layout
        .roots()
        .into_iter()
        .map(|(root, crates)| {
            let mut args = command.to_vec();
            args.extend(["--publishers", "uploads"]);
            if layout.crate_dists {
                args.extend(["--dist", root.as_str()]);
            }
            let (ok, text) = run(dir, &args, envs);
            let packages = crates
                .iter()
                .flat_map(|name| PACKAGE_FORMATS.map(|ext| package_name(name, ext)))
                .collect();
            (root, packages, ok, text)
        })
        .collect()
}

/// The refusal a run over `root` holding `packages` prints.
fn refusal(layout: &Layout, root: &str, packages: &[String]) -> String {
    let shown = if layout.crate_dists {
        root.to_string()
    } else {
        format!("./{root}")
    };
    format!(
        "the release key's signature is not confirmed on {} packages in the preserved dist \
         {shown}: {}. A determinism build signs its packages with a throwaway key, and \
         {PUBLISH_ONLY} is the command that signs them with the release key; run it over this dist",
        packages.len(),
        packages.join(", ")
    )
}

/// `publish` and `continue` over a preserved dist stop before any request,
/// naming each package and `release --publish-only`, with the release keys
/// at hand or not, and a dry run warns with the same text; `publish
/// --merge`, `continue --merge` and `release --merge` over the same flat
/// dist stop the same way; after a
/// publish-only run signed the packages neither is refused, on a machine
/// with the keys and on one without; a `release --prepare` dist (a context
/// without the determinism check's marker) and a dist with no `context.json`
/// publish with no signing key at hand.
fn a_preserved_dist_is_refused_by_publish_and_continue_until_a_publish_only_run_signed_it_in_every_config_mode(
    layout: &'static Layout,
) {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    // The upload server is reached only by the binary, which runs behind
    // its own guard; this one holds the test process to loopback too.
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let label = layout.label;
    let keys = ReleaseKeys::new();
    let with_keys = keys.envs();
    let (server, requests) = upload_server();
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    repository(dir, layout, server, Built::ByTheDeterminismCheck);

    for command in [vec!["publish"], vec!["continue"]] {
        for envs in [&with_keys[..], &[]] {
            for (root, packages, ok, text) in over_each_dist(dir, layout, &command, envs) {
                assert!(!ok, "{label}: {command:?} over {root} is refused:\n{text}");
                let expected = refusal(layout, &root, &packages);
                assert!(
                    text.contains(&expected),
                    "{label}: {command:?} over {root} prints\n{expected}\n\n{text}"
                );
            }
        }
        let mut dry = command.clone();
        dry.push("--dry-run");
        for (root, packages, _, text) in over_each_dist(dir, layout, &dry, &with_keys) {
            let expected = format!(
                "a real run fails here: {}",
                refusal(layout, &root, &packages)
            );
            assert!(
                text.contains(&expected),
                "{label}: {dry:?} over {root} prints\n{expected}\n\n{text}"
            );
        }
    }
    // A merge run with no shard context reads the same manifest.
    if !layout.crate_dists {
        for command in [
            vec!["publish", "--merge"],
            vec!["continue", "--merge"],
            vec![
                "release",
                "--merge",
                "--skip=preflight,announce,verify-release",
            ],
        ] {
            for (root, packages, ok, text) in over_each_dist(dir, layout, &command, &with_keys) {
                assert!(!ok, "{label}: {command:?} over {root} is refused:\n{text}");
                let expected = refusal(layout, &root, &packages);
                assert!(
                    text.contains(&expected),
                    "{label}: {command:?} over {root} prints\n{expected}\n\n{text}"
                );
            }
        }
    }
    assert_eq!(
        *requests.lock().unwrap(),
        Vec::<String>::new(),
        "{label}: a refused run sends nothing"
    );

    let (ok, text) = run(dir, &layout.publish_only(), &with_keys);
    assert!(ok, "{label}: the publish-only run publishes:\n{text}");
    let uploaded = requests.lock().unwrap().len();
    assert!(
        uploaded > 0,
        "{label}: the publish-only run uploads:\n{text}"
    );
    for command in [vec!["publish"], vec!["continue"]] {
        for envs in [&with_keys[..], &[]] {
            for (root, _, _, text) in over_each_dist(dir, layout, &command, envs) {
                assert!(
                    !text.contains("is not confirmed") && !text.contains(PUBLISH_ONLY),
                    "{label}: {command:?} over the signed {root} is not refused:\n{text}"
                );
            }
        }
    }

    // A dist `release --prepare` built, and one with no context at all,
    // hold packages the operator signed or left unsigned on purpose: both
    // publish on a machine holding no signing key.
    for built in [Built::Prepared, Built::Plain] {
        for command in [vec!["publish"], vec!["continue"]] {
            // A dist of its own for each command: `continue` sends nothing
            // a `publish` over the same dist already sent.
            let other = TempDir::new().unwrap();
            repository(other.path(), layout, server, built);
            let before = requests.lock().unwrap().len();
            for (root, _, ok, text) in over_each_dist(other.path(), layout, &command, &[]) {
                assert!(
                    ok && !text.contains("is not confirmed") && !text.contains(PUBLISH_ONLY),
                    "{label}: {command:?} over {root} ({built:?}) with no key publishes:\n{text}"
                );
            }
            assert!(
                requests.lock().unwrap().len() > before,
                "{label}: {command:?} over a {built:?} dist uploads"
            );
        }
    }
}

case_tests!(a_preserved_dist_is_refused_by_publish_and_continue_until_a_publish_only_run_signed_it_in_every_config_mode:
    layouts => a_preserved_dist_is_refused_by_publish_and_continue_until_a_publish_only_run_signed_it_in_every_config_mode
    { single, lockstep, per_crate, workspaces });

/// The publisher selection page states the refusal and names the command
/// that signs the packages.
#[test]
fn the_selection_page_states_the_preserved_dist_refusal() {
    let page =
        anodizer_core::test_helpers::docs_pages::read_docs_page("publish/selecting-publishers.md");
    let text = page.split_whitespace().collect::<Vec<_>>().join(" ");
    for sentence in [
        "`anodizer publish` and `anodizer continue` refuse a dist that `anodizer check \
         determinism --preserve-dist <dir>` wrote while a package in it still carries the signature \
         that build made",
        "`anodizer release --publish-only` is the command that signs them with the release key",
        "A dist from `anodizer release --prepare` carries no such field",
        "A dist preserved by an anodizer that did not yet write the field carries none either, \
         so `anodizer publish` does not refuse it; `anodizer release --publish-only` is the \
         command for a preserved dist.",
    ] {
        let sentence = sentence.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(text.matches(&sentence).count(), 1, "{sentence}");
    }
}
