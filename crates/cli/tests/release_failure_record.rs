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

/// Which asset uploads the loopback GitHub refuses.
#[derive(Clone, Copy, Default, PartialEq)]
enum Uploads {
    /// Every upload answers 500.
    #[default]
    RefuseAll,
    /// An upload to a release whose tag starts `app-` answers 500; every
    /// other one is attached.
    RefuseApp,
    /// An upload to a release whose tag starts `app-` is never answered;
    /// every other one is attached.
    StallApp,
}

/// The loopback GitHub: each created release is a draft listed by the
/// releases listing until its publish PATCH, and an asset upload answers as
/// `uploads` says.
#[derive(Default)]
struct Github {
    uploads: Uploads,
    releases: BTreeMap<u64, String>,
    published: BTreeMap<u64, bool>,
    attached: BTreeMap<u64, Vec<String>>,
    requests: Vec<String>,
}

fn release_json(addr: SocketAddr, id: u64, tag: &str) -> String {
    release_json_as(addr, id, tag, true)
}

fn release_json_as(addr: SocketAddr, id: u64, tag: &str, draft: bool) -> String {
    serde_json::json!({
        "id": id,
        "node_id": format!("RL_{id}"),
        "tag_name": tag,
        "target_commitish": "master",
        "name": tag,
        "draft": draft,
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

fn asset_json(id: u64, name: &str) -> serde_json::Value {
    serde_json::json!({
        "url": format!("http://127.0.0.1/asset/{id}"),
        "browser_download_url": format!("http://127.0.0.1/download/{name}"),
        "id": id,
        "node_id": format!("RA_{id}"),
        "name": name,
        "label": null,
        "state": "uploaded",
        "content_type": "application/octet-stream",
        "size": 8,
        "download_count": 0,
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "uploader": null,
    })
}

/// The release id a path names after `prefix` (`/upload/41?name=…`,
/// `/repos/acme/widget/releases/41/assets`).
fn id_after(path: &str, prefix: &str) -> u64 {
    path.split_once(prefix)
        .and_then(|(_, rest)| rest.split(['?', '/']).next())
        .and_then(|id| id.parse().ok())
        .unwrap_or(0)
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
    let upload = method == "POST" && (path.starts_with("/upload/") || path.contains("/assets"));
    if upload {
        let id = if path.starts_with("/upload/") {
            id_after(&path, "/upload/")
        } else {
            id_after(&path, "/releases/")
        };
        let tag = github.releases.get(&id).cloned().unwrap_or_default();
        let refused = match github.uploads {
            Uploads::RefuseAll => true,
            Uploads::RefuseApp | Uploads::StallApp => tag.starts_with("app-"),
        };
        if refused && github.uploads == Uploads::StallApp {
            drop(github);
            std::thread::sleep(std::time::Duration::from_secs(120));
            return;
        }
        let name = path
            .split_once("name=")
            .map(|(_, rest)| rest.split('&').next().unwrap_or("").to_string())
            .unwrap_or_default();
        let reply = if refused {
            (
                "500 Internal Server Error",
                r#"{"message":"upload refused"}"#.to_string(),
            )
        } else {
            let names = github.attached.entry(id).or_default();
            names.push(name.clone());
            let asset = 900 + names.len() as u64;
            ("201 Created", asset_json(asset, &name).to_string())
        };
        drop(github);
        answer(&mut stream, reply.0, &reply.1);
        return;
    }
    let (status, reply) = match (method.as_str(), path.as_str()) {
        ("POST", "/repos/acme/widget/releases") => {
            let tag = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["tag_name"].as_str().map(String::from))
                .unwrap_or_default();
            if github.releases.values().any(|t| *t == tag) {
                (
                    "422 Unprocessable Entity",
                    r#"{"message":"Validation Failed","errors":[{"resource":"Release","code":"already_exists","field":"tag_name"}]}"#.to_string(),
                )
            } else {
                let id = 40 + github.releases.len() as u64 + 1;
                github.releases.insert(id, tag.clone());
                ("201 Created", release_json(addr, id, &tag))
            }
        }
        ("GET", p) if p.starts_with("/repos/acme/widget/releases/tags/") => {
            let tag = &p["/repos/acme/widget/releases/tags/".len()..];
            match github.releases.iter().find(|(_, t)| *t == tag) {
                Some((id, tag)) => (
                    "200 OK",
                    release_json_as(addr, *id, tag, !github.published.contains_key(id)),
                ),
                None => ("404 Not Found", r#"{"message":"Not Found"}"#.to_string()),
            }
        }
        ("GET", p) if p.starts_with("/repos/acme/widget/releases?") => {
            let listed: Vec<String> = github
                .releases
                .iter()
                .filter(|(id, _)| !github.published.contains_key(id))
                .map(|(id, tag)| release_json(addr, *id, tag))
                .collect();
            ("200 OK", format!("[{}]", listed.join(",")))
        }
        ("GET", p) if p.starts_with("/repos/acme/widget/releases/") && p.contains("/assets") => {
            let id = id_after(p, "/releases/");
            let names = github.attached.get(&id).cloned().unwrap_or_default();
            let assets: Vec<serde_json::Value> = names
                .iter()
                .enumerate()
                .map(|(i, name)| asset_json(901 + i as u64, name))
                .collect();
            ("200 OK", serde_json::Value::Array(assets).to_string())
        }
        ("PATCH", p) if p.starts_with("/repos/acme/widget/releases/") => {
            let id = id_after(p, "/releases/");
            let draft = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["draft"].as_bool())
                .unwrap_or(true);
            if !draft {
                github.published.insert(id, true);
            }
            let tag = github.releases.get(&id).cloned().unwrap_or_default();
            ("200 OK", release_json_as(addr, id, &tag, draft))
        }
        ("GET", p) if p.starts_with("/repos/acme/widget/releases/") => {
            let id = p.rsplit('/').next().and_then(|s| s.parse::<u64>().ok());
            match id.and_then(|id| github.releases.get(&id).map(|t| (id, t.clone()))) {
                Some((id, tag)) => (
                    "200 OK",
                    release_json_as(addr, id, &tag, !github.published.contains_key(&id)),
                ),
                None => ("404 Not Found", r#"{"message":"Not Found"}"#.to_string()),
            }
        }
        ("GET", "/repos/acme/widget") => (
            "200 OK",
            r#"{"name":"widget","permissions":{"push":true}}"#.to_string(),
        ),
        _ => ("404 Not Found", r#"{"message":"Not Found"}"#.to_string()),
    };
    drop(github);
    answer(&mut stream, status, &reply);
}

fn spawn_github(uploads: Uploads) -> (SocketAddr, Arc<Mutex<Github>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(Mutex::new(Github {
        uploads,
        ..Github::default()
    }));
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
        "project_name: demo\nretry:\n  attempts: 1\n  delay: 1ms\n  max_delay: 5ms\ngithub_urls:\n  api: http://{api}/\n  upload: http://{api}/\ndefaults:\n  targets:\n    - {host}\n",
        host = common::host_triple()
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
    std::fs::write(dir.join(".gitignore"), "target\ndist\nCargo.lock\n").unwrap();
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
    let out = command(dir, bin, home.path(), args, gh_token)
        .output()
        .unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// The binary run in `dir` with `bin` first on `PATH`, `home` as its home,
/// the release token and, when given, `gh_token` as gh's.
fn command(dir: &Path, bin: &Path, home: &Path, args: &[&str], gh_token: Option<&str>) -> Command {
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anodizer"));
    cmd.args(args)
        .current_dir(dir)
        .env("PATH", path)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("NO_COLOR", "1")
        .env("ANODIZER_GITHUB_TOKEN", TOKEN)
        .env_remove("GITHUB_TOKEN")
        .env_remove("ANODIZER_GITHUB_API_BASE")
        .env_remove("GITLAB_TOKEN")
        .env_remove("GITEA_TOKEN")
        .env_remove("ANODIZER_FORCE_TOKEN")
        .env_remove("COSIGN_KEY")
        .env_remove("GPG_PRIVATE_KEY")
        .env_remove("GITHUB_STEP_SUMMARY");
    match gh_token {
        Some(t) => cmd.env("GH_TOKEN", t),
        None => cmd.env_remove("GH_TOKEN"),
    };
    cmd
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

/// The `release` arguments of `shape` for `mode`; a `publish-only` shape
/// also writes the preserved dist it publishes.
fn release_args(shape: &str, mode: &Mode, dir: &Path) -> Vec<&'static str> {
    let mut release = vec!["release"];
    release.extend(mode.scope());
    if shape == "publish-only" {
        preserved_dist(dir, mode);
        release.extend(["--publish-only", "--skip=preflight,announce,verify-release"]);
    } else if shape == "merge" {
        // A split shard builds the dist a merge publishes from, as a CI
        // matrix job leaves it.
        let skip = "--skip=sign,sbom,announce,verify-release,preflight,publish";
        let mut split = vec!["release"];
        split.extend(mode.scope());
        split.extend(["--split", "--single-target", skip]);
        let home = TempDir::new().unwrap();
        let out = command(dir, home.path(), home.path(), &split, None)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{} split: {}{}",
            mode.name,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        release.extend(["--merge", skip]);
    } else {
        release.extend([
            "--single-target",
            "--skip=sign,sbom,announce,verify-release,preflight,publish",
        ]);
    }
    release
}

/// The github-release rows of the run's summaries, by crate (`-` for a row
/// that names none).
fn release_rows(dist: &Path) -> BTreeMap<String, serde_json::Value> {
    let mut out = BTreeMap::new();
    for file in summaries(dist) {
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        for row in summary["results"].as_array().into_iter().flatten() {
            if row["name"] == "github-release" {
                let name = row["crate_name"].as_str().unwrap_or("-").to_string();
                out.insert(name, row.clone());
            }
        }
    }
    out
}

fn check(shape: &str, mode: &Mode) {
    let label = format!("{shape} {}", mode.name);
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let (api, github) = spawn_github(Uploads::RefuseAll);
    repository(dir, mode, api);
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));
    let release = release_args(shape, mode, dir);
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

/// Each crate's github-release row reads its own release: in a per-crate run
/// where `core` published its release and `app`'s upload then failed, the
/// run record, the console Summary and the job summary call `core`
/// succeeded and `app` failed; in a single-crate and a lockstep run, whose
/// one release is published, every row is succeeded, and the lockstep
/// crates' assets are all on that one release. Run as a release, a
/// `--publish-only` pass and a `--merge` of a split shard.
fn check_partial(shape: &str, mode: &Mode) {
    let label = format!("{shape} {}", mode.name);
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let (api, github) = spawn_github(Uploads::RefuseApp);
    repository(dir, mode, api);
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));
    let release = release_args(shape, mode, dir);
    let home = TempDir::new().unwrap();
    let step_summary = home.path().join("step-summary.md");
    let out = command(dir, gh.path(), home.path(), &release, Some(TOKEN))
        .env("GITHUB_STEP_SUMMARY", &step_summary)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let job = std::fs::read_to_string(&step_summary).unwrap_or_default();
    let failing = mode.workspace();
    assert_eq!(!out.status.success(), failing, "{label}:\n{text}");
    let published = github.lock().unwrap().published.len();
    // Crates that share a tag share one release, which holds the assets of
    // every one of them.
    assert_eq!(published, 1, "{label}: the published releases:\n{text}");
    if mode.name == "lockstep" {
        let github = github.lock().unwrap();
        let creates = github
            .requests
            .iter()
            .filter(|r| *r == "POST /repos/acme/widget/releases")
            .count();
        assert_eq!(creates, 1, "{label}: {:?}", github.requests);
        let attached: Vec<&String> = github.attached.values().flatten().collect();
        for (name, ..) in mode.crates {
            assert!(
                attached.iter().any(|a| a.starts_with(&format!("{name}_"))),
                "{label}: the one release holds {name}'s assets: {attached:?}\n{text}"
            );
        }
    }

    let rows = release_rows(&dir.join("dist"));
    assert!(
        !rows.is_empty(),
        "{label}: the record has github-release rows:\n{text}"
    );
    for (name, row) in &rows {
        let want = if failing && name == "app" {
            "failed"
        } else {
            "succeeded"
        };
        assert_eq!(row["status"], want, "{label} {name}: {row}\n{text}");
    }
    if failing {
        assert!(
            rows.contains_key("core") && rows.contains_key("app"),
            "{label}: {rows:#?}"
        );
    }
    for line in text.lines().filter(|l| l.contains("github-release")) {
        if line.contains("(core)") || !failing {
            assert!(!line.contains("failed"), "{label}: {line}\n{text}");
        }
    }
    let published_tag = if failing { "core-v1.0.0" } else { "v1.0.0" };
    assert!(
        job.contains(&format!("Published {published_tag}")),
        "{label}: the job summary names the published release:\n{job}"
    );
    for line in job.lines().filter(|l| l.contains("github-release")) {
        if line.contains("core") || !failing {
            assert!(
                !line.to_lowercase().contains("fail"),
                "{label}: {line}\n{job}"
            );
        }
    }
}

#[test]
fn each_crates_release_row_reads_its_own_release_in_every_config_mode() {
    for shape in ["release", "publish-only", "merge"] {
        for mode in &MODES {
            check_partial(shape, mode);
        }
    }
}

/// A release ended by a signal while its upload runs leaves the run record
/// naming the draft it made, written when the draft was made: `tag rollback`
/// with the releasing token then withdraws it.
fn check_signal(shape: &str, mode: &Mode) {
    let label = format!("{shape} {}", mode.name);
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let (api, github) = spawn_github(Uploads::StallApp);
    repository(dir, mode, api);
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));
    let release = release_args(shape, mode, dir);
    let home = TempDir::new().unwrap();
    let mut child = command(dir, gh.path(), home.path(), &release, Some(TOKEN))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    let stalled = loop {
        let stalled = {
            let github = github.lock().unwrap();
            github.requests.iter().any(|r| {
                r.starts_with("POST /upload/")
                    && github
                        .releases
                        .get(&id_after(r, "/upload/"))
                        .is_some_and(|t| t.starts_with("app-"))
            })
        };
        if stalled || start.elapsed() > std::time::Duration::from_secs(120) {
            break stalled;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!("{label}: the run ended before its upload stalled: {status}");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(
        stalled,
        "{label}: an app upload reached the loopback GitHub"
    );
    let pid = child.id().to_string();
    let killed = Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(killed.success(), "{label}: kill -TERM {pid}");
    let status = child.wait().unwrap();
    assert!(
        !status.success(),
        "{label}: the signal ended the run: {status}"
    );

    let targets = recorded_targets(&dir.join("dist"));
    let created: BTreeMap<u64, String> = github.lock().unwrap().releases.clone();
    let (id, tag) = created
        .iter()
        .find(|(_, t)| t.starts_with("app-"))
        .unwrap_or_else(|| panic!("{label}: app's draft was created: {created:?}"));
    let target = targets
        .get(tag)
        .unwrap_or_else(|| panic!("{label}: the record names {tag}: {targets:#?}"));
    assert_eq!(target["drafts_listed"], true, "{label} {tag}: {target}");
    let rows = release_rows(&dir.join("dist"));
    assert!(
        rows.get("app").is_some_and(|row| row["status"] == "failed"),
        "{label}: app's row is failed: {rows:#?}"
    );
    // The record app's draft was flushed into still holds the row of
    // core's release, published before app's upload began.
    assert!(
        rows.get("core")
            .is_some_and(|row| row["status"] == "succeeded"),
        "{label}: core's row from its earlier pass is kept: {rows:#?}"
    );

    for (id, tag) in &created {
        std::fs::write(gh.path().join("state/ids").join(tag), id.to_string()).unwrap();
    }
    let rollback = ["tag", "rollback", "--no-push", "--all-tags"];
    let (ok, text) = run(dir, gh.path(), &rollback, Some(TOKEN));
    assert!(
        ok,
        "{label}: the releasing token withdraws the draft:\n{text}"
    );
    let calls = std::fs::read_to_string(gh.path().join("state/calls")).unwrap();
    assert!(
        calls.contains(&format!("api -X DELETE /repos/acme/widget/releases/{id}")),
        "{label}: release {id} was deleted:\n{calls}"
    );
}

/// The per-crate mode is the one whose second crate's upload can stall after
/// the first crate's release: a single-crate and a lockstep run make one
/// release, held by the record-on-failure tests above.
#[test]
fn a_release_ended_by_a_signal_while_it_uploads_leaves_its_draft_in_the_record() {
    for shape in ["release", "publish-only"] {
        check_signal(shape, &MODES[2]);
    }
}
