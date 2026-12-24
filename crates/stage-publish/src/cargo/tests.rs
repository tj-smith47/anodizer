//! Unit and integration tests for the cargo publisher.

// path-stubs: cargo — the EnvGuard swaps below put a hand-built `cargo` on PATH

// Tests

use super::*;

/// Literal `version = "X.Y.Z"` in [package] is read verbatim.
#[test]
fn read_cargo_toml_version_literal_in_package() {
    let dir = tempfile::tempdir().expect("tempdir");
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &dir.path().join("Cargo.toml"),
        "[package]\nname = \"foo\"\nversion = \"1.2.3\"\n",
    );
    assert_eq!(
        read_cargo_toml_version(dir.path().to_str().unwrap()),
        Some("1.2.3".into())
    );
}

/// `version.workspace = true` resolves via the workspace root's
/// `[workspace.package].version`. Without this resolution the
/// publish path falls back to the release-context version, which
/// is wrong for any multi-cadence workspace.
#[test]
fn read_cargo_toml_version_workspace_dot_form() {
    let ws_root = tempfile::tempdir().expect("tempdir");
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &ws_root.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/leaf\"]\n\n[workspace.package]\nversion = \"4.5.6\"\n",
    );
    let leaf = ws_root.path().join("crates").join("leaf");
    std::fs::create_dir_all(&leaf).unwrap();
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &leaf.join("Cargo.toml"),
        "[package]\nname = \"leaf\"\nversion.workspace = true\n",
    );
    assert_eq!(
        read_cargo_toml_version(leaf.to_str().unwrap()),
        Some("4.5.6".into())
    );
}

/// `version = { workspace = true }` (inline-table form) resolves
/// the same way as the dotted form.
#[test]
fn read_cargo_toml_version_workspace_inline_table_form() {
    let ws_root = tempfile::tempdir().expect("tempdir");
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &ws_root.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"leaf\"]\n[workspace.package]\nversion = \"0.9.0\"\n",
    );
    let leaf = ws_root.path().join("leaf");
    std::fs::create_dir_all(&leaf).unwrap();
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &leaf.join("Cargo.toml"),
        "[package]\nname = \"leaf\"\nversion = { workspace = true }\n",
    );
    assert_eq!(
        read_cargo_toml_version(leaf.to_str().unwrap()),
        Some("0.9.0".into())
    );
}

/// No version anywhere yields None (publish path falls back to the
/// release-context version, preserving prior behavior for
/// version-less manifests).
#[test]
fn read_cargo_toml_version_returns_none_when_absent() {
    let dir = tempfile::tempdir().expect("tempdir");
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &dir.path().join("Cargo.toml"),
        "[package]\nname = \"x\"\n",
    );
    assert_eq!(read_cargo_toml_version(dir.path().to_str().unwrap()), None);
}

#[test]
fn test_topo_sort_simple() {
    let order = vec![
        ("cfgd-core".to_string(), vec![]),
        ("cfgd".to_string(), vec!["cfgd-core".to_string()]),
    ];
    let sorted = topological_sort(&order);
    assert_eq!(sorted, vec!["cfgd-core", "cfgd"]);
}

#[test]
fn test_topo_sort_no_deps() {
    let order = vec![("a".to_string(), vec![]), ("b".to_string(), vec![])];
    let sorted = topological_sort(&order);
    assert_eq!(sorted.len(), 2);
}

#[test]
fn test_publish_command_default() {
    // No config block — historical behaviour preserved (--allow-dirty on).
    let cmd = publish_command("my-crate", None);
    assert_eq!(
        cmd,
        vec![
            "cargo".to_string(),
            "publish".to_string(),
            "-p".to_string(),
            "my-crate".to_string(),
            "--allow-dirty".to_string(),
        ]
    );
}

#[test]
fn test_publish_command_full_flag_set() {
    let cfg = CargoPublishConfig {
        registry: Some("alt-registry".to_string()),
        index: Some("https://example.com/idx".to_string()),
        no_verify: Some(true),
        allow_dirty: Some(true),
        features: Some(vec!["a".to_string(), "b".to_string()]),
        all_features: Some(true),
        no_default_features: Some(true),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        target_dir: Some(std::path::PathBuf::from("/tmp/td")),
        jobs: Some(4),
        keep_going: Some(true),
        manifest_path: Some(std::path::PathBuf::from("./Cargo.toml")),
        locked: Some(true),
        offline: Some(true),
        frozen: Some(true),
        ..Default::default()
    };
    let cmd = publish_command("my-crate", Some(&cfg));

    // Helper: assert the flag is present and (for value-bearing flags)
    // the immediately-next argv slot holds the expected value. Catches
    // bugs where two adjacent flag/value pairs swap.
    let assert_value = |flag: &str, expected: &str| {
        let pos = cmd
            .iter()
            .position(|s| s == flag)
            .unwrap_or_else(|| panic!("missing flag {flag}: {cmd:?}"));
        assert_eq!(
            cmd[pos + 1],
            expected,
            "{flag} value mismatch (full cmd: {cmd:?})"
        );
    };
    let assert_present = |flag: &str| {
        assert!(
            cmd.iter().any(|s| s == flag),
            "missing flag {flag}: {cmd:?}"
        );
    };

    // Value-bearing flags — assert flag + adjacent value at pos+1.
    assert_value("--registry", "alt-registry");
    assert_value("--index", "https://example.com/idx");
    assert_value("--features", "a,b"); // features are comma-joined
    assert_value("--target", "x86_64-unknown-linux-gnu");
    assert_value("--target-dir", "/tmp/td");
    assert_value("--jobs", "4");
    assert_value("--manifest-path", "./Cargo.toml");

    // Boolean flags — only need to assert presence (no following value).
    for flag in [
        "--no-verify",
        "--allow-dirty",
        "--all-features",
        "--no-default-features",
        "--keep-going",
        "--locked",
        "--offline",
        "--frozen",
    ] {
        assert_present(flag);
    }
}

#[test]
fn test_publish_command_allow_dirty_explicit_false() {
    let cfg = CargoPublishConfig {
        allow_dirty: Some(false),
        ..Default::default()
    };
    let cmd = publish_command("my-crate", Some(&cfg));
    assert!(
        !cmd.iter().any(|s| s == "--allow-dirty"),
        "explicit allow_dirty=false should suppress the flag: {cmd:?}"
    );
}

fn crate_with_deps(name: &str, deps: &[&str]) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        depends_on: Some(deps.iter().map(|s| s.to_string()).collect()),
        ..Default::default()
    }
}

#[test]
fn test_expand_transitive_deps_includes_direct_dep() {
    // --crate cfgd should expand to [cfgd, cfgd-core] so cfgd-core
    // gets published before cfgd tries to reference it on crates.io.
    let crates = vec![
        crate_with_deps("cfgd-core", &[]),
        crate_with_deps("cfgd", &["cfgd-core"]),
    ];
    let selection = vec!["cfgd".to_string()];
    let expanded = expand_with_transitive_deps(&crates, &selection);
    assert!(expanded.contains(&"cfgd".to_string()));
    assert!(expanded.contains(&"cfgd-core".to_string()));
    assert_eq!(expanded.len(), 2);
}

#[test]
fn test_expand_transitive_deps_chains_through_multiple_levels() {
    let crates = vec![
        crate_with_deps("a", &[]),
        crate_with_deps("b", &["a"]),
        crate_with_deps("c", &["b"]),
    ];
    let expanded = expand_with_transitive_deps(&crates, &["c".to_string()]);
    assert!(expanded.contains(&"a".to_string()));
    assert!(expanded.contains(&"b".to_string()));
    assert!(expanded.contains(&"c".to_string()));
}

#[test]
fn test_expand_transitive_deps_dedupes_shared_ancestors() {
    // diamond: d depends on both b and c, which both depend on a.
    let crates = vec![
        crate_with_deps("a", &[]),
        crate_with_deps("b", &["a"]),
        crate_with_deps("c", &["a"]),
        crate_with_deps("d", &["b", "c"]),
    ];
    let expanded = expand_with_transitive_deps(&crates, &["d".to_string()]);
    assert_eq!(
        expanded.len(),
        4,
        "expected all 4 crates once: {:?}",
        expanded
    );
}

#[test]
fn test_expand_transitive_deps_ignores_external_deps() {
    // Deps on names not present in the config (i.e. external crates.io
    // crates) are silently dropped — cargo verifies them against the
    // real registry, not this workspace.
    let crates = vec![crate_with_deps("cfgd", &["cfgd-core", "serde"])];
    let expanded = expand_with_transitive_deps(&crates, &["cfgd".to_string()]);
    assert!(expanded.contains(&"cfgd".to_string()));
    // cfgd-core isn't in the config, so it won't appear
    assert!(!expanded.contains(&"cfgd-core".to_string()));
    assert!(!expanded.contains(&"serde".to_string()));
}

// crates.io idempotency (C-new-11 / C-new-13)
//
// The hash-match short-circuit in publish_to_cargo (cf. cargo.rs
// ~line 489) avoids redundant `cargo publish` calls — and the bogus
// 422-with-stale-bytes problem they create — when the version already
// exists on crates.io and the local .crate cksum matches the index. The
// tests below check (a) the sparse-index URL shape, matching the path
// cargo itself uses, and (b) the JSONL parser, which must keep treating
// "version present, no cksum" as a fall-back-to-skip rather than a
// silently-missed publish.

/// Sparse-index URL must follow the cargo registry layout:
/// 1-char names live under `/1/<name>`, 2-char under `/2/<name>`,
/// 3-char under `/3/<first>/<name>`, 4+ under `/<first2>/<next2>/<name>`.
/// A mismatch here queries a URL that always 404s, which silently re-publishes
/// every release.
#[test]
fn test_sparse_index_url_shape() {
    // The base is env-overridable for hermetic tests, so this one checks the
    // production spelling with the override removed and the env mutex held.
    let _env = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _base =
        anodizer_core::test_helpers::env::EnvGuard::remove("ANODIZER_TEST_CRATES_IO_INDEX_BASE");
    // 1-char crate name.
    assert_eq!(sparse_index_url("a"), "https://index.crates.io/1/a");
    // 2-char.
    assert_eq!(sparse_index_url("ab"), "https://index.crates.io/2/ab");
    // 3-char — `/3/<first>/<name>`.
    assert_eq!(sparse_index_url("abc"), "https://index.crates.io/3/a/abc");
    // 4-char — `/<first2>/<next2>/<name>`.
    assert_eq!(
        sparse_index_url("abcd"),
        "https://index.crates.io/ab/cd/abcd"
    );
    // Real-world case (5+ char): `cfgd-core`.
    assert_eq!(
        sparse_index_url("cfgd-core"),
        "https://index.crates.io/cf/gd/cfgd-core"
    );
    // Uppercase normalises to lowercase per cargo registry spec.
    assert_eq!(
        sparse_index_url("MyTool"),
        "https://index.crates.io/my/to/mytool"
    );
}

/// Parser returns the cksum only when a line matches the requested
/// version; mismatched-version lines and absent fields short-circuit
/// to None/empty respectively.
#[test]
fn test_parse_index_cksum_for_version_matches_requested_version() {
    // Two versions on the index; only 1.2.3's cksum should come back.
    let body = r#"{"name":"foo","vers":"1.2.2","cksum":"old","yanked":false}
{"name":"foo","vers":"1.2.3","cksum":"newhash","yanked":false}
{"name":"foo","vers":"1.2.4","cksum":"newer","yanked":false}"#;
    assert_eq!(
        parse_index_cksum_for_version(body, "1.2.3"),
        Some("newhash".to_string())
    );
}

#[test]
fn test_parse_index_cksum_for_version_returns_none_when_absent() {
    // Index has 1.2.2 but caller asked for 1.2.3 — must return None so
    // publish_to_cargo proceeds with the publish.
    let body = r#"{"name":"foo","vers":"1.2.2","cksum":"old","yanked":false}"#;
    assert_eq!(parse_index_cksum_for_version(body, "1.2.3"), None);
}

#[test]
fn test_parse_index_cksum_for_version_empty_string_when_cksum_missing() {
    // Index entry has the requested version but no `cksum` field
    // (malformed/legacy entry). Returning Some("") signals "present but
    // drift undetectable" so the caller falls back to the historical
    // skip behaviour rather than mis-treating it as "not published".
    let body = r#"{"name":"foo","vers":"1.2.3","yanked":false}"#;
    assert_eq!(
        parse_index_cksum_for_version(body, "1.2.3"),
        Some(String::new())
    );
}

#[test]
fn test_parse_index_cksum_for_version_empty_body() {
    // Defensive: an empty/whitespace body parses to None (the function
    // is invoked after a 200-OK status but before further validation,
    // so a malformed body must not panic).
    assert_eq!(parse_index_cksum_for_version("", "1.0.0"), None);
    assert_eq!(parse_index_cksum_for_version("   \n  ", "1.0.0"), None);
}

#[test]
fn test_parse_index_cksum_for_version_skips_garbage_lines() {
    // A non-JSON line in the middle must not abort the scan — cargo's
    // own client tolerates trailing newlines and similar.
    let body = "not-json\n{\"name\":\"foo\",\"vers\":\"1.2.3\",\"cksum\":\"abcd\"}\n";
    assert_eq!(
        parse_index_cksum_for_version(body, "1.2.3"),
        Some("abcd".to_string())
    );
}

// content-vs-version guard decision unit tests

/// Build an in-memory `.crate` tarball (a gzip-compressed tar) with the
/// given `(in-tar path, content)` entries — for `crates_equal_modulo_vcs`
/// and `decide_already_published` fixtures that need real archive bytes
/// rather than opaque cksum labels.
fn make_crate_tarball(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write as _;

    let mut builder = tar::Builder::new(Vec::new());
    for (path, content) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, path, *content)
            .expect("append tar entry");
    }
    let tar_bytes = builder.into_inner().expect("finish tar");
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar_bytes).expect("gzip write");
    gz.finish().expect("gzip finish")
}

/// Like [`make_crate_tarball`] but writes each entry's path directly into
/// the header's raw name bytes instead of going through
/// `tar::Builder::append_data`. `append_data` normalizes the path via
/// `tar`'s `copy_path_into_inner`, which deliberately drops a leading
/// `./` (`Component::CurDir`) — so it can't produce the `./`-prefixed
/// root entry the leading-CurDir hardening test below needs to prove
/// against. `tar::Builder::append` (unlike `append_data`) writes the
/// header as-is with no path processing.
fn make_crate_tarball_raw_paths(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write as _;

    let mut builder = tar::Builder::new(Vec::new());
    for (path, content) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        let path_bytes = path.as_bytes();
        let name_slot = &mut header.as_old_mut().name;
        assert!(
            path_bytes.len() < name_slot.len(),
            "raw path fixture '{path}' too long for the tar header name field"
        );
        name_slot[..path_bytes.len()].copy_from_slice(path_bytes);
        header.set_cksum();
        builder
            .append(&header, *content)
            .expect("append raw tar entry");
    }
    let tar_bytes = builder.into_inner().expect("finish tar");
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar_bytes).expect("gzip write");
    gz.finish().expect("gzip finish")
}

/// Minimal `.cargo_vcs_info.json` body: `{"git":{"sha1":"<sha>"},"path_in_vcs":"<vcs_path>"}`.
fn vcs_info_json(sha1: &str, path_in_vcs: &str) -> Vec<u8> {
    format!(r#"{{"git":{{"sha1":"{sha1}"}},"path_in_vcs":"{path_in_vcs}"}}"#).into_bytes()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    anodizer_core::hashing::hex_lower(&sha2::Sha256::digest(bytes))
}

#[test]
fn crates_equal_modulo_vcs_identical_archives_match() {
    let bytes = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("deadbeef", "."),
        ),
    ]);
    let m = crates_equal_modulo_vcs(&bytes, &bytes, false).expect("compare");
    assert!(matches!(m, CrateContentMatch::Equivalent { .. }));
}

#[test]
fn crates_equal_modulo_vcs_differs_only_in_vcs_sha1_matches() {
    let local = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_a", "."),
        ),
    ]);
    let published = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_b", "."),
        ),
    ]);
    let m = crates_equal_modulo_vcs(&local, &published, false).expect("compare");
    assert!(
        matches!(m, CrateContentMatch::Equivalent { .. }),
        "a git.sha1-only delta is a same-source re-cut"
    );
}

/// cargo 1.84+ writes `"dirty": true` into the stamp when it packages a tree
/// under `--allow-dirty`, which the binstall rewrite before a publish makes
/// every binstall crate. The flag says nothing about the packaged sources.
#[test]
fn crates_equal_modulo_vcs_differs_only_in_vcs_dirty_flag_matches() {
    let local = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            br#"{"git":{"sha1":"commit_a"},"path_in_vcs":"."}"#,
        ),
    ]);
    let published = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            br#"{"git":{"sha1":"commit_b","dirty":true},"path_in_vcs":"."}"#,
        ),
    ]);
    let m = crates_equal_modulo_vcs(&local, &published, false).expect("compare");
    assert!(
        matches!(m, CrateContentMatch::Equivalent { .. }),
        "a git.dirty delta beside the commit stamp is a same-source re-cut: {m:?}"
    );
}

#[test]
fn crates_equal_modulo_vcs_differs_in_src_file_reports_path() {
    let local = make_crate_tarball(&[
        ("c-1.0.0/src/lib.rs", b"fn a() {}"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_a", "."),
        ),
    ]);
    let published = make_crate_tarball(&[
        ("c-1.0.0/src/lib.rs", b"fn a() { /* changed */ }"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_a", "."),
        ),
    ]);
    let m = crates_equal_modulo_vcs(&local, &published, false).expect("compare");
    match m {
        CrateContentMatch::Differs(paths) => {
            assert_eq!(paths, vec!["c-1.0.0/src/lib.rs".to_string()]);
        }
        CrateContentMatch::Equivalent { .. } => panic!("a real source edit must be flagged"),
    }
}

#[test]
fn crates_equal_modulo_vcs_differs_in_vcs_non_sha_field_reports_path() {
    let local = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_a", "."),
        ),
    ]);
    let published = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_a", "subdir"),
        ),
    ]);
    let m = crates_equal_modulo_vcs(&local, &published, false).expect("compare");
    match m {
        CrateContentMatch::Differs(paths) => {
            assert_eq!(paths, vec!["c-1.0.0/.cargo_vcs_info.json".to_string()]);
        }
        CrateContentMatch::Equivalent { .. } => {
            panic!("a path_in_vcs change is structural drift, not just the commit stamp")
        }
    }
}

#[test]
fn crates_equal_modulo_vcs_extra_entry_reports_path() {
    let local = make_crate_tarball(&[("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n")]);
    let published = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        ("c-1.0.0/src/extra.rs", b"// only in published"),
    ]);
    let m = crates_equal_modulo_vcs(&local, &published, false).expect("compare");
    match m {
        CrateContentMatch::Differs(paths) => {
            assert_eq!(paths, vec!["c-1.0.0/src/extra.rs".to_string()]);
        }
        CrateContentMatch::Equivalent { .. } => {
            panic!("an entry present in only one archive must be flagged")
        }
    }
}

#[test]
fn crates_equal_modulo_vcs_nested_decoy_is_byte_compared() {
    let local = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_a", "."),
        ),
        (
            "c-1.0.0/tests/data/.cargo_vcs_info.json",
            &vcs_info_json("commit_a", "."),
        ),
    ]);
    let published = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_a", "."),
        ),
        (
            "c-1.0.0/tests/data/.cargo_vcs_info.json",
            &vcs_info_json("commit_b", "."),
        ),
    ]);
    let m = crates_equal_modulo_vcs(&local, &published, false).expect("compare");
    match m {
        CrateContentMatch::Differs(paths) => {
            assert_eq!(
                paths,
                vec!["c-1.0.0/tests/data/.cargo_vcs_info.json".to_string()]
            );
        }
        CrateContentMatch::Equivalent { .. } => {
            panic!("a nested .cargo_vcs_info.json is ordinary source, not the root vcs stamp")
        }
    }
}

#[test]
fn crates_equal_modulo_vcs_root_vcs_info_still_normalized() {
    let local = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_a", "."),
        ),
    ]);
    let published = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_b", "."),
        ),
    ]);
    let m = crates_equal_modulo_vcs(&local, &published, false).expect("compare");
    assert!(
        matches!(m, CrateContentMatch::Equivalent { .. }),
        "the root .cargo_vcs_info.json's git.sha1 is still normalized"
    );
}

