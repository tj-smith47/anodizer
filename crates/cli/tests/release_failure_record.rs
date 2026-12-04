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

#[macro_use]
mod common;

use common::case_label;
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
    /// Every upload is attached.
    AcceptAll,
    /// An upload of an asset whose name starts `app_` answers 500; every
    /// other one is attached.
    RefuseAppAssets,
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
    /// The size and `sha256:` digest of each attached asset, by release id
    /// and name, as the asset listing serves them.
    bytes: BTreeMap<(u64, String), (usize, String)>,
    /// The bytes and asset id of each attached asset, by release id and name.
    contents: BTreeMap<(u64, String), (u64, Vec<u8>)>,
    next_asset: u64,
    requests: Vec<String>,
}

impl Github {
    /// The text of the asset `name` release `tag` holds.
    fn asset_text(&self, tag: &str, name: &str) -> Option<String> {
        let id = self.releases.iter().find(|(_, t)| *t == tag)?.0;
        self.contents
            .get(&(*id, name.to_string()))
            .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
    }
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

fn asset_json(id: u64, name: &str, size: usize, digest: &str) -> serde_json::Value {
    serde_json::json!({
        "url": format!("http://127.0.0.1/asset/{id}"),
        "browser_download_url": format!("http://127.0.0.1/download/{name}"),
        "id": id,
        "node_id": format!("RA_{id}"),
        "name": name,
        "label": null,
        "state": "uploaded",
        "content_type": "application/octet-stream",
        "size": size,
        "digest": digest,
        "download_count": 0,
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "uploader": null,
    })
}

/// The assets release `id` holds, as GitHub lists them.
fn attached_assets(github: &Github, id: u64) -> serde_json::Value {
    let names = github.attached.get(&id).cloned().unwrap_or_default();
    names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let (size, digest) = github
                .bytes
                .get(&(id, name.clone()))
                .cloned()
                .unwrap_or_default();
            let asset = github
                .contents
                .get(&(id, name.clone()))
                .map_or(901 + i as u64, |(asset, _)| *asset);
            asset_json(asset, name, size, &digest)
        })
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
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
            Uploads::AcceptAll => false,
            Uploads::RefuseAppAssets => path.contains("name=app_"),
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
        let held = github
            .attached
            .get(&id)
            .is_some_and(|names| names.contains(&name));
        let reply = if refused {
            (
                "500 Internal Server Error",
                r#"{"message":"upload refused"}"#.to_string(),
            )
        } else if held {
            (
                "422 Unprocessable Entity",
                r#"{"message":"Validation Failed","errors":[{"resource":"ReleaseAsset","code":"already_exists","field":"name"}]}"#.to_string(),
            )
        } else {
            github.attached.entry(id).or_default().push(name.clone());
            github.next_asset += 1;
            let asset = 900 + github.next_asset;
            let digest = format!("sha256:{}", sha256_hex(&body));
            github
                .bytes
                .insert((id, name.clone()), (body.len(), digest.clone()));
            github
                .contents
                .insert((id, name.clone()), (asset, body.clone()));
            (
                "201 Created",
                asset_json(asset, &name, body.len(), &digest).to_string(),
            )
        };
        drop(github);
        answer(&mut stream, reply.0, &reply.1);
        return;
    }
    if let Some(asset) = path
        .strip_prefix("/repos/acme/widget/releases/assets/")
        .and_then(|id| id.parse::<u64>().ok())
    {
        let found = github
            .contents
            .iter()
            .find(|(_, (a, _))| *a == asset)
            .map(|(key, (_, bytes))| (key.clone(), bytes.clone()));
        let reply = match (method.as_str(), found) {
            ("GET", Some((_, bytes))) => {
                drop(github);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(&bytes);
                return;
            }
            ("PATCH", Some(((id, name), bytes))) => {
                let renamed = serde_json::from_slice::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| v["name"].as_str().map(String::from))
                    .unwrap_or_default();
                let size_digest = github.bytes.remove(&(id, name.clone())).unwrap_or_default();
                github.contents.remove(&(id, name.clone()));
                github
                    .bytes
                    .insert((id, renamed.clone()), size_digest.clone());
                github
                    .contents
                    .insert((id, renamed.clone()), (asset, bytes.clone()));
                if let Some(names) = github.attached.get_mut(&id) {
                    for n in names.iter_mut() {
                        if *n == name {
                            n.clone_from(&renamed);
                        }
                    }
                }
                (
                    "200 OK",
                    asset_json(asset, &renamed, size_digest.0, &size_digest.1).to_string(),
                )
            }
            ("DELETE", Some(((id, name), _))) => {
                github.contents.remove(&(id, name.clone()));
                github.bytes.remove(&(id, name.clone()));
                if let Some(names) = github.attached.get_mut(&id) {
                    names.retain(|n| *n != name);
                }
                ("204 No Content", String::new())
            }
            _ => ("404 Not Found", r#"{"message":"Not Found"}"#.to_string()),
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
                Some((id, tag)) => {
                    let mut release: serde_json::Value = serde_json::from_str(&release_json_as(
                        addr,
                        *id,
                        tag,
                        !github.published.contains_key(id),
                    ))
                    .unwrap();
                    release["assets"] = attached_assets(&github, *id);
                    ("200 OK", release.to_string())
                }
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
            ("200 OK", attached_assets(&github, id).to_string())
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

/// A `gh` that reads its token from the variable real gh reads for `GH_HOST`
/// (`GH_TOKEN_FOR_HOST_SH`), answers a release by its tag from the ids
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
{token_for_host}
case "$*" in
  'auth token') printf '%s\n' "$gh_tok"; exit 0;;
esac
if [ "$2" = "-X" ] && [ "$3" = "DELETE" ]; then
  if [ "$gh_tok" != '{token}' ]; then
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
        token_for_host = anodizer_core::test_helpers::fake_tool::GH_TOKEN_FOR_HOST_SH,
    );
    anodizer_core::test_helpers::fake_tool::write_executable_script(&bin.join("gh"), &script);
}

struct Mode {
    name: &'static str,
    /// (crate, tag template, tag)
    crates: &'static [(&'static str, &'static str, &'static str)],
}

