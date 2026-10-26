//! `release --split` followed by `release --merge` in one `dist/` must
//! round-trip whatever target-selection flags the split leg ran with.
//!
//! The split leg names its shard directory after the resolved partial
//! target (`dist/linux/` for a host build under `partial.by: os`, but
//! `dist/<triple>/` when `--single-target` or `TARGET=` selects an exact
//! triple), while `matrix.json` is keyed on the configured `partial.by`
//! axis. The merge leg must identify each shard by the targets it built,
//! through the same key function that wrote the matrix, so the two flag
//! combinations reconcile identically.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

mod common;

use std::path::Path;

use common::{bootstrap_minimal_cargo_repo, host_triple, tool_on_path};

fn run_anodizer(dir: &Path, args: &[&str]) -> std::process::Output {
    anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .args(args)
        .current_dir(dir)
        .env_remove("TARGET")
        .env_remove("ANODIZER_OS")
        .env_remove("ANODIZER_ARCH")
        .env_remove("GGOOS")
        .env_remove("GGOARCH")
        .env_remove("COSIGN_KEY")
        .env_remove("GPG_PRIVATE_KEY")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("ANODIZER_GITHUB_TOKEN")
        .output()
        .expect("invoke anodizer")
}

/// Split with `split_flags`, then merge, asserting the shard ended up under
/// `expected_subdir` and the merge loaded it.
fn split_then_merge(split_flags: &[&str], expected_subdir: &str) {
    split_then_merge_expecting(
        split_flags,
        expected_subdir,
        "loaded 1 artifact from 1 context",
    );
}

/// [`split_then_merge`] with the merge's expected load line spelled out, for
/// a shard that produces no artifact.
fn split_then_merge_expecting(split_flags: &[&str], expected_subdir: &str, loaded_line: &str) {
    if !tool_on_path("cargo") {
        eprintln!("skipping: cargo not on PATH");
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), "rt");

    let mut args = vec!["release", "--snapshot", "--split"];
    args.extend_from_slice(split_flags);
    let split = run_anodizer(tmp.path(), &args);
    let split_err = String::from_utf8_lossy(&split.stderr);
    assert!(
        split.status.success(),
        "release --split {split_flags:?} failed:\n{split_err}"
    );
    let context = tmp
        .path()
        .join("dist")
        .join(expected_subdir)
        .join("context.json");
    assert!(
        context.is_file(),
        "split {split_flags:?} must write dist/{expected_subdir}/context.json:\n{split_err}"
    );
    assert!(tmp.path().join("dist/matrix.json").is_file());

    let merge = run_anodizer(tmp.path(), &["release", "--snapshot", "--merge"]);
    let merge_err = String::from_utf8_lossy(&merge.stderr);
    assert!(
        merge.status.success(),
        "release --merge after --split {split_flags:?} failed:\n{merge_err}"
    );
    assert!(
        merge_err.contains(loaded_line),
        "merge must load the shard written by --split {split_flags:?}:\n{merge_err}"
    );
    assert!(
        !merge_err.contains("split-worker manifest mismatch"),
        "{merge_err}"
    );
}

#[test]
fn split_then_merge_round_trips_a_host_shard() {
    // Under the default `partial.by: os` a host build shards by OS name.
    let (os, _) = anodizer_core::target::map_target(&host_triple());
    split_then_merge(&[], &os);
}

#[test]
fn split_then_merge_round_trips_a_single_target_shard() {
    let triple = host_triple();
    split_then_merge(&["--single-target"], &triple);
}

/// A `--split --skip=build` shard writes a context that holds no artifact.
/// The merge must still count it as the worker the matrix dispatched, not
/// report the shard missing.
#[test]
fn split_then_merge_round_trips_a_shard_that_built_nothing() {
    let (os, _) = anodizer_core::target::map_target(&host_triple());
    split_then_merge_expecting(&["--skip=build"], &os, "loaded 0 artifacts from 1 context");
}