#[test]
fn crates_equal_modulo_vcs_root_vcs_info_dot_slash_prefixed_still_normalized() {
    let local = make_crate_tarball_raw_paths(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "./c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_a", "."),
        ),
    ]);
    let published = make_crate_tarball_raw_paths(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "./c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_b", "."),
        ),
    ]);
    let m = crates_equal_modulo_vcs(&local, &published, false).expect("compare");
    assert!(
        matches!(m, CrateContentMatch::Equivalent { .. }),
        "a leading `./` (a CurDir component) must not inflate the root gate's \
             component count and misclassify the crate-root vcs-info as nested source"
    );
}

#[test]
fn crates_equal_modulo_vcs_root_vcs_info_missing_on_one_side_differs() {
    let local = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_a", "."),
        ),
    ]);
    let published = make_crate_tarball(&[("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n")]);
    let m = crates_equal_modulo_vcs(&local, &published, false).expect("compare");
    match m {
        CrateContentMatch::Differs(paths) => {
            assert_eq!(paths, vec!["c-1.0.0/.cargo_vcs_info.json".to_string()]);
        }
        CrateContentMatch::Equivalent { .. } => {
            panic!("a root vcs-info present on only one side is an unambiguous divergence")
        }
    }
}

#[test]
fn targets_crates_io_true_for_default_and_false_for_custom() {
    assert!(targets_crates_io(None), "no cfg ⇒ crates.io");
    assert!(
        targets_crates_io(Some(&CargoPublishConfig::default())),
        "empty cfg ⇒ crates.io"
    );
    let custom_reg = CargoPublishConfig {
        registry: Some("corp".into()),
        ..Default::default()
    };
    assert!(!targets_crates_io(Some(&custom_reg)), "registry= ⇒ custom");
    let custom_idx = CargoPublishConfig {
        index: Some("https://example/index".into()),
        ..Default::default()
    };
    assert!(!targets_crates_io(Some(&custom_idx)), "index= ⇒ custom");
}

/// Fetch closure that panics if invoked — for tests proving a code path
/// never reaches the slow-path download.
fn fetch_panics(_: &str, _: &str) -> Result<Vec<u8>> {
    panic!("fetch_published must not run on this path")
}

#[test]
fn decide_already_published_empty_index_cksum_fails_closed() {
    // An empty cksum on a returned index entry cannot prove content
    // identity. Skipping it would reopen the poison hole, so the guard
    // fails closed WITHOUT invoking the local computer or the fetcher.
    let cfg = CrateConfig::default();
    let log = StageLogger::new("t", anodizer_core::log::Verbosity::Normal);
    let local_panics =
        |_: &str, _: &CrateConfig, _: Option<&CargoPublishConfig>| -> Result<Option<LocalCrate>> {
            panic!("local cksum must not run when index cksum is empty")
        };
    let err = decide_already_published(
        "c",
        "1.0.0",
        "",
        &cfg,
        None,
        false,
        local_panics,
        fetch_panics,
        &log,
    )
    .expect_err("empty cksum ⇒ fail closed, never skip");
    assert!(
        err.to_string().contains("carries no cksum"),
        "actionable empty-cksum error: {err}"
    );
}

#[test]
fn decide_already_published_local_none_fails_closed() {
    // Ok(None) means no local digest for a crates.io-targeting crate — an
    // unverifiable state the main loop should never reach, so the guard
    // refuses to skip rather than silently pass a possibly-drifted version.
    let cfg = CrateConfig::default();
    let log = StageLogger::new("t", anodizer_core::log::Verbosity::Normal);
    let local_none = |_: &str,
                      _: &CrateConfig,
                      _: Option<&CargoPublishConfig>|
     -> Result<Option<LocalCrate>> { Ok(None) };
    let err = decide_already_published(
        "c",
        "1.0.0",
        "abcd",
        &cfg,
        None,
        false,
        local_none,
        fetch_panics,
        &log,
    )
    .expect_err("local None ⇒ fail closed, never skip");
    assert!(
        err.to_string().contains("content identity is unverifiable"),
        "actionable local-None error: {err}"
    );
}

#[test]
fn decide_already_published_match_is_case_insensitive_skip() {
    // Fast path: local sha256 == index cksum (case-insensitive) ⇒ Skip
    // WITHOUT ever invoking the (panicking) fetch closure.
    let cfg = CrateConfig::default();
    let log = StageLogger::new("t", anodizer_core::log::Verbosity::Normal);
    let local = |_: &str, _: &CrateConfig, _: Option<&CargoPublishConfig>| {
        Ok(Some(LocalCrate {
            cksum: "ABCD".to_string(),
            bytes: Vec::new(),
        }))
    };
    let d = decide_already_published(
        "c",
        "1.0.0",
        "abcd",
        &cfg,
        None,
        false,
        local,
        fetch_panics,
        &log,
    )
    .expect("case-insensitive match ⇒ Skip, no download");
    assert_eq!(d, CargoSkipDecision::Skip);
}

#[test]
fn decide_already_published_slow_path_identical_modulo_vcs_skips() {
    // Local sha256 != index cksum (the fast path misses), but the
    // fetched published .crate is identical to the local one except for
    // .cargo_vcs_info.json's git.sha1 — the same-source-re-cut case the
    // whole slow path exists for.
    let local_bytes = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_new", "."),
        ),
    ]);
    let published_bytes = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", b"[package]\nname = \"c\"\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_old", "."),
        ),
    ]);
    let index_cksum = sha256_hex(&published_bytes);
    let local_cksum = sha256_hex(&local_bytes);
    assert_ne!(local_cksum, index_cksum, "fixture must miss the fast path");

    let cfg = CrateConfig::default();
    let log = StageLogger::new("t", anodizer_core::log::Verbosity::Normal);
    let local_bytes_clone = local_bytes.clone();
    let local = move |_: &str, _: &CrateConfig, _: Option<&CargoPublishConfig>| {
        Ok(Some(LocalCrate {
            cksum: local_cksum.clone(),
            bytes: local_bytes_clone.clone(),
        }))
    };
    let published_bytes_clone = published_bytes.clone();
    let fetch = move |_: &str, _: &str| Ok(published_bytes_clone.clone());
    let d = decide_already_published(
        "c",
        "1.0.0",
        &index_cksum,
        &cfg,
        None,
        false,
        local,
        fetch,
        &log,
    )
    .expect("same-source re-cut (vcs-only delta) ⇒ Skip");
    assert_eq!(d, CargoSkipDecision::Skip);
}

#[test]
fn decide_already_published_slow_path_real_drift_hard_fails() {
    // Local sha256 != index cksum, and the fetched published .crate has a
    // GENUINE content difference (not just the vcs stamp) ⇒ hard fail,
    // naming the differing path.
    let local_bytes = make_crate_tarball(&[
        ("c-1.0.0/src/lib.rs", b"fn a() {}"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_a", "."),
        ),
    ]);
    let published_bytes = make_crate_tarball(&[
        ("c-1.0.0/src/lib.rs", b"fn a() { /* poisoned */ }"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_a", "."),
        ),
    ]);
    let index_cksum = sha256_hex(&published_bytes);
    let local_cksum = sha256_hex(&local_bytes);
    assert_ne!(local_cksum, index_cksum, "fixture must miss the fast path");

    let cfg = CrateConfig::default();
    let log = StageLogger::new("t", anodizer_core::log::Verbosity::Normal);
    let local_bytes_clone = local_bytes.clone();
    let local = move |_: &str, _: &CrateConfig, _: Option<&CargoPublishConfig>| {
        Ok(Some(LocalCrate {
            cksum: local_cksum.clone(),
            bytes: local_bytes_clone.clone(),
        }))
    };
    let published_bytes_clone = published_bytes.clone();
    let fetch = move |_: &str, _: &str| Ok(published_bytes_clone.clone());
    let err = decide_already_published(
        "c",
        "1.0.0",
        &index_cksum,
        &cfg,
        None,
        false,
        local,
        fetch,
        &log,
    )
    .expect_err("real content drift ⇒ hard fail");
    let msg = format!("{err:#}");
    assert!(msg.contains("DIFFERENT content"), "{msg}");
    assert!(
        msg.contains("c-1.0.0/src/lib.rs"),
        "error must name the differing path: {msg}"
    );
    // Typed, not just worded: `reconcile()` reports `Diverged` off this
    // downcast, and a real divergence reported as `Unknown` would tell an
    // operator that a version needing a bump was merely unprobeable.
    assert!(
        err.downcast_ref::<super::already_published::ContentDivergence>()
            .is_some(),
        "genuine drift must be typed as ContentDivergence: {msg}"
    );
}

/// The counterpart to the test above: a failure that means "could not
/// verify" must NOT be typed as a divergence, or every unreachable-CDN
/// re-run would be reported to the operator as a version that needs bumping.
#[test]
fn decide_already_published_unverifiable_is_not_typed_as_divergence() {
    let cfg = CrateConfig::default();
    let log = StageLogger::new("t", anodizer_core::log::Verbosity::Normal);
    let local = |_: &str, _: &CrateConfig, _: Option<&CargoPublishConfig>| {
        Ok(Some(LocalCrate {
            cksum: "local_sha".to_string(),
            bytes: Vec::new(),
        }))
    };
    let fetch = |_: &str, _: &str| anyhow::bail!("cdn unreachable");
    let err = decide_already_published(
        "c",
        "1.0.0",
        "index_sha",
        &cfg,
        None,
        false,
        local,
        fetch,
        &log,
    )
    .expect_err("unfetchable published crate ⇒ fail closed");
    assert!(
        err.downcast_ref::<super::already_published::ContentDivergence>()
            .is_none(),
        "an unverifiable result must stay Unknown, not Diverged: {err:#}"
    );
}

#[test]
fn decide_already_published_published_fetch_err_fails_closed() {
    // The fast path misses; fetching the published .crate to run the
    // slow-path comparison fails (network) ⇒ fail closed, never skip a
    // version whose content identity couldn't be confirmed either way.
    let cfg = CrateConfig::default();
    let log = StageLogger::new("t", anodizer_core::log::Verbosity::Normal);
    let local = |_: &str, _: &CrateConfig, _: Option<&CargoPublishConfig>| {
        Ok(Some(LocalCrate {
            cksum: "local_sha".to_string(),
            bytes: Vec::new(),
        }))
    };
    let fetch_err =
        |_: &str, _: &str| -> Result<Vec<u8>> { Err(anyhow::anyhow!("connection refused")) };
    let err = decide_already_published(
        "c",
        "1.0.0",
        "index_sha",
        &cfg,
        None,
        false,
        local,
        fetch_err,
        &log,
    )
    .expect_err("published fetch failure ⇒ fail closed");
    assert!(
        format!("{err:#}").contains("could not be fetched"),
        "{err:#}"
    );
}

#[test]
fn decide_already_published_published_sha_mismatch_fails_closed() {
    // The fast path misses; the fetched "published" bytes don't actually
    // hash to the index cksum — a mismatched download is not a valid
    // comparison basis ⇒ fail closed rather than trust it either way.
    let cfg = CrateConfig::default();
    let log = StageLogger::new("t", anodizer_core::log::Verbosity::Normal);
    let local = |_: &str, _: &CrateConfig, _: Option<&CargoPublishConfig>| {
        Ok(Some(LocalCrate {
            cksum: "local_sha".to_string(),
            bytes: Vec::new(),
        }))
    };
    let fetch = |_: &str, _: &str| Ok(b"not the real published bytes".to_vec());
    let err = decide_already_published(
        "c",
        "1.0.0",
        "index_sha_that_wont_match",
        &cfg,
        None,
        false,
        local,
        fetch,
        &log,
    )
    .expect_err("published-sha mismatch ⇒ fail closed");
    assert!(format!("{err:#}").contains("does NOT match"));
}

/// Normalized lib-only packaged manifest, as `cargo package` writes it
/// (explicit `[lib]`, no `[[bin]]`).
const LIB_ONLY_MANIFEST: &[u8] =
    b"[package]\nname = \"c\"\nversion = \"1.0.0\"\n\n[lib]\npath = \"src/lib.rs\"\n";

/// Normalized packaged manifest carrying an explicit `[[bin]]` target.
const BIN_MANIFEST: &[u8] = b"[package]\nname = \"c\"\nversion = \"1.0.0\"\n\n[[bin]]\nname = \"c\"\npath = \"src/main.rs\"\n";

#[test]
fn changelog_provenance_recorded_matches_marker_and_fails_closed() {
    use anodizer_core::test_helpers::TestContextBuilder;
    let tmp = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = std::process::Command::new("git");
                cmd.args(args)
                    .current_dir(tmp.path())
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
    run(&["init"]);
    run(&["config", "user.email", "t@t.com"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(tmp.path().join("CHANGELOG.md"), "notes").unwrap();
    run(&["add", "."]);
    let msg = format!(
        "chore(release): bump workspace → 1.0.0\n\n{}",
        anodizer_core::git::changelog_regenerated_marker("c", "1.0.0")
    );
    run(&["commit", "-m", &msg]);

    let log = StageLogger::new("t", anodizer_core::log::Verbosity::Normal);
    let ctx = TestContextBuilder::new()
        .project_root(tmp.path().to_path_buf())
        .build();
    let rel = crate_changelog_rel_path(".");
    assert!(changelog_provenance_recorded(
        &ctx, "c", "1.0.0", &rel, &log
    ));
    assert!(!changelog_provenance_recorded(
        &ctx, "c", "1.0.1", &rel, &log
    ));
    // The marker binds to its crate — a sibling at the same version has
    // no provenance of its own.
    assert!(!changelog_provenance_recorded(
        &ctx, "other", "1.0.0", &rel, &log
    ));

    // A later hand-edit makes an unmarked commit the file's last toucher —
    // provenance is withdrawn, the guard reverts to byte-strict.
    std::fs::write(tmp.path().join("CHANGELOG.md"), "notes\nedited").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "docs: tweak changelog"]);
    assert!(!changelog_provenance_recorded(
        &ctx, "c", "1.0.0", &rel, &log
    ));

    // A non-repo project root cannot prove provenance — fail closed.
    let bare = tempfile::tempdir().unwrap();
    let ctx = TestContextBuilder::new()
        .project_root(bare.path().to_path_buf())
        .build();
    assert!(!changelog_provenance_recorded(
        &ctx, "c", "1.0.0", &rel, &log
    ));
}

#[test]
fn crate_changelog_rel_path_handles_root_and_nested_crates() {
    assert_eq!(crate_changelog_rel_path("."), "CHANGELOG.md");
    assert_eq!(crate_changelog_rel_path(""), "CHANGELOG.md");
    assert_eq!(crate_changelog_rel_path("./"), "CHANGELOG.md");
    assert_eq!(
        crate_changelog_rel_path("crates/core"),
        "crates/core/CHANGELOG.md"
    );
    assert_eq!(
        crate_changelog_rel_path("crates/core/"),
        "crates/core/CHANGELOG.md"
    );
}

#[test]
fn decide_already_published_recut_changelog_and_lockfile_skips_with_provenance() {
    // The exact cfgd-crd@0.5.0 scenario: a re-cut of a partially-published
    // workspace release where the published crate and the local re-cut
    // differ in exactly two crate-root files — CHANGELOG.md (regenerated
    // by anodizer, proven by the bump-commit provenance marker) and
    // Cargo.lock (the workspace lockfile moved via an unrelated dependency
    // bump) — on a lib-only crate. Sources identical ⇒ safe idempotent
    // Skip.
    let local_bytes = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", LIB_ONLY_MANIFEST),
        ("c-1.0.0/src/lib.rs", b"fn a() {}"),
        (
            "c-1.0.0/CHANGELOG.md",
            b"# Changelog\n\n## 1.0.0 (re-cut)\n",
        ),
        ("c-1.0.0/Cargo.lock", b"# lockfile v2\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_new", "."),
        ),
    ]);
    let published_bytes = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", LIB_ONLY_MANIFEST),
        ("c-1.0.0/src/lib.rs", b"fn a() {}"),
        ("c-1.0.0/CHANGELOG.md", b"# Changelog\n\n## 1.0.0\n"),
        ("c-1.0.0/Cargo.lock", b"# lockfile v1\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_old", "."),
        ),
    ]);
    let index_cksum = sha256_hex(&published_bytes);
    let local_cksum = sha256_hex(&local_bytes);
    assert_ne!(local_cksum, index_cksum, "fixture must miss the fast path");

    let cfg = CrateConfig::default();
    let log = StageLogger::new("t", anodizer_core::log::Verbosity::Normal);
    let local_bytes_clone = local_bytes.clone();
    let local = move |_: &str, _: &CrateConfig, _: Option<&CargoPublishConfig>| {
        Ok(Some(LocalCrate {
            cksum: local_cksum.clone(),
            bytes: local_bytes_clone.clone(),
        }))
    };
    let published_bytes_clone = published_bytes.clone();
    let fetch = move |_: &str, _: &str| Ok(published_bytes_clone.clone());
    let d = decide_already_published(
        "c",
        "1.0.0",
        &index_cksum,
        &cfg,
        None,
        true,
        local,
        fetch,
        &log,
    )
    .expect("changelog+lockfile-only re-cut of a lib crate ⇒ Skip");
    assert_eq!(d, CargoSkipDecision::Skip);
}

#[test]
fn decide_already_published_changelog_drift_without_provenance_hard_fails() {
    // Same CHANGELOG.md delta, but no bump commit records a
    // changelog-provenance marker for this crate@version: there is no
    // proof anodizer regenerated the file, so the drift is real and the
    // guard must hard-fail, naming the file AND the why. This is also
    // what closes the old any-drift-forgiven hole — an active changelog
    // stage in the current run proves nothing about who wrote the file.
    let local_bytes = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", LIB_ONLY_MANIFEST),
        (
            "c-1.0.0/CHANGELOG.md",
            b"# Changelog\n\n## 1.0.0 (edited)\n",
        ),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_new", "."),
        ),
    ]);
    let published_bytes = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", LIB_ONLY_MANIFEST),
        ("c-1.0.0/CHANGELOG.md", b"# Changelog\n\n## 1.0.0\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_old", "."),
        ),
    ]);
    let index_cksum = sha256_hex(&published_bytes);
    let local_cksum = sha256_hex(&local_bytes);

    let cfg = CrateConfig::default();
    let log = StageLogger::new("t", anodizer_core::log::Verbosity::Normal);
    let local_bytes_clone = local_bytes.clone();
    let local = move |_: &str, _: &CrateConfig, _: Option<&CargoPublishConfig>| {
        Ok(Some(LocalCrate {
            cksum: local_cksum.clone(),
            bytes: local_bytes_clone.clone(),
        }))
    };
    let published_bytes_clone = published_bytes.clone();
    let fetch = move |_: &str, _: &str| Ok(published_bytes_clone.clone());
    let err = decide_already_published(
        "c",
        "1.0.0",
        &index_cksum,
        &cfg,
        None,
        false,
        local,
        fetch,
        &log,
    )
    .expect_err("CHANGELOG.md drift with no provenance marker ⇒ hard fail");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("c-1.0.0/CHANGELOG.md"),
        "must name the file: {msg}"
    );
    assert!(
        msg.contains("carries no `changelog regenerated for <crate>@<version>`"),
        "must say why the file was not treated as equivalent: {msg}"
    );
    // The remedies must be actionable: re-cut with provenance, or unshallow
    // the checkout so an existing bump commit becomes visible.
    assert!(
        msg.contains("anodizer tag --changelog") && msg.contains("fetch-depth: 0"),
        "must name both remedies: {msg}"
    );
}