static MODES: [Mode; 3] = [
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

/// Each config mode under its case label.
fn modes() -> Vec<(String, &'static Mode)> {
    MODES.iter().map(|m| (case_label(&[&m.name]), m)).collect()
}

/// A run shape and the config mode it runs in.
type ShapeMode = (&'static str, &'static Mode);

/// Each run shape of `shapes` in each config mode of `modes`, labelled
/// `<shape>_<mode>`.
fn shapes_and_modes(shapes: &[&'static str], modes: &'static [Mode]) -> Vec<(String, ShapeMode)> {
    shapes
        .iter()
        .flat_map(|&shape| {
            modes
                .iter()
                .map(move |m| (case_label(&[&shape, &m.name]), (shape, m)))
        })
        .collect()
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
    // The run lists the release remote's tags; reading the checkout in place
    // of github.com keeps that listing on the machine and its tags listed.
    anodizer_core::test_helpers::git_test_ok(
        dir,
        &[
            "config",
            &format!("url.{}.insteadOf", dir.display()),
            "https://github.com/acme/widget.git",
        ],
    );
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

/// Run the determinism harness over `dir` for the host target and keep
/// its dist at `dest`, as the release workflow's determinism job does.
fn preserve_dist(dir: &Path, dest: &Path, envs: &[(&str, &Path)]) {
    let host = common::host_triple();
    let mut cmd =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .git_remotes_refused()
            .github_api_refused();
    cmd.current_dir(dir)
        .args([
            "check",
            "determinism",
            "--runs",
            "2",
            "--stages",
            "build,archive",
        ])
        .args(["--targets", host.as_str(), "--preserve-dist"])
        .arg(dest);
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "check determinism --preserve-dist: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run(dir: &Path, bin: &Path, args: &[&str], token: Option<&str>) -> (bool, String) {
    run_with(dir, bin, args, token, &[])
}

/// [`run`] with `envs` set on the binary.
fn run_with(
    dir: &Path,
    bin: &Path,
    args: &[&str],
    token: Option<&str>,
    envs: &[(&str, &Path)],
) -> (bool, String) {
    let home = TempDir::new().unwrap();
    let mut cmd = command(dir, bin, home.path(), args, token);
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

/// The binary run in `dir` with `bin` first on `PATH`, `home` as its home,
/// and `token`, when given, as the run token. No variable gh reads a token
/// from is set, so gh authenticates with the token anodizer hands it, as a
/// real gh under an empty config does.
fn command(
    dir: &Path,
    bin: &Path,
    home: &Path,
    args: &[&str],
    token: Option<&str>,
) -> anodizer_core::test_helpers::network_guard::Offline {
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .git_remotes_refused();
    cmd.args(args)
        .current_dir(dir)
        .env("PATH", path)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("NO_COLOR", "1")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("GH_ENTERPRISE_TOKEN")
        .env_remove("GITHUB_ENTERPRISE_TOKEN")
        .env_remove("ANODIZER_GITHUB_API_BASE")
        .env_remove("GITLAB_TOKEN")
        .env_remove("GITEA_TOKEN")
        .env_remove("ANODIZER_FORCE_TOKEN")
        .env_remove("COSIGN_KEY")
        .env_remove("GPG_PRIVATE_KEY")
        .env_remove("GITHUB_STEP_SUMMARY");
    match token {
        Some(t) => cmd.env("ANODIZER_GITHUB_TOKEN", t),
        None => cmd.env_remove("ANODIZER_GITHUB_TOKEN"),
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
        let out = command(dir, home.path(), home.path(), &split, Some(TOKEN))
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
        !text.contains("could not list tags on remote"),
        "{label}: the remote's tags are listed:\n{text}"
    );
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

fn a_release_whose_upload_fails_is_recorded_and_withdrawn_by_the_token_that_made_it(
    mode: &'static Mode,
) {
    check("release", mode);
}

case_tests!(a_release_whose_upload_fails_is_recorded_and_withdrawn_by_the_token_that_made_it:
    modes => a_release_whose_upload_fails_is_recorded_and_withdrawn_by_the_token_that_made_it
    { single, lockstep, per_crate });

fn a_publish_only_run_whose_upload_fails_is_recorded_and_withdrawn_by_the_token_that_made_it(
    mode: &'static Mode,
) {
    check("publish-only", mode);
}

case_tests!(a_publish_only_run_whose_upload_fails_is_recorded_and_withdrawn_by_the_token_that_made_it:
    modes => a_publish_only_run_whose_upload_fails_is_recorded_and_withdrawn_by_the_token_that_made_it
    { single, lockstep, per_crate });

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

fn each_crates_release_row_reads_its_own_release_in_every_config_mode(
    (shape, mode): (&'static str, &'static Mode),
) {
    check_partial(shape, mode);
}

fn release_row_cases() -> Vec<(String, (&'static str, &'static Mode))> {
    shapes_and_modes(&["release", "publish-only", "merge"], &MODES)
}

case_tests!(each_crates_release_row_reads_its_own_release_in_every_config_mode:
    release_row_cases => each_crates_release_row_reads_its_own_release_in_every_config_mode
    { release_single, release_lockstep, release_per_crate,
      publish_only_single, publish_only_lockstep, publish_only_per_crate,
      merge_single, merge_lockstep, merge_per_crate });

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
fn a_release_ended_by_a_signal_while_it_uploads_leaves_its_draft_in_the_record(
    (shape, mode): (&'static str, &'static Mode),
) {
    check_signal(shape, mode);
}

fn signal_cases() -> Vec<(String, (&'static str, &'static Mode))> {
    shapes_and_modes(&["release", "publish-only"], &MODES[2..])
}

case_tests!(a_release_ended_by_a_signal_while_it_uploads_leaves_its_draft_in_the_record:
    signal_cases => a_release_ended_by_a_signal_while_it_uploads_leaves_its_draft_in_the_record
    { release_per_crate, publish_only_per_crate });

/// What a second run over one live release does.
enum Second {
    /// The same release again: every asset is already attached with the
    /// same bytes, so nothing is uploaded.
    Again,
    /// Another crate's assets are added to the release.
    Adds,
}

/// Run `first`, then `second` (after `between`), against one loopback
/// GitHub that attaches every upload, and assert the second run succeeds,
/// uploads only what the release does not hold, and leaves one release
/// holding each asset once.
#[allow(clippy::too_many_arguments)]
fn check_rerun(
    label: &str,
    dir: &Path,
    github: &Mutex<Github>,
    first: &[&str],
    between: impl FnOnce(),
    second: &[&str],
    expect: Second,
    envs: &[(&str, &Path)],
) -> String {
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));
    let (ok, first_text) = run_with(dir, gh.path(), first, Some(TOKEN), envs);
    assert!(ok, "{label}: the first run releases:\n{first_text}");
    between();
    let before = github.lock().unwrap().requests.len();
    let (ok, text) = run_with(dir, gh.path(), second, Some(TOKEN), envs);
    assert!(ok, "{label}: the second run succeeds:\n{text}");
    assert!(
        !text.contains("with other bytes"),
        "{label}: no asset differs:\n{text}"
    );
    let github = github.lock().unwrap();
    let uploads: Vec<&String> = github.requests[before..]
        .iter()
        .filter(|r| r.starts_with("POST /upload/"))
        .collect();
    let creates = github
        .requests
        .iter()
        .filter(|r| *r == "POST /repos/acme/widget/releases")
        .count();
    assert_eq!(creates, 1, "{label}: one release: {:#?}", github.requests);
    let attached: Vec<&String> = github.attached.values().flatten().collect();
    let mut unique = attached.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        attached.len(),
        "{label}: each asset is attached once: {attached:?}\n{text}"
    );
    match expect {
        Second::Again => {
            assert!(
                uploads.is_empty(),
                "{label}: nothing is uploaded again: {uploads:?}\n{text}"
            );
            assert!(
                text.contains(
                    "skipped artifact uploads — release already live with assets attached"
                ),
                "{label}:\n{text}"
            );
        }
        Second::Adds => {
            assert!(
                !uploads.is_empty(),
                "{label}: the new assets are uploaded:\n{text}"
            );
            assert!(
                text.contains("the live release does not hold yet"),
                "{label}:\n{text}"
            );
            for name in ["core", "app"] {
                assert!(
                    attached.iter().any(|a| a.starts_with(&format!("{name}_"))),
                    "{label}: the release holds {name}'s assets: {attached:?}\n{text}"
                );
            }
        }
    }
    format!("{first_text}{text}")
}

const RELEASE_SKIP: &str = "--skip=sign,sbom,announce,verify-release,preflight,publish";

/// One run pair of the second-run test.
#[derive(Clone, Copy)]
enum SecondRun {
    /// The same run again over its own release, as a release or a
    /// `--publish-only` pass.
    Again(&'static str, &'static Mode),
    /// `--crate app` after `--crate core`, compared with one full run.
    OneAtATime(&'static Mode),
    /// `--workspace ws2` after `--workspace ws` on one tag.
    Workspaces,
    /// An asset the release holds with other bytes than this build.
    OtherBytes,
}

fn second_run_cases() -> Vec<(String, (String, SecondRun))> {
    let mut cases: Vec<(String, SecondRun)> =
        shapes_and_modes(&["release", "publish-only"], &MODES[..2])
            .into_iter()
            .map(|(label, (shape, mode))| (format!("again_{label}"), SecondRun::Again(shape, mode)))
            .collect();
    cases.extend(MODES[1..].iter().map(|m| {
        (
            format!("one_at_a_time_{}", case_label(&[&m.name])),
            SecondRun::OneAtATime(m),
        )
    }));
    cases.push(("workspaces".to_string(), SecondRun::Workspaces));
    cases.push(("other_bytes".to_string(), SecondRun::OtherBytes));
    cases
        .into_iter()
        .map(|(label, case)| (label.clone(), (label, case)))
        .collect()
}

/// The case of [`second_run_cases`] whose run prints `line`, a line the
/// re-upload section of the GitHub page quotes; `None` for the lines other
/// tests hold (the shared-release conflicts and the reappeared-asset upload
/// error).
fn second_run_case_printing(line: &str) -> Option<&'static str> {
    if line.starts_with("release: ")
        || (line.starts_with("Error ") && !line.contains(" already holds "))
    {
        None
    } else if line.starts_with("crate 'app' shares the release")
        || line.starts_with("skipped artifact uploads")
    {
        Some("again_release_lockstep")
    } else if line.starts_with("uploading ") || line.starts_with("merged ") {
        Some("one_at_a_time_lockstep")
    } else if line.starts_with("Error ") {
        Some("other_bytes")
    } else {
        panic!("no case of the second-run table is named as printing the quoted line {line}")
    }
}

fn a_second_run_over_a_live_release_uploads_only_what_it_does_not_hold_in_every_shape(
    (name, case): (String, SecondRun),
) {
    let mut outputs = String::new();
    match case {
        SecondRun::Again(shape, mode) => {
            let label = format!("{shape} {} again", mode.name);
            let tmp = TempDir::new().unwrap();
            let dir = tmp.path();
            let (api, github) = spawn_github(Uploads::AcceptAll);
            repository(dir, mode, api);
            let first = release_args(shape, mode, dir);
            let mut second = first.clone();
            if shape == "release" {
                second.push("--clean");
            }
            outputs += &check_rerun(
                &label,
                dir,
                &github,
                &first,
                || {
                    if shape == "publish-only" {
                        std::fs::remove_dir_all(dir.join("dist")).unwrap();
                        preserved_dist(dir, mode);
                    }
                },
                &second,
                Second::Again,
                &[],
            );
            assert_checksums_list_the_release(&label, &github.lock().unwrap());
        }

        // Crates released one at a time under the default names: the second
        // run merges its checksums lines into the file the release holds, so
        // each release ends with the file a run of every crate writes.
        SecondRun::OneAtATime(mode) => {
            let full = {
                let tmp = TempDir::new().unwrap();
                let (api, github) = spawn_github(Uploads::AcceptAll);
                repository(tmp.path(), mode, api);
                let gh = TempDir::new().unwrap();
                install_gh(gh.path(), &gh.path().join("state"));
                let mut args = vec!["release"];
                args.extend(mode.scope());
                args.extend(["--single-target", RELEASE_SKIP]);
                let (ok, text) = run(tmp.path(), gh.path(), &args, Some(TOKEN));
                assert!(ok, "{} full run:\n{text}", mode.name);
                let github = github.lock().unwrap();
                assert_checksums_list_the_release(mode.name, &github)
            };
            let label = format!("{} --crate app after --crate core", mode.name);
            let tmp = TempDir::new().unwrap();
            let dir = tmp.path();
            let (api, github) = spawn_github(Uploads::AcceptAll);
            repository(dir, mode, api);
            let first = [
                "release",
                "--crate",
                "core",
                "--single-target",
                RELEASE_SKIP,
            ];
            let second = [
                "release",
                "--crate",
                "app",
                "--single-target",
                "--clean",
                RELEASE_SKIP,
            ];
            if mode.name == "lockstep" {
                outputs += &check_rerun(
                    &label,
                    dir,
                    &github,
                    &first,
                    || {},
                    &second,
                    Second::Adds,
                    &[],
                );
            } else {
                let gh = TempDir::new().unwrap();
                install_gh(gh.path(), &gh.path().join("state"));
                for args in [&first[..], &second[..]] {
                    let (ok, text) = run(dir, gh.path(), args, Some(TOKEN));
                    assert!(ok, "{label}: {args:?}\n{text}");
                }
            }
            let github = github.lock().unwrap();
            let one_at_a_time = assert_checksums_list_the_release(&label, &github);
            assert_eq!(
                one_at_a_time, full,
                "{label}: the release holds the checksums a full run writes"
            );
        }

        // Two workspaces whose crates both tag `v{{ Version }}` at 1.0.0 share
        // the one release of that tag, each crate's archive named after it.
        SecondRun::Workspaces => {
            let tmp = TempDir::new().unwrap();
            let dir = tmp.path();
            let (api, github) = spawn_github(Uploads::AcceptAll);
            two_workspaces_on_one_tag(dir, api);
            outputs += &check_rerun(
                "workspace ws2 after workspace ws",
                dir,
                &github,
                &[
                    "release",
                    "--workspace",
                    "ws",
                    "--single-target",
                    RELEASE_SKIP,
                ],
                || {},
                &[
                    "release",
                    "--workspace",
                    "ws2",
                    "--single-target",
                    "--clean",
                    RELEASE_SKIP,
                ],
                Second::Adds,
                &[],
            );
            let listed = assert_checksums_list_the_release("ws2 after ws", &github.lock().unwrap());
            let names: Vec<&String> = listed.values().flatten().collect();
            for name in ["core_1.0.0_", "app_1.0.0_"] {
                assert!(
                    names.iter().any(|n| n.starts_with(name)),
                    "the merged checksums list {name}: {names:?}"
                );
            }
        }

        // An asset the release holds with other bytes than this build stops the
        // run naming it, before any upload.
        SecondRun::OtherBytes => {
            let tmp = TempDir::new().unwrap();
            let dir = tmp.path();
            let (api, github) = spawn_github(Uploads::AcceptAll);
            repository(dir, &MODES[0], api);
            let gh = TempDir::new().unwrap();
            install_gh(gh.path(), &gh.path().join("state"));
            let release = ["release", "--single-target", RELEASE_SKIP];
            let (ok, text) = run(dir, gh.path(), &release, Some(TOKEN));
            assert!(ok, "the release is made:\n{text}");
            let archive = {
                let mut github = github.lock().unwrap();
                let key = github
                    .bytes
                    .keys()
                    .find(|(_, n)| n.ends_with(".tar.gz"))
                    .cloned()
                    .expect("an archive");
                let entry = github.bytes.get_mut(&key).unwrap();
                entry.1 = format!("sha256:{}", "0".repeat(64));
                // A second asset the release lacks: the check of every asset comes
                // before any upload, so it is not uploaded ahead of the stop.
                let id = key.0;
                let missing = github.attached[&id]
                    .iter()
                    .find(|n| **n != key.1)
                    .cloned()
                    .expect("a second asset");
                github
                    .attached
                    .get_mut(&id)
                    .unwrap()
                    .retain(|n| *n != missing);
                github.bytes.remove(&(id, missing));
                key.1
            };
            let before = github.lock().unwrap().requests.len();
            let again = ["release", "--single-target", "--clean", RELEASE_SKIP];
            let (ok, text) = run(dir, gh.path(), &again, Some(TOKEN));
            assert!(!ok, "an asset with other bytes stops the run:\n{text}");
            assert!(
                !github.lock().unwrap().requests[before..]
                    .iter()
                    .any(|r| r.starts_with("POST /upload/") || r.starts_with("DELETE ")),
                "nothing is uploaded or deleted"
            );
            outputs += &text.replace(&archive, "demo_1.0.0_linux_amd64.tar.gz");
            // The section's `release: upload artifact …` line is the upload error
            // after a reappeared asset, held by
            // `an_asset_that_keeps_reappearing_fails_naming_the_reappearance`
            // (`stage-release/src/github/upload.rs`).
            let quoted: Vec<String> = reupload_section_lines()
                .into_iter()
                .filter(|l| !l.starts_with("Error ") && !l.starts_with("release: "))
                .collect();
            assert_eq!(quoted.len(), 4, "{quoted:#?}");
            let refused: Vec<String> = reupload_section_lines()
                .into_iter()
                .filter(|l| l.starts_with("Error ") && l.contains(" already holds "))
                .collect();
            assert_eq!(refused.len(), 1, "{refused:#?}");
            let labels: Vec<String> = second_run_cases().into_iter().map(|(l, _)| l).collect();
            for line in quoted.iter().chain(&refused) {
                let case = second_run_case_printing(line).expect("a case prints each counted line");
                assert!(
                    labels.iter().any(|l| l == case),
                    "{case} is a case of the table"
                );
            }
        }
    }
    // Each line the page quotes is printed by the case that runs it.
    for line in reupload_section_lines() {
        if second_run_case_printing(&line) == Some(name.as_str()) {
            assert!(
                printed(&outputs, &line),
                "{name}: the page quotes {line}\n{outputs}"
            );
        }
    }
}

case_tests!(a_second_run_over_a_live_release_uploads_only_what_it_does_not_hold_in_every_shape:
    second_run_cases => a_second_run_over_a_live_release_uploads_only_what_it_does_not_hold_in_every_shape
    { again_release_single, again_release_lockstep, again_publish_only_single, again_publish_only_lockstep,
      one_at_a_time_lockstep, one_at_a_time_per_crate, workspaces, other_bytes });

/// A repository of two workspaces, `ws` holding `core` and `ws2` holding
/// `app`, whose crates both tag `v{{ Version }}` at 1.0.0, so they share
/// the one release of `v1.0.0`.
fn two_workspaces_on_one_tag(dir: &Path, api: SocketAddr) {
    repository(dir, &MODES[2], api);
    let yaml = std::fs::read_to_string(dir.join(".anodizer.yaml"))
        .unwrap()
        .replace("core-v{{ Version }}", "v{{ Version }}")
        .replace("app-v{{ Version }}", "v{{ Version }}")
        .replace(
            "      - name: app",
            "  - name: ws2\n    crates:\n      - name: app",
        );
    std::fs::write(dir.join(".anodizer.yaml"), &yaml).unwrap();
    for args in [
        &["add", "-A"][..],
        &["commit", "-qm", "chore: two workspaces"],
        &["tag", "-d", "core-v1.0.0"],
        &["tag", "-d", "app-v1.0.0"],
        &["tag", "-a", "v1.0.0", "-m", "v1.0.0"],
    ] {
        anodizer_core::test_helpers::git_test_ok(dir, args);
    }
}

/// A second crate's run whose archive upload fails after its checksums file
/// was merged leaves the release's checksums file as it was: the merged file
/// replaces the live one only after every other asset is uploaded. The run
/// fails, no temporary upload is left on the release, and the same run again
/// converges on the checksums one run over both crates writes. A lockstep
/// pair under `--crate`, and two workspaces sharing one tag.
fn a_failed_upload_after_the_checksums_merge_leaves_the_live_checksums_unchanged(
    shape: &'static str,
) {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let (api, github) = spawn_github(Uploads::AcceptAll);
    let (first, second): (Vec<&str>, Vec<&str>) = if shape == "lockstep" {
        repository(dir, &MODES[1], api);
        (
            vec![
                "release",
                "--crate",
                "core",
                "--single-target",
                RELEASE_SKIP,
            ],
            vec![
                "release",
                "--crate",
                "app",
                "--single-target",
                "--clean",
                RELEASE_SKIP,
            ],
        )
    } else {
        two_workspaces_on_one_tag(dir, api);
        (
            vec![
                "release",
                "--workspace",
                "ws",
                "--single-target",
                RELEASE_SKIP,
            ],
            vec![
                "release",
                "--workspace",
                "ws2",
                "--single-target",
                "--clean",
                RELEASE_SKIP,
            ],
        )
    };
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));
    let (ok, text) = run(dir, gh.path(), &first, Some(TOKEN));
    assert!(ok, "{shape}: the first run releases:\n{text}");
    let live = |github: &Github| -> (String, String) {
        let name = github
            .attached
            .values()
            .flatten()
            .find(|n| n.ends_with("checksums.txt"))
            .cloned()
            .expect("a checksums file on the release");
        let text = github.asset_text("v1.0.0", &name).unwrap();
        (name, text)
    };
    let before = live(&github.lock().unwrap());
    github.lock().unwrap().uploads = Uploads::RefuseAppAssets;
    let (ok, text) = run(dir, gh.path(), &second, Some(TOKEN));
    assert!(
        !ok,
        "{shape}: the refused archive upload fails the run:\n{text}"
    );
    {
        let github = github.lock().unwrap();
        assert_eq!(
            live(&github),
            before,
            "{shape}: the live checksums file is the one the first run left\n{text}"
        );
        let attached: Vec<&String> = github.attached.values().flatten().collect();
        assert!(
            !attached.iter().any(|n| n.contains("anodizer-replace")),
            "{shape}: no temporary upload is left: {attached:?}"
        );
    }
    github.lock().unwrap().uploads = Uploads::AcceptAll;
    let (ok, text) = run(dir, gh.path(), &second, Some(TOKEN));
    assert!(ok, "{shape}: the same run again succeeds:\n{text}");
    let github = github.lock().unwrap();
    let listed = assert_checksums_list_the_release(shape, &github);
    let names: Vec<&String> = listed.values().flatten().collect();
    for name in ["core_1.0.0_", "app_1.0.0_"] {
        assert!(
            names.iter().any(|n| n.starts_with(name)),
            "{shape}: the merged checksums list {name}: {names:?}"
        );
    }
    let attached: Vec<&String> = github.attached.values().flatten().collect();
    assert!(
        !attached.iter().any(|n| n.contains("anodizer-replace")),
        "{shape}: no temporary upload is left: {attached:?}"
    );
}

