use super::*;
use std::cell::Cell;
use std::path::PathBuf;

fn answer_naming(members: &[PathBuf]) -> CargoMetadata {
    let root = members[0].parent().unwrap().parent().unwrap();
    let packages: Vec<_> = members
        .iter()
        .map(|m| serde_json::json!({ "manifest_path": m }))
        .collect();
    CargoMetadata::Read(
        serde_json::to_vec(&serde_json::json!({ "packages": packages, "workspace_root": root }))
            .unwrap(),
    )
}

fn workspace() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = crate::path_util::canonicalize(tmp.path()).unwrap();
    std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"a\"]\n").unwrap();
    std::fs::create_dir_all(root.join("a")).unwrap();
    let member = root.join("a").join("Cargo.toml");
    std::fs::write(&member, "[package]\nname = \"a\"\nversion = \"1.0.0\"\n").unwrap();
    (tmp, root.join("Cargo.toml"), member)
}

#[test]
fn a_manifest_rewritten_while_cargo_reads_it_is_asked_again() {
    let (_tmp, root_manifest, member) = workspace();
    let calls = Cell::new(0);
    let ask = |_: &Path| {
        calls.set(calls.get() + 1);
        if calls.get() == 2 {
            std::fs::write(&member, "[package]\nname = \"a\"\nversion = \"1.0.1\"\n").unwrap();
        }
        Ok(answer_naming(std::slice::from_ref(&member)))
    };
    // The first run names a member not read before it, so cargo is asked
    // again with the member read first; that run sees the member rewritten.
    remembered_or_asked(&root_manifest, ask).unwrap();
    assert_eq!(calls.get(), 2);
    // The answer was paired with the bytes from before the rewrite, so the
    // next read does not take it as current.
    remembered_or_asked(&root_manifest, ask).unwrap();
    assert_eq!(
        calls.get(),
        3,
        "the answer read over a rewrite was taken as current"
    );
    // Nothing changed since the third run: it is remembered, for the member too.
    remembered_or_asked(&root_manifest, ask).unwrap();
    remembered_or_asked(&member, ask).unwrap();
    assert_eq!(calls.get(), 3);
}

#[test]
fn an_unchanged_workspace_is_asked_once_and_again_after_a_bump() {
    let (_tmp, root_manifest, member) = workspace();
    let calls = Cell::new(0);
    let ask = |_: &Path| {
        calls.set(calls.get() + 1);
        Ok(answer_naming(std::slice::from_ref(&member)))
    };
    remembered_or_asked(&member, ask).unwrap();
    let first = calls.get();
    assert!((1..=MEMO_ATTEMPTS).contains(&first), "{first} runs");
    remembered_or_asked(&member, ask).unwrap();
    remembered_or_asked(&root_manifest, ask).unwrap();
    assert_eq!(calls.get(), first);
    std::fs::write(&member, "[package]\nname = \"a\"\nversion = \"2.0.0\"\n").unwrap();
    remembered_or_asked(&member, ask).unwrap();
    assert_eq!(
        calls.get(),
        first + 1,
        "a bump is read with one run, its members known"
    );
}
