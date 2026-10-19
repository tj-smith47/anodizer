//! A release that fails after its draft exists leaves a run record naming the
//! draft and the draft listing read for it, so `anodizer tag rollback` with
//! the same token withdraws it, and a rollback with another token keeps the
//! tags. Driven through the binary against a loopback GitHub whose every
//! asset upload fails, for a plain `release` and a `--publish-only` run, in
//! a single-crate, a lockstep and a per-crate (`workspaces:`) config.
#![cfg(unix)]
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

mod common;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use tempfile::TempDir;

const TOKEN: &str = "github_pat_RELEASErecord0123456789";
const OTHER_TOKEN: &str = "github_pat_OTHERrecord0123456789";

/// The loopback GitHub: each created release is a draft listed by the
/// releases listing, and every asset upload answers 500.
#[derive(Default)]
struct Github {
    releases: BTreeMap<u64, String>,
    requests: Vec<String>,
}

fn release_json(addr: SocketAddr, id: u64, tag: &str) -> String {
    serde_json::json!({
        "id": id,
        "node_id": format!("RL_{id}"),
        "tag_name": tag,
        "target_commitish": "master",
        "name": tag,
        "draft": true,
        "prerelease": false,
        "created_at": "2026-01-01T00:00:00Z",
        "published_at": null,
        "author": null,
        "assets": [],
        "tarball_url": null,
        "zipball_url": null,
        "body": null,
        "url": format!("http://{addr}/repos/acme/widget/releases/{id}"),
        "html_url": format!("http://{addr}/acme/widget/releases/{id}"),
        "assets_url": format!("http://{addr}/repos/acme/widget/releases/{id}/assets"),
        "upload_url": format!("http://{addr}/upload/{id}{{?name,label}}"),
    })
    .to_string()
}

fn answer(stream: &mut TcpStream, status: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn serve(mut stream: TcpStream, addr: SocketAddr, state: &Mutex<Github>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or("").to_string(),
        parts.next().unwrap_or("").to_string(),
    );
    let mut length = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; length];
    let _ = reader.read_exact(&mut body);
    let mut github = state.lock().unwrap();
    github.requests.push(format!("{method} {path}"));
    let (status, reply) = match (method.as_str(), path.as_str()) {
        ("POST", "/repos/acme/widget/releases") => {
            let tag = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["tag_name"].as_str().map(String::from))
                .unwrap_or_default();
            let id = 40 + github.releases.len() as u64 + 1;
            github.releases.insert(id, tag.clone());
            ("201 Created", release_json(addr, id, &tag))
        }
        ("GET", p) if p.starts_with("/repos/acme/widget/releases?") => {
            let listed: Vec<String> = github
                .releases
                .iter()
                .map(|(id, tag)| release_json(addr, *id, tag))
                .collect();
            ("200 OK", format!("[{}]", listed.join(",")))
        }
        ("GET", p) if p.starts_with("/repos/acme/widget/releases/") => {
            let id = p.rsplit('/').next().and_then(|s| s.parse::<u64>().ok());
            match id.and_then(|id| github.releases.get(&id).map(|t| (id, t.clone()))) {
                Some((id, tag)) => ("200 OK", release_json(addr, id, &tag)),
                None => ("404 Not Found", r#"{"message":"Not Found"}"#.to_string()),
            }
        }
        ("GET", "/repos/acme/widget") => (
            "200 OK",
            r#"{"name":"widget","permissions":{"push":true}}"#.to_string(),
        ),
        ("POST", p) if p.starts_with("/upload/") || p.contains("/assets") => (
            "500 Internal Server Error",
            r#"{"message":"upload refused"}"#.to_string(),
        ),
        _ => ("404 Not Found", r#"{"message":"Not Found"}"#.to_string()),
    };
    drop(github);
    answer(&mut stream, status, &reply);
}

fn spawn_github() -> (SocketAddr, Arc<Mutex<Github>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(Mutex::new(Github::default()));
    let shared = Arc::clone(&state);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || serve(stream, addr, &shared));
        }
    });
    (addr, state)
}