/// A lockstep pair under `--crate`, and two workspaces sharing one tag.
fn checksums_merge_cases() -> Vec<(String, &'static str)> {
    ["lockstep", "workspaces"]
        .map(|s| (s.to_string(), s))
        .to_vec()
}

case_tests!(a_failed_upload_after_the_checksums_merge_leaves_the_live_checksums_unchanged:
    checksums_merge_cases => a_failed_upload_after_the_checksums_merge_leaves_the_live_checksums_unchanged
    { lockstep, workspaces });

/// The `curl | sh` installer names the archive the release holds: crate
/// `app` builds a binary `demo`, and in a lockstep pair its archive is named
/// after the crate, which the installer must name too. Every config mode.
fn the_installer_names_an_archive_the_release_holds_in_every_config_mode(mode: &'static Mode) {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let (api, github) = spawn_github(Uploads::AcceptAll);
    repository(dir, mode, api);
    let manifest = dir.join("crates/app/Cargo.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        &manifest,
        format!("{text}[[bin]]\nname = \"demo\"\npath = \"src/main.rs\"\n"),
    )
    .unwrap();
    amend_config(dir, mode, |yaml| {
        let mut out = String::new();
        for line in yaml.lines() {
            out.push_str(line);
            out.push('\n');
            if let Some(name) = line.trim_start().strip_prefix("path: crates/") {
                let indent = &line[..line.len() - line.trim_start().len()];
                if name == "app" {
                    out.push_str(&format!("{indent}builds:\n{indent}  - binary: demo\n"));
                }
                out.push_str(&format!(
                    "{indent}archives:\n{indent}  - formats: [tar.gz]\n"
                ));
            }
        }
        format!("{out}install_scripts: {{}}\n")
    });
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));
    let mut args = vec!["release"];
    args.extend(mode.scope());
    args.extend(["--single-target", RELEASE_SKIP]);
    let (ok, text) = run(dir, gh.path(), &args, Some(TOKEN));
    assert!(ok, "{}:\n{text}", mode.name);
    let attached: Vec<String> = github
        .lock()
        .unwrap()
        .attached
        .values()
        .flatten()
        .cloned()
        .collect();
    let mut scripts = Vec::new();
    let mut stack = vec![dir.join("dist")];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "sh") {
                scripts.push(path);
            }
        }
    }
    assert!(
        !scripts.is_empty(),
        "{}: an installer is written",
        mode.name
    );
    let mut named = 0;
    for script in &scripts {
        for line in std::fs::read_to_string(script).unwrap().lines() {
            let Some(asset) = line.trim().strip_prefix("ARCHIVE=\"") else {
                continue;
            };
            let asset = asset.trim_end_matches('"').replace("${version}", "1.0.0");
            if asset.is_empty() {
                continue;
            }
            named += 1;
            assert!(
                attached.contains(&asset),
                "{}: {} names {asset}, which the release does not hold: {attached:?}",
                mode.name,
                script.display()
            );
        }
    }
    assert!(named > 0, "{}: the installer names an archive", mode.name);
    if mode.name == "lockstep" {
        assert!(
            attached.iter().any(|a| a.starts_with("app_1.0.0_")),
            "lockstep names app's archive after the crate: {attached:?}"
        );
    }
}

case_tests!(the_installer_names_an_archive_the_release_holds_in_every_config_mode:
    modes => the_installer_names_an_archive_the_release_holds_in_every_config_mode
    { single, lockstep, per_crate });

/// A gpg home holding one secret key with no passphrase, its agent ended
/// when it drops. `value` is the home as the gpg on `PATH` reads it.
struct GpgHome {
    _dir: TempDir,
    value: String,
}

impl GpgHome {
    fn new() -> Self {
        Self::with_key("default", "default")
    }

    /// A home holding one key of `algorithm` with the capabilities `usage`.
    fn with_key(algorithm: &'static str, usage: &'static str) -> Self {
        let home = TempDir::new().unwrap();
        let value = anodizer_core::harness_signing::path_for_subprocess_env(home.path());
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("gpg");
                cmd.env("GNUPGHOME", &value).args([
                    "--batch",
                    "--passphrase",
                    "",
                    "--quick-gen-key",
                    "release-test@example.invalid",
                    algorithm,
                    usage,
                    "never",
                ]);
                cmd
            },
            "gpg",
        );
        assert!(
            out.status.success(),
            "gpg makes a key: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Self { _dir: home, value }
    }
}

impl Drop for GpgHome {
    fn drop(&mut self) {
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("gpgconf");
                cmd.env("GNUPGHOME", &self.value)
                    .args(["--kill", "gpg-agent"]);
                cmd
            },
            "gpgconf",
        );
    }
}

/// A release that signs its checksums file, run again over the live
/// release, uploads nothing: the checksums file is the one the release
/// holds, so its signature there stands, though gpg stamps a new time into
/// every signature. A `--merge` run twice over one dist signs again over
/// the signature the first left. Single crate and lockstep pair.
fn a_release_that_signs_its_checksums_converges_on_a_rerun_and_a_second_merge(
    (run_pair, mode): (&'static str, &'static Mode),
) {
    const SIGN_SKIP: &str = "--skip=sbom,announce,verify-release,preflight,publish";
    let gpg = GpgHome::new();
    let envs = [("GNUPGHOME", Path::new(&gpg.value))];
    let signs = |yaml: String| format!("{yaml}signs:\n  - artifacts: checksum\n");
    if run_pair == "rerun" {
        let label = format!("signed {} again", mode.name);
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let (api, github) = spawn_github(Uploads::AcceptAll);
        repository(dir, mode, api);
        amend_config(dir, mode, signs);
        check_rerun(
            &label,
            dir,
            &github,
            &["release", "--single-target", SIGN_SKIP],
            || {},
            &["release", "--single-target", "--clean", SIGN_SKIP],
            Second::Again,
            &envs,
        );
        let github = github.lock().unwrap();
        assert!(
            github
                .attached
                .values()
                .flatten()
                .any(|n| n.ends_with("checksums.txt.sig")),
            "{label}: the signature is on the release: {:?}",
            github.attached
        );
        assert_checksums_list_the_release(&label, &github);
    } else {
        let label = format!("signed {} split and merged twice", mode.name);
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let (api, github) = spawn_github(Uploads::AcceptAll);
        repository(dir, mode, api);
        amend_config(dir, mode, signs);
        let gh = TempDir::new().unwrap();
        install_gh(gh.path(), &gh.path().join("state"));
        for args in [
            &["release", "--split", "--single-target", SIGN_SKIP][..],
            &["release", "--merge", SIGN_SKIP],
            &["release", "--merge", SIGN_SKIP],
        ] {
            let (ok, text) = run_with(dir, gh.path(), args, Some(TOKEN), &envs);
            assert!(ok, "{label}: {args:?}\n{text}");
        }
        assert_checksums_list_the_release(&label, &github.lock().unwrap());
    }
}

/// A `--clean` re-run and a split merged twice, each in a single crate and a
/// lockstep pair.
fn signed_checksums_cases() -> Vec<(String, (&'static str, &'static Mode))> {
    shapes_and_modes(&["rerun", "merge"], &MODES[..2])
}

case_tests!(a_release_that_signs_its_checksums_converges_on_a_rerun_and_a_second_merge:
    signed_checksums_cases => a_release_that_signs_its_checksums_converges_on_a_rerun_and_a_second_merge
    { rerun_single, rerun_lockstep, merge_single, merge_lockstep });

/// A `cosign` that writes a new signature and certificate on every run, as a
/// keyless signer does, to the files its `--output-signature=` and
/// `--output-certificate=` options name.
fn install_cosign(bin: &Path) -> PathBuf {
    std::fs::create_dir_all(bin).unwrap();
    let path = bin.join("cosign");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &path,
        r#"#!/bin/sh
stamp="$(date +%s%N)-$$"
for arg in "$@"; do
  case "$arg" in
    --output-signature=*) printf 'sig %s\n' "$stamp" > "${arg#--output-signature=}" ;;
    --output-certificate=*) printf 'cert %s\n' "$stamp" > "${arg#--output-certificate=}" ;;
  esac
done
"#,
    );
    path
}

/// The requests a run made that write an asset: an upload, a delete or a
/// rename.
fn asset_writes(requests: &[String]) -> Vec<&String> {
    requests
        .iter()
        .filter(|r| {
            r.starts_with("POST /upload/")
                || r.starts_with("DELETE ")
                || r.starts_with("PATCH /repos/acme/widget/releases/assets/")
        })
        .collect()
}

/// A release whose `binary_signs:` sign the bare binary, which is not
/// uploaded, run again over the live release uploads nothing, deletes
/// nothing and renames nothing: each signature and certificate is decided by
/// the archive that ships its binary, and the archive is the one the release
/// holds. The same holds for a `--publish-only` run whose dist moved with
/// its checkout, as a CI job that downloads the preserved dist leaves it.
/// gpg and a cosign that writes a certificate, in a single crate, a lockstep
/// pair and per-crate tags.
fn a_release_that_signs_its_binaries_converges_on_a_rerun_and_a_moved_publish_only_in_every_config_mode(
    (signer, (shape, mode)): (&'static str, ShapeMode),
) {
    const SIGN_SKIP: &str = "--skip=sbom,announce,verify-release,preflight,publish";
    let gpg = GpgHome::new();
    let tools = TempDir::new().unwrap();
    let cosign = install_cosign(tools.path());
    let envs = [("GNUPGHOME", Path::new(&gpg.value))];
    let block = if signer == "gpg" {
        "binary_signs:\n  - cmd: gpg\n    args: [\"--batch\", \"--yes\", \"--detach-sig\", \"--output\", \"${signature}\", \"${artifact}\"]\n".to_string()
    } else {
        format!(
            "binary_signs:\n  - cmd: {}\n    args: [\"sign-blob\", \"--yes\", \"--output-signature=${{signature}}\", \"--output-certificate=${{certificate}}\", \"${{artifact}}\"]\n    certificate: \"{{{{ .Artifact }}}}.pem\"\n    verify:\n      enabled: false\n",
            cosign.display()
        )
    };
    let label = format!("{signer} {shape} {}", mode.name);
    let outer = TempDir::new().unwrap();
    let first = outer.path().join("a");
    std::fs::create_dir_all(&first).unwrap();
    let (api, github) = spawn_github(Uploads::AcceptAll);
    repository(&first, mode, api);
    amend_config(&first, mode, |yaml| format!("{yaml}{block}"));
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));
    let scoped = |rest: &[&'static str]| {
        let mut args = vec!["release"];
        args.extend(mode.scope());
        args.extend(rest);
        args
    };
    let publish = scoped(&[
        "--publish-only",
        "--skip=preflight,sbom,announce,verify-release,publish",
    ]);
    let (ok, text) = run_with(
        &first,
        gh.path(),
        &scoped(&["--single-target", SIGN_SKIP]),
        Some(TOKEN),
        &envs,
    );
    assert!(ok, "{label}: the first run succeeds:\n{text}");
    let (dir, again) = if shape == "release" {
        (
            first.clone(),
            scoped(&["--single-target", "--clean", SIGN_SKIP]),
        )
    } else {
        // The determinism harness preserves the dist a CI
        // publish job downloads into a checkout elsewhere: its
        // binaries under `_preserved-bin`, recorded under
        // another path than the run that signed them.
        let preserved = outer.path().join("preserved");
        preserve_dist(&first, &preserved, &envs);
        std::fs::remove_dir_all(first.join("dist")).unwrap();
        let moved = outer.path().join("b");
        std::fs::rename(&first, &moved).unwrap();
        std::fs::rename(&preserved, moved.join("dist")).unwrap();
        (moved, publish)
    };
    let before = github.lock().unwrap().requests.len();
    let (ok, text) = run_with(&dir, gh.path(), &again, Some(TOKEN), &envs);
    assert!(ok, "{label}: the second run succeeds:\n{text}");
    let github = github.lock().unwrap();
    let writes = asset_writes(&github.requests[before..]);
    assert!(
        writes.is_empty(),
        "{label}: the second run writes no asset: {writes:#?}\n{text}"
    );
    // The second run signs again, so its signatures differ from the
    // live ones; only the subject read through the registry keeps
    // them off the upload list.
    assert!(
        text.contains("signing "),
        "{label}: the second run re-signs its binaries:\n{text}"
    );
    assert!(
        text.contains("skipped artifact uploads — release already live with assets attached"),
        "{label}:\n{text}"
    );
    let attached: Vec<&String> = github.attached.values().flatten().collect();
    for (name, ..) in mode.crates {
        let prefix = if mode.crates.len() == 1 {
            "demo_".to_string()
        } else {
            format!("{name}_")
        };
        assert!(
            attached
                .iter()
                .any(|a| a.starts_with(&prefix) && a.ends_with(".sig")),
            "{label}: {name}'s binary signature is on the release: {attached:?}"
        );
        if signer == "cosign" {
            assert!(
                attached
                    .iter()
                    .any(|a| a.starts_with(&prefix) && a.ends_with(".pem")),
                "{label}: {name}'s certificate is on the release: {attached:?}"
            );
        }
    }
}