/// A `--split --dry-run` shard creates no shard directory, copies no
/// binary and writes no `context.json` or `matrix.json`, so the next real
/// run finds dist empty. A real split runs first so the binary the dry-run
/// build registers exists on disk.
#[test]
fn a_dry_run_split_writes_nothing_into_dist() {
    if !tool_on_path("cargo") {
        eprintln!("skipping: cargo not on PATH");
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), "rt");
    let real = run_anodizer(tmp.path(), &["release", "--snapshot", "--split"]);
    assert!(
        real.status.success(),
        "release --split failed:\n{}",
        String::from_utf8_lossy(&real.stderr)
    );
    std::fs::remove_dir_all(tmp.path().join("dist")).unwrap();

    let split = run_anodizer(
        tmp.path(),
        &["release", "--snapshot", "--split", "--dry-run"],
    );
    let split_err = String::from_utf8_lossy(&split.stderr);
    assert!(
        split.status.success(),
        "release --split --dry-run failed:\n{split_err}"
    );
    assert!(
        split_err.contains("(dry-run) would write"),
        "the dry run must name what it would write:\n{split_err}"
    );
    let dist = tmp.path().join("dist");
    let left: Vec<String> = match std::fs::read_dir(&dist) {
        Ok(entries) => entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != "config.yaml")
            .collect(),
        Err(_) => Vec::new(),
    };
    assert!(
        left.is_empty(),
        "a dry run left {left:?} in dist:\n{split_err}"
    );
}

/// The dry-run pair quoted under "Dry run" on the split-merge page is what
/// the two commands print: the split names what it would write above its
/// Summary, and a dry-run merge after it refuses with the quoted error,
/// since a dry-run split writes no shard.
#[test]
fn the_dry_run_pair_quoted_in_the_split_merge_docs_is_what_the_commands_print() {
    if !tool_on_path("cargo") {
        eprintln!("skipping: cargo not on PATH");
        return;
    }
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/split-merge.md");
    let quoted_plan: Vec<&str> = page
        .lines()
        .filter(|l| l.contains("(dry-run) would write"))
        .map(str::trim)
        .collect();
    assert_eq!(
        quoted_plan.len(),
        1,
        "the page quotes one dry-run split line"
    );
    let quoted_errors: Vec<&str> = page
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("Error "))
        .collect();
    assert_eq!(quoted_errors.len(), 1, "the page quotes one Error line");

    let tmp = tempfile::TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), "rt");
    let as_quoted = |text: &[u8]| -> Vec<String> {
        String::from_utf8_lossy(text)
            .lines()
            .map(|l| {
                l.replace('\\', "/")
                    .replace(&host_triple(), "x86_64-unknown-linux-gnu")
            })
            .collect()
    };
    let split = run_anodizer(
        tmp.path(),
        &[
            "release",
            "--snapshot",
            "--split",
            "--single-target",
            "--dry-run",
        ],
    );
    let split_lines = as_quoted(&split.stderr);
    assert!(split.status.success(), "{split_lines:#?}");
    let plan = split_lines
        .iter()
        .position(|l| l.trim() == quoted_plan[0])
        .unwrap_or_else(|| panic!("no line {:?} in {split_lines:#?}", quoted_plan[0]));
    let summary = split_lines
        .iter()
        .position(|l| l.trim() == "Summary")
        .unwrap_or_else(|| panic!("no Summary in {split_lines:#?}"));
    assert!(
        plan < summary,
        "the plan line prints above the Summary: {split_lines:#?}"
    );

    let merge = run_anodizer(tmp.path(), &["continue", "--merge", "--dry-run"]);
    let merge_lines = as_quoted(&merge.stderr);
    assert!(!merge.status.success(), "{merge_lines:#?}");
    let errors: Vec<&str> = merge_lines
        .iter()
        .filter_map(|l| l.trim_start().strip_prefix("Error "))
        .collect();
    assert_eq!(errors, quoted_errors, "{merge_lines:#?}");
}