/// A `gh` that holds `$GH_TOKEN`, answers a release by its tag from the ids
/// the test writes under `<state>/ids/<tag>` until the release is deleted,
/// lists the releases still there, and logs every call. A DELETE made with
/// any token but the releasing one answers 404, as GitHub answers a token
/// that cannot see the draft.
fn install_gh(bin: &Path, state: &Path) {
    std::fs::create_dir_all(state.join("ids")).unwrap();
    std::fs::create_dir_all(state.join("deleted")).unwrap();
    let script = format!(
        r#"#!/bin/sh
state='{state}'
printf '%s\n' "$*" >> "$state/calls"
case "$*" in
  'auth token') printf '%s\n' "$GH_TOKEN"; exit 0;;
esac
if [ "$2" = "-X" ] && [ "$3" = "DELETE" ]; then
  if [ "$GH_TOKEN" != '{token}' ]; then
    echo 'gh: Not Found (HTTP 404)' >&2
    exit 1
  fi
  id="${{4##*/}}"
  : > "$state/deleted/$id"
  exit 0
fi
if [ "$2" = "--paginate" ]; then
  printf '['
  sep=''
  for f in "$state"/ids/*; do
    [ -e "$f" ] || continue
    id="$(cat "$f")"
    [ -e "$state/deleted/$id" ] && continue
    printf '%s{{"id":%s,"tag_name":"%s","draft":true}}' "$sep" "$id" "${{f##*/}}"
    sep=','
  done
  printf ']'
  exit 0
fi
case "$2" in
  /repos/acme/widget) printf '%s' '{{"name":"widget","permissions":{{"push":true}}}}';;
  /user) printf '%s' '{{"login":"octo"}}';;
  */collaborators/*/permission) printf '%s' '{{"permission":"write","role_name":"write"}}';;
  /repos/acme/widget/releases/tags/*)
    tag="${{2##*/}}"
    if [ -e "$state/ids/$tag" ] && [ ! -e "$state/deleted/$(cat "$state/ids/$tag")" ]; then
      printf '{{"id":%s,"tag_name":"%s","draft":true,"html_url":""}}' "$(cat "$state/ids/$tag")" "$tag"
    else
      echo 'gh: Not Found (HTTP 404)' >&2
      exit 1
    fi;;
  *) echo 'gh: Not Found (HTTP 404)' >&2; exit 1;;
esac
"#,
        state = state.display(),
        token = TOKEN,
    );
    anodizer_core::test_helpers::fake_tool::write_executable_script(&bin.join("gh"), &script);
}

struct Mode {
    name: &'static str,
    /// (crate, tag template, tag)
    crates: &'static [(&'static str, &'static str, &'static str)],
}

const MODES: [Mode; 3] = [
    Mode {
        name: "single",
        crates: &[("app", "v{{ Version }}", "v1.0.0")],
    },
    Mode {
        name: "lockstep",
        crates: &[
            ("core", "v{{ Version }}", "v1.0.0"),
            ("app", "v{{ Version }}", "v1.0.0"),
        ],
    },
    Mode {
        name: "per-crate",
        crates: &[
            ("core", "core-v{{ Version }}", "core-v1.0.0"),
            ("app", "app-v{{ Version }}", "app-v1.0.0"),
        ],
    },
];

impl Mode {
    fn workspace(&self) -> bool {
        self.name == "per-crate"
    }

    fn tags(&self) -> Vec<&'static str> {
        let mut tags: Vec<&str> = self.crates.iter().map(|(_, _, t)| *t).collect();
        tags.dedup();
        tags
    }

    fn scope(&self) -> Vec<&'static str> {
        if self.workspace() {
            vec!["--workspace", "ws"]
        } else {
            Vec::new()
        }
    }
}