/// gpg and a cosign that writes a certificate, each as a `--clean` re-run
/// and a moved `--publish-only` run, in every config mode.
fn signed_binaries_cases() -> Vec<(String, (&'static str, ShapeMode))> {
    ["gpg", "cosign"]
        .iter()
        .flat_map(|&signer| {
            shapes_and_modes(&["release", "publish-only"], &MODES)
                .into_iter()
                .map(move |(label, case)| (format!("{signer}_{label}"), (signer, case)))
        })
        .collect()
}

case_tests!(a_release_that_signs_its_binaries_converges_on_a_rerun_and_a_moved_publish_only_in_every_config_mode:
    signed_binaries_cases => a_release_that_signs_its_binaries_converges_on_a_rerun_and_a_moved_publish_only_in_every_config_mode
    { gpg_release_single, gpg_release_lockstep, gpg_release_per_crate,
      gpg_publish_only_single, gpg_publish_only_lockstep, gpg_publish_only_per_crate,
      cosign_release_single, cosign_release_lockstep, cosign_release_per_crate,
      cosign_publish_only_single, cosign_publish_only_lockstep, cosign_publish_only_per_crate });

/// Read every combined checksums file the releases hold and assert each
/// line's hash is the sha256 of the asset of that name on the same release,
/// and that every asset but a checksums file, a signature or a certificate
/// is listed. Returns the names each release's checksums files list, by tag.
fn assert_checksums_list_the_release(
    label: &str,
    github: &Github,
) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for (id, tag) in &github.releases {
        let attached = github.attached.get(id).cloned().unwrap_or_default();
        let mut listed = Vec::new();
        for file in attached.iter().filter(|n| n.ends_with("checksums.txt")) {
            let text = github.asset_text(tag, file).unwrap();
            for line in text.lines() {
                let (hash, name) = line.split_once("  ").expect("a checksum line");
                let digest = github
                    .bytes
                    .get(&(*id, name.to_string()))
                    .map(|(_, d)| d.clone())
                    .unwrap_or_default();
                assert_eq!(
                    digest,
                    format!("sha256:{hash}"),
                    "{label}: {file} on {tag} lists {name} with the bytes the release holds"
                );
                listed.push(name.to_string());
            }
        }
        for name in &attached {
            if name.ends_with("checksums.txt") || name.ends_with(".sig") || name.ends_with(".pem") {
                continue;
            }
            assert!(
                listed.contains(name),
                "{label}: the checksums of {tag} list {name}: {listed:?}"
            );
        }
        listed.sort();
        out.insert(tag.clone(), listed);
    }
    out
}

/// The lines quoted in the ```text blocks of the GitHub page's "Re-uploads
/// onto an existing release" section.
fn reupload_section_lines() -> Vec<String> {
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("publish/github.md");
    let start = page
        .find("## Re-uploads onto an existing release")
        .expect("the section");
    let rest = &page[start + 3..];
    let section = &rest[..rest.find("\n## ").unwrap_or(rest.len())];
    anodizer_core::test_helpers::docs_pages::fenced_blocks(section)
        .into_iter()
        .filter(|b| b.language() == "text")
        .flat_map(|b| b.body.lines().map(str::to_string).collect::<Vec<_>>())
        .filter(|l| !l.trim().is_empty())
        .collect()
}

/// Whether `text` printed `line`, with or without its bullet.
fn printed(text: &str, line: &str) -> bool {
    text.lines()
        .any(|l| l.trim_start().trim_start_matches("• ").trim_end() == line)
}

/// Rewrite `dir`'s config with `edit`, and commit and re-tag it.
fn amend_config(dir: &Path, mode: &Mode, edit: impl FnOnce(String) -> String) {
    let yaml = std::fs::read_to_string(dir.join(".anodizer.yaml")).unwrap();
    std::fs::write(dir.join(".anodizer.yaml"), edit(yaml)).unwrap();
    anodizer_core::test_helpers::git_test_ok(dir, &["add", "-A"]);
    anodizer_core::test_helpers::git_test_ok(dir, &["commit", "-qm", "chore: amend"]);
    for tag in mode.tags() {
        anodizer_core::test_helpers::git_test_ok(dir, &["tag", "-d", tag]);
        anodizer_core::test_helpers::git_test_ok(dir, &["tag", "-a", tag, "-m", tag]);
    }
}

/// Crates that share one release and disagree on it are refused before the
/// release is created: a release-level field set differently, and an asset
/// name both crates produce from different files. Run for a lockstep pair
/// and for the same pair as one `workspaces:` group; the page quotes the
/// refusals.
fn crates_sharing_a_release_that_disagree_are_refused_before_it_is_created(
    (mode, case): (&'static Mode, &'static str),
) {
    let mut outputs = String::new();
    let indent = if mode.workspace() { "    " } else { "" };
    let label = format!("{} {case}", mode.name);
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let (api, github) = spawn_github(Uploads::AcceptAll);
    repository(dir, mode, api);
    amend_config(dir, mode, |yaml| {
        if case == "draft" {
            return format!("{yaml}{indent}      draft: true\n");
        }
        let mut out = String::new();
        for (i, part) in yaml.split_inclusive("        name: widget\n").enumerate() {
            out.push_str(part);
            let name = ["core", "app"].get(i);
            if let Some(name) = name {
                std::fs::write(dir.join(format!("notes-{name}.md")), format!("{name}\n")).unwrap();
                out.push_str(&format!(
                            "{indent}      templated_extra_files:\n{indent}        - src: notes-{name}.md\n{indent}          dst: NOTES.md\n"
                        ));
            }
        }
        out
    });
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));
    let mut args = vec!["release"];
    args.extend(mode.scope());
    args.extend(["--single-target", RELEASE_SKIP]);
    let (ok, text) = run(dir, gh.path(), &args, Some(TOKEN));
    assert!(!ok, "{label}: the run is refused:\n{text}");
    let want = if case == "draft" {
        "share the release v1.0.0, but their release blocks set release.draft differently"
    } else {
        "both put an asset named 'NOTES.md' on the release v1.0.0 rendered to different text"
    };
    assert_eq!(
        text.matches(want).count(),
        1,
        "{label}: the refusal is printed once: {want}\n{text}"
    );
    let requests = github.lock().unwrap().requests.clone();
    assert!(
        !requests
            .iter()
            .any(|r| r == "POST /repos/acme/widget/releases"),
        "{label}: no release is created: {requests:#?}"
    );
    outputs.push_str(&text);
    let quoted: Vec<String> = reupload_section_lines()
        .into_iter()
        .filter(|l| l.starts_with("Error ") && !l.contains(" already holds "))
        .collect();
    assert_eq!(quoted.len(), 2, "{quoted:#?}");
    // The page quotes the lockstep pair's refusal of each kind.
    if mode.name == "lockstep" {
        let line = quoted
            .iter()
            .find(|l| l.contains(want))
            .unwrap_or_else(|| panic!("the page quotes the refusal holding {want}: {quoted:#?}"));
        assert!(printed(&outputs, line), "the page quotes {line}\n{outputs}");
    }
}

/// The same pair as one `workspaces:` group, sharing the tag `v1.0.0`.
static SHARED_WORKSPACE: Mode = Mode {
    name: "per-crate",
    crates: &[
        ("core", "v{{ Version }}", "v1.0.0"),
        ("app", "v{{ Version }}", "v1.0.0"),
    ],
};

/// A release-level field and an asset name, in a lockstep pair and in the
/// pair as one `workspaces:` group.
fn disagreeing_release_cases() -> Vec<(String, (&'static Mode, &'static str))> {
    [("lockstep", &MODES[1]), ("workspaces", &SHARED_WORKSPACE)]
        .iter()
        .flat_map(|&(name, mode)| {
            ["draft", "asset"].map(|case| (format!("{name}_{case}"), (mode, case)))
        })
        .collect()
}

case_tests!(crates_sharing_a_release_that_disagree_are_refused_before_it_is_created:
    disagreeing_release_cases => crates_sharing_a_release_that_disagree_are_refused_before_it_is_created
    { lockstep_draft, lockstep_asset, workspaces_draft, workspaces_asset });

/// A config layout of the package-signing tests: a config mode and whether
/// each crate's preserved dist sits under `dist/<crate>/`, as the CI matrix
/// leaves it for crates on their own tags.
struct Layout {
    label: &'static str,
    mode: &'static Mode,
    crate_dists: bool,
}

/// Top-level `crates:` on their own tag families.
static OWN_TAGS: Mode = Mode {
    name: "own-tags",
    crates: &[
        ("core", "core-v{{ Version }}", "core-v1.0.0"),
        ("app", "app-v{{ Version }}", "app-v1.0.0"),
    ],
};

static LAYOUTS: [Layout; 4] = [
    Layout {
        label: "single",
        mode: &MODES[0],
        crate_dists: false,
    },
    Layout {
        label: "lockstep",
        mode: &MODES[1],
        crate_dists: false,
    },
    Layout {
        label: "per_crate",
        mode: &OWN_TAGS,
        crate_dists: true,
    },
    Layout {
        label: "workspaces",
        mode: &MODES[2],
        crate_dists: false,
    },
];

fn layouts() -> Vec<(String, &'static Layout)> {
    LAYOUTS.iter().map(|l| (l.label.to_string(), l)).collect()
}

const PACKAGE_FORMATS: [&str; 3] = ["deb", "rpm", "apk"];

use anodizer_core::test_helpers::package_signing::{ReleaseKeys, package_fixture, tools_present};

/// The fixture's `attestations:` block.
const ATTESTATIONS_ON: &str = "attestations:\n  enabled: true\n";

/// The file the attest stage writes its subjects to.
const SUBJECTS_MANIFEST: &str = "attestation-subjects.json";

/// The file the attest stage writes its statement to under `mode: emit`.
const STATEMENT: &str = "attestation.intoto.jsonl";

/// The subjects (`name` and sha256) of every subjects manifest and
/// statement `root` holds.
fn attested(root: &Path) -> BTreeMap<String, String> {
    let mut subjects = BTreeMap::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let name = path.to_string_lossy().into_owned();
        let json: serde_json::Value = if name.ends_with(SUBJECTS_MANIFEST) {
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
        } else if name.ends_with(STATEMENT) {
            let statement: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            statement["subject"].clone()
        } else {
            continue;
        };
        for subject in json.as_array().unwrap() {
            subjects.insert(
                subject["name"].as_str().unwrap().to_string(),
                subject["digest"]["sha256"].as_str().unwrap().to_string(),
            );
        }
    }
    subjects
}

fn package_format(ext: &str) -> anodizer_core::package_signature::PackageFormat {
    anodizer_core::package_signature::PackageFormat::from_packager(ext).unwrap()
}

fn package_name(crate_name: &str, ext: &str) -> String {
    format!("{crate_name}_1.0.0_linux_amd64.{ext}")
}

impl Layout {
    /// Each dist root with the crates whose packages it holds.
    fn roots(&self, dir: &Path) -> Vec<(PathBuf, Vec<&'static str>)> {
        let names = self.mode.crates.iter().map(|(name, ..)| *name);
        if self.crate_dists {
            names
                .map(|name| (dir.join("dist").join(name), vec![name]))
                .collect()
        } else {
            vec![(dir.join("dist"), names.collect())]
        }
    }