#[test]
fn decide_already_published_lockfile_drift_on_binary_crate_hard_fails() {
    // Root Cargo.lock delta on a crate WITH a [[bin]] target: the packaged
    // lockfile is consumer-visible via `cargo install --locked`, so it
    // stays byte-strict — hard fail naming the file AND the why.
    let local_bytes = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", BIN_MANIFEST),
        ("c-1.0.0/src/main.rs", b"fn main() {}"),
        ("c-1.0.0/Cargo.lock", b"# lockfile v2\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_new", "."),
        ),
    ]);
    let published_bytes = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", BIN_MANIFEST),
        ("c-1.0.0/src/main.rs", b"fn main() {}"),
        ("c-1.0.0/Cargo.lock", b"# lockfile v1\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_old", "."),
        ),
    ]);
    let index_cksum = sha256_hex(&published_bytes);
    let local_cksum = sha256_hex(&local_bytes);

    let cfg = CrateConfig::default();
    let log = StageLogger::new("t", anodizer_core::log::Verbosity::Normal);
    let local_bytes_clone = local_bytes.clone();
    let local = move |_: &str, _: &CrateConfig, _: Option<&CargoPublishConfig>| {
        Ok(Some(LocalCrate {
            cksum: local_cksum.clone(),
            bytes: local_bytes_clone.clone(),
        }))
    };
    let published_bytes_clone = published_bytes.clone();
    let fetch = move |_: &str, _: &str| Ok(published_bytes_clone.clone());
    let err = decide_already_published(
        "c",
        "1.0.0",
        &index_cksum,
        &cfg,
        None,
        true,
        local,
        fetch,
        &log,
    )
    .expect_err("Cargo.lock drift on a binary crate ⇒ hard fail");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("c-1.0.0/Cargo.lock"),
        "must name the file: {msg}"
    );
    assert!(
        msg.contains("binary or example targets") && msg.contains("cargo install --locked"),
        "must say why the lockfile stayed byte-strict: {msg}"
    );
}

#[test]
fn crates_equal_modulo_vcs_source_drift_beside_normalizable_files_differs() {
    // A real src/lib.rs edit rides along with the forgivable metadata
    // deltas: the source drift must still be flagged — the normalizations
    // never mask a genuine content change.
    let local = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", LIB_ONLY_MANIFEST),
        ("c-1.0.0/src/lib.rs", b"fn a() {}"),
        ("c-1.0.0/CHANGELOG.md", b"# Changelog (re-cut)\n"),
        ("c-1.0.0/Cargo.lock", b"# lockfile v2\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_new", "."),
        ),
    ]);
    let published = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", LIB_ONLY_MANIFEST),
        ("c-1.0.0/src/lib.rs", b"fn a() { /* poisoned */ }"),
        ("c-1.0.0/CHANGELOG.md", b"# Changelog\n"),
        ("c-1.0.0/Cargo.lock", b"# lockfile v1\n"),
        (
            "c-1.0.0/.cargo_vcs_info.json",
            &vcs_info_json("commit_old", "."),
        ),
    ]);
    let m = crates_equal_modulo_vcs(&local, &published, true).expect("compare");
    match m {
        CrateContentMatch::Differs(paths) => {
            assert_eq!(paths, vec!["c-1.0.0/src/lib.rs".to_string()]);
        }
        CrateContentMatch::Equivalent { .. } => {
            panic!("a real source edit must be flagged even beside forgivable metadata")
        }
    }
}

#[test]
fn crates_equal_modulo_vcs_nested_changelog_and_lockfile_are_byte_compared() {
    // Root-only discipline: CHANGELOG.md / Cargo.lock at 3+ Normal
    // components are ordinary packaged source (e.g. test fixtures) and
    // must be byte-compared, never normalized.
    let local = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", LIB_ONLY_MANIFEST),
        ("c-1.0.0/tests/data/CHANGELOG.md", b"fixture a"),
        ("c-1.0.0/tests/data/Cargo.lock", b"fixture lock a"),
    ]);
    let published = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", LIB_ONLY_MANIFEST),
        ("c-1.0.0/tests/data/CHANGELOG.md", b"fixture b"),
        ("c-1.0.0/tests/data/Cargo.lock", b"fixture lock b"),
    ]);
    let m = crates_equal_modulo_vcs(&local, &published, true).expect("compare");
    match m {
        CrateContentMatch::Differs(paths) => {
            assert_eq!(
                paths,
                vec![
                    "c-1.0.0/tests/data/CHANGELOG.md".to_string(),
                    "c-1.0.0/tests/data/Cargo.lock".to_string(),
                ]
            );
        }
        CrateContentMatch::Equivalent { .. } => {
            panic!("nested CHANGELOG.md / Cargo.lock are ordinary source, never normalized")
        }
    }
}

#[test]
fn crates_equal_modulo_vcs_cargo_toml_drift_always_differs() {
    // Cargo.toml is NEVER in the equivalence set — a manifest delta is
    // real drift regardless of the changelog-stage flag.
    let local = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", LIB_ONLY_MANIFEST),
        ("c-1.0.0/src/lib.rs", b"fn a() {}"),
    ]);
    let published = make_crate_tarball(&[
        (
            "c-1.0.0/Cargo.toml",
            b"[package]\nname = \"c\"\nversion = \"1.0.0\"\nedition = \"2024\"\n".as_slice(),
        ),
        ("c-1.0.0/src/lib.rs", b"fn a() {}"),
    ]);
    let m = crates_equal_modulo_vcs(&local, &published, true).expect("compare");
    match m {
        CrateContentMatch::Differs(paths) => {
            assert_eq!(paths, vec!["c-1.0.0/Cargo.toml".to_string()]);
        }
        CrateContentMatch::Equivalent { .. } => {
            panic!("a Cargo.toml delta must always be flagged")
        }
    }
}

#[test]
fn packaged_crate_has_bin_targets_reads_the_normalized_manifest() {
    let lib_only = read_crate_entries(&make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", LIB_ONLY_MANIFEST),
        ("c-1.0.0/src/lib.rs", b"fn a() {}"),
    ]))
    .expect("unpack");
    assert_eq!(packaged_crate_has_bin_targets(&lib_only), Some(false));

    let with_bin = read_crate_entries(&make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", BIN_MANIFEST),
        ("c-1.0.0/src/main.rs", b"fn main() {}"),
    ]))
    .expect("unpack");
    assert_eq!(packaged_crate_has_bin_targets(&with_bin), Some(true));

    // Conventional bin sources count even without an explicit [[bin]]
    // (belt-and-braces against implicit target auto-discovery).
    let implicit_bin = read_crate_entries(&make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", LIB_ONLY_MANIFEST),
        ("c-1.0.0/src/main.rs", b"fn main() {}"),
    ]))
    .expect("unpack");
    assert_eq!(packaged_crate_has_bin_targets(&implicit_bin), Some(true));

    // No root Cargo.toml ⇒ indeterminate ⇒ caller fails closed.
    let no_manifest = read_crate_entries(&make_crate_tarball(&[(
        "c-1.0.0/src/lib.rs",
        b"fn a() {}".as_slice(),
    )]))
    .expect("unpack");
    assert_eq!(packaged_crate_has_bin_targets(&no_manifest), None);
}

#[test]
fn packaged_crate_examples_count_as_installable_targets() {
    // `cargo install --example` consumes the packaged lockfile just like
    // a bin install, so an explicit [[example]] disqualifies the crate
    // from the lib-only Cargo.lock forgiveness.
    const EXAMPLE_MANIFEST: &[u8] = b"[package]\nname = \"c\"\nversion = \"1.0.0\"\n\n[lib]\nname = \"c\"\npath = \"src/lib.rs\"\n\n[[example]]\nname = \"demo\"\npath = \"examples/demo.rs\"\n";
    let with_example = read_crate_entries(&make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", EXAMPLE_MANIFEST),
        ("c-1.0.0/src/lib.rs", b"fn a() {}"),
        ("c-1.0.0/examples/demo.rs", b"fn main() {}"),
    ]))
    .expect("unpack");
    assert_eq!(packaged_crate_has_bin_targets(&with_example), Some(true));

    // Conventional examples/ sources count even without an explicit
    // [[example]] (belt-and-braces against implicit auto-discovery).
    let implicit_example = read_crate_entries(&make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", LIB_ONLY_MANIFEST),
        ("c-1.0.0/src/lib.rs", b"fn a() {}"),
        ("c-1.0.0/examples/demo.rs", b"fn main() {}"),
    ]))
    .expect("unpack");
    assert_eq!(
        packaged_crate_has_bin_targets(&implicit_example),
        Some(true)
    );
}

#[test]
fn crates_equal_modulo_vcs_lockfile_drift_on_example_crate_differs() {
    // Lockfile drift on a crate carrying examples must NOT be forgiven:
    // the packaged lockfile ships to `cargo install --example` consumers.
    let local = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", LIB_ONLY_MANIFEST),
        ("c-1.0.0/src/lib.rs", b"fn a() {}"),
        ("c-1.0.0/examples/demo.rs", b"fn main() {}"),
        ("c-1.0.0/Cargo.lock", b"# lockfile v2\n"),
    ]);
    let published = make_crate_tarball(&[
        ("c-1.0.0/Cargo.toml", LIB_ONLY_MANIFEST),
        ("c-1.0.0/src/lib.rs", b"fn a() {}"),
        ("c-1.0.0/examples/demo.rs", b"fn main() {}"),
        ("c-1.0.0/Cargo.lock", b"# lockfile v1\n"),
    ]);
    match crates_equal_modulo_vcs(&local, &published, false).expect("compare") {
        CrateContentMatch::Differs(files) => {
            assert!(
                files
                    .iter()
                    .any(|f| f.contains("Cargo.lock") && f.contains("binary or example targets")),
                "lockfile drift must be flagged with the install-visibility \
                     rationale: {files:?}"
            );
        }
        other => panic!("example crate lockfile drift must differ, got {other:?}"),
    }
}

// retry plumbing through is_already_published_at
//
// Check: the sparse-index GET must route through retry_http_blocking so
// transient 5xx / 429 / network failures retry per the user's policy.
// 404 (crate never published) must remain Ok(None) — preserved via the
// HttpError(404)-from-Break catch in is_already_published_at.

use anodizer_core::test_helpers::responder::spawn_oneshot_http_responder;

fn fast_retry_policy() -> anodizer_core::retry::RetryPolicy {
    anodizer_core::retry::RetryPolicy {
        max_attempts: 3,
        base_delay: std::time::Duration::from_millis(1),
        max_delay: std::time::Duration::from_millis(2),
    }
}

#[test]
fn is_already_published_at_retries_5xx_then_succeeds() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use std::sync::atomic::Ordering;

    let body = r#"{"name":"foo","vers":"1.2.3","cksum":"abc123","yanked":false}"#.to_string();
    let body_len = body.len();
    let ok_resp: &'static str = Box::leak(
        format!("HTTP/1.1 200 OK\r\nContent-Length: {body_len}\r\n\r\n{body}").into_boxed_str(),
    );
    let (addr, calls) = spawn_oneshot_http_responder(vec![
        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
        ok_resp,
    ]);

    let url = format!("http://{addr}/3/f/foo");
    let result = is_already_published_at(
        &url,
        "foo",
        "1.2.3",
        &fast_retry_policy(),
        None,
        anodizer_core::test_helpers::test_logger(),
    )
    .expect("retries 5xx then parses");
    assert_eq!(result, Some("abc123".to_string()));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "one 503 retry then success"
    );
}

/// The crates.io index probe is on the convergent re-run path — both
/// `reconcile()` and the publish loop's already-published guard reach it — so
/// a wedged index must stop at the invocation's wall-clock budget instead of
/// stalling the very mechanism that lets a partially-failed release converge.
#[test]
fn is_already_published_at_stops_on_an_already_elapsed_deadline() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use std::sync::atomic::Ordering;

    let (addr, calls) = spawn_oneshot_http_responder(vec![
        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";
        10
    ]);
    // Ten attempts a second apart would take ~9s if the ladder ran to its end;
    // the sub-second wall time below is what proves the deadline stopped it.
    let slow_policy = anodizer_core::retry::RetryPolicy {
        max_attempts: 10,
        base_delay: std::time::Duration::from_secs(1),
        max_delay: std::time::Duration::from_secs(1),
    };
    let url = format!("http://{addr}/3/f/foo");
    let start = std::time::Instant::now();
    let err = is_already_published_at(
        &url,
        "foo",
        "1.2.3",
        &slow_policy,
        Some(std::time::Instant::now()),
        anodizer_core::test_helpers::test_logger(),
    )
    .expect_err("a wedged index must return an error");
    assert!(format!("{err:#}").contains("503"), "{err:#}");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a spent budget must stop the ladder after the first attempt"
    );
    assert!(
        start.elapsed() < std::time::Duration::from_secs(1),
        "the ladder must not have slept its way through the attempts"
    );
}

/// The control: `None` still means unbounded, so bounding the probe did not
/// silently shorten the attempt ladder for callers with no invocation budget.
#[test]
fn is_already_published_at_runs_the_full_ladder_without_a_deadline() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use std::sync::atomic::Ordering;

    let (addr, calls) = spawn_oneshot_http_responder(vec![
        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";
        3
    ]);
    let url = format!("http://{addr}/3/f/foo");
    assert!(
        is_already_published_at(
            &url,
            "foo",
            "1.2.3",
            &fast_retry_policy(),
            None,
            anodizer_core::test_helpers::test_logger(),
        )
        .is_err()
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "no deadline → run the full attempt ladder"
    );
}

#[test]
fn is_already_published_at_404_maps_to_ok_none() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // A 404 must NOT retry and must return Ok(None) — preserving
    // the "crate never published" signal that the publish pipeline
    // relies on to skip the drift check.
    use std::sync::atomic::Ordering;

    let (addr, calls) =
        spawn_oneshot_http_responder(vec!["HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"]);
    let url = format!("http://{addr}/3/f/foo");
    let result = is_already_published_at(
        &url,
        "foo",
        "1.2.3",
        &fast_retry_policy(),
        None,
        anodizer_core::test_helpers::test_logger(),
    )
    .expect("404 is Ok(None)");
    assert_eq!(result, None);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "404 must NOT retry");
}

/// Defense-in-depth: a crates.io sparse-index 4xx response that echoes
/// the `Authorization: Bearer <PAT>` header back must not leak the token
/// into the user-visible error chain. The sparse index is unauthenticated
/// in production, so this is paranoia — but mirror/proxy registries can
/// gateway through an auth proxy.
#[test]
fn is_already_published_at_redacts_bearer_in_error_body() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let leaky = "Authorization: Bearer ghp_FAKETOKEN1234567890abcdefg denied";
    let body_len = leaky.len();
    // 401 fast-fails (4xx) so a single response suffices.
    let resp: &'static str = Box::leak(
        format!("HTTP/1.1 401 Unauthorized\r\nContent-Length: {body_len}\r\n\r\n{leaky}")
            .into_boxed_str(),
    );
    let (addr, _calls) = spawn_oneshot_http_responder(vec![resp]);
    let url = format!("http://{addr}/3/f/foo");
    let err = is_already_published_at(
        &url,
        "foo",
        "1.2.3",
        &fast_retry_policy(),
        None,
        anodizer_core::test_helpers::test_logger(),
    )
    .expect_err("401 must fast-fail");
    let chain = format!("{err:#}");
    assert!(
        !chain.contains("ghp_FAKETOKEN1234567890abcdefg"),
        "bearer token leaked into error chain: {chain}"
    );
    assert!(
        chain.contains("<redacted>"),
        "expected `<redacted>` marker in error chain: {chain}"
    );
}

/// Version-exists on crates.io must skip without comparing bytes.
/// Pre-seed a sparse-index response that returns a valid version entry;
/// the publisher loop must emit "skipped" and NOT attempt to POST.
#[test]
fn skip_on_version_exists_no_cksum_comparison() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use std::sync::atomic::Ordering;

    // Serve a JSONL body that says version 1.2.3 is published (with a cksum).
    let body = r#"{"name":"myapp","vers":"1.2.3","cksum":"deadbeef","yanked":false}"#;
    let body_len = body.len();
    let ok_resp: &'static str = Box::leak(
        format!("HTTP/1.1 200 OK\r\nContent-Length: {body_len}\r\n\r\n{body}").into_boxed_str(),
    );
    let (addr, calls) = spawn_oneshot_http_responder(vec![ok_resp]);
    let url = format!("http://{addr}/3/m/myapp");

    // is_already_published_at should return Some(_), signalling skip.
    let result = is_already_published_at(
        &url,
        "myapp",
        "1.2.3",
        &fast_retry_policy(),
        None,
        anodizer_core::test_helpers::test_logger(),
    )
    .expect("index check succeeds");
    assert!(
        result.is_some(),
        "index returned a version entry, expected Some"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "exactly one HTTP request");

    // The important invariant: Some(_) from is_already_published now
    // unconditionally skips — the caller must NOT call
    // compute_local_crate_cksum or bail. That is checked by asserting
    // the value is discarded (any Some triggers skip regardless of content).
    let cksum = result.unwrap();
    // Non-empty cksum in index body: old code would have compared it and
    // potentially bailed; new code ignores the value entirely.
    assert_eq!(cksum, "deadbeef");
}

// The per-crate index confirmation is propagation progress, not a RESULT:
// it fires once per crate with dependents, so it rides at verbose, leaving
// `published crate '<name>'` as the only default-level per-crate output.
#[test]
fn index_confirmation_rides_at_verbose_not_default() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::log::LogLevel;

    let body = r#"{"name":"myapp","vers":"1.2.3","cksum":"deadbeef","yanked":false}"#;
    let body_len = body.len();
    let ok_resp: &'static str = Box::leak(
        format!("HTTP/1.1 200 OK\r\nContent-Length: {body_len}\r\n\r\n{body}").into_boxed_str(),
    );
    let (addr, _calls) = spawn_oneshot_http_responder(vec![ok_resp]);
    let url = format!("http://{addr}/3/m/myapp");

    let (log, cap) =
        StageLogger::with_capture("publish-test", anodizer_core::log::Verbosity::Normal);
    poll_crates_io_index_at(&url, "myapp", "1.2.3", 5, std::time::Duration::ZERO, &log)
        .expect("version present ⇒ confirmed");

    let confirmed = "crates.io index confirmed myapp-1.2.3";
    let status: Vec<String> = cap
        .all_messages()
        .into_iter()
        .filter(|(lvl, _)| *lvl == LogLevel::Status)
        .map(|(_, m)| m)
        .collect();
    let verbose: Vec<String> = cap
        .all_messages()
        .into_iter()
        .filter(|(lvl, _)| *lvl == LogLevel::Verbose)
        .map(|(_, m)| m)
        .collect();
    assert!(
        !status.iter().any(|m| m == confirmed),
        "confirmation must NOT appear at default: {status:?}"
    );
    assert!(
        verbose.iter().any(|m| m == confirmed),
        "confirmation must ride at verbose: {verbose:?}"
    );
}

#[test]
fn poll_index_times_out_after_retrying_non_success_and_transport_errors() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // The propagation poll must not confirm on a 404 (version-not-yet-there)
    // and must keep retrying — through a non-success status AND the transport
    // error the oneshot server produces once it has closed — until the
    // deadline, at which point it bails with a descriptive timeout error.
    let (addr, _calls) =
        spawn_oneshot_http_responder(vec!["HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"]);
    let url = format!("http://{addr}/3/m/myapp");

    let start = std::time::Instant::now();
    let err = poll_crates_io_index_at(
        &url,
        "myapp",
        "9.9.9",
        1, // 1s deadline
        std::time::Duration::from_millis(400),
        anodizer_core::test_helpers::test_logger(),
    )
    .expect_err("version never appears ⇒ timeout");
    assert!(
        start.elapsed() >= std::time::Duration::from_secs(1),
        "must honor the full deadline before bailing"
    );
    let msg = format!("{err:#}");
    assert!(
        msg.contains("timed out waiting for myapp-9.9.9") && msg.contains("crates.io index"),
        "unexpected error: {msg}"
    );
}

// sparse-index propagation retry on cargo publish
//
// Defense in depth on top of poll_crates_io_index: even after the wait
// sees the just-published dep on the sparse index, cargo's own resolution
// may hit a stale Fastly edge a beat later. run_cargo_publish_with_retry
// narrows retry exclusively to the propagation-shaped error signatures
// so real failures (auth, packaging, network) still fast-fail.

/// Discriminator: every known propagation-style cargo stderr must match
/// so the retry harness recognises it; non-propagation failures must NOT
/// match so retry doesn't mask genuine errors.
#[test]
fn is_index_propagation_failure_matches_known_signatures() {
    // Historical signature from anodizer's older topo-sort era.
    assert!(is_index_propagation_failure(
        "error: no matching package named `cfgd-core` found"
    ));
    // Stale-edge resolution failure: cargo found the crate on the
    // sparse index but not the just-published version it depends on.
    assert!(is_index_propagation_failure(
        "error: failed to select a version for the requirement \
             `anodizer-stage-publish = \"^0.3.0\"`"
    ));
    // Sparse-index transport variant.
    assert!(is_index_propagation_failure(
        "error: failed to load source for dependency `anodizer-core`"
    ));
}

