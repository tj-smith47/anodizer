use super::*;

#[test]
fn a_clone_and_a_push_go_through_the_forge_and_name_its_host() {
    let forge = spawn_git_forge(&[("acme/tap", "main")], |method, path| {
        (method == "GET" && path == "/api/v3/repos/acme/tap")
            .then(|| (200, r#"{"default_branch":"main"}"#.to_string()))
    });
    let work = tempfile::tempdir().unwrap();
    let url = format!("{}/acme/tap.git", forge.web_base());
    let dest = work.path().join("clone");
    let dest_text = dest.to_string_lossy().into_owned();
    crate::test_helpers::git_test_ok(work.path(), &["clone", "--depth=1", &url, &dest_text]);
    assert!(dest.join("README").exists());
    std::fs::write(dest.join("x"), "x\n").unwrap();
    crate::test_helpers::git_test_ok(&dest, &["add", "x"]);
    crate::test_helpers::git_test_ok(&dest, &["commit", "-m", "x"]);
    crate::test_helpers::git_test_ok(&dest, &["push", "origin", "HEAD:refs/heads/topic"]);
    let pushed =
        crate::test_helpers::git_test_stdout(&forge.repo_path("acme/tap"), &["show", "topic:x"]);
    assert_eq!(pushed.trim(), "x");

    let reqs = forge.requests();
    assert!(
        reqs.iter()
            .any(|r| r.path.contains("service=git-upload-pack"))
    );
    assert!(reqs.iter().any(|r| r.path.ends_with("/git-receive-pack")));
    for r in &reqs {
        assert_eq!(
            r.header("host"),
            Some(forge.host().as_str()),
            "{} {}",
            r.method,
            r.path
        );
    }
}