    /// Where each package is on disk, by file name.
    fn packages(&self, dir: &Path) -> BTreeMap<String, PathBuf> {
        let mut out = BTreeMap::new();
        for (root, crates) in self.roots(dir) {
            for name in crates {
                for ext in PACKAGE_FORMATS {
                    let file = package_name(name, ext);
                    out.insert(file.clone(), root.join("linux").join(file));
                }
            }
        }
        out
    }

    fn publish_only(&self) -> Vec<&'static str> {
        let mut args = vec!["release"];
        args.extend(self.mode.scope());
        args.extend(["--publish-only", "--skip=preflight,announce,verify-release"]);
        args
    }
}

/// Whether openssl accepts the apk's signature over its control segment
/// with the release key's public half.
fn openssl_verifies_apk(keys: &ReleaseKeys, apk: &[u8]) -> bool {
    use anodizer_core::package_signature::{EmbeddedSignature, Messages, messages, read};
    let format = package_format("apk");
    let Some(EmbeddedSignature::Apk { signature, .. }) = read(format, apk).unwrap() else {
        return false;
    };
    let Messages::Apk(control) = messages(format, apk).unwrap() else {
        return false;
    };
    keys.openssl_verifies(&control, &signature)
}

/// A repository of `layout` whose crates each pack a deb, an rpm and an apk
/// signed with the keys `PKG_GPG_KEY` and `PKG_APK_KEY` name, with its
/// checksum file signed, and a preserved dist holding each package as a
/// determinism build left it: signed by another key.
fn package_repository(dir: &Path, layout: &Layout, api: SocketAddr) {
    let mode = layout.mode;
    repository(dir, mode, api);
    let indent = if mode.workspace() { "    " } else { "" };
    let release = format!("{indent}        name: widget\n");
    let nfpms = format!(
        "{indent}    nfpms:\n\
         {indent}      - id: pkgs\n\
         {indent}        formats: [deb, rpm, apk]\n\
         {indent}        deb: {{ signature: {{ key_file: \"{{{{ .Env.PKG_GPG_KEY }}}}\" }} }}\n\
         {indent}        rpm: {{ signature: {{ key_file: \"{{{{ .Env.PKG_GPG_KEY }}}}\" }} }}\n\
         {indent}        apk: {{ signature: {{ key_file: \"{{{{ .Env.PKG_APK_KEY }}}}\", key_name: release }} }}\n"
    );
    amend_config(dir, mode, |yaml| {
        assert!(yaml.contains(&release), "{yaml}");
        format!(
            "{}signs:\n  - artifacts: checksum\n{ATTESTATIONS_ON}",
            yaml.replace(&release, &format!("{release}{nfpms}"))
        )
    });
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
    for (root, crates) in layout.roots(dir) {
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
                    "sha256": format!("sha256:{}", sha256_hex(&bytes)),
                    "size": bytes.len(),
                    "unsigned_sha256": format!(
                        "sha256:{}",
                        anodizer_core::package_signature::unsigned_sha256(
                            package_format(ext),
                            &bytes
                        )
                        .unwrap()
                    ),
                }));
            }
        }
        std::fs::write(
            root.join("artifacts.json"),
            serde_json::Value::Array(artifacts).to_string(),
        )
        .unwrap();
        let context = serde_json::json!({
            "artifacts": entries,
            "targets": [host],
            "version": "1.0.0",
            "commit": head.trim(),
        });
        std::fs::write(root.join("context.json"), context.to_string()).unwrap();
    }
}

/// The bytes of the asset `name`, on whichever release holds it.
fn uploaded(github: &Github, name: &str) -> Option<Vec<u8>> {
    github
        .contents
        .iter()
        .find(|((_, asset), _)| asset == name)
        .map(|(_, (_, bytes))| bytes.clone())
}

fn package_bytes(layout: &Layout, dir: &Path) -> BTreeMap<String, Vec<u8>> {
    layout
        .packages(dir)
        .into_iter()
        .map(|(name, path)| (name, std::fs::read(path).unwrap()))
        .collect()
}

/// A publish-only run over a preserved dist ships each deb, rpm and apk
/// signed by the release key, with the checksum file listing the bytes
/// uploaded and its signature made over that file; the same run again
/// leaves every package as it is; a package altered afterwards is refused.
fn a_publish_only_run_ships_packages_signed_by_the_release_key_in_every_config_mode(
    layout: &'static Layout,
) {
    use anodizer_core::package_signature::{EmbeddedSignature, Messages, messages, read};
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let label = layout.label;
    let keys = ReleaseKeys::new();
    let key_id = keys.key_id();
    let (gpg_key, apk_key) = (keys.gpg_key(), keys.apk_key());
    let envs = [
        ("GNUPGHOME", Path::new(keys.gnupg_home())),
        ("PKG_GPG_KEY", gpg_key.as_path()),
        ("PKG_APK_KEY", apk_key.as_path()),
    ];
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let (api, github) = spawn_github(Uploads::AcceptAll);
    package_repository(dir, layout, api);
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));
    let args = layout.publish_only();

    let (ok, text) = run_with(dir, gh.path(), &args, Some(TOKEN), &envs);
    assert!(ok, "{label}: the run publishes:\n{text}");
    let signed = package_bytes(layout, dir);
    {
        let github = github.lock().unwrap();
        for (name, on_disk) in &signed {
            let ext = name.rsplit('.').next().unwrap();
            let format = package_format(ext);
            let sent = uploaded(&github, name)
                .unwrap_or_else(|| panic!("{label}: {name} is uploaded:\n{text}"));
            assert_eq!(
                &sent, on_disk,
                "{label}: {name} is uploaded as the dist holds it"
            );
            assert_ne!(
                sent,
                package_fixture(&format!("signed.{ext}")),
                "{label}: {name} no longer carries the build's signature"
            );
            let signature = read(format, &sent)
                .unwrap()
                .unwrap_or_else(|| panic!("{label}: {name} carries a signature"));
            match (&signature, messages(format, &sent).unwrap()) {
                (EmbeddedSignature::Apk { .. }, _) => {
                    assert_eq!(signature.apk_key_name(), Some("release.rsa.pub"), "{label}");
                    assert!(
                        openssl_verifies_apk(&keys, &sent),
                        "{label}: openssl accepts {name}"
                    );
                }
                (EmbeddedSignature::Deb { armored, .. }, Messages::Deb(message)) => {
                    assert_eq!(
                        signature.issuer_key_ids(),
                        std::slice::from_ref(&key_id),
                        "{label}"
                    );
                    assert!(
                        keys.gpg_verifies(&message, armored),
                        "{label}: gpg accepts {name}"
                    );
                }
                (
                    EmbeddedSignature::Rpm {
                        header: Some(header_signature),
                        header_and_payload: Some(payload_signature),
                    },
                    Messages::Rpm {
                        header,
                        header_and_payload,
                    },
                ) => {
                    assert_eq!(
                        signature.issuer_key_ids(),
                        std::slice::from_ref(&key_id),
                        "{label}: {name}"
                    );
                    assert!(
                        keys.gpg_verifies(&header, &header_signature.packet),
                        "{label}: gpg accepts the header signature of {name}"
                    );
                    assert!(
                        keys.gpg_verifies(&header_and_payload, &payload_signature.packet),
                        "{label}: gpg accepts the header and payload signature of {name}"
                    );
                }
                (other, _) => panic!("{label}: {name} carries {other:?}"),
            }
        }
        // The leg that uploads the packages attests each one as uploaded.
        for (root, _) in layout.roots(dir) {
            let subjects = attested(&root);
            for (name, on_disk) in &signed {
                if root.join("linux").join(name).exists() {
                    assert_eq!(
                        subjects.get(name),
                        Some(&sha256_hex(on_disk)),
                        "{label}: the subjects name {name} as the release key signed it"
                    );
                }
            }
        }
        let listed = assert_checksums_list_the_release(label, &github);
        for name in signed.keys() {
            assert!(
                listed.values().flatten().any(|l| l == name),
                "{label}: a checksum file lists {name}: {listed:?}"
            );
        }
        let signatures: Vec<&String> = github
            .attached
            .values()
            .flatten()
            .filter(|n| n.ends_with("checksums.txt.sig"))
            .collect();
        assert!(!signatures.is_empty(), "{label}: {:?}", github.attached);
        for signature in signatures {
            let file = signature.trim_end_matches(".sig");
            assert!(
                keys.gpg_verifies(
                    &uploaded(&github, file).unwrap(),
                    &uploaded(&github, signature).unwrap()
                ),
                "{label}: {signature} is made over the uploaded {file}"
            );
        }
    }
    for (root, crates) in layout.roots(dir) {
        let manifest: Vec<serde_json::Value> =
            serde_json::from_slice(&std::fs::read(root.join("artifacts.json")).unwrap()).unwrap();
        let mut packages = 0;
        // A real preserved dist lists the checksum file the determinism
        // build wrote, over the packages as that build signed them. The
        // run above wrote the file again, so the context is given the
        // digest of other bytes for it, as a real dist's would hold.
        let context_path = root.join("context.json");
        let mut context: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&context_path).unwrap()).unwrap();
        let mut checksum_files = 0;
        for artifact in manifest.iter().filter(|a| a["kind"] == "checksum") {
            let path = dir.join(artifact["path"].as_str().unwrap());
            let relative = path.strip_prefix(&root).unwrap().to_str().unwrap();
            context["artifacts"].as_array_mut().unwrap().push(serde_json::json!({
                "name": artifact["name"],
                "path": relative,
                "sha256": format!("sha256:{}", sha256_hex(b"the determinism build's checksums")),
                "size": 33,
            }));
            checksum_files += 1;
        }
        assert!(checksum_files > 0, "{label}: {manifest:?}");
        std::fs::write(&context_path, context.to_string()).unwrap();
        for artifact in &manifest {
            // The manifest holds no digest of any artifact (the registry
            // leaves content hashes out of it), so the checksum file above
            // is where the uploaded bytes are named; the manifest names the
            // file and the key now inside it.
            assert!(
                dir.join(artifact["path"].as_str().unwrap()).is_file(),
                "{label}: {artifact}"
            );
            assert!(
                artifact["metadata"].get("sha256").is_none(),
                "{label}: {artifact}"
            );
            if artifact["kind"] == "linux_package" {
                packages += 1;
                let key = if artifact["name"].as_str().unwrap().ends_with(".apk") {
                    "release.rsa.pub"
                } else {
                    key_id.as_str()
                };
                assert_eq!(
                    artifact["metadata"]["embedded_signature_key"], key,
                    "{label}: {artifact}"
                );
            }
        }
        assert_eq!(packages, crates.len() * PACKAGE_FORMATS.len(), "{label}");
        let record: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.join("embedded-signatures.json"))
                .unwrap_or_else(|e| panic!("{label}: {}: {e}", root.display())),
        )
        .unwrap();
        assert_eq!(
            record["packages"].as_array().unwrap().len(),
            packages,
            "{label}: {record}"
        );
    }

    let before = github.lock().unwrap().requests.len();
    let (ok, again) = run_with(dir, gh.path(), &args, Some(TOKEN), &envs);
    assert!(ok, "{label}: the same run again succeeds:\n{again}");
    assert_eq!(
        package_bytes(layout, dir),
        signed,
        "{label}: a second run writes no package again"
    );
    for name in signed.keys() {
        let key = if name.ends_with(".apk") {
            "release.rsa.pub"
        } else {
            key_id.as_str()
        };
        assert!(
            printed(&again, &format!("{name} already carries key {key}")),
            "{label}: {name}\n{again}"
        );
    }
    assert!(!again.contains("with other bytes"), "{label}:\n{again}");
    {
        let github = github.lock().unwrap();
        let rewritten: Vec<&String> = github.requests[before..]
            .iter()
            .filter(|r| {
                r.starts_with("POST /upload/")
                    && PACKAGE_FORMATS.iter().any(|e| r.contains(&format!(".{e}")))
            })
            .collect();
        assert!(rewritten.is_empty(), "{label}: {rewritten:?}");
    }

    // A byte of the deb's control archive, the first member after
    // `debian-binary`: the content changes, the signature member does not.
    let (name, path) = layout
        .packages(dir)
        .into_iter()
        .find(|(name, _)| name.ends_with(".deb"))
        .unwrap();
    let mut altered = std::fs::read(&path).unwrap();
    altered[140] ^= 0x01;
    std::fs::write(&path, altered).unwrap();
    let before = github.lock().unwrap().requests.len();
    let (ok, refused) = run_with(dir, gh.path(), &args, Some(TOKEN), &envs);
    assert!(!ok, "{label}: an altered package is refused:\n{refused}");
    assert!(
        refused.contains(&name) && refused.contains("refusing to ship"),
        "{label}:\n{refused}"
    );
    let github = github.lock().unwrap();
    let writes: Vec<&String> = github.requests[before..]
        .iter()
        .filter(|r| !r.starts_with("GET "))
        .collect();
    assert!(writes.is_empty(), "{label}: {writes:?}");
}

case_tests!(a_publish_only_run_ships_packages_signed_by_the_release_key_in_every_config_mode:
    layouts => a_publish_only_run_ships_packages_signed_by_the_release_key_in_every_config_mode
    { single, lockstep, per_crate, workspaces });