#[test]
fn is_index_propagation_failure_rejects_unrelated_errors() {
    // Auth failure — must NOT retry (token won't appear by waiting).
    assert!(!is_index_propagation_failure(
        "error: failed to publish to registry: 401 Unauthorized"
    ));
    // Validation failure — must NOT retry (broken Cargo.toml stays broken).
    assert!(!is_index_propagation_failure(
        "error: invalid character `_` in crate name `bad_name`"
    ));
    // Network failure — caller has its own transport retries; the
    // propagation-retry path shouldn't double-count those.
    assert!(!is_index_propagation_failure(
        "error: failed to send HTTP request: connection refused"
    ));
    // Empty stderr (cargo crashed without saying anything) — don't retry.
    assert!(!is_index_propagation_failure(""));
}

#[test]
fn is_transient_network_failure_matches_known_signatures() {
    // The exact v0.11.3 makeself abort, verbatim from the run log.
    assert!(is_transient_network_failure(
        "    Updating crates.io index\nerror: download of ti/ny/tinystr failed\n\
             Caused by:\n  [16] Error in the HTTP2 framing layer"
    ));
    // libcurl transport faults.
    assert!(is_transient_network_failure(
        "error: failed to send HTTP request: connection refused"
    ));
    assert!(is_transient_network_failure("Connection reset by peer"));
    assert!(is_transient_network_failure(
        "error: could not resolve host: static.crates.io"
    ));
    // cargo's own wording + CDN 5xx / rate-limit.
    assert!(is_transient_network_failure(
        "warning: spurious network error (3 tries remaining)"
    ));
    assert!(is_transient_network_failure(
        "error: failed to get successful HTTP response: 503 Service Unavailable"
    ));
    assert!(is_transient_network_failure("429 Too Many Requests"));
    // Case-insensitive: curl/cargo vary casing across versions.
    assert!(is_transient_network_failure(
        "ERROR IN THE HTTP2 FRAMING LAYER"
    ));
}

#[test]
fn is_transient_network_failure_rejects_unrelated_errors() {
    // Auth — a retry will not conjure a token. Must fast-fail.
    assert!(!is_transient_network_failure(
        "error: failed to publish to registry: 401 Unauthorized"
    ));
    // Packaging/validation — a broken Cargo.toml stays broken.
    assert!(!is_transient_network_failure(
        "error: invalid character `_` in crate name `bad_name`"
    ));
    // Already-published is handled upstream (idempotent skip), not by retry.
    assert!(!is_transient_network_failure(
        "error: crate version `0.11.3` is already uploaded"
    ));
    // A missing/yanked dependency reports "failed to download" too, but it
    // is NOT transient — retrying cannot conjure the version. The bare
    // phrase is deliberately excluded so this hard error fast-fails.
    assert!(!is_transient_network_failure(
        "error: failed to download `foo v1.2.3`\n  no matching package named `foo` found"
    ));
    // Empty stderr — don't retry.
    assert!(!is_transient_network_failure(""));
}

/// Record the cargo major.minor version against which the discriminator
/// substrings in [`is_index_propagation_failure`] were last verified.
///
/// If CI upgrades to a newer cargo major.minor this test fails,
/// signalling that a maintainer must confirm all three substrings still
/// appear verbatim in the new cargo before bumping `VERIFIED_CARGO_MINOR`
/// below. An older cargo passes: every minor up to the verified one was
/// checked when it was current, and a local toolchain may trail CI's.
///
/// Last verified against cargo 1.101.0 on 2026-12-24 by checking that each
/// substring is still present in the shipped cargo binary
/// (`strings $(rustup which cargo) | grep -F "<substring>"`) and in the
/// rust-lang/cargo `rust-1.101.0` branch, where the messages now live in
/// `src/resolver/errors.rs` and `src/workspace/registry.rs`. That proves the
/// wording survives in 1.101; it does not prove cargo emits it for an
/// index-propagation failure, which would need a live crates.io publish race.
#[test]
#[serial_test::serial(path_env)]
fn cargo_version_matches_pinned_discriminator_strings() {
    // Last-verified cargo minor. Update together with re-verification.
    const VERIFIED_CARGO_MINOR: u64 = 101;

    // Resolve cargo via the `CARGO` env var — the absolute path cargo
    // exports when it spawns the test binary. A peer `#[serial]`
    // test prepends a stub-cargo dir to the process-global PATH, and a
    // PATH-resolved spawn here would race it and read the stub's version.
    let cargo_bin = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = std::process::Command::new(cargo_bin)
        .arg("--version")
        // Fix the cwd: a peer test that deletes the process-global cwd would
        // otherwise make this forked `cargo --version` abort on getcwd.
        .current_dir(anodizer_core::path_util::probe_dir())
        .output()
        .expect("cargo --version must succeed");
    let version_str = String::from_utf8_lossy(&output.stdout);
    // Format: "cargo X.Y.Z (hash date)"
    let minor: Option<u64> = version_str
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.split('.').nth(1))
        .and_then(|s| s.parse().ok());
    let minor = minor.unwrap_or_else(|| panic!("could not parse cargo minor from: {version_str}"));
    assert!(
        minor <= VERIFIED_CARGO_MINOR,
        "cargo minor version changed from {VERIFIED_CARGO_MINOR} to {minor}. \
             Re-verify the is_index_propagation_failure substrings against \
             `cargo publish` output on the new version, then bump \
             VERIFIED_CARGO_MINOR in this test."
    );
}

/// End-to-end retry behaviour: stub `cargo` with a shell script that
/// fails twice with a propagation-style stderr, then succeeds. The
/// retry harness must persist through the failures and report success.
///
/// Uses a counter file under tempdir so successive invocations of the
/// same script select different exit paths — keeps the test
/// deterministic without needing a global mutex.
#[cfg(unix)]
#[test]
fn run_cargo_publish_with_retry_recovers_from_propagation_lag() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let counter = tmp.path().join("counter");
    let stub = tmp.path().join("cargo");
    let script = format!(
        "#!/bin/sh\n\
             n=$(cat {counter} 2>/dev/null || echo 0)\n\
             n=$((n+1))\n\
             echo $n > {counter}\n\
             if [ $n -lt 3 ]; then\n\
             echo 'error: failed to select a version for the requirement `dep = \"^1.0.0\"`' >&2\n\
             exit 101\n\
             fi\n\
             echo 'published ok'\n\
             exit 0\n",
        counter = counter.display(),
    );
    std::fs::write(&stub, script).expect("write stub");

    // Run the stub via `sh` instead of exec'ing it directly. A freshly
    // written executable that another test thread forks across in the
    // window before its write fd is closed trips ETXTBSY ("Text file
    // busy") on execve; `sh` is a long-lived binary and the stub is only
    // read, so the race cannot occur. When the test itself execs the
    // stub, use
    // `anodizer_core::test_helpers::fake_tool::output_retrying_etxtbsy`
    // instead of sh-routing.
    let cmd = vec![
        "sh".to_string(),
        stub.display().to_string(),
        "publish".to_string(),
    ];
    let log =
        anodizer_core::log::StageLogger::new("publish-test", anodizer_core::log::Verbosity::Normal);
    // Use a tiny backoff so the retry path exercises the full counter/sleep/error
    // envelope without incurring real wall-clock cost.
    let result = run_cargo_publish_with_retry(
        &cmd,
        "stub publish",
        &log,
        std::time::Duration::from_millis(1),
        None,
    )
    .expect("retry harness must succeed after propagation lag");
    assert!(result.status.success(), "final attempt must succeed");

    // Counter file confirms the harness invoked the stub 3 times
    // (initial + 2 retries).
    let n: u32 = std::fs::read_to_string(&counter)
        .expect("counter")
        .trim()
        .parse()
        .expect("u32");
    assert_eq!(n, 3, "expected 3 invocations (initial + 2 retries)");
}

/// End-to-end retry on a transient network fault: the v0.11.3 regression.
/// The stub fails twice with the exact `HTTP2 framing layer` stderr cargo
/// emitted when makeself's publish died, then succeeds. The harness must
/// persist through the transport blips rather than burning the re-cut.
#[cfg(unix)]
#[test]
fn run_cargo_publish_with_retry_recovers_from_transient_network() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let counter = tmp.path().join("counter");
    let stub = tmp.path().join("cargo");
    let script = format!(
        "#!/bin/sh\n\
             n=$(cat {counter} 2>/dev/null || echo 0)\n\
             n=$((n+1))\n\
             echo $n > {counter}\n\
             if [ $n -lt 3 ]; then\n\
             echo '    Updating crates.io index' >&2\n\
             echo 'error: [16] Error in the HTTP2 framing layer' >&2\n\
             exit 101\n\
             fi\n\
             echo 'published ok'\n\
             exit 0\n",
        counter = counter.display(),
    );
    std::fs::write(&stub, script).expect("write stub");

    // Route through `sh` to dodge the ETXTBSY race exec'ing a
    // freshly-written stub under parallel tests (see the propagation test).
    let cmd = vec![
        "sh".to_string(),
        stub.display().to_string(),
        "publish".to_string(),
    ];
    let log =
        anodizer_core::log::StageLogger::new("publish-test", anodizer_core::log::Verbosity::Normal);
    let result = run_cargo_publish_with_retry(
        &cmd,
        "stub publish",
        &log,
        std::time::Duration::from_millis(1),
        None,
    )
    .expect("retry harness must recover from a transient network blip");
    assert!(result.status.success(), "final attempt must succeed");

    let n: u32 = std::fs::read_to_string(&counter)
        .expect("counter")
        .trim()
        .parse()
        .expect("u32");
    assert_eq!(n, 3, "expected 3 invocations (initial + 2 retries)");
}

/// Fast-fail behaviour: a non-propagation failure (auth) must NOT
/// trigger retry. The stub fails with a 401-style stderr; harness must
/// fail immediately without further invocations.
#[cfg(unix)]
#[test]
fn run_cargo_publish_with_retry_does_not_retry_unrelated_failure() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let counter = tmp.path().join("counter");
    let stub = tmp.path().join("cargo");
    let script = format!(
        "#!/bin/sh\n\
             n=$(cat {counter} 2>/dev/null || echo 0)\n\
             n=$((n+1))\n\
             echo $n > {counter}\n\
             echo 'error: failed to publish: 401 Unauthorized' >&2\n\
             exit 101\n",
        counter = counter.display(),
    );
    std::fs::write(&stub, script).expect("write stub");

    // See the recovery test above: route through `sh` to dodge the
    // ETXTBSY race exec'ing a freshly-written stub under parallel tests.
    let cmd = vec![
        "sh".to_string(),
        stub.display().to_string(),
        "publish".to_string(),
    ];
    let log =
        anodizer_core::log::StageLogger::new("publish-test", anodizer_core::log::Verbosity::Normal);
    let err = run_cargo_publish_with_retry(
        &cmd,
        "stub publish",
        &log,
        std::time::Duration::from_millis(1),
        None,
    )
    .expect_err("non-propagation failure must be returned");
    let chain = format!("{err:#}");
    assert!(
        chain.contains("401") || chain.contains("Unauthorized") || chain.contains("exit code"),
        "expected upstream error in chain: {chain}"
    );

    let n: u32 = std::fs::read_to_string(&counter)
        .expect("counter")
        .trim()
        .parse()
        .expect("u32");
    assert_eq!(n, 1, "non-propagation failure must NOT retry");
}

/// Cross-platform variant of the retry recovery test. Instead of a shell
/// script stub (unix-only), this variant compiles a minimal Rust binary
/// whose behaviour is controlled by a counter file — same contract as the
/// unix shell stub, but works on Windows CI where /bin/sh is absent.
///
/// Gated on `cfg(not(unix))` so only one of the two variants runs per
/// platform; the shell-script path is preferred on unix (faster compile).
#[cfg(not(unix))]
#[test]
#[serial_test::serial(stub_counter)]
fn run_cargo_publish_with_retry_recovers_from_propagation_lag_windows() {
    // Build the counter stub from an in-test source string: a tiny Rust
    // program written to a tempdir and compiled with `rustc`.
    let tmp = tempfile::tempdir().expect("tempdir");
    let counter = tmp.path().join("counter.txt");
    let src_path = tmp.path().join("stub.rs");
    let exe_path = if cfg!(windows) {
        tmp.path().join("stub.exe")
    } else {
        tmp.path().join("stub")
    };

    // Counter file path passed via env var so the compiled binary can
    // locate it at runtime without baking in a temp path at compile time.
    let src = r#"
use std::fs;

fn main() {
    let counter_path = std::env::var("STUB_COUNTER").expect("STUB_COUNTER not set");
    let n: u32 = fs::read_to_string(&counter_path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
        + 1;
    fs::write(&counter_path, n.to_string()).expect("write counter");
    if n < 3 {
        eprintln!("error: failed to select a version for the requirement `dep = \"^1.0.0\"`");
        std::process::exit(101);
    }
    println!("published ok");
}
"#;
    std::fs::write(&src_path, src).expect("write stub source");

    let compile = std::process::Command::new("rustc")
        .arg(&src_path)
        .arg("-o")
        .arg(&exe_path)
        .output()
        .expect("rustc spawn");
    if !compile.status.success() {
        panic!(
            "stub compile failed: {}",
            String::from_utf8_lossy(&compile.stderr)
        );
    }

    let cmd = vec![exe_path.display().to_string(), "publish".to_string()];
    let log =
        anodizer_core::log::StageLogger::new("publish-test", anodizer_core::log::Verbosity::Normal);
    // STUB_COUNTER points the spawned stub at this test's own tempdir
    // counter file; the env-var NAME is shared, so the sibling
    // `..._unrelated_failure_windows` test races the set/remove pair
    // without serialization. The `#[serial(stub_counter)]` annotation on
    // the test guarantees no other stub_counter test runs concurrently.
    let _counter = anodizer_core::test_helpers::env::EnvGuard::set(
        "STUB_COUNTER",
        counter.display().to_string(),
    );
    let result = run_cargo_publish_with_retry(
        &cmd,
        "stub publish",
        &log,
        std::time::Duration::from_millis(1),
        None,
    )
    .expect("retry harness must succeed after propagation lag");
    assert!(result.status.success(), "final attempt must succeed");

    let n: u32 = std::fs::read_to_string(&counter)
        .expect("counter")
        .trim()
        .parse()
        .expect("u32");
    assert_eq!(n, 3, "expected 3 invocations (initial + 2 retries)");
}

/// Cross-platform fast-fail variant: non-propagation failure must NOT
/// retry. Windows CI exercises this path because the unix shell-script
/// variants are excluded on non-unix platforms.
#[cfg(not(unix))]
#[test]
#[serial_test::serial(stub_counter)]
fn run_cargo_publish_with_retry_does_not_retry_unrelated_failure_windows() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let counter = tmp.path().join("counter.txt");
    let src_path = tmp.path().join("stub_auth.rs");
    let exe_path = if cfg!(windows) {
        tmp.path().join("stub_auth.exe")
    } else {
        tmp.path().join("stub_auth")
    };

    let src = r#"
fn main() {
    let counter_path = std::env::var("STUB_COUNTER").expect("STUB_COUNTER not set");
    let n: u32 = std::fs::read_to_string(&counter_path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
        + 1;
    std::fs::write(&counter_path, n.to_string()).expect("write counter");
    eprintln!("error: failed to publish: 401 Unauthorized");
    std::process::exit(101);
}
"#;
    std::fs::write(&src_path, src).expect("write stub source");
    let compile = std::process::Command::new("rustc")
        .arg(&src_path)
        .arg("-o")
        .arg(&exe_path)
        .output()
        .expect("rustc spawn");
    if !compile.status.success() {
        panic!(
            "stub compile failed: {}",
            String::from_utf8_lossy(&compile.stderr)
        );
    }

    let cmd = vec![exe_path.display().to_string(), "publish".to_string()];
    let log =
        anodizer_core::log::StageLogger::new("publish-test", anodizer_core::log::Verbosity::Normal);
    // Serialized by `#[serial(stub_counter)]` — see the sibling
    // `..._recovers_from_propagation_lag_windows` test for the
    // race this guards against.
    let _counter = anodizer_core::test_helpers::env::EnvGuard::set(
        "STUB_COUNTER",
        counter.display().to_string(),
    );
    let err = run_cargo_publish_with_retry(
        &cmd,
        "stub publish",
        &log,
        std::time::Duration::from_millis(1),
        None,
    )
    .expect_err("non-propagation failure must be returned");
    let chain = format!("{err:#}");
    assert!(
        chain.contains("401") || chain.contains("Unauthorized") || chain.contains("exit code"),
        "expected upstream error in chain: {chain}"
    );

    let n: u32 = std::fs::read_to_string(&counter)
        .expect("counter")
        .trim()
        .parse()
        .expect("u32");
    assert_eq!(n, 1, "non-propagation failure must NOT retry");
}

// wait_for_workspace_deps — pre-publish gate
//
// Test the manifest parser shape and the polling-success path. The
// sparse-index URL math is exercised by `test_sparse_index_url_shape`
// above; the gate reuses that helper unchanged.

fn write_manifest(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    let p = dir.join("Cargo.toml");
    anodizer_core::test_helpers::cargo_fixture::write_manifest(&p, body);
    p
}

/// Bare-string dep (`name = "1.2.3"`) and inline-table dep
/// (`name = { path = "...", version = "..." }`) are both parsed as
/// version pins; deps not in the workspace name set are filtered out.
#[test]
fn workspace_deps_for_crate_picks_up_pinned_workspace_deps() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = write_manifest(
        tmp.path(),
        r#"
[package]
name = "cfgd-operator"
version = "1.0.0"

[dependencies]
cfgd-core = { path = "../core", version = "0.4.0" }
cfgd-shared = "0.5.0"
serde = "1.0"
tokio = { version = "1.0", features = ["full"] }
"#,
    );
    let ws_names: HashSet<&str> = ["cfgd-core", "cfgd-shared", "cfgd-operator"]
        .iter()
        .copied()
        .collect();
    let mut deps = workspace_deps_for_crate(&manifest, &ws_names, &mut RootDepCache::new());
    deps.sort();
    assert_eq!(
        deps,
        vec![
            ("cfgd-core".to_string(), "0.4.0".to_string()),
            ("cfgd-shared".to_string(), "0.5.0".to_string()),
        ]
    );
}

/// `dev-dependencies` and `build-dependencies` participate alongside
/// `dependencies` — version_sync rewrites all three, and a downstream
/// publish of an integration-test fixture would race the same way.
#[test]
fn workspace_deps_for_crate_includes_dev_and_build_sections() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = write_manifest(
        tmp.path(),
        r#"
[package]
name = "leaf"
version = "1.0.0"

[dependencies]
core-lib = { path = "../core", version = "0.4.0" }

[dev-dependencies]
test-fixtures = { path = "../fixtures", version = "0.2.0" }

[build-dependencies]
build-tools = { path = "../build", version = "0.3.0" }
"#,
    );
    let ws_names: HashSet<&str> = ["core-lib", "test-fixtures", "build-tools", "leaf"]
        .iter()
        .copied()
        .collect();
    let mut deps = workspace_deps_for_crate(&manifest, &ws_names, &mut RootDepCache::new());
    deps.sort();
    assert_eq!(
        deps,
        vec![
            ("build-tools".to_string(), "0.3.0".to_string()),
            ("core-lib".to_string(), "0.4.0".to_string()),
            ("test-fixtures".to_string(), "0.2.0".to_string()),
        ]
    );
}

/// `target.'cfg(...)'.dependencies` (and dev/build target variants)
/// must also be scanned — version_sync rewrites them; missing them
/// would leave a publish racing the index on platform-specific deps.
#[test]
fn workspace_deps_for_crate_scans_target_specific_sections() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = write_manifest(
        tmp.path(),
        r#"
[package]
name = "leaf"
version = "1.0.0"

[target.'cfg(unix)'.dependencies]
unix-helper = { path = "../unix", version = "0.1.0" }

[target.'cfg(windows)'.build-dependencies]
win-build = { path = "../win", version = "0.2.0" }
"#,
    );
    let ws_names: HashSet<&str> = ["unix-helper", "win-build", "leaf"]
        .iter()
        .copied()
        .collect();
    let mut deps = workspace_deps_for_crate(&manifest, &ws_names, &mut RootDepCache::new());
    deps.sort();
    assert_eq!(
        deps,
        vec![
            ("unix-helper".to_string(), "0.1.0".to_string()),
            ("win-build".to_string(), "0.2.0".to_string()),
        ]
    );
}

