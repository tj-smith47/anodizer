//! Cargo package fixtures cargo itself accepts.
//!
//! The Cargo workspace is read through `cargo metadata`, and cargo refuses a
//! package that has no target (`no targets specified in the manifest`). A
//! fixture that writes only a `Cargo.toml` with a `[package]` table is then
//! refused where a real project is read, so every package a test writes
//! gets an empty `src/lib.rs` when it names no target of its own.

use std::path::Path;

/// Writes `body` as the manifest at `path`, creating its directory, and
/// gives a package with no target an empty `src/lib.rs`.
pub fn write_manifest(path: &Path, body: &str) {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).expect("create the manifest's directory");
    }
    std::fs::write(path, body).expect("write the manifest");
    give_package_a_target(path);
}

/// Gives every package manifest under `root` that names no target an empty
/// `src/lib.rs`, skipping `target/` and `.git/`.
pub fn give_every_package_a_target(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if name != "target" && name != ".git" {
                give_every_package_a_target(&path);
            }
        } else if name == "Cargo.toml" {
            give_package_a_target(&path);
        }
    }
}

fn give_package_a_target(manifest: &Path) {
    let Ok(body) = std::fs::read_to_string(manifest) else {
        return;
    };
    let is_package = body.lines().any(|l| l.trim() == "[package]");
    let names_a_target = body.lines().any(|l| {
        let l = l.trim();
        l == "[lib]" || l == "[[bin]]"
    });
    let Some(dir) = manifest.parent() else {
        return;
    };
    let src = dir.join("src");
    if !is_package || names_a_target || src.join("lib.rs").exists() || src.join("main.rs").exists()
    {
        return;
    }
    std::fs::create_dir_all(&src).expect("create src");
    std::fs::write(src.join("lib.rs"), "").expect("write src/lib.rs");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_package_gets_a_target_and_a_virtual_manifest_or_one_with_a_target_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_manifest(
            &root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"a\", \"b\"]\n",
        );
        write_manifest(&root.join("a/Cargo.toml"), "[package]\nname = \"a\"\n");
        std::fs::create_dir_all(root.join("b/src")).unwrap();
        std::fs::write(root.join("b/src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("b/Cargo.toml"), "[package]\nname = \"b\"\n").unwrap();
        std::fs::create_dir_all(root.join("c")).unwrap();
        std::fs::write(root.join("c/Cargo.toml"), "[package]\nname = \"c\"\n").unwrap();
        give_every_package_a_target(root);
        assert!(!root.join("src").exists());
        assert!(root.join("a/src/lib.rs").exists());
        assert!(!root.join("b/src/lib.rs").exists());
        assert!(root.join("c/src/lib.rs").exists());
    }
}
