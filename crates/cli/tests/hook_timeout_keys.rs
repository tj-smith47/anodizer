//! A hook killed at its time limit names the key the config check names for
//! the same entry, on every hook list a Linux or macOS release reaches, in a
//! single-crate, a lockstep and a per-crate (`workspaces:`) config.
//!
//! Each case writes a quick hook and then a slow one into one list. With the
//! slow hook's `timeout: 0s` the load is refused naming its key; with
//! `timeout: 1s` the run kills it and names the key that raises its limit.
//! Both must be the case's key.
#![cfg(unix)]
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

mod common;

use std::os::unix::process::CommandExt as _;
use std::path::Path;

use serde_yaml_ng::{Mapping, Value};

/// The value at `path` (`crates[0].builds[0].hooks.pre`) in `root`,
/// creating maps on the way.
fn slot<'a>(root: &'a mut Value, path: &str) -> &'a mut Value {
    let mut node = root;
    for part in path.split('.') {
        let (key, index) = match part.split_once('[') {
            Some((key, rest)) => (
                key,
                Some(rest.trim_end_matches(']').parse::<usize>().unwrap()),
            ),
            None => (part, None),
        };
        if !node.is_mapping() {
            *node = Value::Mapping(Mapping::new());
        }
        node = node
            .as_mapping_mut()
            .unwrap()
            .entry(key.into())
            .or_insert(Value::Null);
        if let Some(i) = index {
            node = node
                .as_sequence_mut()
                .unwrap_or_else(|| panic!("{key} is a list"))
                .get_mut(i)
                .unwrap_or_else(|| panic!("{key}[{i}] exists"));
        }
    }
    node
}

/// A hook list of a quick hook and then `slow` under `timeout`.
fn hook_list(timeout: &str, quick: bool) -> Value {
    let slow =
        serde_yaml_ng::from_str(&format!("{{ cmd: ./scripts/slow.sh, timeout: {timeout} }}"))
            .unwrap();
    let mut list = Vec::new();
    if quick {
        list.push(Value::String("true".into()));
    }
    list.push(slow);
    Value::Sequence(list)
}

struct Case {
    /// The list the slow hook is written into.
    list: &'static str,
    /// Whether a quick hook comes first in that list.
    quick: bool,
    /// The key both sides must name.
    key: &'static str,
    /// Other config written beside the list (`path: yaml`).
    extra: &'static [(&'static str, &'static str)],
    /// The command run.
    args: &'static [&'static str],
}

const RELEASE: &[&str] = &["release", "--snapshot", "--clean"];
const TAG: &[&str] = &["tag"];