/// Deps with no crates.io-queryable pin anywhere — git deps, path-only
/// entries, and `workspace = true` inherits with no root version pin —
/// are skipped (returning them would either timeout or false-confirm
/// against an unrelated version). The explicit root manifest pins
/// nothing: "inherited" resolves to a path-only root entry and
/// "unrooted" has no root entry at all.
#[test]
fn workspace_deps_for_crate_skips_deps_without_resolvable_pin() {
    let tmp = tempfile::tempdir().expect("tempdir");
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &tmp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"leaf\", \"inherited\"]\n\n\
             [workspace.dependencies]\ninherited = { path = \"inherited\" }\n",
    );
    let leaf_dir = tmp.path().join("leaf");
    std::fs::create_dir_all(&leaf_dir).expect("mkdir leaf");
    let manifest = write_manifest(
        &leaf_dir,
        r#"
[package]
name = "leaf"
version = "1.0.0"

[dependencies]
inherited = { workspace = true }
unrooted = { workspace = true }
git-only = { git = "https://example.com/foo" }
path-only = { path = "../foo" }
pinned = { path = "../bar", version = "0.5.0" }
"#,
    );
    let ws_names: HashSet<&str> = [
        "inherited",
        "unrooted",
        "git-only",
        "path-only",
        "pinned",
        "leaf",
    ]
    .iter()
    .copied()
    .collect();
    let deps = workspace_deps_for_crate(&manifest, &ws_names, &mut RootDepCache::new());
    assert_eq!(deps, vec![("pinned".to_string(), "0.5.0".to_string())]);
}

/// The same package may appear in several sections with different specs;
/// a version-less sighting (here an inherit whose root entry has no pin)
/// must not shadow a pinned occurrence in a later section.
#[test]
fn workspace_deps_for_crate_backfills_version_from_later_section() {
    let tmp = tempfile::tempdir().expect("tempdir");
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &tmp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"leaf\", \"lib\"]\n\n\
             [workspace.dependencies]\nlib = { path = \"lib\" }\n",
    );
    let leaf_dir = tmp.path().join("leaf");
    std::fs::create_dir_all(&leaf_dir).expect("mkdir leaf");
    let manifest = write_manifest(
        &leaf_dir,
        r#"
[package]
name = "leaf"
version = "1.0.0"

[dependencies]
lib = { workspace = true }

[build-dependencies]
lib = { path = "../lib", version = "0.3.0" }
"#,
    );
    let ws_names: HashSet<&str> = ["lib", "leaf"].iter().copied().collect();
    let deps = workspace_deps_for_crate(&manifest, &ws_names, &mut RootDepCache::new());
    assert_eq!(
        deps,
        vec![("lib".to_string(), "0.3.0".to_string())],
        "one entry, carrying the pinned version from the later section"
    );
}

/// A package pinned in two sections collapses to one wait entry; the
/// first pin wins.
#[test]
fn workspace_deps_for_crate_dedupes_across_sections() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = write_manifest(
        tmp.path(),
        r#"
[package]
name = "leaf"
version = "1.0.0"

[dependencies]
lib = { path = "../lib", version = "0.4.0" }

[dev-dependencies]
lib = { path = "../lib", version = "0.9.9" }
"#,
    );
    let ws_names: HashSet<&str> = ["lib", "leaf"].iter().copied().collect();
    let deps = workspace_deps_for_crate(&manifest, &ws_names, &mut RootDepCache::new());
    assert_eq!(
        deps,
        vec![("lib".to_string(), "0.4.0".to_string())],
        "duplicate pins collapse to one entry, first pin wins"
    );
}

/// One run can touch crates from two distinct cargo workspaces (a nested
/// standalone `[workspace]`); a shared cache must resolve each crate's
/// inherits against its OWN root, not whichever root was parsed first.
#[test]
fn workspace_deps_root_cache_is_keyed_per_workspace_root() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // Outer workspace: pins shared@1.1.1.
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &tmp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\n\n\
             [workspace.dependencies]\nshared = { path = \"shared\", version = \"1.1.1\" }\n",
    );
    let app_dir = tmp.path().join("app");
    std::fs::create_dir_all(&app_dir).expect("mkdir app");
    let app_manifest = write_manifest(
        &app_dir,
        "[package]\nname = \"app\"\nversion = \"1.0.0\"\n\n\
             [dependencies]\nshared.workspace = true\n",
    );
    // Nested standalone workspace: pins shared@2.2.2.
    let nested = tmp.path().join("nested");
    std::fs::create_dir_all(&nested).expect("mkdir nested");
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &nested.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app2\"]\n\n\
             [workspace.dependencies]\nshared = { path = \"shared\", version = \"2.2.2\" }\n",
    );
    let app2_dir = nested.join("app2");
    std::fs::create_dir_all(&app2_dir).expect("mkdir app2");
    let app2_manifest = write_manifest(
        &app2_dir,
        "[package]\nname = \"app2\"\nversion = \"1.0.0\"\n\n\
             [dependencies]\nshared.workspace = true\n",
    );

    for (dir, version) in [
        (tmp.path().join("shared"), "1.1.1"),
        (nested.join("shared"), "2.2.2"),
    ] {
        anodizer_core::test_helpers::cargo_fixture::write_manifest(
            &dir.join("Cargo.toml"),
            &format!("[package]\nname = \"shared\"\nversion = \"{version}\"\n"),
        );
    }
    let ws_names: HashSet<&str> = ["shared", "app", "app2"].iter().copied().collect();
    let mut cache = RootDepCache::new();
    assert_eq!(
        workspace_deps_for_crate(&app_manifest, &ws_names, &mut cache),
        vec![("shared".to_string(), "1.1.1".to_string())],
        "outer crate resolves against the outer root"
    );
    assert_eq!(
        workspace_deps_for_crate(&app2_manifest, &ws_names, &mut cache),
        vec![("shared".to_string(), "2.2.2".to_string())],
        "nested crate must resolve against its own root, not the cached outer one"
    );
}

/// Full-table form rename (`[dependencies.core]` with `package = ...`)
/// resolves like the inline form.
#[test]
fn workspace_deps_for_crate_resolves_full_table_rename() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = write_manifest(
        tmp.path(),
        r#"
[package]
name = "leaf"
version = "1.0.0"

[dependencies.core]
package = "anodizer-core"
path = "../core"
version = "0.8.0"
"#,
    );
    let ws_names: HashSet<&str> = ["anodizer-core", "core", "leaf"].iter().copied().collect();
    let deps = workspace_deps_for_crate(&manifest, &ws_names, &mut RootDepCache::new());
    assert_eq!(
        deps,
        vec![("anodizer-core".to_string(), "0.8.0".to_string())],
        "full-table rename must be waited on under the real package name"
    );
}

/// Standard-table form (`[dependencies.name]\nversion = "..."`) is
/// accepted alongside inline-table / bare-string forms.
#[test]
fn workspace_deps_for_crate_handles_standard_table_form() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = write_manifest(
        tmp.path(),
        r#"
[package]
name = "leaf"
version = "1.0.0"

[dependencies.cfgd-core]
path = "../core"
version = "0.4.0"
features = ["extra"]
"#,
    );
    let ws_names: HashSet<&str> = ["cfgd-core", "leaf"].iter().copied().collect();
    let deps = workspace_deps_for_crate(&manifest, &ws_names, &mut RootDepCache::new());
    assert_eq!(deps, vec![("cfgd-core".to_string(), "0.4.0".to_string())]);
}

/// A renamed dep (`alias = { package = "real", ... }`) must be waited on
/// under its real package name — that is the name cargo resolves against
/// the index. The alias key must NOT be matched, even when a workspace
/// member shares the alias's name ("core" below).
#[test]
fn workspace_deps_for_crate_resolves_package_renamed_dep() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = write_manifest(
        tmp.path(),
        r#"
[package]
name = "leaf"
version = "1.0.0"

[dependencies]
core = { package = "anodizer-core", path = "../core", version = "0.8.0" }
"#,
    );
    let ws_names: HashSet<&str> = ["anodizer-core", "core", "leaf"].iter().copied().collect();
    let deps = workspace_deps_for_crate(&manifest, &ws_names, &mut RootDepCache::new());
    assert_eq!(
        deps,
        vec![("anodizer-core".to_string(), "0.8.0".to_string())],
        "wait set must carry the real package name, not the alias"
    );
}

/// A rename declared on the workspace root entry — the only place cargo
/// accepts `package =` for an inherited dep — with the leaf inheriting
/// via `core.workspace = true`. The wait set must carry the real package
/// name at the root-pinned version.
#[test]
fn workspace_deps_for_crate_resolves_inherited_renamed_dep() {
    let tmp = tempfile::tempdir().expect("tempdir");
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &tmp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\", \"core\"]\n\n\
             [workspace.dependencies]\n\
             core = { path = \"core\", version = \"0.8.0\", package = \"anodizer-core\" }\n",
    );
    let app_dir = tmp.path().join("app");
    std::fs::create_dir_all(&app_dir).expect("mkdir app");
    let manifest = write_manifest(
        &app_dir,
        r#"
[package]
name = "app"
version = "0.8.0"

[dependencies]
core.workspace = true
"#,
    );
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &tmp.path().join("core/Cargo.toml"),
        "[package]\nname = \"anodizer-core\"\nversion = \"0.8.0\"\n",
    );
    let ws_names: HashSet<&str> = ["anodizer-core", "app"].iter().copied().collect();
    let deps = workspace_deps_for_crate(&manifest, &ws_names, &mut RootDepCache::new());
    assert_eq!(
        deps,
        vec![("anodizer-core".to_string(), "0.8.0".to_string())],
        "inherited rename must be waited on under its real package name"
    );
}

/// A plain `<dep>.workspace = true` inherit whose version pin lives on
/// the workspace root entry must be waited on at that version — the same
/// propagation race exists whether the pin is on the leaf or the root.
#[test]
fn workspace_deps_for_crate_resolves_inherited_dep_version_from_root() {
    let tmp = tempfile::tempdir().expect("tempdir");
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &tmp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\", \"lib\"]\n\n\
             [workspace.dependencies]\nlib = { path = \"lib\", version = \"0.7.0\" }\n",
    );
    let app_dir = tmp.path().join("app");
    std::fs::create_dir_all(&app_dir).expect("mkdir app");
    let manifest = write_manifest(
        &app_dir,
        r#"
[package]
name = "app"
version = "0.7.0"

[dependencies]
lib.workspace = true
"#,
    );
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &tmp.path().join("lib/Cargo.toml"),
        "[package]\nname = \"lib\"\nversion = \"0.7.0\"\n",
    );
    let ws_names: HashSet<&str> = ["lib", "app"].iter().copied().collect();
    let deps = workspace_deps_for_crate(&manifest, &ws_names, &mut RootDepCache::new());
    assert_eq!(
        deps,
        vec![("lib".to_string(), "0.7.0".to_string())],
        "root-pinned inherit must be waited on at the root version"
    );
}

/// Disabled gate is a no-op even when deps are present — the master
/// switch protects single-crate workspaces (anodizer itself) from the
/// always-on polling cost.
#[test]
fn wait_for_workspace_deps_no_op_when_disabled() {
    // The gate returns before it sends anything; were it to send, the index
    // base is a refusing loopback port and any other host fails the test.
    let _env = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    use anodizer_core::test_helpers::env::EnvGuard;
    let _harness = EnvGuard::set("ANODIZE_TEST_HARNESS", "1");
    let _index = EnvGuard::set(
        "ANODIZER_TEST_CRATES_IO_INDEX_BASE",
        format!(
            "http://{}",
            anodizer_core::test_helpers::refusing_addr::refusing_addr()
        ),
    );
    let _offline = anodizer_core::test_helpers::network_guard::offline_process();
    let cfg = WaitForWorkspaceDepsConfig {
        enabled: Some(false),
        ..Default::default()
    };
    let log =
        anodizer_core::log::StageLogger::new("publish-test", anodizer_core::log::Verbosity::Normal);
    let deps = vec![("would-block".to_string(), "9.9.9".to_string())];
    wait_for_workspace_deps_to_appear("dummy", &deps, &cfg, &log)
        .expect("disabled gate must short-circuit before any HTTP");
}

/// Empty dep list is a no-op even when the gate is enabled — keeps
/// the publisher from paying HTTP-client-construction cost on every
/// crate even after deps have been filtered down to zero.
#[test]
fn wait_for_workspace_deps_no_op_when_no_deps() {
    // The gate returns before it sends anything; were it to send, the index
    // base is a refusing loopback port and any other host fails the test.
    let _env = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    use anodizer_core::test_helpers::env::EnvGuard;
    let _harness = EnvGuard::set("ANODIZE_TEST_HARNESS", "1");
    let _index = EnvGuard::set(
        "ANODIZER_TEST_CRATES_IO_INDEX_BASE",
        format!(
            "http://{}",
            anodizer_core::test_helpers::refusing_addr::refusing_addr()
        ),
    );
    let _offline = anodizer_core::test_helpers::network_guard::offline_process();
    let cfg = WaitForWorkspaceDepsConfig {
        enabled: Some(true),
        ..Default::default()
    };
    let log =
        anodizer_core::log::StageLogger::new("publish-test", anodizer_core::log::Verbosity::Normal);
    wait_for_workspace_deps_to_appear("dummy", &[], &cfg, &log)
        .expect("empty deps must short-circuit");
}

/// End-to-end: a local HTTP responder serves a populated sparse-index
/// response on first call, so the gate breaks out of its poll loop
/// after exactly one probe. Exercises `probe_dep_on_index` +
/// `parse_index_cksum_for_version` integration without hitting the
/// real crates.io.
#[test]
fn probe_dep_on_index_returns_true_when_version_present() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let body = r#"{"name":"cfgd-core","vers":"0.4.0","cksum":"abc","yanked":false}"#;
    let body_len = body.len();
    let resp: &'static str = Box::leak(
        format!("HTTP/1.1 200 OK\r\nContent-Length: {body_len}\r\n\r\n{body}").into_boxed_str(),
    );
    let (addr, _calls) = spawn_oneshot_http_responder(vec![resp]);
    let client =
        anodizer_core::http::blocking_client(std::time::Duration::from_secs(2)).expect("client");
    let url = format!("http://{addr}/cf/gd/cfgd-core");
    let found = probe_dep_on_index(&client, &url, "0.4.0").expect("probe ok");
    assert!(found, "version should be detected as present");
}

/// A 200 with a body that lacks the requested version returns
/// false — the gate must loop and retry, not treat any 2xx as
/// "dep present."
#[test]
fn probe_dep_on_index_returns_false_when_version_absent() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // Index has 0.3.0 but the wait is for 0.4.0.
    let body = r#"{"name":"cfgd-core","vers":"0.3.0","cksum":"old","yanked":false}"#;
    let body_len = body.len();
    let resp: &'static str = Box::leak(
        format!("HTTP/1.1 200 OK\r\nContent-Length: {body_len}\r\n\r\n{body}").into_boxed_str(),
    );
    let (addr, _calls) = spawn_oneshot_http_responder(vec![resp]);
    let client =
        anodizer_core::http::blocking_client(std::time::Duration::from_secs(2)).expect("client");
    let url = format!("http://{addr}/cf/gd/cfgd-core");
    let found = probe_dep_on_index(&client, &url, "0.4.0").expect("probe ok");
    assert!(!found, "missing version must return false, not error");
}

/// A 404 response (crate has never been published) returns false —
/// the gate keeps polling rather than bailing, because the dep's
/// upstream Release.yml run may still be in flight.
#[test]
fn probe_dep_on_index_returns_false_on_404() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _calls) =
        spawn_oneshot_http_responder(vec!["HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"]);
    let client =
        anodizer_core::http::blocking_client(std::time::Duration::from_secs(2)).expect("client");
    let url = format!("http://{addr}/cf/gd/cfgd-core");
    let found = probe_dep_on_index(&client, &url, "0.4.0").expect("404 is not an error");
    assert!(!found);
}

// Operator-facing log message helpers.

#[test]
fn run_start_and_done_messages_carry_counts() {
    assert_eq!(
        run_start_message(3),
        "starting cargo publish — processing 3 selected crates"
    );
    assert_eq!(
        run_per_crate_start_message("cfgd-core"),
        "starting per-crate cargo publish for 'cfgd-core'"
    );
    assert_eq!(
        crate::publisher_helpers::run_done_message("cargo", 2),
        "finished cargo publish — 2 configured crates considered"
    );
}

#[test]
fn run_no_eligible_crates_warning_names_the_total() {
    let w = crate::publisher_helpers::run_no_eligible_crates_warning("cargo", 5);
    assert!(w.starts_with("cargo publisher registered but 0 of 5 effective crates"));
    assert!(w.contains("--crate / --all"));
}

// strip_key_prefix — key-boundary check guarding `version` scans.

#[test]
fn strip_key_prefix_accepts_boundary_chars_only() {
    // Whitespace, `=`, and `.` are valid boundaries after the key.
    assert_eq!(
        strip_key_prefix("version = \"1.0\"", "version"),
        Some(" = \"1.0\"")
    );
    assert_eq!(
        strip_key_prefix("version= \"1.0\"", "version"),
        Some("= \"1.0\"")
    );
    assert_eq!(
        strip_key_prefix("version.workspace = true", "version"),
        Some(".workspace = true")
    );
    // A non-boundary continuation (`versioned`, `versions`) is rejected.
    assert_eq!(strip_key_prefix("versioned = 1", "version"), None);
    assert_eq!(strip_key_prefix("versions = []", "version"), None);
    // Bare key with nothing after it is rejected (not a key=value line).
    assert_eq!(strip_key_prefix("version", "version"), None);
}

// scan_section_version — section scoping + literal/workspace/none.

#[test]
fn scan_section_version_reads_literal_and_strips_inline_comment() {
    let body = "[package]\nname = \"x\"\nversion = \"1.2.3\" # pinned\n";
    assert_eq!(
        scan_section_version(body, "[package]"),
        CargoVersionRef::Literal("1.2.3".to_string())
    );
}

#[test]
fn scan_section_version_detects_dot_and_inline_workspace_inherit() {
    let dot = "[package]\nversion.workspace = true\n";
    assert_eq!(
        scan_section_version(dot, "[package]"),
        CargoVersionRef::Workspace
    );
    let inline = "[package]\nversion = { workspace = true }\n";
    assert_eq!(
        scan_section_version(inline, "[package]"),
        CargoVersionRef::Workspace
    );
}

#[test]
fn scan_section_version_stops_at_sibling_section_but_not_subtable() {
    // The version lives only in a SIBLING section -> None (scan stops at
    // `[dependencies]`, never reaching it).
    let sibling = "[package]\nname = \"x\"\n[dependencies]\nversion = \"9.9.9\"\n";
    assert_eq!(
        scan_section_version(sibling, "[package]"),
        CargoVersionRef::None
    );

    // A sub-table of the logical block does NOT end the scan: the version
    // after `[workspace.package.metadata.x]` is still found.
    let subtable = concat!(
        "[workspace.package]\n",
        "[workspace.package.metadata.docs]\n",
        "foo = 1\n",
        "version = \"7.7.7\"\n",
    );
    assert_eq!(
        scan_section_version(subtable, "[workspace.package]"),
        CargoVersionRef::Literal("7.7.7".to_string())
    );
}

#[test]
fn scan_section_version_skips_comment_lines() {
    let body = "# comment\n[package]\n# version = \"0.0.0\"\nversion = \"4.5.6\"\n";
    assert_eq!(
        scan_section_version(body, "[package]"),
        CargoVersionRef::Literal("4.5.6".to_string())
    );
}

// find_workspace_root_manifest — the workspace root cargo finds.