/// A tagged repository of `mode`'s crates at version 1.0.0, each releasing
/// to `acme/widget` through the loopback GitHub at `api`.
fn repository(dir: &Path, mode: &Mode, api: SocketAddr) {
    let members: Vec<String> = mode
        .crates
        .iter()
        .map(|(name, ..)| format!("\"crates/{name}\""))
        .collect();
    let mut manifest = format!(
        "[workspace]\nresolver = \"2\"\nmembers = [{}]\n",
        members.join(", ")
    );
    if mode.name == "lockstep" {
        manifest.push_str("[workspace.package]\nversion = \"1.0.0\"\n");
    }
    std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    let indent = if mode.workspace() { "    " } else { "" };
    let mut yaml = format!(
        "project_name: demo\nretry:\n  attempts: 1\n  delay: 1ms\n  max_delay: 5ms\ngithub_urls:\n  api: http://{api}/\n  upload: http://{api}/\n"
    );
    yaml.push_str(if mode.workspace() {
        "workspaces:\n  - name: ws\n    crates:\n"
    } else {
        "crates:\n"
    });
    for (name, template, _) in mode.crates {
        std::fs::create_dir_all(dir.join(format!("crates/{name}/src"))).unwrap();
        std::fs::write(
            dir.join(format!("crates/{name}/src/main.rs")),
            "fn main() {}\n",
        )
        .unwrap();
        let version = if mode.name == "lockstep" {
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
            "{indent}  - name: {name}\n{indent}    path: crates/{name}\n{indent}    tag_template: \"{template}\"\n{indent}    release:\n{indent}      github:\n{indent}        owner: acme\n{indent}        name: widget\n"
        ));
    }
    std::fs::write(dir.join(".anodizer.yaml"), yaml).unwrap();
    std::fs::write(dir.join(".gitignore"), "target\ndist\n").unwrap();
    anodizer_core::test_helpers::git_test_ok(dir, &["init", "-q"]);
    anodizer_core::test_helpers::git_test_ok(
        dir,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widget.git",
        ],
    );
    anodizer_core::test_helpers::git_test_ok(dir, &["add", "-A"]);
    anodizer_core::test_helpers::git_test_ok(
        dir,
        &["commit", "-qm", "chore(release): bump to 1.0.0"],
    );
    for tag in mode.tags() {
        anodizer_core::test_helpers::git_test_ok(dir, &["tag", "-a", tag, "-m", tag]);
    }
}

/// A preserved dist holding one archive per crate at HEAD, as a determinism
/// run leaves it for `--publish-only`.
fn preserved_dist(dir: &Path, mode: &Mode) {
    let head = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir).args(["rev-parse", "HEAD"]);
            cmd
        },
        "git",
    );
    let head = String::from_utf8(head.stdout).unwrap();
    let host = common::host_triple();
    let dist = dir.join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    let mut artifacts = Vec::new();
    let mut entries = Vec::new();
    for (name, ..) in mode.crates {
        let file = format!("{name}_1.0.0_{host}.tar.gz");
        std::fs::write(dist.join(&file), "ARCHIVE\n").unwrap();
        artifacts.push(serde_json::json!({
            "kind": "archive",
            "name": file,
            "path": dist.join(&file),
            "target": host,
            "crate_name": name,
            "metadata": { "ID": name, "Format": "tar.gz" },
        }));
        entries.push(serde_json::json!({
            "name": file,
            "path": file,
            "sha256": "sha256:5c1f30e5f037be631bf54f0b521304c77bb439bfe90f7839b885a1b5099c724c",
            "size": 8,
        }));
    }
    std::fs::write(
        dist.join("artifacts.json"),
        serde_json::Value::Array(artifacts).to_string(),
    )
    .unwrap();
    let context = serde_json::json!({
        "artifacts": entries,
        "targets": [host],
        "version": "1.0.0",
        "commit": head.trim(),
    });
    std::fs::write(dist.join("context.json"), context.to_string()).unwrap();
}

fn run(dir: &Path, bin: &Path, args: &[&str], gh_token: Option<&str>) -> (bool, String) {
    let home = TempDir::new().unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anodizer"));
    cmd.args(args)
        .current_dir(dir)
        .env("PATH", path)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("NO_COLOR", "1")
        .env("ANODIZER_GITHUB_TOKEN", TOKEN)
        .env_remove("GITHUB_TOKEN")
        .env_remove("ANODIZER_GITHUB_API_BASE")
        .env_remove("GITLAB_TOKEN")
        .env_remove("GITEA_TOKEN")
        .env_remove("ANODIZER_FORCE_TOKEN")
        .env_remove("COSIGN_KEY")
        .env_remove("GPG_PRIVATE_KEY");
    match gh_token {
        Some(t) => cmd.env("GH_TOKEN", t),
        None => cmd.env_remove("GH_TOKEN"),
    };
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

/// Every `summary.json` under `dist`.
fn summaries(dist: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dist.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().is_some_and(|n| n == "summary.json") {
                found.push(path);
            }
        }
    }
    found
}