/// A publish run that signs the packages again while its config keeps the
/// checksum or the attest stage from writing stops before any publisher: the
/// file the build wrote names digests no published package has.
fn a_publish_run_whose_config_leaves_a_digest_file_stale_stops_before_any_publisher_in_every_config_mode(
    (stage, layout): (&'static str, &'static Layout),
) {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let label = format!("{} {stage}", layout.label);
    let keys = ReleaseKeys::new();
    let (gpg_key, apk_key) = (keys.gpg_key(), keys.apk_key());
    let envs = [
        ("GNUPGHOME", Path::new(keys.gnupg_home())),
        ("PKG_GPG_KEY", gpg_key.as_path()),
        ("PKG_APK_KEY", apk_key.as_path()),
    ];
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let (api, github) = spawn_github(Uploads::AcceptAll);
    package_repository(dir, layout, api);
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));

    // The checksum files and the subjects the build wrote, under the names
    // the stages write them, listed in the manifest and the context.
    let gnupg = [("GNUPGHOME", Path::new(keys.gnupg_home()))];
    let subjects = digest_files_as_built(dir, layout, gh.path(), &gnupg, Built::SUBJECTS);
    let mut stale: Vec<(PathBuf, &str)> = Vec::new();
    for (root, crates) in layout.roots(dir) {
        if stage == "attest" {
            stale.extend(crates.iter().map(|name| (subjects[name].clone(), *name)));
            continue;
        }
        let manifest: Vec<serde_json::Value> =
            serde_json::from_slice(&std::fs::read(root.join("artifacts.json")).unwrap()).unwrap();
        for artifact in manifest.iter().filter(|a| a["kind"] == "checksum") {
            let owner = artifact["crate_name"].as_str().unwrap();
            let owner = crates.iter().find(|name| **name == owner).unwrap();
            stale.push((dir.join(artifact["path"].as_str().unwrap()), *owner));
        }
    }
    assert!(!stale.is_empty(), "{label}");
    // The skip the publish runner's config holds and the build's did not.
    let indent = if layout.mode.workspace() { "    " } else { "" };
    let release = format!("{indent}        name: widget\n");
    amend_config(dir, layout.mode, |yaml| match stage {
        "attest" => {
            assert!(yaml.contains(ATTESTATIONS_ON), "{yaml}");
            yaml.replace(ATTESTATIONS_ON, &format!("{ATTESTATIONS_ON}  skip: true\n"))
        }
        _ => yaml.replace(
            &release,
            &format!("{release}{indent}    checksum: {{ skip: true }}\n"),
        ),
    });

    // The config change is a commit, and the dist is one built from it.
    dists_built_from_head(dir, layout);

    let names_a_stale_file = |text: &str| {
        stale.iter().any(|(path, crate_name)| {
            let why = match stage {
                "attest" => "attestations.skip is true".to_string(),
                _ => format!("checksum.skip of crate '{crate_name}' is true"),
            };
            let shown = format!("./{}", path.strip_prefix(dir).unwrap().display());
            text.contains(&format!("{stage}: {shown}")) && text.contains(&why)
        })
    };
    let before: Vec<Vec<u8>> = stale
        .iter()
        .map(|(path, _)| std::fs::read(path).unwrap())
        .collect();
    let preserved = package_bytes(layout, dir);

    // A dry run names the file as a warning and rehearses the later stages.
    let mut dry = layout.publish_only();
    dry.push("--dry-run");
    let (ok, text) = run_with(dir, gh.path(), &dry, Some(TOKEN), &envs);
    assert!(ok, "{label}: the dry run goes on:\n{text}");
    let warned: Vec<&str> = text
        .lines()
        .filter(|l| l.contains(&format!("a real run fails here: {stage}: ")))
        .collect();
    assert!(
        !warned.is_empty() && warned.iter().all(|l| names_a_stale_file(l)),
        "{label}: the dry run warns naming the stale file and the skip:\n{text}"
    );
    assert!(
        text.contains("(dry-run) would run: gpg "),
        "{label}: the sign stage, which runs after {stage}, is rehearsed:\n{text}"
    );
    assert_eq!(package_bytes(layout, dir), preserved, "{label}");

    let (ok, text) = run_with(dir, gh.path(), &layout.publish_only(), Some(TOKEN), &envs);
    assert!(!ok, "{label}: the run stops:\n{text}");
    // The run stops at the first dist it reaches.
    assert!(
        names_a_stale_file(&text),
        "{label}: the error names the stale file and the skip:\n{text}"
    );
    assert!(
        text.contains("the digests the build recorded")
            && text.contains("Change that for the publish run"),
        "{label}:\n{text}"
    );
    assert!(!text.contains("remove the stale"), "{label}:\n{text}");
    for ((path, _), bytes) in stale.iter().zip(&before) {
        assert_eq!(
            &std::fs::read(path).unwrap(),
            bytes,
            "{label}: {}",
            path.display()
        );
    }
    // The determinism page quotes the single-crate checksum error.
    if stage == "checksum" && layout.label == "single" {
        let page =
            anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/determinism.md");
        let quoted: Vec<&str> = page
            .lines()
            .filter(|l| l.starts_with("checksum: ") && l.contains("the digests the build recorded"))
            .collect();
        assert_eq!(quoted.len(), 1, "one quoted stale-checksum error");
        assert!(
            text.contains(quoted[0]),
            "{label}: the run prints the page's line\n{}\n\n{text}",
            quoted[0]
        );
    }
    let github = github.lock().unwrap();
    let writes: Vec<&String> = github
        .requests
        .iter()
        .filter(|r| !r.starts_with("GET "))
        .collect();
    assert!(writes.is_empty(), "{label}: no publisher ran: {writes:?}");
}

fn stale_digest_file_cases() -> Vec<(String, (&'static str, &'static Layout))> {
    ["attest", "checksum"]
        .into_iter()
        .flat_map(|stage| {
            LAYOUTS
                .iter()
                .map(move |l| (case_label(&[&stage, &l.label]), (stage, l)))
        })
        .collect()
}

case_tests!(a_publish_run_whose_config_leaves_a_digest_file_stale_stops_before_any_publisher_in_every_config_mode:
    stale_digest_file_cases => a_publish_run_whose_config_leaves_a_digest_file_stale_stops_before_any_publisher_in_every_config_mode
    { attest_single, attest_lockstep, attest_per_crate, attest_workspaces,
      checksum_single, checksum_lockstep, checksum_per_crate, checksum_workspaces });

/// Record the current HEAD as the commit every dist of `layout` was built
/// from, for a config change committed after the dists were made.
fn dists_built_from_head(dir: &Path, layout: &Layout) {
    let head = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir).args(["rev-parse", "HEAD"]);
            cmd
        },
        "git",
    );
    let head = String::from_utf8(head.stdout).unwrap();
    for (root, _) in layout.roots(dir) {
        let context_path = root.join("context.json");
        let mut context: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&context_path).unwrap()).unwrap();
        context["commit"] = head.trim().into();
        std::fs::write(&context_path, context.to_string()).unwrap();
    }
}

/// What a determinism build left beside the packages.
#[derive(Clone, Copy)]
struct Built {
    /// The attest stage wrote a statement (`mode: emit`) in place of a
    /// subjects manifest.
    statement: bool,
    /// The first crate has an archive.
    archive: bool,
}

impl Built {
    /// Subjects manifests, and an archive of the first crate.
    const SUBJECTS: Built = Built {
        statement: false,
        archive: true,
    };
}

/// Give the package dists of `layout` what a determinism build leaves
/// beside the packages: an archive of the first crate (when `built` has
/// one), each crate's attestation output over its files as built, and the
/// checksum files, every one listed in the artifacts manifest and in
/// `context.json` with its digest. A crate with an archive has it among its
/// subjects, so a leg that leaves the packages out narrows that crate's
/// file; any other crate's subjects are packages only, so such a leg
/// removes its file.
///
/// Returns each crate's attestation output.
fn digest_files_as_built(
    dir: &Path,
    layout: &Layout,
    gh: &Path,
    envs: &[(&str, &Path)],
    built: Built,
) -> BTreeMap<&'static str, PathBuf> {
    let host = common::host_triple();
    let several = layout.mode.crates.len() > 1;
    let with_archive = layout.mode.crates[0].0;
    let mut subjects_files = BTreeMap::new();
    let edit = |root: &Path, file: &str, edit: &mut dyn FnMut(&mut Vec<serde_json::Value>)| {
        let path = root.join(file);
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let list = match &mut json {
            serde_json::Value::Array(list) => list,
            other => other["artifacts"].as_array_mut().unwrap(),
        };
        edit(list);
        std::fs::write(&path, json.to_string()).unwrap();
    };
    let listed = |name: &str, relative: &str, bytes: &[u8]| {
        serde_json::json!({
            "name": name,
            "path": relative,
            "sha256": format!("sha256:{}", sha256_hex(bytes)),
            "size": bytes.len(),
        })
    };
    for (root, crates) in layout.roots(dir) {
        for name in crates {
            let mut subjects = Vec::new();
            if built.archive && name == with_archive {
                let file = format!("{name}_1.0.0_{host}.tar.gz");
                std::fs::write(root.join(&file), "ARCHIVE\n").unwrap();
                edit(&root, "artifacts.json", &mut |list| {
                    list.push(serde_json::json!({
                        "kind": "archive",
                        "name": file,
                        "path": root.join(&file),
                        "target": host,
                        "crate_name": name,
                        "metadata": { "ID": name, "Format": "tar.gz" },
                    }))
                });
                edit(&root, "context.json", &mut |list| {
                    list.push(listed(&file, &file, b"ARCHIVE\n"))
                });
                subjects.push((file, sha256_hex(b"ARCHIVE\n")));
            }
            for ext in PACKAGE_FORMATS {
                subjects.push((
                    package_name(name, ext),
                    sha256_hex(&package_fixture(&format!("signed.{ext}"))),
                ));
            }
            subjects.sort();
            let (base, kind, meta) = if built.statement {
                (STATEMENT, "uploadable_file", "attestation_statement")
            } else {
                (SUBJECTS_MANIFEST, "metadata", "attestation_subjects")
            };
            let file = if several {
                format!("{name}.{base}")
            } else {
                base.to_string()
            };
            let listed_subjects = serde_json::Value::Array(
                subjects
                    .iter()
                    .map(|(name, sha)| serde_json::json!({ "name": name, "digest": { "sha256": sha } }))
                    .collect(),
            );
            let text = if built.statement {
                format!("{}\n", serde_json::json!({ "subject": listed_subjects }))
            } else {
                listed_subjects.to_string()
            };
            std::fs::write(root.join(&file), &text).unwrap();
            edit(&root, "artifacts.json", &mut |list| {
                list.push(serde_json::json!({
                    "kind": kind,
                    "name": file,
                    "path": root.join(&file),
                    "crate_name": name,
                    "metadata": { meta: "true" },
                }))
            });
            edit(&root, "context.json", &mut |list| {
                list.push(listed(&file, &file, text.as_bytes()))
            });
            subjects_files.insert(name, root.join(file));
        }
    }
    // The checksum files of the build are the ones the checksum stage writes
    // over the packages as built, which a run that signs none writes too.
    let mut args = layout.publish_only();
    args.pop();
    args.push("--skip=preflight,announce,verify-release,attest,sign");
    args.extend(["--publishers", "cargo"]);
    let (ok, text) = run_with(dir, gh, &args, Some(TOKEN), envs);
    assert!(
        ok,
        "{}: the checksum files are written:\n{text}",
        layout.label
    );
    for (root, _) in layout.roots(dir) {
        let manifest: Vec<serde_json::Value> =
            serde_json::from_slice(&std::fs::read(root.join("artifacts.json")).unwrap()).unwrap();
        let mut found = 0;
        for artifact in manifest.iter().filter(|a| a["kind"] == "checksum") {
            let path = dir.join(artifact["path"].as_str().unwrap());
            let relative = path
                .strip_prefix(&root)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            let bytes = std::fs::read(&path).unwrap();
            edit(&root, "context.json", &mut |list| {
                list.push(listed(
                    artifact["name"].as_str().unwrap(),
                    &relative,
                    &bytes,
                ))
            });
            found += 1;
        }
        assert!(found > 0, "{}: {manifest:?}", layout.label);
    }
    subjects_files
}