/// Searches upward from a leaf crate dir to the manifest carrying `[workspace]`.
#[test]
fn find_workspace_root_manifest_walks_up_to_workspace() {
    let root = tempfile::tempdir().expect("tempdir");
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &root.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/leaf\"]\n",
    );
    let leaf = root.path().join("crates").join("leaf");
    std::fs::create_dir_all(&leaf).unwrap();
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &leaf.join("Cargo.toml"),
        "[package]\nname = \"leaf\"\nversion = \"1.0.0\"\n",
    );
    let found = find_workspace_root_manifest(&leaf).expect("workspace root found");
    assert_eq!(
        std::fs::canonicalize(found).unwrap(),
        std::fs::canonicalize(root.path().join("Cargo.toml")).unwrap()
    );
}

/// A `[workspace.package.metadata.docs.rs]` sub-table makes the manifest
/// its own workspace root, as `cargo metadata` reads it.
#[test]
fn a_workspace_sub_table_makes_the_manifest_its_own_root() {
    let root = tempfile::tempdir().expect("tempdir");
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &root.path().join("Cargo.toml"),
        "[package]\nname = \"solo\"\n[workspace.package.metadata.docs.rs]\nall-features = true\n",
    );
    assert_eq!(
        find_workspace_root_manifest(root.path()).map(|m| std::fs::canonicalize(m).unwrap()),
        Some(std::fs::canonicalize(root.path().join("Cargo.toml")).unwrap())
    );
}

// publish_to_cargo — end-to-end orchestration in dry-run mode.
//
// Dry-run takes the early `ctx.is_dry_run()` branch: it builds the same
// expanded selection, eligibility map (skip/if gating), and topological
// `sorted_names` the live path uses, then emits per-crate start +
// `(dry-run) would run: <cmd>` status lines instead of shelling out. The
// captured status stream is therefore a faithful witness of the ordering
// and gating decisions WITHOUT any network or subprocess. Covers all
// three config modes — single-crate, workspace-lockstep, workspace
// per-crate — for the publish-graph traversal.

use anodizer_core::config::{PublishConfig, WorkspaceConfig};
// `Verbosity` / `LogLevel` are not in the file-level imports `super::*`
// re-exports; `StageLogger` is, but an explicit re-import of a glob item
// is permitted (explicit binding wins, same resolved path — no conflict).
use anodizer_core::log::{LogLevel, StageLogger, Verbosity};
use anodizer_core::test_helpers::TestContextBuilder;