fn run(dir: &Path, args: &[&str]) -> String {
    // A group of its own keeps anodizer off the terminal's foreground, where
    // a hook would run without its limit.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anodizer"))
        .args(args)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .process_group(0)
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The key a refused zero names, and the key a kill line names.
fn keys_named(dir: &Path, base: &Value, case: &Case) -> (Option<String>, Option<String>) {
    let write = |timeout: &str| {
        let mut config = base.clone();
        for (path, yaml) in case.extra {
            *slot(&mut config, path) = serde_yaml_ng::from_str(yaml).unwrap();
        }
        *slot(&mut config, case.list) = hook_list(timeout, case.quick);
        std::fs::write(
            dir.join(".anodizer.yaml"),
            serde_yaml_ng::to_string(&config).unwrap(),
        )
        .unwrap();
    };
    write("0s");
    let refused = run(dir, case.args);
    let zero = refused
        .split_once(&format!(": {}", anodizer_core::config::ZERO_TIME_LIMIT))
        .and_then(|(before, _)| before.rsplit(' ').next())
        .map(String::from);
    write("1s");
    let killed = run(dir, case.args);
    let kill = killed
        .split_once(" if it needs longer")
        .and_then(|(before, _)| before.rsplit_once("raise "))
        .map(|(_, key)| key.to_string());
    if zero.is_none() || kill.is_none() {
        eprintln!(
            "--- {} (0s) ---\n{refused}\n--- {} (1s) ---\n{killed}",
            case.list, case.list
        );
    }
    (zero, kill)
}

fn check(dir: &Path, cases: &[Case]) {
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    let script = dir.join("scripts/slow.sh");
    anodizer_core::test_helpers::fake_tool::write_executable_script(&script, "exec sleep 30\n");
    let base: Value =
        serde_yaml_ng::from_str(&std::fs::read_to_string(dir.join(".anodizer.yaml")).unwrap())
            .unwrap();
    let mut wrong = Vec::new();
    for case in cases {
        let (zero, kill) = keys_named(dir, &base, case);
        let want = Some(case.key.to_string());
        if zero != want || kill != want {
            wrong.push(format!(
                "{}: want {}, load names {zero:?}, kill names {kill:?}",
                case.list, case.key
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A failing build hook, so the run reaches its `on_error` hooks.
const FAIL_BUILD: (&str, &str) = ("crates[0].builds[0].hooks.pre", "[\"false\"]");

#[test]
fn a_single_crate_hook_killed_at_its_limit_names_its_config_key() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    common::bootstrap_minimal_cargo_repo(dir, "hookkeys");
    common::run_git(dir, &["tag", "v0.1.0"]);
    std::fs::write(dir.join("README"), "x\n").unwrap();
    common::run_git(dir, &["add", "-A"]);
    common::run_git(dir, &["commit", "-q", "-m", "fix: touch"]);
    let tag_template: &[(&str, &str)] = &[("crates[0].tag_template", "\"v{{ .Version }}\"")];
    check(
        dir,
        &[
            Case {
                list: "before.hooks",
                quick: true,
                key: "before.hooks[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "after.hooks",
                quick: true,
                key: "after.hooks[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "always.hooks",
                quick: true,
                key: "always.hooks[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "on_error.hooks",
                quick: true,
                key: "on_error.hooks[1].timeout",
                extra: &[FAIL_BUILD],
                args: RELEASE,
            },
            Case {
                list: "crates[0].before.hooks",
                quick: true,
                key: "crates[0].before.hooks[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "crates[0].after.hooks",
                quick: true,
                key: "crates[0].after.hooks[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "before_publish.hooks",
                quick: true,
                key: "before_publish.hooks[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "crates[0].before_publish.hooks",
                quick: true,
                key: "crates[0].before_publish.hooks[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "crates[0].builds[0].hooks.pre",
                quick: true,
                key: "crates[0].builds[0].hooks.pre[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "crates[0].builds[0].hooks.post",
                quick: true,
                key: "crates[0].builds[0].hooks.post[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "defaults.builds.hooks.pre",
                quick: false,
                key: "defaults.builds.hooks.pre[0].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "crates[0].archives[0].hooks.before",
                quick: true,
                key: "crates[0].archives[0].hooks.before[1].timeout",
                extra: &[("crates[0].archives", "[{}]")],
                args: RELEASE,
            },
            Case {
                list: "crates[0].archives[0].hooks.after",
                quick: true,
                key: "crates[0].archives[0].hooks.after[1].timeout",
                extra: &[("crates[0].archives", "[{}]")],
                args: RELEASE,
            },
            Case {
                list: "tag.tag_pre_hooks",
                quick: true,
                key: "tag.tag_pre_hooks[1].timeout",
                extra: tag_template,
                args: TAG,
            },
            Case {
                list: "tag.tag_post_hooks",
                quick: true,
                key: "tag.tag_post_hooks[1].timeout",
                extra: tag_template,
                args: TAG,
            },
        ],
    );
}

/// A cargo workspace of two binaries, `a` and `b`, under one version, with
/// `config` as its `.anodizer.yaml` (`{host}` stands for the host triple).
fn two_crate_repo(dir: &Path, config: &str) {
    let write = |path: &str, text: &str| {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    for name in ["a", "b"] {
        write(
            &format!("crates/{name}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion.workspace = true\nedition.workspace = true\n\n[[bin]]\nname = \"{name}\"\npath = \"src/main.rs\"\n"
            ),
        );
        write(&format!("crates/{name}/src/main.rs"), "fn main() {}\n");
    }
    write(
        ".anodizer.yaml",
        &config.replace("{host}", &common::host_triple()),
    );
    common::run_git(dir, &["init", "-q", "-b", "master"]);
    common::run_git(dir, &["add", "-A"]);
    common::run_git(dir, &["commit", "-q", "-m", "init"]);
}

#[test]
fn a_lockstep_hook_killed_at_its_limit_names_its_config_key() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    two_crate_repo(
        dir,
        r#"crates:
  - name: a
    path: crates/a
    tag_template: "v{{ Version }}"
    builds: [{ id: a, binary: a, targets: ["{host}"] }]
  - name: b
    path: crates/b
    tag_template: "v{{ Version }}"
    builds: [{ id: b, binary: b, targets: ["{host}"] }]
"#,
    );
    check(
        dir,
        &[
            Case {
                list: "crates[1].before.hooks",
                quick: true,
                key: "crates[1].before.hooks[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "crates[1].after.hooks",
                quick: true,
                key: "crates[1].after.hooks[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "crates[1].before_publish.hooks",
                quick: true,
                key: "crates[1].before_publish.hooks[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "crates[1].builds[0].hooks.pre",
                quick: true,
                key: "crates[1].builds[0].hooks.pre[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "crates[1].archives[0].hooks.after",
                quick: true,
                key: "crates[1].archives[0].hooks.after[1].timeout",
                extra: &[("crates[1].archives", "[{}]")],
                args: RELEASE,
            },
            Case {
                list: "defaults.builds.hooks.post",
                quick: false,
                key: "defaults.builds.hooks.post[0].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "before.hooks",
                quick: true,
                key: "before.hooks[1].timeout",
                extra: &[],
                args: RELEASE,
            },
        ],
    );
}

#[test]
fn a_per_crate_hook_killed_at_its_limit_names_its_config_key() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    two_crate_repo(
        dir,
        r#"workspaces:
  - name: wa
    crates:
      - name: a
        path: crates/a
        tag_template: "a-v{{ Version }}"
        builds: [{ id: a, binary: a, targets: ["{host}"] }]
  - name: wb
    crates:
      - name: b
        path: crates/b
        tag_template: "b-v{{ Version }}"
        builds: [{ id: b, binary: b, targets: ["{host}"] }]
"#,
    );
    check(
        dir,
        &[
            Case {
                list: "workspaces[1].crates[0].before.hooks",
                quick: true,
                key: "workspaces[1].crates[0].before.hooks[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "workspaces[1].crates[0].after.hooks",
                quick: true,
                key: "workspaces[1].crates[0].after.hooks[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "workspaces[1].crates[0].before_publish.hooks",
                quick: true,
                key: "workspaces[1].crates[0].before_publish.hooks[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "workspaces[1].crates[0].builds[0].hooks.pre",
                quick: true,
                key: "workspaces[1].crates[0].builds[0].hooks.pre[1].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "workspaces[0].crates[0].archives[0].hooks.before",
                quick: true,
                key: "workspaces[0].crates[0].archives[0].hooks.before[1].timeout",
                extra: &[("workspaces[0].crates[0].archives", "[{}]")],
                args: RELEASE,
            },
            Case {
                list: "defaults.builds.hooks.pre",
                quick: false,
                key: "defaults.builds.hooks.pre[0].timeout",
                extra: &[],
                args: RELEASE,
            },
            Case {
                list: "after.hooks",
                quick: true,
                key: "after.hooks[1].timeout",
                extra: &[],
                args: RELEASE,
            },
        ],
    );
}