/// The github-release targets the run's summaries record, by tag.
fn recorded_targets(dist: &Path) -> BTreeMap<String, serde_json::Value> {
    let mut out = BTreeMap::new();
    for file in summaries(dist) {
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        for row in summary["results"].as_array().into_iter().flatten() {
            if row["name"] != "github-release" {
                continue;
            }
            let targets = &row["evidence"]["extra"]["github_release_targets"];
            for target in targets.as_array().into_iter().flatten() {
                out.insert(target["tag"].as_str().unwrap().to_string(), target.clone());
            }
        }
    }
    out
}

fn tag_exists(dir: &Path, tag: &str) -> bool {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir).args(["tag", "--list", tag]);
            cmd
        },
        "git",
    );
    !String::from_utf8_lossy(&out.stdout).trim().is_empty()
}

fn check(shape: &str, mode: &Mode) {
    let label = format!("{shape} {}", mode.name);
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let (api, github) = spawn_github();
    repository(dir, mode, api);
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));
    let mut release = vec!["release"];
    release.extend(mode.scope());
    if shape == "publish-only" {
        preserved_dist(dir, mode);
        release.extend(["--publish-only", "--skip=preflight,announce,verify-release"]);
    } else {
        release.extend([
            "--single-target",
            "--skip=sign,sbom,announce,verify-release,preflight,publish",
        ]);
    }
    let (ok, text) = run(dir, gh.path(), &release, Some(TOKEN));
    let requests = github.lock().unwrap().requests.clone();
    assert!(!ok, "{label}: every upload fails the release:\n{text}");
    assert!(
        requests
            .iter()
            .any(|r| r.starts_with("POST /upload/")
                || (r.starts_with("POST ") && r.contains("/assets"))),
        "{label}: the run reached the upload: {requests:#?}\n{text}"
    );

    let targets = recorded_targets(&dir.join("dist"));
    let fingerprint = anodizer_core::git::credential_fingerprint(TOKEN);
    let created: BTreeMap<u64, String> = github.lock().unwrap().releases.clone();
    assert!(!created.is_empty(), "{label}: a draft was created:\n{text}");
    for (id, tag) in &created {
        let target = targets
            .get(tag)
            .unwrap_or_else(|| panic!("{label}: the record names {tag}: {targets:#?}\n{text}"));
        assert_eq!(target["drafts_listed"], true, "{label} {tag}: {target}");
        assert_eq!(
            target["drafts_listed_by"],
            serde_json::to_value(&fingerprint).unwrap(),
            "{label} {tag}: {target}"
        );
        std::fs::write(gh.path().join("state/ids").join(tag), id.to_string()).unwrap();
    }

    let rollback = ["tag", "rollback", "--no-push", "--all-tags"];
    let (ok, text) = run(dir, gh.path(), &rollback, Some(OTHER_TOKEN));
    assert!(
        !ok && text.contains("was proved with a different token"),
        "{label}: another token cannot prove the draft gone:\n{text}"
    );
    for tag in mode.tags() {
        assert!(tag_exists(dir, tag), "{label}: {tag} is kept:\n{text}");
    }

    let (ok, text) = run(dir, gh.path(), &rollback, Some(TOKEN));
    assert!(
        ok,
        "{label}: the releasing token withdraws the draft:\n{text}"
    );
    for tag in mode.tags() {
        assert!(!tag_exists(dir, tag), "{label}: {tag} is deleted:\n{text}");
    }
    let calls = std::fs::read_to_string(gh.path().join("state/calls")).unwrap();
    for id in created.keys() {
        assert!(
            calls.contains(&format!("api -X DELETE /repos/acme/widget/releases/{id}")),
            "{label}: release {id} was deleted:\n{calls}"
        );
    }
}

#[test]
fn a_release_whose_upload_fails_is_recorded_and_withdrawn_by_the_token_that_made_it() {
    for mode in &MODES {
        check("release", mode);
    }
}

#[test]
fn a_publish_only_run_whose_upload_fails_is_recorded_and_withdrawn_by_the_token_that_made_it() {
    for mode in &MODES {
        check("publish-only", mode);
    }
}