/// A crate with a `publish.cargo` block (eligible for the cargo
/// publisher) plus the given workspace-internal `depends_on` edges.
fn cargo_crate(name: &str, deps: &[&str]) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        depends_on: Some(deps.iter().map(|s| s.to_string()).collect()),
        publish: Some(PublishConfig {
            cargo: Some(CargoPublishConfig::default()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A crate with the given `publish.cargo` config (so `skip:` / `if:`
/// can be exercised) and `depends_on` edges.
fn cargo_crate_with_cfg(name: &str, deps: &[&str], cfg: CargoPublishConfig) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        depends_on: Some(deps.iter().map(|s| s.to_string()).collect()),
        publish: Some(PublishConfig {
            cargo: Some(cfg),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A crate with NO `publish.cargo` block — present in the config (so it
/// participates in `depends_on` resolution) but not eligible to publish.
fn plain_crate(name: &str, deps: &[&str]) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        depends_on: Some(deps.iter().map(|s| s.to_string()).collect()),
        ..Default::default()
    }
}

/// Run `publish_to_cargo` in dry-run mode with a capturing logger and
/// return the ordered list of crate names whose per-crate-start line was
/// emitted — i.e. the order `publish_to_cargo` traversed the publish graph.
fn dry_run_publish_order(ctx: &mut Context) -> Vec<String> {
    let (log, cap) = StageLogger::with_capture("publish-test", Verbosity::Normal);
    let selected = ctx.options.selected_crates.clone();
    let mut record = Vec::new();
    publish_to_cargo(ctx, &selected, &log, &mut record).expect("dry-run publish must succeed");
    // Each crate emits `run_per_crate_start_message(name)` exactly once
    // (at verbose), in topological order, before its `(dry-run) would
    // run` line.
    cap.all_messages()
        .into_iter()
        .filter(|(lvl, _)| *lvl == LogLevel::Verbose)
        .filter_map(|(_, m)| {
            m.strip_prefix("starting per-crate cargo publish for '")
                .and_then(|rest| rest.strip_suffix('\''))
                .map(str::to_string)
        })
        .collect()
}

// resolve_workspace_cargo_token — the workspace credential-decision ladder
//
// The ladder (auth: token / auto / oidc × ambient-token × OIDC-context) was
// previously exercised only incidentally, by the real-run integration tests on
// a host that happened to carry a `CARGO_REGISTRY_TOKEN`. These drive it
// directly through the builder's `MapEnvSource`, so every branch is proven
// without touching the process environment (no `#[serial]`, parallel-safe).

/// A context whose crate universe is `crates`, with `env` seeded into the
/// `MapEnvSource` the resolver reads (`env_source().var` / `env_var`).
fn auth_ctx(crates: Vec<CrateConfig>, env: &[(&str, &str)]) -> Context {
    // `sealed_env()` forces a CLOSED MapEnvSource even when `env` is empty, so
    // the resolver never observes the host's ambient `CARGO_REGISTRY_TOKEN` /
    // OIDC vars — the exact leak that let these branches pass only on a
    // token-carrying box.
    let mut b = TestContextBuilder::new().crates(crates).sealed_env();
    for (k, v) in env {
        b = b.env(*k, *v);
    }
    b.build()
}

/// A cargo-eligible crate carrying the given auth mode and (optional) custom
/// index.
fn cargo_auth_crate(
    name: &str,
    auth: Option<anodizer_core::config::CargoAuthMode>,
    index: Option<&str>,
) -> CrateConfig {
    cargo_crate_with_cfg(
        name,
        &[],
        CargoPublishConfig {
            auth,
            index: index.map(str::to_string),
            ..Default::default()
        },
    )
}

/// `auth: token` inherits the ambient token path — Ok(None) WITHOUT consulting
/// the environment (no token and no OIDC context still never bails).
#[test]
fn resolve_token_mode_returns_none_without_any_env() {
    use anodizer_core::config::CargoAuthMode;
    let ctx = auth_ctx(
        vec![cargo_auth_crate("a", Some(CargoAuthMode::Token), None)],
        &[],
    );
    let got = resolve_workspace_cargo_token(
        &ctx,
        &anodizer_core::retry::RetryPolicy::PREFLIGHT,
        None,
        &quiet_log(),
    )
    .expect("token mode never errors during resolution");
    assert_eq!(
        got, None,
        "token mode inherits the ambient token; nothing issued"
    );
}

/// `auth: auto` with an ambient `CARGO_REGISTRY_TOKEN` takes the token path
/// (Ok(None)) — no token request attempted.
#[test]
fn resolve_auto_with_ambient_token_returns_none() {
    use anodizer_core::config::CargoAuthMode;
    let ctx = auth_ctx(
        vec![cargo_auth_crate("a", Some(CargoAuthMode::Auto), None)],
        &[("CARGO_REGISTRY_TOKEN", "deadbeef")],
    );
    let got = resolve_workspace_cargo_token(
        &ctx,
        &anodizer_core::retry::RetryPolicy::PREFLIGHT,
        None,
        &quiet_log(),
    )
    .expect("auto with a token never errors");
    assert_eq!(got, None);
}

/// `auth: auto` with NEITHER an ambient token NOR an OIDC context is a hard
/// error — the run refuses to proceed credential-less rather than reach a
/// `cargo publish` that would fail unauthenticated.
#[test]
fn resolve_auto_without_token_or_oidc_bails() {
    use anodizer_core::config::CargoAuthMode;
    let ctx = auth_ctx(
        vec![cargo_auth_crate("a", Some(CargoAuthMode::Auto), None)],
        &[],
    );
    let err = resolve_workspace_cargo_token(
        &ctx,
        &anodizer_core::retry::RetryPolicy::PREFLIGHT,
        None,
        &quiet_log(),
    )
    .expect_err("auto with no credential must bail");
    assert!(
        err.to_string().contains("no credential available"),
        "unexpected error: {err:#}"
    );
}

/// `auth: oidc` against a CUSTOM registry (Trusted Publishing is crates.io-only)
/// bails on the registry check BEFORE any token request — even with a full OIDC
/// context present.
#[test]
fn resolve_oidc_against_custom_registry_bails() {
    use anodizer_core::config::CargoAuthMode;
    let ctx = auth_ctx(
        vec![cargo_auth_crate(
            "a",
            Some(CargoAuthMode::Oidc),
            Some("sparse+https://custom.example/"),
        )],
        &[
            ("ACTIONS_ID_TOKEN_REQUEST_URL", "http://127.0.0.1:1/token"),
            ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "x"),
        ],
    );
    let err = resolve_workspace_cargo_token(
        &ctx,
        &anodizer_core::retry::RetryPolicy::PREFLIGHT,
        None,
        &quiet_log(),
    )
    .expect_err("oidc + custom registry is unsupported");
    assert!(
        err.to_string().contains("only supported against crates.io"),
        "unexpected error: {err:#}"
    );
}

/// No active cargo config in the universe ⇒ nothing to authenticate ⇒ Ok(None),
/// regardless of environment.
#[test]
fn resolve_no_active_cargo_config_returns_none() {
    let ctx = auth_ctx(vec![plain_crate("plain", &[])], &[]);
    let got = resolve_workspace_cargo_token(
        &ctx,
        &anodizer_core::retry::RetryPolicy::PREFLIGHT,
        None,
        &quiet_log(),
    )
    .expect("no active cargo config never errors");
    assert_eq!(got, None);
}

/// `release --crate x`: `x` is `auth: token` (ambient token present), a
/// DESELECTED sibling `y` is `auth: oidc` with no OIDC context available.
/// The resolver must apply the same `selected_crates` scoping as
/// `active_cargo_configs` and never even look at `y` — Ok(None) via the
/// token path, no token request and no error attributable to the
/// out-of-scope sibling.
#[test]
fn resolve_ignores_deselected_sibling_oidc_block() {
    use anodizer_core::config::CargoAuthMode;
    let x = cargo_auth_crate("x", Some(CargoAuthMode::Token), None);
    let y = cargo_auth_crate("y", Some(CargoAuthMode::Oidc), None);
    let ctx = TestContextBuilder::new()
        .crates(vec![x, y])
        .selected_crates(vec!["x".to_string()])
        .sealed_env()
        .env("CARGO_REGISTRY_TOKEN", "deadbeef")
        .build();
    let got = resolve_workspace_cargo_token(
        &ctx,
        &anodizer_core::retry::RetryPolicy::PREFLIGHT,
        None,
        &quiet_log(),
    )
    .expect("deselected y's auth:oidc must not be considered; x's ambient token resolves cleanly");
    assert_eq!(
        got, None,
        "x is auth:token with an ambient token present; the resolver must take the token path, \
         not exchange a token against y's out-of-scope oidc block"
    );
}

/// `auth: auto` with NO ambient token but a PRESENT OIDC context routes to the
/// token path, NOT the credential-less bail. The request fails here (the OIDC
/// endpoint is an unreachable localhost sentinel), which is exactly the point:
/// the error is a token-request failure, proving the ladder CHOSE to request one.
#[test]
fn resolve_auto_without_token_but_oidc_context_routes_to_mint() {
    use anodizer_core::config::CargoAuthMode;
    let ctx = auth_ctx(
        vec![cargo_auth_crate("a", Some(CargoAuthMode::Auto), None)],
        &[
            ("ACTIONS_ID_TOKEN_REQUEST_URL", "http://127.0.0.1:1/token"),
            ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "x"),
        ],
    );
    let no_retry = anodizer_core::retry::RetryPolicy {
        max_attempts: 1,
        base_delay: std::time::Duration::from_millis(1),
        max_delay: std::time::Duration::from_millis(1),
    };
    let err = resolve_workspace_cargo_token(&ctx, &no_retry, None, &quiet_log())
        .expect_err("a token exchange against an unreachable OIDC endpoint fails");
    assert!(
        !err.to_string().contains("no credential available"),
        "auto must route to the token exchange when an OIDC context exists: {err:#}"
    );
}

/// Single-crate mode: one eligible crate with no deps publishes itself
/// and only itself. The expanded selection is exactly `[the crate]`.
#[test]
fn publish_to_cargo_single_crate_mode_publishes_the_one_crate() {
    let mut ctx = TestContextBuilder::new()
        .crates(vec![cargo_crate("solo", &[])])
        .selected_crates(vec!["solo".to_string()])
        .dry_run(true)
        .build();
    assert_eq!(dry_run_publish_order(&mut ctx), vec!["solo"]);
}

/// Workspace-lockstep mode: every crate lives under top-level
/// `crates:` and a single `--crate cfgd` selection expands transitively
/// to its dependency chain, published dependencies-first.
#[test]
fn publish_to_cargo_lockstep_orders_dependency_before_dependent() {
    let mut ctx = TestContextBuilder::new()
        .crates(vec![
            cargo_crate("cfgd", &["cfgd-core"]),
            cargo_crate("cfgd-core", &[]),
        ])
        // Select only the leaf binary; the dependency must be pulled in
        // by expand_with_transitive_deps and published FIRST.
        .selected_crates(vec!["cfgd".to_string()])
        .dry_run(true)
        .build();
    assert_eq!(dry_run_publish_order(&mut ctx), vec!["cfgd-core", "cfgd"]);
}

/// Workspace-lockstep, three-level chain: a→b→c must publish c, b, a in
/// strict topological order regardless of declaration order.
#[test]
fn publish_to_cargo_lockstep_orders_three_level_chain() {
    let mut ctx = TestContextBuilder::new()
        .crates(vec![
            cargo_crate("a", &["b"]),
            cargo_crate("b", &["c"]),
            cargo_crate("c", &[]),
        ])
        .selected_crates(vec!["a".to_string()])
        .dry_run(true)
        .build();
    assert_eq!(dry_run_publish_order(&mut ctx), vec!["c", "b", "a"]);
}

/// Workspace per-crate mode: crates live under `workspaces:` (NOT
/// top-level `crates:`). `all_crates` overlays the workspace members,
/// and a cross-member dep is still ordered dependency-first.
#[test]
fn publish_to_cargo_per_crate_workspace_orders_across_members() {
    let core_ws = WorkspaceConfig {
        name: "core-ws".to_string(),
        crates: vec![cargo_crate("cfgd-core", &[])],
        ..Default::default()
    };
    let app_ws = WorkspaceConfig {
        name: "app-ws".to_string(),
        crates: vec![cargo_crate("cfgd", &["cfgd-core"])],
        ..Default::default()
    };
    let mut ctx = TestContextBuilder::new()
        .workspaces(vec![core_ws, app_ws])
        .selected_crates(vec!["cfgd".to_string()])
        .dry_run(true)
        .build();
    // cfgd-core lives in a DIFFERENT workspace than cfgd, yet the cross-
    // workspace depends_on edge still forces it to publish first.
    assert_eq!(dry_run_publish_order(&mut ctx), vec!["cfgd-core", "cfgd"]);
}

/// A dependency without its own `publish.cargo` block is pulled into the
/// graph for ordering but is itself NOT published — only cargo-eligible
/// crates appear in the emitted order, and the eligible dependent still
/// publishes.
#[test]
fn publish_to_cargo_skips_dep_lacking_cargo_block() {
    let mut ctx = TestContextBuilder::new()
        .crates(vec![
            cargo_crate("app", &["helper"]),
            plain_crate("helper", &[]),
        ])
        .selected_crates(vec!["app".to_string()])
        .dry_run(true)
        .build();
    // `helper` has no publish.cargo → not in cargo_cfgs → filtered out of
    // `publishable`; only `app` is published.
    assert_eq!(dry_run_publish_order(&mut ctx), vec!["app"]);
}

/// `publish.cargo.skip: true` removes the crate from the eligible set
/// even though it carries a cargo block — the other eligible crate still
/// publishes.
#[test]
fn publish_to_cargo_honors_skip_true() {
    let skipped = cargo_crate_with_cfg(
        "skipme",
        &[],
        CargoPublishConfig {
            skip: Some(anodizer_core::config::StringOrBool::Bool(true)),
            ..Default::default()
        },
    );
    let mut ctx = TestContextBuilder::new()
        .crates(vec![skipped, cargo_crate("keepme", &[])])
        .selected_crates(vec!["skipme".to_string(), "keepme".to_string()])
        .dry_run(true)
        .build();
    assert_eq!(dry_run_publish_order(&mut ctx), vec!["keepme"]);
}

/// `publish.cargo.if: "false"` (a falsy `if` condition) gates the crate
/// out of the eligible set — the live path renders the template and
/// drops the crate when it evaluates falsy.
#[test]
fn publish_to_cargo_honors_falsy_if_condition() {
    let gated = cargo_crate_with_cfg(
        "gated",
        &[],
        CargoPublishConfig {
            if_condition: Some("false".to_string()),
            ..Default::default()
        },
    );
    let mut ctx = TestContextBuilder::new()
        .crates(vec![gated, cargo_crate("open", &[])])
        .selected_crates(vec!["gated".to_string(), "open".to_string()])
        .dry_run(true)
        .build();
    assert_eq!(dry_run_publish_order(&mut ctx), vec!["open"]);
}

/// `if: "true"` keeps the crate eligible — the truthy branch of the
/// `if` gate is the complement of the falsy test above.
#[test]
fn publish_to_cargo_keeps_crate_when_if_condition_truthy() {
    let gated = cargo_crate_with_cfg(
        "gated",
        &[],
        CargoPublishConfig {
            if_condition: Some("true".to_string()),
            ..Default::default()
        },
    );
    let mut ctx = TestContextBuilder::new()
        .crates(vec![gated])
        .selected_crates(vec!["gated".to_string()])
        .dry_run(true)
        .build();
    assert_eq!(dry_run_publish_order(&mut ctx), vec!["gated"]);
}

/// The `--skip=cargo` stage gate short-circuits `publish_to_cargo`
/// before any per-crate work: no crate-start lines are emitted even
/// though an eligible crate is selected.
#[test]
fn publish_to_cargo_short_circuits_when_stage_skipped() {
    let mut ctx = TestContextBuilder::new()
        .crates(vec![cargo_crate("solo", &[])])
        .selected_crates(vec!["solo".to_string()])
        .skip_stages(vec!["cargo".to_string()])
        .dry_run(true)
        .build();
    assert!(
        dry_run_publish_order(&mut ctx).is_empty(),
        "--skip=cargo must publish nothing"
    );
}

/// The dry-run command line for each crate reflects its per-crate
/// `publish.cargo` config (here `--no-verify` + the implicit
/// `--allow-dirty`), proving the cfg→argv wiring survives the
/// orchestration, not just the unit `publish_command` call.
#[test]
fn publish_to_cargo_dry_run_emits_configured_flags() {
    let crate_cfg = cargo_crate_with_cfg(
        "flagged",
        &[],
        CargoPublishConfig {
            no_verify: Some(true),
            ..Default::default()
        },
    );
    let mut ctx = TestContextBuilder::new()
        .crates(vec![crate_cfg])
        .selected_crates(vec!["flagged".to_string()])
        .dry_run(true)
        .build();
    let (log, cap) = StageLogger::with_capture("publish-test", Verbosity::Normal);
    let selected = ctx.options.selected_crates.clone();
    let mut record = Vec::new();
    publish_to_cargo(&mut ctx, &selected, &log, &mut record).expect("dry-run ok");
    let dry_line = cap
        .all_messages()
        .into_iter()
        .find_map(|(_, m)| m.strip_prefix("(dry-run) would run: ").map(str::to_string))
        .expect("dry-run command line emitted");
    assert!(
        dry_line.contains("cargo publish -p flagged"),
        "missing publish target: {dry_line}"
    );
    assert!(
        dry_line.contains("--no-verify"),
        "configured --no-verify not threaded into dry-run cmd: {dry_line}"
    );
    assert!(
        dry_line.contains("--allow-dirty"),
        "implicit --allow-dirty missing: {dry_line}"
    );
}

/// Diamond graph (d depends on b and c, both depend on a) publishes `a`
/// first and `d` last; the two middle crates appear in the
/// deterministic alphabetical seed order the topo-sort guarantees.
#[test]
fn publish_to_cargo_orders_diamond_dependency_graph() {
    let mut ctx = TestContextBuilder::new()
        .crates(vec![
            cargo_crate("d", &["b", "c"]),
            cargo_crate("b", &["a"]),
            cargo_crate("c", &["a"]),
            cargo_crate("a", &[]),
        ])
        .selected_crates(vec!["d".to_string()])
        .dry_run(true)
        .build();
    let order = dry_run_publish_order(&mut ctx);
    assert_eq!(order.first().map(String::as_str), Some("a"), "root first");
    assert_eq!(order.last().map(String::as_str), Some("d"), "sink last");
    // b and c are independent middles — deterministic alpha seed order.
    assert_eq!(order, vec!["a", "b", "c", "d"]);
}

// cargo_publish_plan — the #25 single-source-of-truth extraction.
//
// Asserts the resolved plan directly (order + per-crate cfgs + per-crate
// versions) rather than only the dry-run log, so a regression in the
// version/cfg resolution shows up even if the ordering stays correct.
// Covered across all three config modes per the all-modes requirement.

/// Quiet logger for plan resolution — the plan emits skip/if status
/// lines that go uninspected here, so a non-capturing logger suffices.
fn quiet_log() -> StageLogger {
    StageLogger::new("publish-test", Verbosity::Normal)
}

/// Write a `[package]` manifest pinning `version` under a fresh subdir of
/// `root` and return a cargo-eligible `CrateConfig` rooted there, so the
/// plan's per-crate version resolution reads a REAL on-disk version
/// instead of the cwd manifest. `cfg` controls the publish.cargo block.
fn disk_crate(
    root: &std::path::Path,
    name: &str,
    version: &str,
    deps: &[&str],
    cfg: CargoPublishConfig,
) -> CrateConfig {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("mkdir crate dir");
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &dir.join("Cargo.toml"),
        &format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\n"),
    );
    CrateConfig {
        name: name.to_string(),
        path: dir.display().to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        depends_on: Some(deps.iter().map(|s| s.to_string()).collect()),
        publish: Some(PublishConfig {
            cargo: Some(cfg),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Single-crate mode: the plan resolves exactly the one selected crate,
/// carries its cargo cfg, and reads the crate's own on-disk version.
#[test]
fn cargo_publish_plan_single_crate_resolves_order_cfg_and_version() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let solo = disk_crate(
        tmp.path(),
        "solo",
        "1.2.3",
        &[],
        CargoPublishConfig {
            no_verify: Some(true),
            ..Default::default()
        },
    );
    let mut ctx = TestContextBuilder::new()
        .tag("v9.9.9") // release version differs from the on-disk version
        .crates(vec![solo])
        .selected_crates(vec!["solo".to_string()])
        .build();
    let plan =
        cargo_publish_plan(&mut ctx, &["solo".to_string()], &quiet_log()).expect("plan resolves");

    assert_eq!(plan.order, vec!["solo"]);
    // cfg survives into the plan map verbatim.
    assert_eq!(plan.cfgs.get("solo").and_then(|c| c.no_verify), Some(true));
    // Version is read from the crate's own manifest, not the release tag.
    assert_eq!(plan.versions.get("solo").map(String::as_str), Some("1.2.3"));
}

/// Workspace-lockstep mode: a `--crate` selection of the leaf expands
/// transitively, the plan orders the dependency first, and EACH crate's
/// own on-disk version is resolved (mixed cadence: 0.4.0 vs 0.4.1).
#[test]
fn cargo_publish_plan_lockstep_orders_deps_and_resolves_both_versions() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let core = disk_crate(
        tmp.path(),
        "cfgd-core",
        "0.4.0",
        &[],
        CargoPublishConfig::default(),
    );
    let app = disk_crate(
        tmp.path(),
        "cfgd",
        "0.4.1",
        &["cfgd-core"],
        CargoPublishConfig::default(),
    );
    let mut ctx = TestContextBuilder::new()
        .tag("v0.4.0")
        .crates(vec![app, core])
        .selected_crates(vec!["cfgd".to_string()])
        .build();
    let plan =
        cargo_publish_plan(&mut ctx, &["cfgd".to_string()], &quiet_log()).expect("plan resolves");

    assert_eq!(plan.order, vec!["cfgd-core", "cfgd"]);
    assert_eq!(
        plan.versions.get("cfgd-core").map(String::as_str),
        Some("0.4.0")
    );
    // Distinct per-crate version proves the plan reads each manifest.
    assert_eq!(plan.versions.get("cfgd").map(String::as_str), Some("0.4.1"));
    // Both eligible crates have a (default) cargo cfg recorded.
    assert!(plan.cfgs.contains_key("cfgd-core"));
    assert!(plan.cfgs.contains_key("cfgd"));
}

/// Like [`disk_crate`] but writes the intra-workspace deps into the crate's
/// real `Cargo.toml` `[dependencies]` and leaves the config `depends_on`
/// UNSET — so the plan must DERIVE the publish order from the manifest (the
/// same source the post-publish index poll and wait-for-deps gate read),
/// reproducing the environment where the config-load `depends_on` derivation
/// yielded nothing.
fn disk_crate_manifest_deps(
    root: &std::path::Path,
    name: &str,
    version: &str,
    manifest_deps: &[&str],
) -> CrateConfig {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("mkdir crate dir");
    let mut manifest = format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\n");
    if !manifest_deps.is_empty() {
        manifest.push_str("\n[dependencies]\n");
        for dep in manifest_deps {
            manifest.push_str(&format!("{dep}.workspace = true\n"));
        }
    }
    anodizer_core::test_helpers::cargo_fixture::write_manifest(&dir.join("Cargo.toml"), &manifest);
    CrateConfig {
        name: name.to_string(),
        path: dir.display().to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        depends_on: None,
        publish: Some(PublishConfig {
            cargo: Some(CargoPublishConfig::default()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Regression: with config `depends_on` UNSET, the publish order is derived
/// from each crate's `Cargo.toml` — never left empty, which made
/// `topological_sort` fall back to an alphabetical order that would publish a
/// dependent before its dependency and hard-failed on crates.io. Names are
/// chosen so the alphabetical fallback would be WRONG (`aaa-app` sorts before
/// its `zzz-lib` dependency), so a correct dependency-first order must invert
/// the alphabetical one — proving the fix, not an alphabetical coincidence.
#[test]
fn cargo_publish_plan_derives_order_from_cargo_toml_when_depends_on_unset() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let lib = disk_crate_manifest_deps(tmp.path(), "zzz-lib", "0.1.0", &[]);
    let app = disk_crate_manifest_deps(tmp.path(), "aaa-app", "0.1.0", &["zzz-lib"]);
    let mut ctx = TestContextBuilder::new()
        .tag("v0.1.0")
        .crates(vec![app, lib])
        .build();
    let plan = cargo_publish_plan(&mut ctx, &[], &quiet_log()).expect("plan resolves");

    // Dependency-first, inverting the (wrong) alphabetical fallback.
    assert_eq!(plan.order, vec!["zzz-lib", "aaa-app"]);
    // The derived edge is exposed for the post-publish index-poll gate.
    assert_eq!(
        plan.deps.get("aaa-app").map(Vec::as_slice),
        Some(["zzz-lib".to_string()].as_slice())
    );
}

/// Before the tag writeback the manifests still hold the last release, so a
/// probe keyed on them asks the index about a version this tree will not
/// publish. A planned version replaces the manifest read for that crate only.
#[test]
fn cargo_publish_plan_reads_the_planned_version_before_the_manifest() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let lib = disk_crate_manifest_deps(tmp.path(), "zzz-lib", "0.1.0", &[]);
    let app = disk_crate_manifest_deps(tmp.path(), "aaa-app", "0.1.0", &["zzz-lib"]);
    let mut ctx = TestContextBuilder::new()
        .tag("v0.1.0")
        .crates(vec![app, lib])
        .build();
    ctx.planned_crate_versions
        .insert("aaa-app".to_string(), "0.2.0".to_string());
    let plan = cargo_publish_plan(&mut ctx, &[], &quiet_log()).expect("plan resolves");

    assert_eq!(
        plan.versions.get("aaa-app").map(String::as_str),
        Some("0.2.0")
    );
    assert_eq!(
        plan.versions.get("zzz-lib").map(String::as_str),
        Some("0.1.0")
    );
}

/// `reconcile()` packages the tree the publish packaged: the binstall table
/// is written into `Cargo.toml` before `cargo package` runs, so the stub
/// cargo must see it there. v0.28.0's publish-oidc re-run compared a
/// packaging of the unrewritten tree against the published crate and called
/// every crate diverged. And the probe puts the manifest back afterwards: a
/// rewrite left behind dirties the tree the release's dirty-tree gate refuses
/// moments later.
#[test]
#[serial_test::serial(path_env)]
fn reconcile_packages_with_the_binstall_table_and_restores_the_manifest() {
    use anodizer_core::config::BinstallConfig;
    use anodizer_core::test_helpers::env::EnvGuard;
    use anodizer_core::test_helpers::fake_tool::FakeToolDir;
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder,
    };

    let _env = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().expect("tempdir");
    let git = |args: &[&str]| {
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = std::process::Command::new("git");
                cmd.args(args).current_dir(tmp.path());
                cmd
            },
            "git",
        );
        assert!(out.status.success(), "git {args:?} failed");
    };
    let mut app = disk_crate_manifest_deps(tmp.path(), "aaa-app", "0.1.0", &[]);
    app.binstall = Some(BinstallConfig {
        enabled: Some(true),
        pkg_url: Some("https://example.invalid/{{ Version }}".to_string()),
        ..Default::default()
    });
    let manifest_path = tmp.path().join("aaa-app").join("Cargo.toml");
    let before = std::fs::read(&manifest_path).expect("manifest");
    git(&["init", "-q"]);
    git(&["-c", "user.email=t@t", "-c", "user.name=t", "add", "."]);
    git(&[
        "-c",
        "user.email=t@t",
        "-c",
        "user.name=t",
        "commit",
        "-q",
        "-m",
        "init",
    ]);
    git(&["tag", "v0.1.0"]);

    // The index says the version is published, so reconcile goes on to the
    // binstall step; the cargo stub then fails the content check, which is
    // after the write this test is about.
    let body = r#"{"name":"aaa-app","vers":"0.1.0","cksum":"00"}"#;
    let response: &'static str = Box::leak(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_boxed_str(),
    );
    let (addr, _requests) = spawn_scripted_responder(vec![ScriptedRoute {
        method: "GET",
        path_pattern: "/aa/a-/aaa-app",
        response,
        times: None,
    }]);
    let _harness = EnvGuard::set("ANODIZE_TEST_HARNESS", "1");
    let _index = EnvGuard::set(
        "ANODIZER_TEST_CRATES_IO_INDEX_BASE",
        format!("http://{addr}"),
    );
    // A packaging that succeeds goes on to fetch the published `.crate`;
    // that fetch is refused, and any request off the loopback fails here.
    let _static = EnvGuard::set(
        "ANODIZER_TEST_CRATES_IO_STATIC_BASE",
        format!(
            "http://{}",
            anodizer_core::test_helpers::refusing_addr::refusing_addr()
        ),
    );
    let _offline = anodizer_core::test_helpers::network_guard::offline_process();
    let tools = FakeToolDir::new();
    // The stub captures the manifest as it stands when `cargo package` runs,
    // then fails so the probe stops at the content check. The capture is a
    // shell script, which the fake tool renders on unix only. On Windows the
    // `.cmd` stub is out of reach of a bare `cargo` spawn and `tools.path()`
    // leaves off the directory of the real `cargo.exe`, so packaging fails to
    // start; the restore half is still checked there.
    let captured = tmp.path().join("captured-Cargo.toml");
    #[cfg(unix)]
    tools
        .tool("cargo")
        .script(format!("cp Cargo.toml '{}'\nexit 1\n", captured.display()))
        .install();
    #[cfg(not(unix))]
    tools.tool("cargo").exit(1).install();
    // The stub cargo goes first; git stays reachable for the tag lookup.
    let _path = EnvGuard::set("PATH", tools.path());

    let mut ctx = TestContextBuilder::new()
        .tag("v0.1.0")
        .project_root(tmp.path().to_path_buf())
        .crates(vec![app])
        .build();
    let state = anodizer_core::Publisher::reconcile(&CargoPublisher::new(), &mut ctx)
        .expect("reconcile ok");

    // The stub cargo fails the content check, which is after the binstall
    // step: reaching it proves the binstall render ran and did not fail.
    let anodizer_core::ReconcileState::Unknown { reason } = &state else {
        panic!("the content check must run after the binstall step: {state:?}");
    };
    assert!(
        !reason.starts_with("binstall metadata") && reason.contains("cargo"),
        "the binstall step must render and the cargo check must follow: {reason}"
    );
    #[cfg(unix)]
    {
        let seen_by_cargo = std::fs::read_to_string(&captured).expect("the stub cargo ran");
        assert!(
            seen_by_cargo.contains("[package.metadata.binstall]"),
            "cargo package must see the binstall table the publish wrote: {seen_by_cargo}"
        );
    }
    #[cfg(not(unix))]
    let _ = captured;
    assert_eq!(
        std::fs::read(&manifest_path).expect("manifest"),
        before,
        "reconcile must put Cargo.toml back once the comparison is done"
    );
}

/// A dependency cycle in the Cargo.toml graph makes `topological_sort` append
/// the cycle members in input order — an order that violates a real edge.
/// `validate_publish_order` must reject it BEFORE any one-way-door publish,
/// with an actionable message, rather than let crates.io fail mid-loop where
/// the retry layer misreports it as transient index lag.
#[test]
fn cargo_publish_plan_rejects_dependency_cycle() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let a = disk_crate_manifest_deps(tmp.path(), "crate-a", "0.1.0", &["crate-b"]);
    let b = disk_crate_manifest_deps(tmp.path(), "crate-b", "0.1.0", &["crate-a"]);
    let mut ctx = TestContextBuilder::new()
        .tag("v0.1.0")
        .crates(vec![a, b])
        .build();
    let msg = match cargo_publish_plan(&mut ctx, &[], &quiet_log()) {
        Ok(_) => panic!("cyclic publish graph must be rejected before publishing"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        msg.contains("publish order is broken"),
        "unexpected error: {msg}"
    );
}

/// Workspace per-crate mode: members live under `workspaces:` and the
/// plan overlays them into `all_crates`, orders a cross-member dep
/// first, and records each member's cfg/version from disk.
#[test]
fn cargo_publish_plan_per_crate_workspace_overlays_members() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let core = disk_crate(
        tmp.path(),
        "cfgd-core",
        "0.3.0",
        &[],
        CargoPublishConfig::default(),
    );
    let app = disk_crate(
        tmp.path(),
        "cfgd",
        "2.0.0",
        &["cfgd-core"],
        CargoPublishConfig::default(),
    );
    let core_ws = WorkspaceConfig {
        name: "core-ws".to_string(),
        crates: vec![core],
        ..Default::default()
    };
    let app_ws = WorkspaceConfig {
        name: "app-ws".to_string(),
        crates: vec![app],
        ..Default::default()
    };
    let mut ctx = TestContextBuilder::new()
        .tag("v2.0.0")
        .workspaces(vec![core_ws, app_ws])
        .selected_crates(vec!["cfgd".to_string()])
        .build();
    let plan =
        cargo_publish_plan(&mut ctx, &["cfgd".to_string()], &quiet_log()).expect("plan resolves");

    assert_eq!(plan.order, vec!["cfgd-core", "cfgd"]);
    // `all_crates` is the overlay both members are drawn from.
    let names: HashSet<&str> = plan.all_crates.iter().map(|c| c.name.as_str()).collect();
    assert!(names.contains("cfgd-core") && names.contains("cfgd"));
    // Cross-member crates resolve their distinct on-disk versions.
    assert_eq!(
        plan.versions.get("cfgd-core").map(String::as_str),
        Some("0.3.0")
    );
    assert_eq!(plan.versions.get("cfgd").map(String::as_str), Some("2.0.0"));
}

/// A `skip: true` crate is dropped from BOTH the cfg map and the order —
/// the plan is the single source of truth, so the skip must not leave a
/// dangling cfg entry that a later consumer could publish.
#[test]
fn cargo_publish_plan_skip_true_removes_from_cfgs_and_order() {
    let skipped = cargo_crate_with_cfg(
        "skipme",
        &[],
        CargoPublishConfig {
            skip: Some(anodizer_core::config::StringOrBool::Bool(true)),
            ..Default::default()
        },
    );
    let mut ctx = TestContextBuilder::new()
        .tag("v1.0.0")
        .crates(vec![skipped, cargo_crate("keepme", &[])])
        .selected_crates(vec!["skipme".to_string(), "keepme".to_string()])
        .build();
    let plan = cargo_publish_plan(
        &mut ctx,
        &["skipme".to_string(), "keepme".to_string()],
        &quiet_log(),
    )
    .expect("plan resolves");

    assert_eq!(plan.order, vec!["keepme"]);
    assert!(
        !plan.cfgs.contains_key("skipme"),
        "skip=true must drop the cfg entry too: {:?}",
        plan.cfgs.keys().collect::<Vec<_>>()
    );
}

/// A falsy `if:` condition drops the crate from the plan; the surviving
/// crate keeps its cfg + order. Complements the skip test (separate gate).
#[test]
fn cargo_publish_plan_falsy_if_drops_crate() {
    let gated = cargo_crate_with_cfg(
        "gated",
        &[],
        CargoPublishConfig {
            if_condition: Some("false".to_string()),
            ..Default::default()
        },
    );
    let mut ctx = TestContextBuilder::new()
        .tag("v1.0.0")
        .crates(vec![gated, cargo_crate("open", &[])])
        .selected_crates(vec!["gated".to_string(), "open".to_string()])
        .build();
    let plan = cargo_publish_plan(
        &mut ctx,
        &["gated".to_string(), "open".to_string()],
        &quiet_log(),
    )
    .expect("plan resolves");
    assert_eq!(plan.order, vec!["open"]);
    assert!(!plan.cfgs.contains_key("gated"));
}

/// Empty selection (no `--crate`) means "all eligible crates": every
/// crate with a publish.cargo block ends up in the plan, ordered topo.
#[test]
fn cargo_publish_plan_empty_selection_takes_all_eligible() {
    let mut ctx = TestContextBuilder::new()
        .tag("v1.0.0")
        .crates(vec![cargo_crate("app", &["lib"]), cargo_crate("lib", &[])])
        .build();
    let plan = cargo_publish_plan(&mut ctx, &[], &quiet_log()).expect("plan resolves");
    assert_eq!(plan.order, vec!["lib", "app"]);
}

/// A malformed `if:` template (unterminated Tera expression) propagates
/// the render error out of plan resolution rather than silently keeping
/// or dropping the crate.
#[test]
fn cargo_publish_plan_propagates_if_render_error() {
    let bad = cargo_crate_with_cfg(
        "bad",
        &[],
        CargoPublishConfig {
            // Unbalanced delimiters — Tera render must error.
            if_condition: Some("{{ unterminated".to_string()),
            ..Default::default()
        },
    );
    let mut ctx = TestContextBuilder::new()
        .tag("v1.0.0")
        .crates(vec![bad])
        .selected_crates(vec!["bad".to_string()])
        .build();
    // CargoPublishPlan is not Debug, so match rather than expect_err.
    let chain = match cargo_publish_plan(&mut ctx, &["bad".to_string()], &quiet_log()) {
        Ok(_) => panic!("malformed if template must return Err"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        chain.contains("if") || chain.contains("template") || chain.contains("render"),
        "expected an if-template render error in the chain: {chain}"
    );
}

// publish_to_cargo — empty-plan early return + no-eligible publisher run.

/// When the expanded selection matches no cargo-eligible crate, the plan
/// is empty and `publish_to_cargo` returns Ok without emitting any
/// per-crate start line (the empty-`sorted_names` early return).
#[test]
fn publish_to_cargo_empty_plan_is_clean_noop() {
    let mut ctx = TestContextBuilder::new()
        .crates(vec![cargo_crate("real", &[])])
        // Select a name that doesn't exist → expanded selection is empty
        // of any eligible crate → plan order is empty.
        .selected_crates(vec!["ghost".to_string()])
        .dry_run(true)
        .build();
    assert!(
        dry_run_publish_order(&mut ctx).is_empty(),
        "no eligible crate selected ⇒ no per-crate work"
    );
}

/// `CargoPublisher::run` with zero cargo-configured crates emits the
/// canonical no-eligible warn and returns empty evidence (the
/// `eligible == 0` short-circuit), without delegating into the loop.
#[test]
fn cargo_publisher_run_warns_when_no_cargo_crate_configured() {
    use anodizer_core::Publisher;
    // A crate with NO publish.cargo block ⇒ count_cargo_configured == 0.
    let mut ctx = TestContextBuilder::new()
        .crates(vec![plain_crate("plain", &[])])
        .selected_crates(vec!["plain".to_string()])
        .dry_run(true)
        .build();
    let ev = CargoPublisher::new().run(&mut ctx).expect("run ok");
    assert_eq!(ev.publisher, "cargo");
    // No crate published ⇒ no recorded yank targets, no primary ref.
    assert!(decode_cargo_yank_targets(&ev.extra).is_empty());
    assert!(ev.primary_ref.is_none());
}

/// `skips_on_nightly` is true for the cargo publisher — nightly/snapshot
/// builds carry a non-publishable version and must not hit crates.io.
#[test]
fn cargo_publisher_skips_on_nightly() {
    use anodizer_core::Publisher;
    assert!(CargoPublisher::new().skips_on_nightly());
}

/// `decode_cargo_yank_targets` returns an empty vec for any non-Cargo
/// evidence variant, so rollback treats a foreign-evidence run as
/// "nothing published" and no-ops instead of panicking.
#[test]
fn decode_cargo_yank_targets_empty_for_non_cargo_variant() {
    // `PublishEvidenceExtra::None` is the default/empty variant — any
    // non-Cargo variant must decode to an empty target list.
    let extra = anodizer_core::PublishEvidenceExtra::default();
    assert!(decode_cargo_yank_targets(&extra).is_empty());
}

/// Dry-run rollback takes the `is_dry_run` branch: it returns Ok WITHOUT
/// spawning `cargo`. "No spawn" is proven by shadowing `cargo` with the
/// argv-recording stub: any reached `cargo yank` would end up in the argv
/// log, so an empty log witnesses the dry-run short-circuit firing
/// before the loop. The stub is PREPENDED to PATH (never a wholesale
/// replacement, which would make every concurrent PATH-resolved spawn
/// in this binary flaky). Gated unix: mutates PATH and uses unix paths.
#[cfg(unix)]
#[test]
#[serial_test::serial(path_env)]
fn rollback_dry_run_returns_ok_without_spawning_cargo() {
    use anodizer_core::Publisher;
    let tmp = tempfile::tempdir().expect("tempdir");
    let argv_log = tmp.path().join("argv.log");
    let new_path = super::partial_rollback_tests::install_cargo_stub(tmp.path(), &argv_log, "none");
    let mut ctx = TestContextBuilder::new()
        .tag("v1.0.0")
        .dry_run(true)
        .build();
    // Two recorded targets so the loop WOULD spawn twice if reached.
    let targets = vec![
        CargoYankTarget {
            name: "a".into(),
            version: "1.0.0".into(),
            registry: None,
            index: None,
        },
        CargoYankTarget {
            name: "b".into(),
            version: "2.0.0".into(),
            registry: None,
            index: None,
        },
    ];
    let mut evidence = anodizer_core::PublishEvidence::new("cargo");
    evidence.extra = encode_cargo_yank_targets(&targets);

    let _g = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _path = anodizer_core::test_helpers::env::EnvGuard::set("PATH", &new_path);
    let rb = CargoPublisher::new().rollback(&mut ctx, &evidence);
    rb.expect("dry-run rollback must short-circuit to Ok before spawning");
    assert!(
        super::partial_rollback_tests::read_argv_log(&argv_log).is_empty(),
        "dry-run rollback must never spawn cargo"
    );
}

/// A failed `cargo yank` echoes whatever cargo printed, and cargo can print
/// the token it was handed. The warning carries cargo's diagnostic with the
/// token masked.
#[cfg(unix)]
#[test]
#[serial_test::serial(path_env)]
fn a_failed_yank_redacts_the_registry_token_from_its_warning() {
    use anodizer_core::Publisher;
    let tmp = tempfile::tempdir().expect("tempdir");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &tmp.path().join("cargo"),
        "#!/bin/sh\necho \"error: token $CARGO_REGISTRY_TOKEN was rejected\" >&2\nexit 1\n",
    );
    let new_path = format!(
        "{}:{}",
        tmp.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut ctx = TestContextBuilder::new().tag("v1.0.0").build();
    ctx.set_env_source(
        anodizer_core::MapEnvSource::new().with("CARGO_REGISTRY_TOKEN", "hunter2-yank-token"),
    );
    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());
    let mut evidence = anodizer_core::PublishEvidence::new("cargo");
    evidence.extra = encode_cargo_yank_targets(&[CargoYankTarget {
        name: "a".into(),
        version: "1.0.0".into(),
        registry: None,
        index: None,
    }]);

    let _g = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _path = anodizer_core::test_helpers::env::EnvGuard::set("PATH", &new_path);
    let err = CargoPublisher::new()
        .rollback(&mut ctx, &evidence)
        .expect_err("a version left unyanked fails the row");
    let err = format!("{err:#}");
    assert!(
        err.starts_with("cargo rollback left 1 target in place: a 1.0.0; "),
        "{err}"
    );
    assert!(!err.contains("hunter2-yank-token"), "{err}");
    let warnings: Vec<String> = capture
        .all_messages()
        .into_iter()
        .filter(|(lvl, _)| *lvl == anodizer_core::log::LogLevel::Warn)
        .map(|(_, m)| m)
        .collect();
    assert!(
        warnings
            .iter()
            .any(|m| m.contains("cargo yank failed for a 1.0.0") && m.contains("was rejected")),
        "the yank failure must be warned about with cargo's text: {warnings:?}"
    );
    assert!(
        !warnings.iter().any(|m| m.contains("hunter2-yank-token")),
        "the registry token leaked into the warning: {warnings:?}"
    );
}

/// A `cargo yank` that never answers is ended at its fixed limit, which the
/// test shortens to half a second; the version is counted left in place and
/// the warning names the call. Unix only: the rollback spawns `cargo` by
/// name, which on Windows resolves `cargo.exe` alone, never the stub's
/// `cargo.cmd`.
#[cfg(unix)]
#[test]
#[serial_test::serial(path_env)]
fn a_cargo_yank_past_its_limit_is_ended_and_the_version_left_in_place() {
    use anodizer_core::Publisher;
    let tools = anodizer_core::test_helpers::fake_tool::FakeToolDir::new();
    tools.tool("cargo").sleeps(30).install();
    let mut ctx = TestContextBuilder::new().tag("v1.0.0").build();
    ctx.set_env_source(anodizer_core::MapEnvSource::new().with("CARGO_REGISTRY_TOKEN", "tok"));
    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());
    let mut evidence = anodizer_core::PublishEvidence::new("cargo");
    evidence.extra = encode_cargo_yank_targets(&[CargoYankTarget {
        name: "a".into(),
        version: "1.0.0".into(),
        registry: None,
        index: None,
    }]);
    let _path = tools.activate();
    let _short = anodizer_core::run::shorten_fixed_limits(std::time::Duration::from_millis(500));
    let started = std::time::Instant::now();
    let err = CargoPublisher::new()
        .rollback(&mut ctx, &evidence)
        .expect_err("a version left unyanked fails the row");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "the yank was not ended at its limit: {:?}",
        started.elapsed()
    );
    let err = format!("{err:#}");
    assert!(
        err.starts_with("cargo rollback left 1 target in place: a 1.0.0"),
        "{err}"
    );
    let warnings: Vec<String> = capture
        .all_messages()
        .into_iter()
        .filter(|(lvl, _)| *lvl == anodizer_core::log::LogLevel::Warn)
        .map(|(_, m)| m)
        .collect();
    assert!(
        warnings.iter().any(|m| m
            .starts_with("cargo yank could not run for a 1.0.0 on crates.io: ")
            && m.ends_with("cargo yank: child did not exit within 500ms; killed")),
        "{warnings:?}"
    );
}