/// One dist directory is published from again by either leg in any order:
/// the leg whose publishers upload no package (`--publishers cargo`, which
/// signs no package and attests none) and the leg that uploads them (which
/// signs each package and attests it). Each run finds the attestation files
/// an earlier run narrowed, removed or wrote in full, and the hash check
/// passes over them.
fn one_dist_is_published_again_by_either_leg_in_any_order_in_every_config_mode(
    (order, layout): (&'static str, &'static Layout),
) {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let label = format!("{} {order}", layout.label);
    let keys = ReleaseKeys::new();
    let (gpg_key, apk_key) = (keys.gpg_key(), keys.apk_key());
    let gnupg = ("GNUPGHOME", Path::new(keys.gnupg_home()));
    let with_keys = [
        gnupg,
        ("PKG_GPG_KEY", gpg_key.as_path()),
        ("PKG_APK_KEY", apk_key.as_path()),
    ];
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let (api, _github) = spawn_github(Uploads::AcceptAll);
    package_repository(dir, layout, api);
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));
    let subjects_files = digest_files_as_built(dir, layout, gh.path(), &[gnupg], Built::SUBJECTS);
    let preserved = package_bytes(layout, dir);
    let with_archive = layout.mode.crates[0].0;
    let archive = format!("{with_archive}_1.0.0_{}.tar.gz", common::host_triple());
    let main = layout.publish_only();
    let mut keyless = main.clone();
    keyless.extend(["--publishers", "cargo"]);

    let legs: &[&str] = match order {
        "keyless_twice" => &["keyless", "keyless"],
        "keyless_then_main" => &["keyless", "main", "main"],
        _ => &["main", "keyless", "main"],
    };
    let mut signed: Option<BTreeMap<String, Vec<u8>>> = None;
    for (at, leg) in legs.iter().enumerate() {
        let step = format!("{label}: run {} ({leg})", at + 1);
        let (ok, text) = match *leg {
            "keyless" => run_with(dir, gh.path(), &keyless, Some(TOKEN), &[gnupg]),
            _ => run_with(dir, gh.path(), &main, Some(TOKEN), &with_keys),
        };
        assert!(ok, "{step} succeeds:\n{text}");
        let on_disk = package_bytes(layout, dir);
        if *leg == "keyless" {
            assert!(
                printed(
                    &text,
                    "skipped package-sign — no selected publisher uploads a package"
                ),
                "{step}:\n{text}"
            );
            // The packages stay as the last run that wrote them left them.
            assert_eq!(&on_disk, signed.as_ref().unwrap_or(&preserved), "{step}");
        } else {
            match &signed {
                Some(signed) => assert_eq!(&on_disk, signed, "{step} writes no package again"),
                None => {
                    for (name, bytes) in &on_disk {
                        assert_ne!(bytes, &preserved[name], "{step} signs {name}");
                    }
                    signed = Some(on_disk.clone());
                }
            }
        }
        for (root, crates) in layout.roots(dir) {
            let manifest = std::fs::read_to_string(root.join("artifacts.json")).unwrap();
            let subjects = attested(&root);
            for name in crates {
                let file = &subjects_files[name];
                let file_name = file.file_name().unwrap().to_str().unwrap();
                let packages: Vec<String> = PACKAGE_FORMATS
                    .iter()
                    .map(|ext| package_name(name, ext))
                    .collect();
                if *leg == "keyless" {
                    // What the action's subject step reads names no package,
                    // and the manifest names the file only while it exists.
                    for package in &packages {
                        assert!(!subjects.contains_key(package), "{step}: {subjects:?}");
                    }
                    let kept = name == with_archive;
                    assert_eq!(file.exists(), kept, "{step}: {}", file.display());
                    assert_eq!(
                        manifest.contains(&format!("\"{file_name}\"")),
                        kept,
                        "{step}: {file_name} in {manifest}"
                    );
                } else {
                    for package in &packages {
                        assert_eq!(
                            subjects.get(package),
                            Some(&sha256_hex(&on_disk[package])),
                            "{step}: the subjects name {package} as uploaded"
                        );
                    }
                    assert!(
                        manifest.contains(&format!("\"{file_name}\"")),
                        "{step}: {file_name} in {manifest}"
                    );
                }
                if name == with_archive {
                    assert_eq!(
                        subjects.get(&archive),
                        Some(&sha256_hex(b"ARCHIVE\n")),
                        "{step}: {subjects:?}"
                    );
                }
            }
            assert_eq!(
                root.join("embedded-signatures.json").exists(),
                signed.is_some(),
                "{step}"
            );
        }
    }
}

fn leg_order_cases() -> Vec<(String, (&'static str, &'static Layout))> {
    ["keyless_twice", "keyless_then_main", "main_then_keyless"]
        .into_iter()
        .flat_map(|order| {
            LAYOUTS
                .iter()
                .map(move |l| (case_label(&[&order, &l.label]), (order, l)))
        })
        .collect()
}

case_tests!(one_dist_is_published_again_by_either_leg_in_any_order_in_every_config_mode:
    leg_order_cases => one_dist_is_published_again_by_either_leg_in_any_order_in_every_config_mode
    { keyless_twice_single, keyless_twice_lockstep, keyless_twice_per_crate, keyless_twice_workspaces,
      keyless_then_main_single, keyless_then_main_lockstep, keyless_then_main_per_crate,
      keyless_then_main_workspaces,
      main_then_keyless_single, main_then_keyless_lockstep, main_then_keyless_per_crate,
      main_then_keyless_workspaces });

/// A publish-only run of one crate over a dist that holds two crates'
/// attestation subjects refuses the other crate's file when it changed after
/// the build: the attest stage writes only the selected crate's file, so the
/// other one would be attested as it lies in the dist. The selected crate's
/// own changed file is written again, so the run passes over it.
fn a_publish_only_run_of_one_crate_refuses_another_crates_changed_attestation_file(
    layout: &'static Layout,
) {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let label = layout.label;
    let keys = ReleaseKeys::new();
    let (gpg_key, apk_key) = (keys.gpg_key(), keys.apk_key());
    let gnupg = ("GNUPGHOME", Path::new(keys.gnupg_home()));
    let with_keys = [
        gnupg,
        ("PKG_GPG_KEY", gpg_key.as_path()),
        ("PKG_APK_KEY", apk_key.as_path()),
    ];
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let (api, github) = spawn_github(Uploads::AcceptAll);
    package_repository(dir, layout, api);
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));
    let subjects = digest_files_as_built(dir, layout, gh.path(), &[gnupg], Built::SUBJECTS);
    let (selected, other) = (layout.mode.crates[0].0, layout.mode.crates[1].0);
    let file_name = |name: &str| {
        subjects[name]
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    };
    let built = std::fs::read(&subjects[other]).unwrap();
    const CHANGED: &str = "[]\n";
    for name in [selected, other] {
        std::fs::write(&subjects[name], CHANGED).unwrap();
    }
    // `--crate` names a crate of any workspace, and takes no `--workspace`.
    let args = [
        "release",
        "--crate",
        selected,
        "--publish-only",
        "--skip=preflight,announce,verify-release",
    ];

    let (ok, text) = run_with(dir, gh.path(), &args, Some(TOKEN), &with_keys);
    assert!(!ok, "{label}: the run stops:\n{text}");
    assert!(
        text.contains(&file_name(other))
            && text.contains("bytes on disk diverge")
            && !text.contains(&file_name(selected)),
        "{label}: the error names the file of the crate the run leaves out:\n{text}"
    );
    assert_eq!(
        std::fs::read_to_string(&subjects[other]).unwrap(),
        CHANGED,
        "{label}"
    );
    {
        let github = github.lock().unwrap();
        let writes: Vec<&String> = github
            .requests
            .iter()
            .filter(|r| !r.starts_with("GET "))
            .collect();
        assert!(
            writes.is_empty(),
            "{label}: nothing was uploaded: {writes:?}"
        );
    }

    // With the other crate's file as built, the same run goes through and
    // writes the selected crate's file again.
    std::fs::write(&subjects[other], &built).unwrap();
    let (ok, text) = run_with(dir, gh.path(), &args, Some(TOKEN), &with_keys);
    assert!(ok, "{label}: the run succeeds:\n{text}");
    assert_ne!(
        std::fs::read_to_string(&subjects[selected]).unwrap(),
        CHANGED,
        "{label}: the selected crate's subjects are written again"
    );
    assert_eq!(std::fs::read(&subjects[other]).unwrap(), built, "{label}");
}

/// The layouts whose one dist holds the files of two crates.
fn shared_dist_layouts() -> Vec<(String, &'static Layout)> {
    LAYOUTS
        .iter()
        .filter(|l| !l.crate_dists && l.mode.crates.len() > 1)
        .map(|l| (l.label.to_string(), l))
        .collect()
}

case_tests!(a_publish_only_run_of_one_crate_refuses_another_crates_changed_attestation_file:
    shared_dist_layouts => a_publish_only_run_of_one_crate_refuses_another_crates_changed_attestation_file
    { lockstep, workspaces });

/// On a dist two crates share, the leg that uploads no package, run over
/// every crate, narrows the first crate's subjects and removes the second's,
/// and records both in `attestation-outputs.json`. A `--crate` run of either
/// crate then passes over the other crate's file in the recorded state, and
/// refuses it in any other; the run over every crate passes last.
fn a_publish_only_run_of_one_crate_accepts_the_attestation_files_an_earlier_leg_rewrote(
    layout: &'static Layout,
) {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let label = layout.label;
    let keys = ReleaseKeys::new();
    let (gpg_key, apk_key) = (keys.gpg_key(), keys.apk_key());
    let gnupg = ("GNUPGHOME", Path::new(keys.gnupg_home()));
    let with_keys = [
        gnupg,
        ("PKG_GPG_KEY", gpg_key.as_path()),
        ("PKG_APK_KEY", apk_key.as_path()),
    ];
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let (api, _github) = spawn_github(Uploads::AcceptAll);
    package_repository(dir, layout, api);
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));
    let subjects = digest_files_as_built(dir, layout, gh.path(), &[gnupg], Built::SUBJECTS);
    let (narrowed, removed) = (layout.mode.crates[0].0, layout.mode.crates[1].0);
    let file_name = |name: &str| {
        subjects[name]
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    };
    let roots = layout.roots(dir);
    assert_eq!(roots.len(), 1, "{label}: one dist holds both crates");
    let record = roots[0].0.join("attestation-outputs.json");
    let recorded = |name: &str| -> Option<String> {
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        assert_eq!(json["version"], 1, "{label}: {json}");
        let entry = json["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["path"] == file_name(name).as_str())
            .unwrap_or_else(|| panic!("{label}: {name} is recorded: {json}"))
            .clone();
        entry["sha256"].as_str().map(str::to_string)
    };
    let on_disk = |name: &str| {
        format!(
            "sha256:{}",
            sha256_hex(&std::fs::read(&subjects[name]).unwrap())
        )
    };
    let main = layout.publish_only();
    let mut keyless = main.clone();
    keyless.extend(["--publishers", "cargo"]);
    // `--crate` names a crate of any workspace, and takes no `--workspace`.
    let one_crate = |name: &'static str| {
        [
            "release",
            "--crate",
            name,
            "--publish-only",
            "--skip=preflight,announce,verify-release",
        ]
    };

    let (ok, text) = run_with(dir, gh.path(), &keyless, Some(TOKEN), &[gnupg]);
    assert!(
        ok,
        "{label}: the leg that uploads no package succeeds:\n{text}"
    );
    assert!(!subjects[removed].exists(), "{label}");
    assert_eq!(recorded(removed), None, "{label}: recorded as removed");
    assert_eq!(recorded(narrowed), Some(on_disk(narrowed)), "{label}");

    // A file at the removed crate's path is no state the earlier leg left.
    std::fs::write(&subjects[removed], "[]\n").unwrap();
    let (ok, text) = run_with(
        dir,
        gh.path(),
        &one_crate(narrowed),
        Some(TOKEN),
        &with_keys,
    );
    assert!(!ok, "{label}: the run stops:\n{text}");
    assert!(
        text.contains(&file_name(removed))
            && text.contains("attestation-outputs.json records for it (recorded as removed,")
            && !text.contains(&file_name(narrowed)),
        "{label}: the error names the file of the crate the run leaves out:\n{text}"
    );
    std::fs::remove_file(&subjects[removed]).unwrap();

    let (ok, text) = run_with(
        dir,
        gh.path(),
        &one_crate(narrowed),
        Some(TOKEN),
        &with_keys,
    );
    assert!(ok, "{label}: --crate {narrowed} succeeds:\n{text}");
    assert!(!subjects[removed].exists(), "{label}");
    assert_eq!(recorded(removed), None, "{label}: the entry is kept");
    let full = on_disk(narrowed);
    assert_eq!(recorded(narrowed), Some(full.clone()), "{label}");

    // The first crate's file, changed since the run that wrote it, is
    // refused by the run that leaves that crate out.
    let written = std::fs::read(&subjects[narrowed]).unwrap();
    std::fs::write(&subjects[narrowed], "[]\n").unwrap();
    let (ok, text) = run_with(dir, gh.path(), &one_crate(removed), Some(TOKEN), &with_keys);
    assert!(!ok, "{label}: the run stops:\n{text}");
    assert!(
        text.contains(&file_name(narrowed))
            && text.contains("is neither the file the build wrote nor the state")
            && text.contains(&format!("(recorded: {full}, on disk: sha256:")),
        "{label}:\n{text}"
    );
    std::fs::write(&subjects[narrowed], &written).unwrap();

    let (ok, text) = run_with(dir, gh.path(), &one_crate(removed), Some(TOKEN), &with_keys);
    assert!(ok, "{label}: --crate {removed} succeeds:\n{text}");
    assert_eq!(recorded(removed), Some(on_disk(removed)), "{label}");
    assert_eq!(recorded(narrowed), Some(full), "{label}");
    assert_eq!(
        std::fs::read(&subjects[narrowed]).unwrap(),
        written,
        "{label}"
    );

    let (ok, text) = run_with(dir, gh.path(), &main, Some(TOKEN), &with_keys);
    assert!(ok, "{label}: the run over every crate succeeds:\n{text}");
    for name in [narrowed, removed] {
        assert_eq!(recorded(name), Some(on_disk(name)), "{label}: {name}");
    }
}

case_tests!(a_publish_only_run_of_one_crate_accepts_the_attestation_files_an_earlier_leg_rewrote:
    shared_dist_layouts => a_publish_only_run_of_one_crate_accepts_the_attestation_files_an_earlier_leg_rewrote
    { lockstep, workspaces });

/// Under `attestations.mode: emit`, the leg that uploads no package
/// (`--publishers cargo`) removes the statement of a crate whose only
/// subjects are packages. When that leg fails after its attest stage (here
/// at a `before_publish` hook), the
/// manifest on disk still names the removed statement, and the same leg run
/// again goes through; either leg then publishes from the dist again.
fn a_keyless_leg_that_failed_after_attesting_is_run_again_in_every_config_mode(
    (shape, layout): (&'static str, &'static Layout),
) {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let label = format!("{} {shape}", layout.label);
    let built = Built {
        statement: true,
        archive: shape == "with_archive",
    };
    let keys = ReleaseKeys::new();
    let (gpg_key, apk_key) = (keys.gpg_key(), keys.apk_key());
    let gnupg = ("GNUPGHOME", Path::new(keys.gnupg_home()));
    let with_keys = [
        gnupg,
        ("PKG_GPG_KEY", gpg_key.as_path()),
        ("PKG_APK_KEY", apk_key.as_path()),
    ];
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let (api, _github) = spawn_github(Uploads::AcceptAll);
    package_repository(dir, layout, api);
    // A `before_publish` hook that fails while the marker file exists.
    let gate = TempDir::new().unwrap();
    let marker = gate.path().join("fail");
    amend_config(dir, layout.mode, |yaml| {
        assert!(yaml.contains(ATTESTATIONS_ON), "{yaml}");
        yaml.replace(
            ATTESTATIONS_ON,
            &format!(
                "{ATTESTATIONS_ON}  mode: emit\nbefore_publish:\n  hooks:\n    - cmd: \"test ! -e {}\"\n      run_once: true\n",
                marker.display()
            ),
        )
    });
    dists_built_from_head(dir, layout);
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));
    let statements = digest_files_as_built(dir, layout, gh.path(), &[gnupg], built);
    let kept = |name: &str| built.archive && name == layout.mode.crates[0].0;
    let main = layout.publish_only();
    let mut keyless = main.clone();
    keyless.extend(["--publishers", "cargo"]);
    // Each crate's statement with its file name and whether `artifacts.json`
    // beside it names it.
    let on_disk = || -> Vec<(&'static str, bool, bool)> {
        let mut out = Vec::new();
        for (root, crates) in layout.roots(dir) {
            let manifest = std::fs::read_to_string(root.join("artifacts.json")).unwrap();
            for name in crates {
                let file = &statements[name];
                let file_name = file.file_name().unwrap().to_str().unwrap();
                out.push((
                    name,
                    file.exists(),
                    manifest.contains(&format!("\"{file_name}\"")),
                ));
            }
        }
        out
    };

    // The hook runs after the attest stage.
    std::fs::write(&marker, "").unwrap();
    let (ok, text) = run_with(dir, gh.path(), &keyless, Some(TOKEN), &[gnupg]);
    std::fs::remove_file(&marker).unwrap();
    assert!(
        !ok && text.contains("before-publish") && text.contains("Generating attestations"),
        "{label}: the leg fails at its before_publish hook:\n{text}"
    );
    // The run stops at the first dist it reaches, so crates on their own
    // dists are not all attested by it.
    let state = on_disk();
    let expected: Vec<&str> = state
        .iter()
        .map(|(name, ..)| *name)
        .filter(|name| !kept(name))
        .collect();
    let removed: Vec<&str> = state
        .iter()
        .filter(|(_, exists, _)| !exists)
        .map(|(name, ..)| *name)
        .collect();
    if layout.crate_dists {
        assert!(
            removed.iter().all(|name| expected.contains(name))
                && removed.is_empty() == expected.is_empty(),
            "{label}: {removed:?} of {expected:?} removed:\n{text}"
        );
    } else {
        assert_eq!(
            removed, expected,
            "{label}: the statements removed:\n{text}"
        );
    }
    for (name, _, listed) in &state {
        assert!(
            listed,
            "{label}: the manifest of the failed run still names {name}'s statement"
        );
    }

    for (at, leg) in ["keyless", "main", "keyless", "main"].iter().enumerate() {
        let step = format!("{label}: run {} ({leg})", at + 2);
        let (ok, text) = match *leg {
            "keyless" => run_with(dir, gh.path(), &keyless, Some(TOKEN), &[gnupg]),
            _ => run_with(dir, gh.path(), &main, Some(TOKEN), &with_keys),
        };
        assert!(ok, "{step} succeeds:\n{text}");
        let packages = package_bytes(layout, dir);
        let keyless_leg = *leg == "keyless";
        for (name, exists, listed) in on_disk() {
            let expected = !keyless_leg || kept(name);
            assert_eq!(exists, expected, "{step}: {name}'s statement");
            assert_eq!(
                listed, expected,
                "{step}: {name}'s statement in the manifest"
            );
        }
        for (root, crates) in layout.roots(dir) {
            let subjects = attested(&root);
            for name in crates {
                for ext in PACKAGE_FORMATS {
                    let package = package_name(name, ext);
                    let named = subjects.get(&package);
                    if keyless_leg {
                        assert_eq!(named, None, "{step}: {subjects:?}");
                    } else {
                        assert_eq!(
                            named,
                            Some(&sha256_hex(&packages[&package])),
                            "{step}: the statement names {package} as uploaded"
                        );
                    }
                }
            }
        }
    }
}

fn failed_keyless_leg_cases() -> Vec<(String, (&'static str, &'static Layout))> {
    ["with_archive", "packages_only"]
        .into_iter()
        .flat_map(|shape| {
            LAYOUTS
                .iter()
                .map(move |l| (case_label(&[&shape, &l.label]), (shape, l)))
        })
        .collect()
}

case_tests!(a_keyless_leg_that_failed_after_attesting_is_run_again_in_every_config_mode:
    failed_keyless_leg_cases => a_keyless_leg_that_failed_after_attesting_is_run_again_in_every_config_mode
    { with_archive_single, with_archive_lockstep, with_archive_per_crate, with_archive_workspaces,
      packages_only_single, packages_only_lockstep, packages_only_per_crate,
      packages_only_workspaces });

/// The runs that sign no package: without the release key the run stops
/// before it asks the forge anything; `--skip=sign` takes each signature
/// out and needs no key; a dry run writes nothing; a run whose publishers
/// upload no package leaves the packages as they are.
fn a_publish_only_run_that_signs_no_package_says_why_in_every_config_mode(
    (case, layout): (&'static str, &'static Layout),
) {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let label = format!("{} {case}", layout.label);
    let keys = ReleaseKeys::new();
    let (gpg_key, apk_key) = (keys.gpg_key(), keys.apk_key());
    let gnupg = ("GNUPGHOME", Path::new(keys.gnupg_home()));
    let with_keys = [
        gnupg,
        ("PKG_GPG_KEY", gpg_key.as_path()),
        ("PKG_APK_KEY", apk_key.as_path()),
    ];
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let (api, github) = spawn_github(Uploads::AcceptAll);
    package_repository(dir, layout, api);
    let gh = TempDir::new().unwrap();
    install_gh(gh.path(), &gh.path().join("state"));
    let preserved = package_bytes(layout, dir);
    let mut args = layout.publish_only();
    let count = preserved.len();

    match case {
        "no_key" => {
            let (ok, text) = run_with(dir, gh.path(), &args, Some(TOKEN), &[gnupg]);
            assert!(!ok, "{label}: the run stops:\n{text}");
            let first = preserved.keys().find(|n| text.contains(n.as_str()));
            assert!(
                first.is_some() && text.contains("PKG_") && text.contains("--skip=sign"),
                "{label}: the error names a package and the variable:\n{text}"
            );
            let requests = github.lock().unwrap().requests.clone();
            assert!(requests.is_empty(), "{label}: {requests:?}");
            assert_eq!(package_bytes(layout, dir), preserved, "{label}");
        }
        "skip_sign" => {
            args.pop();
            args.push("--skip=preflight,announce,verify-release,sign");
            let (ok, text) = run_with(dir, gh.path(), &args, Some(TOKEN), &[gnupg]);
            assert!(ok, "{label}: the run publishes:\n{text}");
            let github = github.lock().unwrap();
            for name in preserved.keys() {
                let ext = name.rsplit('.').next().unwrap();
                let sent = uploaded(&github, name)
                    .unwrap_or_else(|| panic!("{label}: {name} is uploaded:\n{text}"));
                assert_eq!(
                    anodizer_core::package_signature::read(package_format(ext), &sent).unwrap(),
                    None,
                    "{label}: {name} is uploaded with no signature inside"
                );
                assert_eq!(
                    sent,
                    package_fixture(&format!("unsigned.{ext}")),
                    "{label}: {name}"
                );
                assert!(
                    printed(
                        &text,
                        &format!("stripped the embedded signature of {name} (--skip=sign)")
                    ),
                    "{label}: {name}\n{text}"
                );
            }
            assert_checksums_list_the_release(&label, &github);
        }
        "dry_run" => {
            args.push("--dry-run");
            let manifests = |dir: &Path| -> Vec<Vec<u8>> {
                layout
                    .roots(dir)
                    .iter()
                    .map(|(root, _)| std::fs::read(root.join("artifacts.json")).unwrap())
                    .collect()
            };
            let before = manifests(dir);
            let (ok, text) = run_with(dir, gh.path(), &args, Some(TOKEN), &with_keys);
            assert!(ok, "{label}: the dry run succeeds:\n{text}");
            assert_eq!(package_bytes(layout, dir), preserved, "{label}");
            assert_eq!(manifests(dir), before, "{label}");
            let per_root = count / layout.roots(dir).len();
            assert!(
                printed(
                    &text,
                    &format!("(dry-run) would re-sign {per_root} packages")
                ),
                "{label}:\n{text}"
            );
            for (root, _) in layout.roots(dir) {
                assert!(!root.join("embedded-signatures.json").exists(), "{label}");
            }
        }
        _ => {
            args.extend(["--publishers", "cargo"]);
            // The subjects the build wrote, over the packages as it signed
            // them, under the name the attest stage writes for each crate.
            let several = layout
                .roots(dir)
                .iter()
                .map(|(_, c)| c.len())
                .sum::<usize>()
                > 1;
            let mut stale = Vec::new();
            for (root, crates) in layout.roots(dir) {
                for name in crates {
                    let file = if several {
                        format!("{name}.{SUBJECTS_MANIFEST}")
                    } else {
                        SUBJECTS_MANIFEST.to_string()
                    };
                    let subject = serde_json::json!([{
                        "name": package_name(name, "deb"),
                        "digest": { "sha256": sha256_hex(&package_fixture("signed.deb")) },
                    }]);
                    std::fs::write(root.join(&file), subject.to_string()).unwrap();
                    stale.push(root.join(file));
                }
            }
            let (ok, text) = run_with(dir, gh.path(), &args, Some(TOKEN), &[gnupg]);
            assert!(ok, "{label}: the run succeeds:\n{text}");
            // No package is attested on a leg that uploads none: these
            // packages carry the build's signature, which no leg publishes.
            let per_root = count / layout.roots(dir).len();
            assert!(
                printed(
                    &text,
                    &format!(
                        "left {per_root} packages out of the attestation subjects — no \
                         selected publisher uploads a package"
                    )
                ),
                "{label}:\n{text}"
            );
            for (root, _) in layout.roots(dir) {
                let subjects = attested(&root);
                assert!(
                    preserved.keys().all(|name| !subjects.contains_key(name)),
                    "{label}: {subjects:?}"
                );
            }
            for file in &stale {
                assert!(!file.exists(), "{label}: {} is removed", file.display());
            }
            assert!(
                printed(
                    &text,
                    "skipped package-sign — no selected publisher uploads a package"
                ),
                "{label}:\n{text}"
            );
            assert_eq!(package_bytes(layout, dir), preserved, "{label}");
            for (root, _) in layout.roots(dir) {
                assert!(!root.join("embedded-signatures.json").exists(), "{label}");
            }
            let (ok, text) = run_with(dir, gh.path(), &args, Some(TOKEN), &[gnupg]);
            assert!(ok, "{label}: the same leg again succeeds:\n{text}");
        }
    }
}

fn unsigned_run_cases() -> Vec<(String, (&'static str, &'static Layout))> {
    ["no_key", "skip_sign", "dry_run", "no_consumer"]
        .into_iter()
        .flat_map(|case| {
            LAYOUTS
                .iter()
                .map(move |l| (case_label(&[&case, &l.label]), (case, l)))
        })
        .collect()
}

case_tests!(a_publish_only_run_that_signs_no_package_says_why_in_every_config_mode:
    unsigned_run_cases => a_publish_only_run_that_signs_no_package_says_why_in_every_config_mode
    { no_key_single, no_key_lockstep, no_key_per_crate, no_key_workspaces,
      skip_sign_single, skip_sign_lockstep, skip_sign_per_crate, skip_sign_workspaces,
      dry_run_single, dry_run_lockstep, dry_run_per_crate, dry_run_workspaces,
      no_consumer_single, no_consumer_lockstep, no_consumer_per_crate, no_consumer_workspaces });