// extract_version_pin — the three TOML dep shapes + the None branches.
//
// workspace_deps_for_crate tests above exercise the happy paths end to
// end; these test the helper directly so each early-return branch (bare
// string, inline-table workspace-inherit, inline-table version, standard
// table workspace-inherit, standard table version, no-version) is
// observable in isolation.

fn dep_item(toml_body: &str, key: &str) -> toml_edit::Item {
    let doc = toml_body.parse::<toml_edit::DocumentMut>().expect("parse");
    doc["dependencies"][key].clone()
}

#[test]
fn extract_version_pin_bare_string() {
    let item = dep_item("[dependencies]\nfoo = \"1.2.3\"\n", "foo");
    assert_eq!(extract_version_pin(&item), Some("1.2.3".to_string()));
}

#[test]
fn extract_version_pin_inline_table_version() {
    let item = dep_item(
        "[dependencies]\nfoo = { path = \"../foo\", version = \"4.5.6\" }\n",
        "foo",
    );
    assert_eq!(extract_version_pin(&item), Some("4.5.6".to_string()));
}

#[test]
fn extract_version_pin_inline_table_workspace_inherit_is_none() {
    let item = dep_item("[dependencies]\nfoo = { workspace = true }\n", "foo");
    assert_eq!(extract_version_pin(&item), None);
}

#[test]
fn extract_version_pin_inline_table_no_version_is_none() {
    // path-only inline table — nothing to poll for.
    let item = dep_item("[dependencies]\nfoo = { path = \"../foo\" }\n", "foo");
    assert_eq!(extract_version_pin(&item), None);
}

#[test]
fn extract_version_pin_standard_table_version() {
    let item = dep_item(
        "[dependencies.foo]\npath = \"../foo\"\nversion = \"7.8.9\"\n",
        "foo",
    );
    assert_eq!(extract_version_pin(&item), Some("7.8.9".to_string()));
}

#[test]
fn extract_version_pin_standard_table_workspace_inherit_is_none() {
    let item = dep_item("[dependencies.foo]\nworkspace = true\n", "foo");
    assert_eq!(extract_version_pin(&item), None);
}

#[test]
fn extract_version_pin_standard_table_no_version_is_none() {
    let item = dep_item("[dependencies.foo]\npath = \"../foo\"\n", "foo");
    assert_eq!(extract_version_pin(&item), None);
}

// workspace_deps_for_crate — degraded-input branches (unreadable /
// unparseable manifest) must return an empty vec so the gate no-ops
// rather than erroring out an otherwise-valid publish.

#[test]
fn workspace_deps_for_crate_missing_manifest_returns_empty() {
    let ws: HashSet<&str> = ["a"].iter().copied().collect();
    let nonexistent = std::path::Path::new("/nonexistent/dir/does/not/exist/Cargo.toml");
    assert!(workspace_deps_for_crate(nonexistent, &ws, &mut RootDepCache::new()).is_empty());
}

#[test]
fn workspace_deps_for_crate_unparseable_manifest_returns_empty() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = write_manifest(tmp.path(), "this is = = not valid toml [[[");
    let ws: HashSet<&str> = ["a"].iter().copied().collect();
    assert!(workspace_deps_for_crate(&manifest, &ws, &mut RootDepCache::new()).is_empty());
}

/// A `[target.<cfg>]` whose value is not a dependency table (e.g. a
/// stray scalar) is skipped without panicking — the recursion guards
/// against malformed target sections.
#[test]
fn workspace_deps_for_crate_skips_non_table_target_value() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = write_manifest(
        tmp.path(),
        r#"
[package]
name = "leaf"
version = "1.0.0"

[target]
"cfg(unix)" = "not-a-table"

[dependencies]
real = { path = "../real", version = "1.0.0" }
"#,
    );
    let ws: HashSet<&str> = ["real", "leaf"].iter().copied().collect();
    // The malformed target scalar is skipped; the normal dep is still found.
    assert_eq!(
        workspace_deps_for_crate(&manifest, &ws, &mut RootDepCache::new()),
        vec![("real".to_string(), "1.0.0".to_string())]
    );
}

// scan_section_version — workspace-inherit branches inside the scan that
// the read_cargo_toml_version tests reach only indirectly.

/// `version.workspace = true` immediately followed by another value on
/// the same logical line is classified Workspace (the dot-form branch).
#[test]
fn scan_section_version_dot_workspace_true() {
    let body = "[package]\nname = \"x\"\nversion.workspace = true\n";
    assert_eq!(
        scan_section_version(body, "[package]"),
        CargoVersionRef::Workspace
    );
}

/// A workspace-inherit manifest whose workspace root has NO
/// `[workspace.package].version` resolves to None (the `_ => None` arm
/// in read_cargo_toml_version) — the publish path then falls back to the
/// release version.
#[test]
fn read_cargo_toml_version_workspace_root_without_version_is_none() {
    let ws_root = tempfile::tempdir().expect("tempdir");
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &ws_root.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"leaf\"]\n[workspace.package]\nedition = \"2021\"\n",
    );
    let leaf = ws_root.path().join("leaf");
    std::fs::create_dir_all(&leaf).unwrap();
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &leaf.join("Cargo.toml"),
        "[package]\nname = \"leaf\"\nversion.workspace = true\n",
    );
    // [workspace.package] exists but carries no `version` ⇒ None.
    assert_eq!(read_cargo_toml_version(leaf.to_str().unwrap()), None);
}

// run_cargo_publish_with_retry — exhaustion path (all retries fail).
//
// The recovery + fast-fail paths are covered above; this tests the third
// arm: a propagation-style failure that NEVER clears must retry the full
// PUBLISH_PROPAGATION_RETRIES budget, then report the last failure.

/// A stub that emits a propagation-style stderr on EVERY invocation must
/// be retried exactly `PUBLISH_PROPAGATION_RETRIES` times (initial + the
/// rest) and then report the failure — never loop forever, never
/// succeed.
#[cfg(unix)]
#[test]
fn run_cargo_publish_with_retry_exhausts_then_returns_error() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let counter = tmp.path().join("counter");
    let stub = tmp.path().join("cargo");
    // Always fail with a propagation-shaped stderr; bump the counter so
    // the exact attempt count can be asserted.
    let script = format!(
        "#!/bin/sh\n\
             n=$(cat {counter} 2>/dev/null || echo 0)\n\
             n=$((n+1))\n\
             echo $n > {counter}\n\
             echo 'error: no matching package named `dep` found' >&2\n\
             exit 101\n",
        counter = counter.display(),
    );
    std::fs::write(&stub, script).expect("write stub");

    // Route through `sh` to dodge the ETXTBSY race (see the recovery
    // test above for the rationale).
    let cmd = vec![
        "sh".to_string(),
        stub.display().to_string(),
        "publish".to_string(),
    ];
    let log = StageLogger::new("publish-test", Verbosity::Normal);
    let err = run_cargo_publish_with_retry(
        &cmd,
        "stub publish",
        &log,
        std::time::Duration::from_millis(1),
        None,
    )
    .expect_err("persistent propagation failure must be returned after exhaustion");
    let chain = format!("{err:#}");
    assert!(
        chain.contains("no matching package") || chain.contains("exit code"),
        "expected last failure in chain: {chain}"
    );

    let n: u32 = std::fs::read_to_string(&counter)
        .expect("counter")
        .trim()
        .parse()
        .expect("u32");
    assert_eq!(
        n, PUBLISH_PROPAGATION_RETRIES,
        "must retry the full budget before reporting the error"
    );
}

#[test]
fn run_cargo_publish_with_retry_returns_spawn_failure() {
    // A command that cannot be spawned (no such binary) must bubble the spawn
    // error with its context, never silently retry into a timeout.
    let cmd = vec!["anodizer-nonexistent-cargo-binary-xyz".to_string()];
    let err = run_cargo_publish_with_retry(
        &cmd,
        "demo",
        anodizer_core::test_helpers::test_logger(),
        std::time::Duration::ZERO,
        None,
    )
    .expect_err("spawning a missing binary must fail");
    assert!(
        format!("{err:#}").contains("spawn")
            && format!("{err:#}").contains("nonexistent-cargo-binary"),
        "error should carry spawn context: {err:#}"
    );
}

#[test]
fn a_published_crate_download_outlasts_the_api_request_limit() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let addr = anodizer_core::test_helpers::responder::spawn_slow_five_byte_body(
        "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n",
    );
    let client = anodizer_core::http::UPLOAD_POLICY
        .blocking_builder(anodizer_core::test_helpers::responder::SLOW_BODY_READ_LIMIT)
        .build()
        .unwrap();
    let bytes = super::already_published::fetch_crate_from(
        &client,
        &format!("http://{addr}/crates/x/x-1.0.0.crate"),
        "x",
        "1.0.0",
        &anodizer_core::retry::RetryPolicy {
            max_attempts: 1,
            ..anodizer_core::retry::RetryPolicy::PREFLIGHT
        },
        None,
        anodizer_core::test_helpers::test_logger(),
    )
    .expect("the body is read while it moves, past the request limit");
    assert_eq!(bytes, vec![7u8; 5]);
}

/// The `cargo` stand-in for the exit probe: it starts a long wait in a
/// process of its own, writes that process's pid to `wait.pid` and waits
/// for it. Returns the argv the publish path runs.
fn long_cargo_stand_in(dir: &std::path::Path) -> Vec<String> {
    let pid_file = dir.join("wait.pid");
    if cfg!(windows) {
        let script = dir.join("cargo.ps1");
        std::fs::write(
            &script,
            format!(
                "$p = Start-Process -FilePath ping -ArgumentList '-n','43','127.0.0.1' -NoNewWindow -PassThru\r\n\
                 Set-Content -Path '{}' -Value $p.Id -Encoding ascii\r\n\
                 $p.WaitForExit()\r\n",
                pid_file.display()
            ),
        )
        .unwrap();
        ["powershell", "-NoProfile", "-NonInteractive", "-File"]
            .iter()
            .map(|s| s.to_string())
            .chain([script.display().to_string()])
            .collect()
    } else {
        let script = dir.join("cargo");
        std::fs::write(
            &script,
            format!("sleep 42 & echo $! > '{}'\nwait\n", pid_file.display()),
        )
        .unwrap();
        vec!["sh".to_string(), script.display().to_string()]
    }
}

/// Run by `a_cargo_publish_running_at_exit_is_ended_with_anodizer` in a
/// process of its own: starts `cargo publish` through the publisher's
/// retry path with the stand-in, then exits through `exit_ending_children`,
/// as the `--timeout` watchdog does.
#[test]
#[ignore = "run by its outer test in a process of its own, since it exits"]
fn cargo_publish_exit_probe() {
    let dir = std::path::PathBuf::from(
        std::env::var("ANODIZER_PUBLISH_PROBE_DIR").expect("the outer test sets the directory"),
    );
    let cmd = long_cargo_stand_in(&dir);
    std::thread::spawn(move || {
        let log = anodizer_core::log::StageLogger::new(
            "publish-test",
            anodizer_core::log::Verbosity::Normal,
        );
        let _ = run_cargo_publish_with_retry(
            &cmd,
            "stand-in publish",
            &log,
            std::time::Duration::from_millis(1),
            None,
        );
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !dir.join("wait.pid").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the stand-in did not start its wait"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    anodizer_core::run::exit_ending_children(124);
}

/// Whether `pid` still runs (a process that exited and waits only to be
/// reaped does not).
fn pid_runs(pid: u32) -> bool {
    if cfg!(windows) {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .expect("tasklist runs");
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    } else {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
        match stat {
            Ok(stat) => stat
                .rsplit(')')
                .next()
                .and_then(|after| after.split_whitespace().next())
                .is_some_and(|state| state != "Z"),
            Err(_) => std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success()),
        }
    }
}

/// A `cargo publish` still running when anodizer exits (a `--timeout`, a
/// signal) is ended with it, together with the processes it started.
#[test]
fn a_cargo_publish_running_at_exit_is_ended_with_anodizer() {
    let dir = tempfile::tempdir().unwrap();
    let mut probe = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cargo::tests::cargo_publish_exit_probe",
            "--ignored",
            "--test-threads=1",
        ])
        .env("ANODIZER_PUBLISH_PROBE_DIR", dir.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let status = loop {
        if let Some(status) = probe.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() > deadline {
            probe.kill().ok();
            panic!("the probe did not exit within 60s");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(
        status.code(),
        Some(124),
        "the probe exits through the helper"
    );
    let pid: u32 = std::fs::read_to_string(dir.path().join("wait.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while pid_runs(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(
        !pid_runs(pid),
        "the wait {pid} the cargo stand-in started outlived anodizer's exit"
    );
}
