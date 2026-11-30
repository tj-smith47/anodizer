use super::remote::{
    display_remote, parse_github_remote, parse_remote_owner_repo, parse_remote_web_base,
    remote_host, remote_identity,
};
use super::semver::{compare_prerelease, parse_semver, parse_semver_tag};
use super::tags::{
    create_tag_local_only, filter_ignored_tags, find_latest_tag_matching_in,
    find_latest_tag_matching_with_prefix_in, find_previous_tag_in,
    find_previous_tag_with_prefix_in, get_all_semver_tags_in, is_nightly_tag,
    list_remote_tag_names_in, strip_monorepo_prefix, tag_is_signed,
};
use crate::redact::redact_url_credentials;
use crate::test_helpers::CwdGuard;
use crate::test_helpers::env::EnvGuard;

/// The directory a `CwdGuard` moved the test into: the repository the
/// readers below are pointed at.
fn here() -> std::path::PathBuf {
    std::env::current_dir().expect("current dir")
}

#[test]
fn test_parse_semver() {
    let v = parse_semver("v1.2.3").unwrap();
    assert_eq!(v.major, 1);
    assert_eq!(v.minor, 2);
    assert_eq!(v.patch, 3);
    assert_eq!(v.prerelease, None);
    assert_eq!(v.build_metadata, None);
}

#[test]
fn test_parse_semver_prerelease() {
    let v = parse_semver("v1.0.0-rc.1").unwrap();
    assert_eq!(v.major, 1);
    assert_eq!(v.prerelease, Some("rc.1".to_string()));
    assert_eq!(v.build_metadata, None);
}

#[test]
fn test_parse_semver_build_metadata() {
    let v = parse_semver("v1.0.0+build.42").unwrap();
    assert_eq!(v.major, 1);
    assert_eq!(v.minor, 0);
    assert_eq!(v.patch, 0);
    assert_eq!(v.prerelease, None);
    assert_eq!(v.build_metadata, Some("build.42".to_string()));
}

#[test]
fn test_parse_semver_prerelease_and_build_metadata() {
    let v = parse_semver("v1.0.0-rc.1+build.42").unwrap();
    assert_eq!(v.major, 1);
    assert_eq!(v.prerelease, Some("rc.1".to_string()));
    assert_eq!(v.build_metadata, Some("build.42".to_string()));
}

#[test]
fn test_parse_semver_rejects_prefix() {
    // Strict parse_semver rejects prefixed tags (use parse_semver_tag instead)
    assert!(parse_semver("cfgd-core-v2.1.0").is_err());
    assert!(parse_semver("release-notes-v1.2.3").is_err());
}

/// The loose-mode `TestNewVersion` table and `TestNewVersionTooLong` of
/// Masterminds semver v3.5.0, the parser GoReleaser reads a tag with,
/// vendored in `tests/fixtures/masterminds_semver_v3.5.0_new_version.tsv`:
/// every case `parse_semver` accepts or refuses as `NewVersion` does.
#[test]
fn parse_semver_answers_the_masterminds_new_version_table() {
    let table = include_str!("../../tests/fixtures/masterminds_semver_v3.5.0_new_version.tsv");
    let mut cases = 0;
    for line in table.lines().filter(|l| !l.starts_with('#')) {
        let (version, expected) = line.split_once('\t').expect("<version>\\t<error|ok>");
        let version = version.replace("\\n", "\n");
        let refused = parse_semver(&version).is_err();
        assert_eq!(
            refused,
            expected == "error",
            "{version:?}: expected {expected}"
        );
        cases += 1;
    }
    assert_eq!(
        cases, 45,
        "the vendored table holds 44 TestNewVersion cases and one too-long case"
    );
    assert!(parse_semver(&format!("1.0.0-{}", "a".repeat(250))).is_ok());
}

/// Masterminds semver v3.5.0's `TestCompare` table, vendored in
/// `tests/fixtures/masterminds_semver_v3.5.0_compare.tsv`: the order of two
/// parsed versions is the order `Compare` gives, build metadata ignored.
#[test]
fn semver_order_answers_the_masterminds_compare_table() {
    let table = include_str!("../../tests/fixtures/masterminds_semver_v3.5.0_compare.tsv");
    let mut cases = 0;
    for line in table.lines().filter(|l| !l.starts_with('#')) {
        let fields: Vec<&str> = line.split('\t').collect();
        let [a, b, expected] = fields[..] else {
            panic!("<v1>\\t<v2>\\t<order>: {line:?}")
        };
        let expected = match expected {
            "-1" => std::cmp::Ordering::Less,
            "0" => std::cmp::Ordering::Equal,
            "1" => std::cmp::Ordering::Greater,
            other => panic!("order {other:?}"),
        };
        let a_v = parse_semver(a).unwrap_or_else(|e| panic!("{a}: {e:#}"));
        let b_v = parse_semver(b).unwrap_or_else(|e| panic!("{b}: {e:#}"));
        assert_eq!(a_v.cmp(&b_v), expected, "{a} against {b}");
        cases += 1;
    }
    assert_eq!(cases, 19, "the vendored table holds 19 TestCompare cases");
}

/// Masterminds semver v3.5.0's `TestCoerceString` table, vendored in
/// `tests/fixtures/masterminds_semver_v3.5.0_coerce_string.tsv`: the
/// normalized form of a version is the string `NewVersion(…).String()`
/// gives.
#[test]
fn the_normalized_version_answers_the_masterminds_coerce_string_table() {
    let table = include_str!("../../tests/fixtures/masterminds_semver_v3.5.0_coerce_string.tsv");
    let mut cases = 0;
    for line in table.lines().filter(|l| !l.starts_with('#')) {
        let (version, expected) = line.split_once('\t').expect("<version>\\t<string>");
        let sv = parse_semver(version).unwrap_or_else(|e| panic!("{version}: {e:#}"));
        assert_eq!(sv.normalized_version_string(), expected, "{version}");
        assert_eq!(
            crate::git::normalized_version(version),
            expected,
            "{version}"
        );
        cases += 1;
    }
    assert_eq!(
        cases, 16,
        "the vendored table holds 16 TestCoerceString cases"
    );
}

/// One parser decides what a version is, for a bare version and a tag alike,
/// as GoReleaser's Masterminds semver v3.5.0 (`NewVersion`, coercing) reads
/// it: one to three numeric parts, a zero-padded or missing part ordered as
/// its number, the text kept as written for `Version`; a zero-padded
/// numeric prerelease identifier, an empty or doubled identifier is refused.
#[test]
fn parse_semver_and_parse_semver_tag_refuse_what_semver_refuses() {
    for (text, parts, normalized) in [
        ("01.2.3", (1, 2, 3), "1.2.3"),
        ("1.02.3", (1, 2, 3), "1.2.3"),
        ("2024.01.15", (2024, 1, 15), "2024.1.15"),
        ("1.2.00", (1, 2, 0), "1.2.0"),
        ("1.2.3+build.05", (1, 2, 3), "1.2.3+build.05"),
        ("1.3.0-01a.2", (1, 3, 0), "1.3.0-01a.2"),
    ] {
        for spelled in [text.to_string(), format!("v{text}")] {
            let sv = parse_semver(&spelled).unwrap_or_else(|e| panic!("{spelled}: {e}"));
            assert_eq!((sv.major, sv.minor, sv.patch), parts, "{spelled}");
            assert_eq!(sv.version_string(), text, "{spelled}");
            assert_eq!(sv.normalized_version_string(), normalized, "{spelled}");
        }
        let sv = parse_semver_tag(&format!("core-v{text}")).unwrap();
        assert_eq!(sv.version_string(), text, "core-v{text}");
    }
    // A missing part reads as 0. A reader with no template needs all three
    // parts behind a prefix: without one it cannot tell a version from a
    // name that ends in a number (`build-42`).
    for (text, parts) in [
        ("1.2", (1, 2, 0)),
        ("1", (1, 0, 0)),
        ("2024.01", (2024, 1, 0)),
    ] {
        for spelled in [text.to_string(), format!("v{text}")] {
            let sv = parse_semver(&spelled).unwrap_or_else(|e| panic!("{spelled}: {e}"));
            assert_eq!((sv.major, sv.minor, sv.patch), parts, "{spelled}");
            assert_eq!(sv.version_string(), text, "{spelled}");
        }
        assert!(
            parse_semver_tag(&format!("core-v{text}")).is_err(),
            "core-v{text}"
        );
    }
    for text in [
        "1.3.0-rc.01",
        "1.3.0-rc.01+build.05",
        "1.3.0-01a.002",
        "1.2.3-01",
        "1.2.3-",
        "1.2.3+b+c",
        "1.2.3-rc_1",
        "1.2.3.4",
        "vv1.2.3",
        "99999999999999999999.0.0",
    ] {
        assert!(parse_semver(text).is_err(), "{text}");
        assert!(parse_semver(&format!("v{text}")).is_err(), "v{text}");
        assert!(
            parse_semver_tag(&format!("core-v{text}")).is_err(),
            "core-v{text}"
        );
    }
    for text in [
        "1.2.3-RC.1",
        "1.2.3+build.05",
        "1.2.3-0a",
        "1.2.3-rc.1+b.2",
        "1.2.3-0",
    ] {
        assert!(parse_semver(text).is_ok(), "{text}");
        assert!(
            parse_semver_tag(&format!("core-v{text}")).is_ok(),
            "core-v{text}"
        );
    }
}

/// `v1.2` orders as `1.2.0`: above `v1.1.9`, below `v1.2.1`, and level with
/// `v1.2.0`, where the tie-break ranks the longer name higher.
#[test]
fn a_two_part_version_orders_as_its_zero_patch() {
    use super::semver::cmp_tag_versions;
    use std::cmp::Ordering;
    let two = parse_semver("v1.2").unwrap();
    assert!(two > parse_semver("v1.1.9").unwrap());
    assert!(two < parse_semver("v1.2.1").unwrap());
    assert_eq!(two, parse_semver("v1.2.0").unwrap());
    assert_eq!(
        cmp_tag_versions((&two, "v1.2"), (&parse_semver("v1.2.0").unwrap(), "v1.2.0")),
        Ordering::Less
    );
}

/// The tie-break every newest-tag reader shares: precedence, then the tag
/// without build metadata, then the greater name.
#[test]
fn cmp_tag_versions_breaks_a_build_metadata_tie_by_the_bare_tag_then_the_name() {
    use super::semver::cmp_tag_versions;
    use std::cmp::Ordering;
    let v = |t: &str| parse_semver(t).unwrap();
    let (a, b, c, d) = (v("1.2.3"), v("1.2.3+b"), v("1.2.3+a"), v("1.2.4-rc.1"));
    assert_eq!(
        cmp_tag_versions((&a, "v1.2.3"), (&b, "v1.2.3+b")),
        Ordering::Greater
    );
    assert_eq!(
        cmp_tag_versions((&b, "v1.2.3+b"), (&c, "v1.2.3+a")),
        Ordering::Greater
    );
    assert_eq!(
        cmp_tag_versions((&d, "v1.2.4-rc.1"), (&a, "v1.2.3")),
        Ordering::Greater
    );
    assert_eq!(
        cmp_tag_versions((&a, "v1.2.3"), (&a, "v1.2.3")),
        Ordering::Equal
    );
}

#[test]
fn test_parse_semver_tag_with_prefix() {
    let v = parse_semver_tag("cfgd-core-v2.1.0").unwrap();
    assert_eq!(v.major, 2);
    assert_eq!(v.minor, 1);
    assert_eq!(v.patch, 0);
}

#[test]
fn test_parse_semver_tag_plain() {
    // parse_semver_tag also handles plain versions
    let v = parse_semver_tag("v1.2.3").unwrap();
    assert_eq!(v.major, 1);
    assert_eq!(v.minor, 2);
    assert_eq!(v.patch, 3);
}

#[test]
fn test_parse_semver_tag_with_prerelease_prefix() {
    let v = parse_semver_tag("my-project-v1.0.0-rc.1").unwrap();
    assert_eq!(v.major, 1);
    assert_eq!(v.prerelease, Some("rc.1".to_string()));
}

#[test]
fn test_version_from_tag_extracts_across_tag_families() {
    use super::semver::version_from_tag;
    assert_eq!(version_from_tag("v1.2.3"), Some("1.2.3".to_string()));
    assert_eq!(version_from_tag("1.2.3"), Some("1.2.3".to_string()));
    assert_eq!(version_from_tag("crd-v0.5.0"), Some("0.5.0".to_string()));
    assert_eq!(
        version_from_tag("sub/v1.2.3-rc.1"),
        Some("1.2.3-rc.1".to_string())
    );
    assert_eq!(version_from_tag("core-v2.0.1"), Some("2.0.1".to_string()));
    assert_eq!(
        version_from_tag("v0.4.0-beta.1"),
        Some("0.4.0-beta.1".to_string())
    );
    assert_eq!(
        version_from_tag("v2024.01.15"),
        Some("2024.1.15".to_string()),
        "the version written into manifests is normalized"
    );
    assert_eq!(version_from_tag(""), None);
    assert_eq!(version_from_tag("nightly"), None);
    assert_eq!(version_from_tag("not-a-version"), None);
}

#[test]
fn test_split_tag_family_prefix_and_version() {
    use super::semver::split_tag_family;
    let (prefix, sv) = split_tag_family("v1.2.3").unwrap();
    assert_eq!(prefix, "v");
    assert_eq!(sv.version_string(), "1.2.3");
    let (prefix, sv) = split_tag_family("crd-v0.5.0").unwrap();
    assert_eq!(prefix, "crd-v");
    assert_eq!(sv.version_string(), "0.5.0");
    let (prefix, sv) = split_tag_family("sub/v1.2.3-rc.1").unwrap();
    assert_eq!(prefix, "sub/v");
    assert_eq!(sv.version_string(), "1.2.3-rc.1");
    let (prefix, _) = split_tag_family("1.2.3").unwrap();
    assert_eq!(prefix, "");
    assert!(split_tag_family("").is_none());
    assert!(split_tag_family("nightly").is_none());
}

#[test]
fn test_is_prerelease() {
    assert!(parse_semver("v1.0.0-rc.1").unwrap().is_prerelease());
    assert!(!parse_semver("v1.0.0").unwrap().is_prerelease());
    // Build metadata only is NOT a prerelease
    assert!(!parse_semver("v1.0.0+build.42").unwrap().is_prerelease());
}

#[test]
fn a_remote_prints_by_its_shape_and_never_its_secret() {
    for (remote, shown) in [
        ("git@github.com:org/repo.git", "github.com:org/repo.git"),
        ("git@github.com:repo.git", "github.com:repo.git"),
        ("/srv/git/repo.git", "/srv/git/repo.git"),
        ("file:///srv/git/repo.git", "file:///srv/git/repo.git"),
        (
            "https://ci:SECRETPASS@gitlab.example.com/org/repo.git",
            "https://<redacted>@gitlab.example.com/org/repo.git",
        ),
        (
            "user:SECRETPASS@github.com:org/repo.git",
            "<unparseable URL>",
        ),
        ("user:SEC/RET@github.com:org/repo.git", "<unparseable URL>"),
        (
            "github.example.com:org/re@po.git",
            "github.example.com:org/re@po.git",
        ),
        ("[::1]:org/repo.git", "[::1]:org/repo.git"),
        ("git@[::1]:org/repo.git", "[::1]:org/repo.git"),
        (r"C:\Users\me@corp\repo", r"C:\Users\me@corp\repo"),
        ("C:/Users/me@corp:x/repo", "C:/Users/me@corp:x/repo"),
        ("/home/me/a@b:c", "/home/me/a@b:c"),
        (r"\\server\share\a@b:c", r"\\server\share\a@b:c"),
        ("./a@b:c/repo", "./a@b:c/repo"),
        ("../a@b:c/repo", "../a@b:c/repo"),
    ] {
        assert_eq!(display_remote(remote), shown, "{remote}");
    }
}

#[test]
fn a_non_github_scp_origin_is_named_in_the_slug_error() {
    let dir = tempfile::tempdir().unwrap();
    init_repo_with_tags(dir.path(), &[]);
    let add = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = std::process::Command::new("git");
            cmd.args(["remote", "add", "origin", "git@gitlab.com:org/repo.git"])
                .current_dir(dir.path());
            cmd
        },
        "git",
    );
    assert!(add.status.success());
    let err = super::slug::resolve_github_slug_in(None, None, dir.path()).unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "could not parse GitHub owner/repo from the origin remote gitlab.com:org/repo.git"
    );
}

#[test]
fn test_parse_github_remote_https() {
    let result = parse_github_remote("https://github.com/tj-smith47/anodizer.git");
    assert_eq!(
        result,
        Some(("tj-smith47".to_string(), "anodizer".to_string()))
    );
}

#[test]
fn test_parse_github_remote_https_no_dotgit() {
    let result = parse_github_remote("https://github.com/owner/repo");
    assert_eq!(result, Some(("owner".to_string(), "repo".to_string())));
}

#[test]
fn test_parse_github_remote_ssh() {
    let result = parse_github_remote("git@github.com:owner/repo.git");
    assert_eq!(result, Some(("owner".to_string(), "repo".to_string())));
}

#[test]
fn test_parse_github_remote_ssh_no_dotgit() {
    let result = parse_github_remote("git@github.com:owner/repo");
    assert_eq!(result, Some(("owner".to_string(), "repo".to_string())));
}

/// A remote URL can end in `/` (`git remote add origin https://host/o/r.git/`
/// is accepted verbatim), and the trailing slash must not survive into the
/// repository name.
/// Every spelling of one remote is one identity, and an unrecognized spelling
/// still compares by its trimmed text.
#[test]
fn every_spelling_of_one_remote_has_one_identity() {
    for url in [
        "ssh://aur@aur.archlinux.org/widget.git",
        "ssh://aur@aur.archlinux.org:22/widget.git/",
        "aur@aur.archlinux.org:widget.git",
        "aur@AUR.archlinux.org:widget",
        "AUR.archlinux.org:widget.git/",
        "https://aur.archlinux.org/widget.git",
        "  https://aur.archlinux.org/widget  ",
    ] {
        assert_eq!(remote_identity(url), "aur.archlinux.org/widget", "{url}");
    }
    assert_eq!(
        remote_identity("ssh://git@gitlab.example.com/group/sub/repo.git"),
        "gitlab.example.com/group/sub/repo"
    );
    assert_ne!(
        remote_identity("https://host.example:8443/a/b"),
        remote_identity("https://host.example/a/b"),
        "a web port names a different host"
    );
    assert_eq!(remote_identity("/srv/git/widget.git"), "/srv/git/widget");
    assert_eq!(remote_identity(r"C:\repos\widget.git"), r"C:\repos\widget");
    assert_eq!(remote_identity("   "), "");
}

/// `remote_host` reads the host of every remote spelling and of an API URL
/// with no path, lower-cased, every port and userinfo dropped, the port-443
/// SSH names mapped to their web host, and names no host for a local path.
/// A port is dropped on an API base too, so an ssh remote and an https API
/// base on one machine name one host.
#[test]
fn every_scp_reader_accepts_the_same_spellings() {
    for (url, host, owner, repo) in [
        (
            "git@gitlab.com:acme/widget.git",
            "gitlab.com",
            "acme",
            "widget",
        ),
        ("gitlab.com:acme/widget.git", "gitlab.com", "acme", "widget"),
        ("git@[::1]:o/r.git", "[::1]", "o", "r"),
        ("git@host:2222/o/r.git", "host", "2222/o", "r"),
    ] {
        assert_eq!(remote_host(url).as_deref(), Some(host), "host: {url}");
        assert_eq!(
            parse_remote_owner_repo(url),
            Some((owner.to_string(), repo.to_string())),
            "owner/repo: {url}"
        );
        assert_eq!(
            parse_remote_web_base(url),
            Some(format!("https://{host}/{owner}/{repo}")),
            "web base: {url}"
        );
    }
    for url in [r"C:\x@y:z", "/srv/git/widget.git", "widget:"] {
        assert_eq!(remote_host(url), None, "{url}");
        assert_eq!(parse_remote_owner_repo(url), None, "{url}");
        assert_eq!(parse_remote_web_base(url), None, "{url}");
    }
}

#[test]
fn remote_host_reads_every_spelling_and_an_api_url_without_a_path() {
    for (url, want) in [
        ("https://github.com/acme/widget.git", "github.com"),
        ("https://User:tok@GitHub.com/acme/widget", "github.com"),
        ("ssh://git@ssh.github.com:443/acme/widget.git", "github.com"),
        ("git@ssh.github.com:acme/widget.git", "github.com"),
        ("git@github.mycorp.com:acme/widget.git", "github.mycorp.com"),
        (
            "ssh://git@github.mycorp.com:2222/acme/widget.git",
            "github.mycorp.com",
        ),
        ("git@altssh.gitlab.com:group/sub/repo.git", "gitlab.com"),
        ("https://gitlab.mycorp.com/api/v4", "gitlab.mycorp.com"),
        ("https://api.github.com/", "api.github.com"),
        ("https://api.github.com", "api.github.com"),
        ("https://host.example:8443/a/b", "host.example"),
        ("https://ghe.corp:8443/api/v3", "ghe.corp"),
        ("ssh://git@ghe.corp:2222/o/r.git", "ghe.corp"),
        ("https://[::1]:8443/api/v3", "[::1]"),
        ("git@[::1]:o/r.git", "[::1]"),
        ("gitlab.com:acme/widget.git", "gitlab.com"),
    ] {
        assert_eq!(remote_host(url).as_deref(), Some(want), "{url}");
    }
    for url in [
        "/srv/git/widget.git",
        r"C:\repos\widget.git",
        "",
        "   ",
        "https://",
    ] {
        assert_eq!(remote_host(url), None, "{url:?}");
    }
}

#[test]
fn a_trailing_slash_on_a_remote_url_is_ignored_by_every_parser() {
    let want = Some(("owner".to_string(), "repo".to_string()));
    for url in [
        "https://github.com/owner/repo.git/",
        "https://github.com/owner/repo/",
        "git@github.com:owner/repo.git/",
        "git@github.com:owner/repo/",
    ] {
        assert_eq!(parse_github_remote(url), want, "github: {url}");
        assert_eq!(parse_remote_owner_repo(url), want, "owner/repo: {url}");
    }
    for url in [
        "https://gitlab.example.com/group/repo.git/",
        "https://gitlab.example.com/group/repo/",
        "git@gitlab.example.com:group/repo.git/",
        "git@gitlab.example.com:group/repo/",
    ] {
        assert_eq!(
            parse_remote_owner_repo(url),
            Some(("group".to_string(), "repo".to_string())),
            "owner/repo: {url}"
        );
        assert_eq!(
            parse_remote_web_base(url).as_deref(),
            Some("https://gitlab.example.com/group/repo"),
            "web base: {url}"
        );
    }
    // A nested group keeps every segment but the last as the owner.
    assert_eq!(
        parse_remote_owner_repo("https://gitlab.example.com/a/b/repo/"),
        Some(("a/b".to_string(), "repo".to_string()))
    );
    assert_eq!(
        parse_remote_web_base("https://gitlab.example.com/a/b/repo/").as_deref(),
        Some("https://gitlab.example.com/a/b/repo")
    );
}

/// The `ssh://` spelling of an SSH remote (`ssh://git@host/o/r.git`, the one
/// `git clone` prints for a non-default port) parses like the scp-like
/// `git@host:o/r.git`: the user and port are dropped, nested groups kept.
#[test]
fn an_ssh_scheme_remote_parses_like_the_scp_spelling() {
    let want = Some(("owner".to_string(), "repo".to_string()));
    for url in [
        "ssh://git@github.com/owner/repo.git",
        "ssh://git@github.com/owner/repo",
        "ssh://git@github.com:22/owner/repo.git/",
    ] {
        assert_eq!(parse_github_remote(url), want, "github: {url}");
        assert_eq!(parse_remote_owner_repo(url), want, "owner/repo: {url}");
        assert_eq!(
            parse_remote_web_base(url).as_deref(),
            Some("https://github.com/owner/repo"),
            "web base: {url}"
        );
    }
    assert_eq!(
        parse_remote_owner_repo("ssh://git@gitlab.example.com:2222/a/b/repo.git"),
        Some(("a/b".to_string(), "repo".to_string()))
    );
    assert_eq!(
        parse_remote_web_base("ssh://git@gitlab.example.com:2222/a/b/repo.git").as_deref(),
        Some("https://gitlab.example.com/a/b/repo")
    );
    assert_eq!(
        parse_github_remote("ssh://git@gitlab.example.com/owner/repo.git"),
        None,
        "another host is not GitHub"
    );
}

/// GitHub and GitLab serve SSH over port 443 from a dedicated host name; a
/// remote written against it is still a repository on the plain host.
#[test]
fn an_ssh_over_443_host_resolves_to_its_web_host() {
    let want = Some(("owner".to_string(), "repo".to_string()));
    for url in [
        "ssh://git@ssh.github.com:443/owner/repo.git",
        "ssh://git@ssh.github.com/owner/repo",
        "git@ssh.github.com:owner/repo.git",
    ] {
        assert_eq!(parse_github_remote(url), want, "github: {url}");
        assert_eq!(
            parse_remote_web_base(url).as_deref(),
            Some("https://github.com/owner/repo"),
            "web base: {url}"
        );
    }
    for url in [
        "ssh://git@altssh.gitlab.com:443/group/sub/repo.git",
        "git@altssh.gitlab.com:group/sub/repo.git",
    ] {
        assert_eq!(
            parse_remote_web_base(url).as_deref(),
            Some("https://gitlab.com/group/sub/repo"),
            "web base: {url}"
        );
    }
    assert_eq!(
        parse_remote_web_base("https://ssh.github.com/owner/repo").as_deref(),
        Some("https://ssh.github.com/owner/repo"),
        "an http(s) URL names its web host already"
    );
}

/// A bracketed IPv6 host keeps its brackets and loses only the port after
/// them; the colons inside the literal are not a port separator.
#[test]
fn a_bracketed_ipv6_ssh_host_loses_only_its_port() {
    for url in ["ssh://git@[::1]:22/o/r", "ssh://git@[::1]/o/r.git"] {
        assert_eq!(
            parse_remote_web_base(url).as_deref(),
            Some("https://[::1]/o/r"),
            "web base: {url}"
        );
        assert_eq!(
            parse_remote_owner_repo(url),
            Some(("o".to_string(), "r".to_string())),
            "owner/repo: {url}"
        );
    }
}

#[test]
fn test_parse_github_remote_invalid() {
    let result = parse_github_remote("https://gitlab.com/foo/bar.git");
    assert_eq!(result, None);
}

#[test]
fn test_parse_github_remote_empty() {
    let result = parse_github_remote("");
    assert_eq!(result, None);
}

// parse_remote_owner_repo (generic)

#[test]
fn test_parse_remote_github_https() {
    let result = parse_remote_owner_repo("https://github.com/owner/repo.git");
    assert_eq!(result, Some(("owner".to_string(), "repo".to_string())));
}

#[test]
fn test_parse_remote_gitlab_https() {
    let result = parse_remote_owner_repo("https://gitlab.com/owner/repo.git");
    assert_eq!(result, Some(("owner".to_string(), "repo".to_string())));
}

#[test]
fn test_parse_remote_gitea_https() {
    let result = parse_remote_owner_repo("https://gitea.example.com/myorg/myapp.git");
    assert_eq!(result, Some(("myorg".to_string(), "myapp".to_string())));
}

#[test]
fn test_parse_remote_gitlab_nested_group() {
    let result = parse_remote_owner_repo("https://gitlab.com/group/subgroup/repo.git");
    assert_eq!(
        result,
        Some(("group/subgroup".to_string(), "repo".to_string()))
    );
}

#[test]
fn test_parse_remote_ssh_gitlab() {
    let result = parse_remote_owner_repo("git@gitlab.com:owner/repo.git");
    assert_eq!(result, Some(("owner".to_string(), "repo".to_string())));
}

#[test]
fn test_parse_remote_ssh_gitea() {
    let result = parse_remote_owner_repo("git@gitea.example.com:org/app.git");
    assert_eq!(result, Some(("org".to_string(), "app".to_string())));
}

#[test]
fn test_parse_remote_ssh_nested_group() {
    let result = parse_remote_owner_repo("git@gitlab.com:group/subgroup/repo.git");
    assert_eq!(
        result,
        Some(("group/subgroup".to_string(), "repo".to_string()))
    );
}

#[test]
fn test_parse_remote_no_dotgit() {
    let result = parse_remote_owner_repo("https://gitlab.com/owner/repo");
    assert_eq!(result, Some(("owner".to_string(), "repo".to_string())));
}

#[test]
fn test_parse_remote_empty() {
    assert_eq!(parse_remote_owner_repo(""), None);
}

#[test]
fn test_parse_remote_http() {
    let result = parse_remote_owner_repo("http://gitlab.local/team/project.git");
    assert_eq!(result, Some(("team".to_string(), "project".to_string())));
}

// parse_remote_web_base (host-preserving)

#[test]
fn test_web_base_github_https() {
    assert_eq!(
        parse_remote_web_base("https://github.com/owner/repo.git").as_deref(),
        Some("https://github.com/owner/repo")
    );
}

#[test]
fn test_web_base_github_ssh() {
    assert_eq!(
        parse_remote_web_base("git@github.com:owner/repo.git").as_deref(),
        Some("https://github.com/owner/repo")
    );
}

#[test]
fn test_web_base_gitlab_ssh_self_hosted() {
    assert_eq!(
        parse_remote_web_base("git@gitlab.example.com:team/widget.git").as_deref(),
        Some("https://gitlab.example.com/team/widget")
    );
}

#[test]
fn test_web_base_gitea_https_nested_group() {
    assert_eq!(
        parse_remote_web_base("https://gitea.example.com/group/subgroup/repo.git").as_deref(),
        Some("https://gitea.example.com/group/subgroup/repo")
    );
}

#[test]
fn test_web_base_http_normalized_to_https() {
    assert_eq!(
        parse_remote_web_base("http://gitlab.local/team/project.git").as_deref(),
        Some("https://gitlab.local/team/project")
    );
}

#[test]
fn test_web_base_https_strips_userinfo() {
    assert_eq!(
        parse_remote_web_base("https://user:token@gitlab.com/owner/repo.git").as_deref(),
        Some("https://gitlab.com/owner/repo")
    );
}

#[test]
fn test_web_base_empty() {
    assert_eq!(parse_remote_web_base(""), None);
}

#[test]
fn test_strip_url_credentials_with_userinfo() {
    // `redact_url_credentials` keeps the `@` boundary and inserts the
    // `<redacted>` placeholder so the output signals there was userinfo.
    assert_eq!(
        redact_url_credentials("https://user:token@github.com/owner/repo.git"),
        "https://<redacted>@github.com/owner/repo.git"
    );
}

#[test]
fn test_strip_url_credentials_no_userinfo() {
    assert_eq!(
        redact_url_credentials("https://github.com/owner/repo.git"),
        "https://github.com/owner/repo.git"
    );
}

#[test]
fn test_strip_url_credentials_ssh_unchanged() {
    // SSH-style `git@github.com:owner/repo.git` has no `://`, so the
    // helper leaves it alone.
    assert_eq!(
        redact_url_credentials("git@github.com:owner/repo.git"),
        "git@github.com:owner/repo.git"
    );
}

#[test]
fn test_strip_url_credentials_user_only() {
    assert_eq!(
        redact_url_credentials("https://user@github.com/owner/repo.git"),
        "https://<redacted>@github.com/owner/repo.git"
    );
}

#[test]
fn test_strip_url_credentials_token_with_at_sign_does_not_leak() {
    // A token literal containing `@` (which the previous `find('@')` would
    // have split early on) must be fully consumed by the userinfo redaction
    // — `rfind('@')` locks onto the host-boundary `@`.
    let leaky = "https://user:t@k@n@github.com/owner/repo.git";
    let scrubbed = redact_url_credentials(leaky);
    assert!(!scrubbed.contains("t@k@n"));
    assert_eq!(scrubbed, "https://<redacted>@github.com/owner/repo.git");
}

#[test]
fn test_compare_prerelease_numeric() {
    // rc.9 < rc.10: the pre-release numbers compare as numbers
    assert_eq!(
        compare_prerelease("rc.9", "rc.10"),
        std::cmp::Ordering::Less
    );
    assert_eq!(
        compare_prerelease("rc.10", "rc.9"),
        std::cmp::Ordering::Greater
    );
}

#[test]
fn test_compare_prerelease_numeric_less_than_alpha() {
    // Numeric identifiers always have lower precedence than alphanumeric
    assert_eq!(compare_prerelease("1", "alpha"), std::cmp::Ordering::Less);
    assert_eq!(
        compare_prerelease("alpha", "1"),
        std::cmp::Ordering::Greater
    );
}

#[test]
fn test_compare_prerelease_alpha_lexicographic() {
    assert_eq!(
        compare_prerelease("alpha", "beta"),
        std::cmp::Ordering::Less
    );
}

#[test]
fn test_compare_prerelease_shorter_lower_precedence() {
    // alpha < alpha.1 (shorter set = lower precedence)
    assert_eq!(
        compare_prerelease("alpha", "alpha.1"),
        std::cmp::Ordering::Less
    );
}

#[test]
fn test_compare_prerelease_equal() {
    assert_eq!(
        compare_prerelease("rc.1", "rc.1"),
        std::cmp::Ordering::Equal
    );
}

#[test]
fn test_semver_ord_prerelease_less_than_release() {
    let pre = parse_semver("v1.0.0-rc.1").unwrap();
    let rel = parse_semver("v1.0.0").unwrap();
    assert!(pre < rel);
}

#[test]
fn test_semver_ord_prerelease_numeric_sorting() {
    // v1.0.0-rc.9 < v1.0.0-rc.10 (SemVer 2.0.0 compliant)
    let rc9 = parse_semver("v1.0.0-rc.9").unwrap();
    let rc10 = parse_semver("v1.0.0-rc.10").unwrap();
    assert!(rc9 < rc10);
}

#[test]
fn test_semver_build_metadata_ignored_in_ord_and_eq() {
    // SemVer 2.0.0 section 10: build metadata MUST be ignored when
    // determining version precedence. Two versions differing only in build
    // metadata are equal under both Ord and PartialEq, even though the raw
    // string survives the round-trip via `build_metadata`.
    let a = parse_semver("v1.2.3+abc").unwrap();
    let b = parse_semver("v1.2.3+def").unwrap();

    assert_eq!(a.build_metadata.as_deref(), Some("abc"));
    assert_eq!(b.build_metadata.as_deref(), Some("def"));
    assert_eq!(a.cmp(&b), std::cmp::Ordering::Equal);
    assert_eq!(a, b);
    assert_eq!(b.cmp(&a), std::cmp::Ordering::Equal);

    // Same for build metadata vs. no metadata at all.
    let plain = parse_semver("v1.2.3").unwrap();
    assert_eq!(plain.cmp(&a), std::cmp::Ordering::Equal);
    assert_eq!(plain, a);

    // Build metadata on a prerelease — still ignored.
    let pre_a = parse_semver("v1.0.0-rc.1+build.42").unwrap();
    let pre_b = parse_semver("v1.0.0-rc.1+build.99").unwrap();
    assert_eq!(pre_a.cmp(&pre_b), std::cmp::Ordering::Equal);
    assert_eq!(pre_a, pre_b);
}

// find_latest_tag_matching + GitConfig integration tests
//
// Each test creates a fresh temporary git repository with tags, then
// verifies that GitConfig fields (ignore_tags, ignore_tag_prefixes, etc.)
// are respected.

use serial_test::serial;

/// Create a bare-bones git repo in `dir` with an initial commit and the
/// given list of lightweight tags.
fn init_repo_with_tags(dir: &std::path::Path, tags: &[&str]) {
    use std::process::Command;

    let run = |args: &[&str]| {
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(args)
                    .current_dir(dir)
                    .env("GIT_AUTHOR_NAME", "test")
                    .env("GIT_AUTHOR_EMAIL", "test@test.com")
                    .env("GIT_COMMITTER_NAME", "test")
                    .env("GIT_COMMITTER_EMAIL", "test@test.com");
                cmd
            },
            "git",
        );
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run(&["init"]);
    run(&["config", "user.email", "test@test.com"]);
    run(&["config", "user.name", "test"]);
    std::fs::write(dir.join("README"), "init").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "initial"]);

    for tag in tags {
        run(&["tag", tag]);
    }
}

#[test]
fn is_nightly_tag_matches_minted_shapes_only() {
    // anodizer's own issued shapes (default + per-crate prefix + nushell-style).
    for t in [
        "nightly",
        "v0.5.1-9a0d7ed0-nightly",
        "operator-v0.5.1-9a0d7ed0-nightly",
        "csi-v0.5.1-9a0d7ed0-nightly",
        "v1.2.3-nightly.4+abc1234",
        "app-v2.0.0-nightly",
        "0.107.0-nightly.4+9f9c12c",
        "app-nightly-v1.0.0-9a0d7ed0-nightly",
    ] {
        assert!(is_nightly_tag(t), "{t} must be nightly-shaped");
    }
    // Real release tags — including crates genuinely named `nightly-*` /
    // `*-nightly` (the marker sits in the crate-prefix portion, before the
    // `v<digit>` version start) — must never be swallowed.
    for t in [
        "v1.2.3",
        "core-v0.5.0",
        "v0.2.0-beta.3",
        "nightly-tools-v1.0.0",
        "app-nightly-v1.0.0",
        "v1.0.0-rc.1",
        "vnightlyish-1.0.0",
    ] {
        assert!(!is_nightly_tag(t), "{t} must NOT be nightly-shaped");
    }
}

#[test]
fn filter_ignored_tags_applies_config_and_nightly_exclusion() {
    let tags: Vec<String> = [
        "v1.0.0",
        "operator-v0.5.1-9a0d7ed0-nightly",
        "withdrawn-v0.9.9",
        "rc-v2.0.0",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let gc = crate::config::GitConfig {
        ignore_tags: Some(vec!["withdrawn-*".to_string()]),
        ignore_tag_prefixes: Some(vec!["rc-".to_string()]),
        ..Default::default()
    };
    assert_eq!(
        filter_ignored_tags(&tags, Some(&gc), None),
        vec!["v1.0.0".to_string()]
    );
    // Nightly exclusion holds with NO git config at all — the stranded-tag
    // poisoning must not depend on the consumer's ignore_tags being right.
    assert_eq!(
        filter_ignored_tags(&tags[..2], None, None),
        vec!["v1.0.0".to_string()]
    );
}

#[test]
#[serial(cwd, path_env)]
fn find_latest_tag_skips_stranded_nightly_tags_unconditionally() {
    // A failed nightly strands `<prefix>v<higher-semver>-<sha>-nightly`;
    // latest-tag resolution must keep returning the real latest stable tag
    // even with NO ignore_tags config (cfgd nightly 2026-07-21 incident:
    // the stranded csi tag outranked the real latest 0.5.0).
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v0.5.0", "v0.5.1-9a0d7ed0-nightly", "nightly"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let result = find_latest_tag_matching_in(&here(), "v{{ .Version }}", None, None).unwrap();
    assert_eq!(result, Some("v0.5.0".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_none_config_unchanged_behavior() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v1.1.0", "v2.0.0"]);

    // Change to the temp repo so git commands work.
    let _cwd = CwdGuard::new(dir).unwrap();

    let result = find_latest_tag_matching_in(&here(), "v{{ .Version }}", None, None).unwrap();
    assert_eq!(result, Some("v2.0.0".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_get_all_semver_tags_ignore_tags() {
    // The tag subcommand's find_previous_tag calls through to
    // get_all_semver_tags; its ignore_tags wiring must exclude matching
    // tags so an autotag pass doesn't regress onto a deliberately-ignored
    // tag (e.g. a withdrawn release).
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v2.0.0", "v3.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        ignore_tags: Some(vec!["v3.0.0".to_string()]),
        ..Default::default()
    };
    let tags = get_all_semver_tags_in(&here(), "v", Some(&gc), None).unwrap();
    assert_eq!(tags, vec!["v2.0.0".to_string(), "v1.0.0".to_string()]);
}

#[test]
#[serial(cwd, path_env)]
fn test_get_all_semver_tags_ignore_tag_prefixes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v2.0.0", "v3.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        ignore_tag_prefixes: Some(vec!["v3.".to_string()]),
        ..Default::default()
    };
    let tags = get_all_semver_tags_in(&here(), "v", Some(&gc), None).unwrap();
    // "v3.0.0" is excluded by prefix; only v2, v1 survive, ordered desc.
    assert_eq!(tags, vec!["v2.0.0".to_string(), "v1.0.0".to_string()]);
}

/// `find_latest_tag_matching` matches `ignore_tag_prefixes` WITHOUT skipping
/// empty entries (`skip_empty_ignore_prefix = false`): an empty prefix
/// matches every tag (`starts_with("")`), so all candidates are ignored and
/// the lookup yields `None`. Locks the subtler half of the dedup divergence.
#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_empty_ignore_prefix_excludes_all() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v2.0.0", "v3.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        ignore_tag_prefixes: Some(vec![String::new()]),
        ..Default::default()
    };
    let result = find_latest_tag_matching_in(&here(), "v{{ .Version }}", Some(&gc), None).unwrap();
    assert_eq!(
        result, None,
        "empty ignore_tag_prefixes must exclude every tag in find_latest"
    );
}

/// The smartsemver previous-tag path matches `ignore_tag_prefixes` WITH the
/// empty-prefix skip (`skip_empty_ignore_prefix = true`): an empty entry is
/// ignored, so candidates are retained and the previous tag is returned.
/// The opposite polarity from `find_latest` above — flipping the flag in the
/// shared helper would break exactly one of this pair.
#[test]
#[serial(cwd, path_env)]
fn test_smartsemver_empty_ignore_prefix_is_skipped() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v2.0.0", "v3.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        tag_sort: Some("smartsemver".to_string()),
        ignore_tag_prefixes: Some(vec![String::new()]),
        ..Default::default()
    };
    // Releasing v3.0.0 → previous is v2.0.0; the empty prefix is skipped, so
    // it does NOT swallow the candidate list.
    let result =
        find_previous_tag_with_prefix_in(&here(), "v3.0.0", Some(&gc), None, None).unwrap();
    assert_eq!(
        result,
        Some("v2.0.0".to_string()),
        "empty ignore_tag_prefixes must be skipped on the smartsemver path"
    );
}

/// A candidate tag resolving to the SAME commit as the tag being released can
/// never be a range start — `v0.3.0..v0.2.0` spans zero commits no matter how
/// the two names sort. Name inequality alone lets it through, so the
/// smartsemver path compares resolved commits and moves on to `v0.1.0`.
#[test]
#[serial(cwd, path_env)]
fn test_smartsemver_skips_candidate_on_the_current_tags_commit() {
    use std::process::Command;

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v0.1.0"]);

    let run = |args: &[&str]| {
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(args)
                    .current_dir(dir)
                    .env("GIT_AUTHOR_NAME", "test")
                    .env("GIT_AUTHOR_EMAIL", "test@test.com")
                    .env("GIT_COMMITTER_NAME", "test")
                    .env("GIT_COMMITTER_EMAIL", "test@test.com");
                cmd
            },
            "git",
        );
        assert!(out.status.success(), "git {:?} failed", args);
    };
    std::fs::write(dir.join("CHANGE"), "work").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "feat: work"]);
    // Both tags reach this second commit: a stray higher tag co-located with
    // the release being cut.
    run(&["tag", "v0.2.0"]);
    run(&["tag", "v0.3.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        tag_sort: Some("smartsemver".to_string()),
        ..Default::default()
    };
    let result =
        find_previous_tag_with_prefix_in(&here(), "v0.2.0", Some(&gc), None, None).unwrap();
    assert_eq!(
        result,
        Some("v0.1.0".to_string()),
        "a tag on the current tag's own commit must not become the range start"
    );
}

/// The other direction of the co-located rule: when EVERY candidate sits on
/// the current tag's commit, the highest is still the answer. A release cut
/// from an already-tagged commit has no new commits, and answering `None`
/// would widen the range from "empty" to "the entire history".
#[test]
#[serial(cwd, path_env)]
fn test_smartsemver_keeps_co_located_tag_when_no_other_candidate() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v2.0.0", "v3.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        tag_sort: Some("smartsemver".to_string()),
        ..Default::default()
    };
    let result =
        find_previous_tag_with_prefix_in(&here(), "v3.0.0", Some(&gc), None, None).unwrap();
    assert_eq!(
        result,
        Some("v2.0.0".to_string()),
        "an all-co-located candidate set must still yield the tightest bound"
    );
}

#[test]
#[serial(cwd, path_env)]
fn test_get_all_semver_tags_no_config_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v2.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let tags = get_all_semver_tags_in(&here(), "v", None, None).unwrap();
    assert_eq!(tags, vec!["v2.0.0".to_string(), "v1.0.0".to_string()]);
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_ignore_tags_exact_match() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v2.0.0", "v3.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        ignore_tags: Some(vec!["v3.0.0".to_string()]),
        ..Default::default()
    };
    let result = find_latest_tag_matching_in(&here(), "v{{ .Version }}", Some(&gc), None).unwrap();
    assert_eq!(result, Some("v2.0.0".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_ignore_tags_multiple() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v2.0.0", "v3.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        ignore_tags: Some(vec!["v3.0.0".to_string(), "v2.0.0".to_string()]),
        ..Default::default()
    };
    let result = find_latest_tag_matching_in(&here(), "v{{ .Version }}", Some(&gc), None).unwrap();
    assert_eq!(result, Some("v1.0.0".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_ignore_tag_prefixes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(
        dir,
        &["v1.0.0", "v2.0.0", "nightly-v3.0.0", "nightly-v4.0.0"],
    );

    let _cwd = CwdGuard::new(dir).unwrap();

    // Without prefix filtering, the template "v{{ .Version }}" won't match
    // nightly-v* tags anyway (regex mismatch). So test with a broader template
    // or with nightly-prefixed tags that do match a nightly template.
    // Filter the "nightly-" prefix out of "nightly-v{{ .Version }}"
    let gc = crate::config::GitConfig {
        ignore_tag_prefixes: Some(vec!["nightly-".to_string()]),
        ..Default::default()
    };
    // The "v{{ .Version }}" template only matches v1.0.0, v2.0.0.
    // Without filtering, nightly tags don't match anyway, so latest = v2.0.0.
    let result = find_latest_tag_matching_in(&here(), "v{{ .Version }}", Some(&gc), None).unwrap();
    assert_eq!(result, Some("v2.0.0".to_string()));

    // Now test with a template that would match nightly tags too:
    // Use a nightly template. Without ignore_tag_prefixes, nightly-v4.0.0 wins.
    let result_nightly =
        find_latest_tag_matching_in(&here(), "nightly-v{{ .Version }}", None, None).unwrap();
    assert_eq!(result_nightly, Some("nightly-v4.0.0".to_string()));

    // With ignore_tag_prefixes filtering out "nightly-", all nightly tags are excluded.
    let result_filtered =
        find_latest_tag_matching_in(&here(), "nightly-v{{ .Version }}", Some(&gc), None).unwrap();
    assert_eq!(result_filtered, None);
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_ignore_all_returns_none() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v2.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        ignore_tags: Some(vec!["v1.0.0".to_string(), "v2.0.0".to_string()]),
        ..Default::default()
    };
    let result = find_latest_tag_matching_in(&here(), "v{{ .Version }}", Some(&gc), None).unwrap();
    assert_eq!(result, None);
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_ignore_tags_and_prefixes_combined() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v2.0.0", "v3.0.0-beta.1"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    // ignore v2.0.0 by exact match, and anything starting with "v3" by prefix
    let gc = crate::config::GitConfig {
        ignore_tags: Some(vec!["v2.0.0".to_string()]),
        ignore_tag_prefixes: Some(vec!["v3".to_string()]),
        ..Default::default()
    };
    let result = find_latest_tag_matching_in(&here(), "v{{ .Version }}", Some(&gc), None).unwrap();
    assert_eq!(result, Some("v1.0.0".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_with_prefixed_template() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(
        dir,
        &[
            "myapp-v1.0.0",
            "myapp-v2.0.0",
            "myapp-v3.0.0",
            "other-v9.0.0",
        ],
    );

    let _cwd = CwdGuard::new(dir).unwrap();

    // Ignore myapp-v3.0.0 specifically
    let gc = crate::config::GitConfig {
        ignore_tags: Some(vec!["myapp-v3.0.0".to_string()]),
        ..Default::default()
    };
    let result =
        find_latest_tag_matching_in(&here(), "myapp-v{{ .Version }}", Some(&gc), None).unwrap();
    assert_eq!(result, Some("myapp-v2.0.0".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_default_git_config_same_as_none() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v1.1.0", "v2.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    // Default GitConfig has all fields None — should behave identically to None
    let gc = crate::config::GitConfig::default();
    let with_default =
        find_latest_tag_matching_in(&here(), "v{{ .Version }}", Some(&gc), None).unwrap();
    let with_none = find_latest_tag_matching_in(&here(), "v{{ .Version }}", None, None).unwrap();
    assert_eq!(with_default, with_none);
    assert_eq!(with_default, Some("v2.0.0".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_prerelease_suffix_with_default_sort() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    // Create tags: two releases and a prerelease with -rc suffix.
    // v1.1.1-rc.1 is semantically version 1.1.1 with a prerelease,
    // which is > 1.1.0 in both SemVer and git version sort.
    // versionsort.suffix only affects ordering relative to the same
    // base version (e.g. v1.1.1-rc.1 vs v1.1.1); different patch levels
    // sort by their numbers.
    init_repo_with_tags(dir, &["v1.0.0", "v1.1.0", "v1.1.1-rc.1"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    // Without prerelease_suffix, using Rust-side SemVer sort:
    // v1.1.1-rc.1 is a prerelease of v1.1.1, which is > v1.1.0 but
    // SemVer says prereleases are < the release, so 1.1.1-rc.1 < 1.1.1.
    // But 1.1.1-rc.1 > 1.1.0 (different patch version), so it wins.
    let result_no_suffix =
        find_latest_tag_matching_in(&here(), "v{{ .Version }}", None, None).unwrap();
    assert_eq!(
        result_no_suffix,
        Some("v1.1.1-rc.1".to_string()),
        "without prerelease_suffix, SemVer sort puts v1.1.1-rc.1 highest"
    );

    // With prerelease_suffix="-rc", git-delegated sort is activated
    // (use_git_sort=true). versionsort.suffix=-rc makes -rc tags sort
    // after their base version (so v1.1.1-rc.1 comes after v1.1.1),
    // but v1.1.1-rc.1 is still version 1.1.1 which is > 1.1.0.
    // Since the first (highest) from git's descending sort is taken,
    // v1.1.1-rc.1 remains the latest.
    let gc = crate::config::GitConfig {
        prerelease_suffix: Some("-rc".to_string()),
        ..Default::default()
    };
    let result = find_latest_tag_matching_in(&here(), "v{{ .Version }}", Some(&gc), None).unwrap();
    assert_eq!(
        result,
        Some("v1.1.1-rc.1".to_string()),
        "prerelease_suffix activates git-delegated sort; v1.1.1-rc.1 still highest"
    );

    // Now test the scenario where versionsort.suffix actually matters:
    // when the release version exists alongside the prerelease.
    // Add v1.1.1 — without suffix, git sorts rc before release (v1.1.1-rc.1 < v1.1.1);
    // with suffix, rc sorts *after* release but --sort=-version:refname
    // means descending, so release comes first.
    let run = |args: &[&str]| {
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = std::process::Command::new("git");
                cmd.args(args)
                    .current_dir(dir)
                    .env("GIT_AUTHOR_NAME", "test")
                    .env("GIT_AUTHOR_EMAIL", "test@test.com")
                    .env("GIT_COMMITTER_NAME", "test")
                    .env("GIT_COMMITTER_EMAIL", "test@test.com");
                cmd
            },
            "git",
        );
        assert!(out.status.success());
    };
    run(&["tag", "v1.1.1"]);

    // With versionsort.suffix=-rc and both v1.1.1 and v1.1.1-rc.1 present,
    // the suffix causes -rc.1 to sort after v1.1.1 in ascending order,
    // meaning v1.1.1-rc.1 comes last. In descending sort (-version:refname),
    // v1.1.1-rc.1 would be first. But the key point is that git-delegated
    // sort IS being used (prerelease_suffix triggers it).
    let result_both =
        find_latest_tag_matching_in(&here(), "v{{ .Version }}", Some(&gc), None).unwrap();
    assert!(
        result_both.is_some(),
        "should find a tag with both release and rc present"
    );
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_ignore_tags_template_rendered() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v2.0.0", "v3.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    // Set up template vars with an env variable
    let mut vars = crate::template::TemplateVars::new();
    vars.set_env("IGNORE_TAG", "v3.0.0");

    // Use a template expression in ignore_tags
    let gc = crate::config::GitConfig {
        ignore_tags: Some(vec!["{{ .Env.IGNORE_TAG }}".to_string()]),
        ..Default::default()
    };

    // Without template_vars, the raw string "{{ .Env.IGNORE_TAG }}" won't
    // match any tag, so v3.0.0 is still included.
    let result_raw =
        find_latest_tag_matching_in(&here(), "v{{ .Version }}", Some(&gc), None).unwrap();
    assert_eq!(result_raw, Some("v3.0.0".to_string()));

    // With template_vars, the template is rendered to "v3.0.0" which
    // matches and excludes that tag.
    let result_rendered =
        find_latest_tag_matching_in(&here(), "v{{ .Version }}", Some(&gc), Some(&vars)).unwrap();
    assert_eq!(result_rendered, Some("v2.0.0".to_string()));
}

/// Create a git repo in `dir` with separate commits for each tag
/// (needed for `git describe --tags --abbrev=0` to work correctly).
fn init_repo_with_tagged_commits(dir: &std::path::Path, tags: &[&str]) {
    use std::process::Command;

    let run = |args: &[&str]| {
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(args)
                    .current_dir(dir)
                    .env("GIT_AUTHOR_NAME", "test")
                    .env("GIT_AUTHOR_EMAIL", "test@test.com")
                    .env("GIT_COMMITTER_NAME", "test")
                    .env("GIT_COMMITTER_EMAIL", "test@test.com");
                cmd
            },
            "git",
        );
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run(&["init"]);
    run(&["config", "user.email", "test@test.com"]);
    run(&["config", "user.name", "test"]);

    for (i, tag) in tags.iter().enumerate() {
        let filename = format!("file_{}", i);
        std::fs::write(dir.join(&filename), format!("content {}", i)).unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", &format!("commit for {}", tag)]);
        run(&["tag", tag]);
    }
}

/// `--match=v*` covers `vault-v1.5.0` too, so without the sibling exclusion
/// the `v` family's look-back reaches another track and the changelog
/// range spans both.
#[test]
#[serial(path_env)]
fn previous_tag_in_family_skips_a_nested_sibling_track() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tagged_commits(dir, &["v1.0.0", "vault-v1.5.0", "v2.0.0"]);

    let siblings = vec!["vault-v{{ Version }}".to_string()];
    let prev = crate::git::find_previous_tag_in_family_in(
        dir,
        "v2.0.0",
        "v{{ Version }}",
        None,
        None,
        None,
        &siblings,
    )
    .unwrap();
    assert_eq!(prev, Some("v1.0.0".to_string()));
}

/// `compose_prefix` supports an operator spelling the monorepo namespace out
/// in the template, so the latest-tag probe must match the candidate the way
/// the template spells it: stripping the namespace off a tag whose template
/// still carries it left the regex matching nothing.
#[test]
#[serial(path_env)]
fn latest_tag_matches_a_template_that_spells_the_monorepo_namespace_out() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tagged_commits(dir, &["sub/v1.0.0", "sub/v1.2.0"]);

    let latest = crate::git::find_latest_tag_matching_with_prefix_in(
        dir,
        "sub/v{{ Version }}",
        None,
        None,
        Some("sub/"),
    )
    .unwrap();
    assert_eq!(latest, Some("sub/v1.2.0".to_string()));
}

/// The other spelling of the same family: a template that leaves the
/// namespace implicit still matches, because the candidate is stripped first.
#[test]
#[serial(path_env)]
fn latest_tag_matches_a_template_that_leaves_the_monorepo_namespace_implicit() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tagged_commits(dir, &["sub/v1.0.0", "sub/v1.2.0"]);

    let latest = crate::git::find_latest_tag_matching_with_prefix_in(
        dir,
        "v{{ Version }}",
        None,
        None,
        Some("sub/"),
    )
    .unwrap();
    assert_eq!(latest, Some("sub/v1.2.0".to_string()));
}

/// The two probes that bound one changelog range must agree on the family.
/// When the latest-tag probe returned None for a spelled-out template while
/// the previous-tag probe resolved it, the range silently widened to the
/// whole history.
#[test]
#[serial(path_env)]
fn both_tag_probes_resolve_the_same_spelled_out_monorepo_family() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tagged_commits(dir, &["sub/v1.0.0", "sub/v1.2.0"]);

    let latest = crate::git::find_latest_tag_matching_with_prefix_in(
        dir,
        "sub/v{{ Version }}",
        None,
        None,
        Some("sub/"),
    )
    .unwrap();
    let previous = crate::git::find_previous_tag_in_family_in(
        dir,
        "sub/v1.2.0",
        "sub/v{{ Version }}",
        None,
        None,
        Some("sub/"),
        &[],
    )
    .unwrap();
    assert_eq!(
        (latest, previous),
        (
            Some("sub/v1.2.0".to_string()),
            Some("sub/v1.0.0".to_string())
        ),
        "one probe finding nothing where the other finds the family is the \
         disagreement that widens a changelog range"
    );
}

/// The same fixture on the flat-list path: the sibling is dropped by rule,
/// not because a stripped `ault-v1.5.0` happens to fail the SemVer parse.
#[test]
#[serial(path_env)]
fn smartsemver_previous_tag_skips_a_nested_sibling_track() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tagged_commits(dir, &["v1.0.0", "vault-v1.5.0", "v2.0.0"]);

    let gc = crate::config::GitConfig {
        tag_sort: Some("smartsemver".to_string()),
        ..Default::default()
    };
    let siblings = vec!["vault-v{{ Version }}".to_string()];
    let prev = crate::git::find_previous_tag_in_family_in(
        dir,
        "v2.0.0",
        "v{{ Version }}",
        Some(&gc),
        None,
        None,
        &siblings,
    )
    .unwrap();
    assert_eq!(prev, Some("v1.0.0".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_find_previous_tag_with_ignore_tags() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    // Create commits with tags: v1.0.0, v2.0.0, v3.0.0
    // Each tag on a separate commit so git describe can find them.
    init_repo_with_tagged_commits(dir, &["v1.0.0", "v2.0.0", "v3.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    // Without ignore_tags, previous tag of v3.0.0 should be v2.0.0
    let result = find_previous_tag_in(&here(), "v3.0.0", None, None).unwrap();
    assert_eq!(result, Some("v2.0.0".to_string()));

    // With v2.0.0 in ignore_tags, it should be excluded via --exclude
    // and the previous tag should be v1.0.0
    let gc = crate::config::GitConfig {
        ignore_tags: Some(vec!["v2.0.0".to_string()]),
        ..Default::default()
    };
    let result_filtered = find_previous_tag_in(&here(), "v3.0.0", Some(&gc), None).unwrap();
    assert_eq!(result_filtered, Some("v1.0.0".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_find_previous_tag_with_ignore_tag_prefixes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    // Create tags where the previous tag carries an ignored prefix
    init_repo_with_tagged_commits(dir, &["v1.0.0", "nightly-v2.0.0", "v3.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    // Without filtering, previous tag of v3.0.0 is nightly-v2.0.0
    let result = find_previous_tag_in(&here(), "v3.0.0", None, None).unwrap();
    assert_eq!(result, Some("nightly-v2.0.0".to_string()));

    // With ignore_tag_prefixes=["nightly-"], nightly-v2.0.0 is excluded
    // via --exclude=nightly-* and git describe skips it, returning v1.0.0
    let gc = crate::config::GitConfig {
        ignore_tag_prefixes: Some(vec!["nightly-".to_string()]),
        ..Default::default()
    };
    let result_filtered = find_previous_tag_in(&here(), "v3.0.0", Some(&gc), None).unwrap();
    assert_eq!(result_filtered, Some("v1.0.0".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_find_previous_tag_no_config_unchanged_behavior() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tagged_commits(dir, &["v1.0.0", "v2.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let result = find_previous_tag_in(&here(), "v2.0.0", None, None).unwrap();
    assert_eq!(result, Some("v1.0.0".to_string()));
}

// strip_monorepo_prefix tests

#[test]
fn test_strip_monorepo_prefix_with_match() {
    assert_eq!(
        strip_monorepo_prefix("subproject1/v1.2.3", "subproject1/"),
        "v1.2.3"
    );
}

#[test]
fn test_strip_monorepo_prefix_no_match() {
    assert_eq!(strip_monorepo_prefix("v1.2.3", "subproject1/"), "v1.2.3");
}

#[test]
fn test_strip_monorepo_prefix_empty_prefix() {
    assert_eq!(strip_monorepo_prefix("v1.2.3", ""), "v1.2.3");
}

#[test]
fn test_strip_monorepo_prefix_partial_match() {
    // "sub" is a prefix of "subproject1/" but not the full prefix.
    assert_eq!(
        strip_monorepo_prefix("subproject1/v1.2.3", "sub"),
        "project1/v1.2.3"
    );
}

// find_latest_tag_matching_with_prefix (monorepo) tests

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_with_monorepo_prefix_filters_and_returns_full_tag() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(
        dir,
        &[
            "v1.0.0",
            "subproject1/v1.0.0",
            "subproject1/v2.0.0",
            "subproject2/v3.0.0",
        ],
    );

    let _cwd = CwdGuard::new(dir).unwrap();

    // With monorepo prefix "subproject1/", should only find subproject1 tags
    // and return the FULL tag (with prefix).
    let result = find_latest_tag_matching_with_prefix_in(
        &here(),
        "v{{ .Version }}",
        None,
        None,
        Some("subproject1/"),
    )
    .unwrap();
    assert_eq!(
        result,
        Some("subproject1/v2.0.0".to_string()),
        "should return the full tag with prefix"
    );
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_with_monorepo_prefix_semver_comparison_uses_stripped_tag() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    // Versions should be compared using the stripped tag
    init_repo_with_tags(dir, &["myapp/v1.0.0", "myapp/v2.0.0", "myapp/v1.5.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let result = find_latest_tag_matching_with_prefix_in(
        &here(),
        "v{{ .Version }}",
        None,
        None,
        Some("myapp/"),
    )
    .unwrap();
    assert_eq!(
        result,
        Some("myapp/v2.0.0".to_string()),
        "should pick the highest version based on stripped semver"
    );
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_with_monorepo_prefix_no_matching_tags() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v2.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    // No tags start with "myapp/" so result should be None.
    let result = find_latest_tag_matching_with_prefix_in(
        &here(),
        "v{{ .Version }}",
        None,
        None,
        Some("myapp/"),
    )
    .unwrap();
    assert_eq!(result, None);
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_with_monorepo_prefix_none_behaves_like_original() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v1.1.0", "v2.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    // Without monorepo prefix, should behave exactly like find_latest_tag_matching.
    let result_with_prefix =
        find_latest_tag_matching_with_prefix_in(&here(), "v{{ .Version }}", None, None, None)
            .unwrap();
    let result_original =
        find_latest_tag_matching_in(&here(), "v{{ .Version }}", None, None).unwrap();
    assert_eq!(result_with_prefix, result_original);
    assert_eq!(result_with_prefix, Some("v2.0.0".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_with_monorepo_prefix_and_prerelease() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["svc/v1.0.0", "svc/v1.1.0-rc.1", "svc/v1.1.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    // The three tags share one commit, which git's version sort orders:
    // the rc above its release unless the suffix setting says otherwise.
    let result = find_latest_tag_matching_with_prefix_in(
        &here(),
        "v{{ .Version }}",
        None,
        None,
        Some("svc/"),
    )
    .unwrap();
    assert_eq!(result, Some("svc/v1.1.0-rc.1".to_string()));
    let suffix = crate::config::GitConfig {
        prerelease_suffix: Some("-".to_string()),
        ..Default::default()
    };
    let result = find_latest_tag_matching_with_prefix_in(
        &here(),
        "v{{ .Version }}",
        Some(&suffix),
        None,
        Some("svc/"),
    )
    .unwrap();
    assert_eq!(
        result,
        Some("svc/v1.1.0".to_string()),
        "release v1.1.0 should win over v1.1.0-rc.1 under the - suffix"
    );
}

// bail!()-site redaction in git/ submodules.
//
// `git_output_in` interpolates raw `git` stderr into anyhow errors, and the
// bump commit (`stage_and_commit_in`) reaches it for both `git add` and
// `git commit`. The redact wrapper must scrub any secret value reachable
// through the process env (e.g. GITHUB_TOKEN) before the message reaches
// user-visible logs.

use super::commits::stage_and_commit_in;

fn quiet_log() -> crate::log::StageLogger {
    crate::log::StageLogger::new("test", crate::log::Verbosity::Quiet)
}

#[test]
#[serial(token_env)]
fn test_stage_bail_redacts_token_in_stderr() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &[]);

    let secret = "ghp_addpathintestSentinel_123456789";
    let _token = EnvGuard::set("GITHUB_TOKEN", secret);

    // git cannot add a path that does not exist, and its error names the
    // path, so the secret reaches stderr through the file name.
    let rel = format!("missing-{secret}.txt");
    let err = stage_and_commit_in(dir, &[&rel], "chore: x", false, &quiet_log())
        .expect_err("git add must fail on a non-existent path");
    let msg = format!("{err:#}");

    assert!(
        !msg.contains(secret),
        "git add bail leaked GITHUB_TOKEN: {msg}"
    );
    assert!(
        msg.contains("$GITHUB_TOKEN"),
        "redaction must substitute $GITHUB_TOKEN: {msg}"
    );
}

#[test]
#[serial(token_env)]
fn test_commit_bail_redacts_token_in_stderr() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &[]);

    let secret = "ghp_commitintestSentinel_987654321";
    let _token = EnvGuard::set("GITHUB_TOKEN", secret);

    // A pre-commit hook that prints the token and refuses puts the secret
    // into git commit's stderr.
    let hooks = dir.join(".git").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let hook = "#!/bin/sh\necho \"refused: $GITHUB_TOKEN\" >&2\nexit 1\n";
    #[cfg(unix)]
    crate::test_helpers::fake_tool::write_executable_script(&hooks.join("pre-commit"), hook);
    #[cfg(not(unix))]
    std::fs::write(hooks.join("pre-commit"), hook).unwrap();
    std::fs::write(dir.join("bump.txt"), "x").unwrap();
    let err = stage_and_commit_in(dir, &["bump.txt"], "chore: bump", false, &quiet_log())
        .expect_err("the hook refuses the commit");
    let msg = format!("{err:#}");

    assert!(
        msg.contains("refused:"),
        "the hook's stderr is quoted: {msg}"
    );
    assert!(
        !msg.contains(secret),
        "git commit bail leaked GITHUB_TOKEN: {msg}"
    );
}

#[test]
fn test_detect_github_repo_error_strips_url_credentials() {
    // `parse_github_remote` does not match a `gitlab.example.com` URL,
    // so feeding such a URL to the wrapping error path forces the
    // redaction helper to run on its argument. Exercise the redaction
    // wrapper directly because spinning up a non-github origin in a
    // temp repo just to trigger this branch is not worth the test
    // runtime.
    let leaky = "https://ghp_leakytoken@gitlab.example.com/grp/proj.git";
    // The helper used inside detect_github_repo:
    let scrubbed = redact_url_credentials(leaky);
    assert!(!scrubbed.contains("ghp_leakytoken"));
    assert_eq!(
        scrubbed,
        "https://<redacted>@gitlab.example.com/grp/proj.git"
    );
}

// short_commit_str — canonical short-hash truncation

#[test]
fn short_commit_str_truncates_to_seven_chars_to_match_git_short() {
    use super::commits::{SHORT_COMMIT_LEN, short_commit_str};
    // git's `--short` default is 7 chars; the helper must match.
    assert_eq!(SHORT_COMMIT_LEN, 7);
    let full = "deadbeef1234567890abcdef";
    let short = short_commit_str(full);
    assert_eq!(short.len(), 7);
    assert_eq!(short, "deadbee");
}

#[test]
fn short_commit_str_passes_short_inputs_through_unchanged() {
    use super::commits::short_commit_str;
    // Inputs already at or under SHORT_COMMIT_LEN are returned
    // unchanged — saves an allocation in the common case where the
    // caller is already passing a short hash from a template var.
    assert_eq!(short_commit_str("abc"), "abc");
    assert_eq!(short_commit_str("abc1234"), "abc1234");
    assert_eq!(short_commit_str(""), "");
}

// head_is_at_tag — auto-detect tag commits

#[test]
fn head_is_at_tag_returns_true_when_head_has_tag() {
    use super::tags::head_is_at_tag;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tagged_commits(dir, &["v1.0.0"]);
    // HEAD is at v1.0.0's commit; describe --exact-match should succeed.
    assert!(
        head_is_at_tag(dir).unwrap(),
        "HEAD has tag v1.0.0 attached; head_is_at_tag should return true"
    );
}

#[test]
fn head_is_at_tag_returns_false_when_head_has_no_tag() {
    use super::tags::head_is_at_tag;
    use std::process::Command;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tagged_commits(dir, &["v1.0.0"]);
    // Advance HEAD past the tagged commit so describe --exact-match fails.
    std::fs::write(dir.join("untagged.txt"), "no tag here").unwrap();
    anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@test.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@test.com")
                .args(["add", "."]);
            cmd
        },
        "git",
    );
    anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@test.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@test.com")
                .args(["commit", "-m", "post-tag commit"]);
            cmd
        },
        "git",
    );
    assert!(
        !head_is_at_tag(dir).unwrap(),
        "HEAD is one commit past v1.0.0; head_is_at_tag should return false"
    );
}

// semver / smartsemver tag_sort modes

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_semver_mode_orders_by_semver() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v1.1.0-rc.1", "v1.1.0", "v1.2.0-beta.1"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        tag_sort: Some("semver".to_string()),
        ..Default::default()
    };
    let result = find_latest_tag_matching_in(&here(), "v{{ .Version }}", Some(&gc), None).unwrap();
    // v1.2.0-beta.1 has the highest M.m.p tuple even though it's a prerelease.
    assert_eq!(result, Some("v1.2.0-beta.1".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_semver_mode_ignores_prerelease_suffix_setting() {
    // For semver mode, `prerelease_suffix` must not flip the path into
    // git-delegated sort; ordering stays Rust-side SemVer.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v1.1.0-rc.1", "v1.1.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        tag_sort: Some("semver".to_string()),
        prerelease_suffix: Some("-rc".to_string()),
        ..Default::default()
    };
    let result = find_latest_tag_matching_in(&here(), "v{{ .Version }}", Some(&gc), None).unwrap();
    // SemVer: release v1.1.0 > prerelease v1.1.0-rc.1.
    assert_eq!(result, Some("v1.1.0".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_smartsemver_returns_semver_highest() {
    // find_latest_tag_matching with smartsemver performs pure SemVer ordering
    // without prerelease filtering. The filter applies only to the
    // previous-tag lookup (find_previous_tag*), where current_tag determines
    // whether prereleases should be excluded.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v1.1.0-rc.1", "v1.1.0", "v1.2.0-beta.1"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        tag_sort: Some("smartsemver".to_string()),
        ..Default::default()
    };

    let result = find_latest_tag_matching_in(&here(), "v{{ .Version }}", Some(&gc), None).unwrap();
    // v1.2.0-beta.1 has the highest M.m.p tuple; no prerelease filtering here.
    assert_eq!(result, Some("v1.2.0-beta.1".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_find_latest_tag_smartsemver_keeps_prereleases_for_prerelease_target() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &["v1.0.0", "v1.1.0-rc.1", "v1.1.0", "v1.2.0-beta.1"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        tag_sort: Some("smartsemver".to_string()),
        ..Default::default()
    };
    let mut vars = crate::template::TemplateVars::new();
    vars.set("Version", "v1.2.0-beta.2");

    let result =
        find_latest_tag_matching_in(&here(), "v{{ .Version }}", Some(&gc), Some(&vars)).unwrap();
    assert_eq!(
        result,
        Some("v1.2.0-beta.1".to_string()),
        "smartsemver with prerelease target keeps all candidates"
    );
}

#[test]
#[serial(cwd, path_env)]
fn test_find_previous_tag_smartsemver_rc1_classified_as_prerelease() {
    // The SemVer regex captures everything after the first `-` as the prerelease
    // identifier, so `v1.1.0-rc1` (no dot separator) is still flagged as a
    // prerelease and dropped by the smartsemver filter when current is a
    // release. No prerelease_suffix config is required.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tagged_commits(dir, &["v1.0.0", "v1.1.0-rc1", "v1.1.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        tag_sort: Some("smartsemver".to_string()),
        ..Default::default()
    };
    let result = find_previous_tag_in(&here(), "v1.1.0", Some(&gc), None).unwrap();
    assert_eq!(
        result,
        Some("v1.0.0".to_string()),
        "v1.1.0-rc1 must be classified as prerelease via SemVer parsing alone"
    );

    // Confirm the parser agrees: v1.1.0-rc1 has prerelease = Some("rc1").
    let sv = parse_semver_tag("v1.1.0-rc1").unwrap();
    assert!(sv.is_prerelease());
}

#[test]
#[serial(cwd, path_env)]
fn test_find_previous_tag_smartsemver_skips_prerelease_predecessor() {
    // Regression: shipping v0.2.0 after a v0.2.0-beta.3
    // tag must report v0.1.0 as the predecessor (not the beta) so the
    // changelog has real commits to enumerate.
    //
    // No template_vars are needed — current_tag carries the signal.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tagged_commits(dir, &["v0.1.0", "v0.2.0-beta.3", "v0.2.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        tag_sort: Some("smartsemver".to_string()),
        ..Default::default()
    };

    // No template vars — signal is derived from current_tag "v0.2.0" (release).
    let result = find_previous_tag_in(&here(), "v0.2.0", Some(&gc), None).unwrap();
    assert_eq!(result, Some("v0.1.0".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_find_previous_tag_smartsemver_keeps_prerelease_when_current_is_prerelease() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tagged_commits(dir, &["v0.1.0", "v0.2.0-beta.1", "v0.2.0-beta.2"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        tag_sort: Some("smartsemver".to_string()),
        ..Default::default()
    };

    // current_tag is a prerelease → filter is off → v0.2.0-beta.1 is found.
    let result = find_previous_tag_in(&here(), "v0.2.0-beta.2", Some(&gc), None).unwrap();
    assert_eq!(result, Some("v0.2.0-beta.1".to_string()));
}

#[test]
#[serial(cwd, path_env)]
fn test_find_previous_tag_smartsemver_release_tag_filters_prereleases() {
    // No template_vars supplied; filter must engage from current_tag alone.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tagged_commits(dir, &["v0.1.0", "v0.2.0-beta.3", "v0.2.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        tag_sort: Some("smartsemver".to_string()),
        ..Default::default()
    };
    let result = find_previous_tag_in(&here(), "v0.2.0", Some(&gc), None).unwrap();
    assert_eq!(
        result,
        Some("v0.1.0".to_string()),
        "smartsemver must skip v0.2.0-beta.3 with current_tag v0.2.0"
    );
}

#[test]
#[serial(cwd, path_env)]
fn test_find_previous_tag_smartsemver_monorepo_prefix() {
    // Monorepo: tags "svc/v0.1.0", "svc/v0.2.0-beta.3", "svc/v0.2.0".
    // With current_tag "svc/v0.2.0" (release), smartsemver must return
    // "svc/v0.1.0", not "svc/v0.2.0-beta.3".
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tagged_commits(dir, &["svc/v0.1.0", "svc/v0.2.0-beta.3", "svc/v0.2.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        tag_sort: Some("smartsemver".to_string()),
        ..Default::default()
    };
    let result =
        find_previous_tag_with_prefix_in(&here(), "svc/v0.2.0", Some(&gc), None, Some("svc/"))
            .unwrap();
    assert_eq!(
        result,
        Some("svc/v0.1.0".to_string()),
        "smartsemver must skip svc/v0.2.0-beta.3 in monorepo mode"
    );
}

#[test]
#[serial(cwd, path_env)]
fn test_find_previous_tag_smartsemver_early_dev_no_panic() {
    // Only tag is the current one; after excluding current_tag, no candidates remain.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_repo_with_tagged_commits(dir, &["v0.0.0"]);

    let _cwd = CwdGuard::new(dir).unwrap();

    let gc = crate::config::GitConfig {
        tag_sort: Some("smartsemver".to_string()),
        ..Default::default()
    };
    let result = find_previous_tag_in(&here(), "v0.0.0", Some(&gc), None).unwrap();
    assert_eq!(result, None);
}

#[test]
#[serial(path_env)]
fn list_remote_tag_names_dedupes_peeled_annotated_entries() {
    use std::process::Command;

    let work = tempfile::tempdir().unwrap();
    init_repo_with_tags(work.path(), &["v1.0.0"]);

    let run = |args: &[&str]| {
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(args)
                    .current_dir(work.path())
                    .env("GIT_AUTHOR_NAME", "test")
                    .env("GIT_AUTHOR_EMAIL", "test@test.com")
                    .env("GIT_COMMITTER_NAME", "test")
                    .env("GIT_COMMITTER_EMAIL", "test@test.com");
                cmd
            },
            "git",
        );
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    // An annotated tag produces BOTH `refs/tags/v1.1.0` and the peeled
    // `refs/tags/v1.1.0^{}` in ls-remote output; each name must come back once.
    run(&["tag", "-a", "v1.1.0", "-m", "release v1.1.0"]);

    let bare = tempfile::tempdir().unwrap();
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.args(["init", "--bare", "-q"]).arg(bare.path());
            cmd
        },
        "git",
    );
    assert!(out.status.success(), "git init --bare failed");
    run(&["remote", "add", "origin", bare.path().to_str().unwrap()]);
    run(&["push", "origin", "v1.0.0", "v1.1.0"]);

    let mut names = list_remote_tag_names_in(work.path(), "origin").unwrap();
    names.sort();
    assert_eq!(names, vec!["v1.0.0".to_string(), "v1.1.0".to_string()]);

    // An unreachable remote propagates the error (callers fall back to local).
    run(&[
        "remote",
        "set-url",
        "origin",
        "/nonexistent/never-a-repo.git",
    ]);
    assert!(list_remote_tag_names_in(work.path(), "origin").is_err());
}

/// Set up an empty repo with a single commit and ephemeral SSH tag-signing
/// configured (no gpg-agent needed). Returns the keydir so the key outlives
/// the repo for the whole test.
fn init_repo_with_ssh_signing(dir: &std::path::Path) -> tempfile::TempDir {
    use std::process::Command;

    let run = |args: &[&str]| {
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(args)
                    .current_dir(dir)
                    .env("GIT_AUTHOR_NAME", "test")
                    .env("GIT_AUTHOR_EMAIL", "test@test.com")
                    .env("GIT_COMMITTER_NAME", "test")
                    .env("GIT_COMMITTER_EMAIL", "test@test.com");
                cmd
            },
            "git",
        );
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run(&["init"]);
    run(&["config", "user.email", "test@test.com"]);
    run(&["config", "user.name", "test"]);
    std::fs::write(dir.join("README"), "init").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "initial"]);

    let keydir = tempfile::tempdir().unwrap();
    let key_path = keydir.path().join("sign_key");
    let keygen = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("ssh-keygen");
            cmd.args(["-t", "ed25519", "-N", "", "-C", "anodizer-test", "-f"])
                .arg(&key_path);
            cmd
        },
        "ssh-keygen",
    );
    assert!(
        keygen.status.success(),
        "ssh-keygen failed: {}",
        String::from_utf8_lossy(&keygen.stderr)
    );
    let pub_path = format!("{}.pub", key_path.display());
    run(&["config", "gpg.format", "ssh"]);
    run(&["config", "user.signingkey", &pub_path]);
    keydir
}

/// A prior run leaves an UNSIGNED tag at HEAD; a re-run with `sign=true`
/// replaces it with a SIGNED tag through the idempotent-reuse branch.
#[test]
#[serial(path_env)]
fn create_tag_local_only_upgrades_unsigned_reuse_to_signed() {
    let tmp = tempfile::tempdir().unwrap();
    let _keydir = init_repo_with_ssh_signing(tmp.path());
    let log = crate::log::StageLogger::new("test", crate::log::Verbosity::Quiet);

    // Seed the exact debris the bug is about: an UNSIGNED annotated tag at HEAD.
    let seeded = create_tag_local_only(tmp.path(), "v1.0.0", "seed", "origin", false, false, &log);
    assert!(seeded.is_ok(), "seeding unsigned tag failed: {seeded:?}");
    assert!(
        !tag_is_signed(tmp.path(), "v1.0.0").unwrap(),
        "precondition: seeded tag must be unsigned"
    );

    // Re-run with sign=true: the reuse branch must delete + re-create signed.
    let re = create_tag_local_only(tmp.path(), "v1.0.0", "seed", "origin", false, true, &log);
    assert!(re.is_ok(), "signed re-run failed: {re:?}");
    assert!(
        tag_is_signed(tmp.path(), "v1.0.0").unwrap(),
        "reuse path must UPGRADE the unsigned tag to a signed one"
    );
}

/// The reuse branch must NOT re-create when the existing tag is ALREADY signed
/// (sign=true): a signed tag at HEAD is reused as-is.
#[test]
#[serial(path_env)]
fn create_tag_local_only_reuses_already_signed_tag() {
    let tmp = tempfile::tempdir().unwrap();
    let _keydir = init_repo_with_ssh_signing(tmp.path());
    let log = crate::log::StageLogger::new("test", crate::log::Verbosity::Quiet);

    let first = create_tag_local_only(tmp.path(), "v1.0.0", "seed", "origin", false, true, &log);
    assert!(first.is_ok(), "first signed create failed: {first:?}");
    assert!(tag_is_signed(tmp.path(), "v1.0.0").unwrap());

    // Re-run over the already-signed tag: idempotent reuse, still signed.
    let again = create_tag_local_only(tmp.path(), "v1.0.0", "seed", "origin", false, true, &log);
    assert!(again.is_ok(), "signed reuse failed: {again:?}");
    assert!(
        tag_is_signed(tmp.path(), "v1.0.0").unwrap(),
        "already-signed tag must remain signed on reuse"
    );
}

// Path-taking (`*_in`) tag mutate/query helpers — driven against throwaway
// git repos (no cwd mutation, so no `#[serial]` needed).

/// Run a git command in `dir`, asserting success.
fn tags_run_git(dir: &std::path::Path, args: &[&str]) {
    use std::process::Command;
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@test.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@test.com");
            cmd
        },
        "git",
    );
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Init a repo in `dir` with one commit on `main`.
fn tags_init_commit_repo(dir: &std::path::Path) {
    tags_run_git(dir, &["init", "-q", "-b", "main"]);
    tags_run_git(dir, &["config", "user.email", "test@test.com"]);
    tags_run_git(dir, &["config", "user.name", "test"]);
    std::fs::write(dir.join("README"), "init").unwrap();
    tags_run_git(dir, &["add", "."]);
    tags_run_git(dir, &["commit", "-q", "-m", "initial"]);
}

/// Add a bare `origin` remote to the repo in `dir`; returns the bare dir
/// (keep it alive for the remote's lifetime).
fn tags_add_bare_origin(dir: &std::path::Path) -> tempfile::TempDir {
    let bare = tempfile::tempdir().unwrap();
    tags_run_git(bare.path(), &["init", "--bare", "-q"]);
    tags_run_git(
        dir,
        &["remote", "add", "origin", bare.path().to_str().unwrap()],
    );
    bare
}

fn tags_quiet_log() -> crate::log::StageLogger {
    crate::log::StageLogger::new("test", crate::log::Verbosity::Quiet)
}

#[test]
fn get_branch_semver_tags_in_excludes_tags_unmerged_into_head() {
    use super::tags::get_branch_semver_tags_in;
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    // v1.0.0 sits on main (merged into HEAD).
    tags_run_git(tmp.path(), &["tag", "v1.0.0"]);
    // v9.9.9 sits on a divergent branch that is NEVER merged into main.
    tags_run_git(tmp.path(), &["checkout", "-q", "-b", "feature"]);
    std::fs::write(tmp.path().join("f"), "x").unwrap();
    tags_run_git(tmp.path(), &["add", "."]);
    tags_run_git(tmp.path(), &["commit", "-q", "-m", "feature"]);
    tags_run_git(tmp.path(), &["tag", "v9.9.9"]);
    tags_run_git(tmp.path(), &["checkout", "-q", "main"]);

    let tags = get_branch_semver_tags_in(tmp.path(), "v", None, None).unwrap();
    // `--merged HEAD` must keep v1.0.0 and drop the unmerged v9.9.9.
    assert_eq!(
        tags,
        vec!["v1.0.0".to_string()],
        "only tags merged into HEAD are returned; v9.9.9 is on an unmerged branch"
    );
}

#[test]
fn create_and_push_tag_in_creates_tag_and_warns_without_origin() {
    use super::tags::create_and_push_tag_in;
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    let log = tags_quiet_log();
    // No origin, non-strict: the tag is created locally and the missing push
    // is a warning (not an error).
    create_and_push_tag_in(
        tmp.path(),
        "origin",
        "v1.0.0",
        "rel",
        false,
        false,
        &log,
        false,
    )
    .expect("tag creation must succeed without an origin in non-strict mode");
    let out = super::git_output_in(tmp.path(), &["tag", "--list"]).unwrap();
    assert!(
        out.lines().any(|l| l == "v1.0.0"),
        "the annotated tag must exist locally; got {out:?}"
    );
}

#[test]
fn create_and_push_tag_in_pushes_to_origin() {
    use super::tags::{create_and_push_tag_in, list_remote_tag_names_in};
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    let _bare = tags_add_bare_origin(tmp.path());
    let log = tags_quiet_log();
    create_and_push_tag_in(
        tmp.path(),
        "origin",
        "v2.0.0",
        "rel",
        false,
        false,
        &log,
        true,
    )
    .expect("push to a present origin must succeed");
    let names = list_remote_tag_names_in(tmp.path(), "origin").unwrap();
    assert!(
        names.contains(&"v2.0.0".to_string()),
        "the tag must reach origin; got {names:?}"
    );
}

#[test]
fn create_and_push_tag_in_strict_bails_without_origin() {
    use super::tags::create_and_push_tag_in;
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    let log = tags_quiet_log();
    let err = create_and_push_tag_in(
        tmp.path(),
        "origin",
        "v3.0.0",
        "rel",
        false,
        false,
        &log,
        true,
    )
    .expect_err("strict mode with no origin must error");
    assert!(
        format!("{err:#}").contains("no 'origin' remote"),
        "strict-mode error must name the missing origin: {err:#}"
    );
}

#[test]
fn delete_local_tag_in_is_idempotent_and_removes_present_tags() {
    use super::tags::delete_local_tag_in;
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    tags_run_git(tmp.path(), &["tag", "v1.0.0"]);
    // Present tag: removed.
    delete_local_tag_in(tmp.path(), "v1.0.0").expect("deleting a present tag succeeds");
    let out = super::git_output_in(tmp.path(), &["tag", "--list"]).unwrap();
    assert!(!out.lines().any(|l| l == "v1.0.0"), "tag must be gone");
    // Missing tag: idempotent success (the `not found` branch).
    delete_local_tag_in(tmp.path(), "v1.0.0").expect("deleting an already-absent tag succeeds");
}

#[test]
fn delete_remote_tag_in_removes_a_present_remote_tag() {
    use super::tags::{delete_remote_tag_in, list_remote_tag_names_in};
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    let _bare = tags_add_bare_origin(tmp.path());
    // Seed a tag on origin, then delete it: the success path returns Ok and the
    // ref is gone from the remote.
    tags_run_git(tmp.path(), &["tag", "v1.0.0"]);
    tags_run_git(tmp.path(), &["push", "-q", "origin", "v1.0.0"]);
    assert!(
        list_remote_tag_names_in(tmp.path(), "origin")
            .unwrap()
            .contains(&"v1.0.0".to_string()),
        "precondition: the tag is on origin"
    );
    delete_remote_tag_in(tmp.path(), "origin", "v1.0.0")
        .expect("deleting a present remote tag succeeds");
    assert!(
        !list_remote_tag_names_in(tmp.path(), "origin")
            .unwrap()
            .contains(&"v1.0.0".to_string()),
        "the tag must be gone from origin after delete"
    );
}

#[test]
fn delete_remote_tag_in_bails_without_origin() {
    use super::tags::delete_remote_tag_in;
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    // No origin at all: the push fails for a reason other than "already absent",
    // so it must bubble up as an error.
    let err = delete_remote_tag_in(tmp.path(), "origin", "v1.0.0")
        .expect_err("a push with no origin remote must error");
    assert!(
        format!("{err:#}").contains("git push origin"),
        "the error must name the failed push: {err:#}"
    );
}

#[test]
fn get_tags_at_sha_in_returns_empty_on_unknown_sha() {
    use super::tags::get_tags_at_sha_in;
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    // A malformed object name makes `git tag --points-at` exit non-zero (a
    // valid-form but non-existent 40-hex sha exits 0 with no output, which would
    // pass through the success path instead); the helper warns and returns an
    // empty list.
    let tags = get_tags_at_sha_in(tmp.path(), "bad!!ref")
        .expect("a malformed revision yields an empty list");
    assert!(
        tags.is_empty(),
        "malformed revision must yield no tags; got {tags:?}"
    );
}

#[test]
fn push_branch_and_tags_atomic_in_dry_run_pushes_nothing() {
    use super::tags::{AtomicPushSpec, push_branch_and_tags_atomic_in};
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    tags_run_git(tmp.path(), &["tag", "v1.0.0"]);
    let _bare = tags_add_bare_origin(tmp.path());
    let log = tags_quiet_log();
    let tags = vec!["v1.0.0".to_string()];

    // Dry-run with a REAL origin present: the tag must NOT reach the remote.
    push_branch_and_tags_atomic_in(
        tmp.path(),
        &AtomicPushSpec {
            remote: "origin",
            branch: Some("main"),
            tags: &tags,
            dry_run: true,
            strict: false,
        },
        &log,
    )
    .expect("dry-run push is a no-op");
    let names = super::tags::list_remote_tag_names_in(tmp.path(), "origin").unwrap();
    assert!(
        names.is_empty(),
        "dry-run must push nothing to origin; got {names:?}"
    );
}

#[test]
fn push_branch_and_tags_atomic_in_lands_branch_and_tags_on_origin() {
    use super::tags::{AtomicPushSpec, list_remote_tag_names_in, push_branch_and_tags_atomic_in};
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    tags_run_git(tmp.path(), &["tag", "v1.0.0"]);
    let bare = tags_add_bare_origin(tmp.path());
    let log = tags_quiet_log();
    let tags = vec!["v1.0.0".to_string()];

    // Real atomic push of branch HEAD + the tag: both refs must reach origin.
    push_branch_and_tags_atomic_in(
        tmp.path(),
        &AtomicPushSpec {
            remote: "origin",
            branch: Some("main"),
            tags: &tags,
            dry_run: false,
            strict: true,
        },
        &log,
    )
    .expect("atomic branch+tag push to a present origin must succeed");

    let names = list_remote_tag_names_in(tmp.path(), "origin").unwrap();
    assert!(
        names.contains(&"v1.0.0".to_string()),
        "the tag must reach origin; got {names:?}"
    );
    // The exact branch ref must exist on the bare remote too (show-ref --verify
    // resolves the full refname, so a differently-named branch would not pass).
    super::git_output_in(bare.path(), &["show-ref", "--verify", "refs/heads/main"])
        .expect("refs/heads/main must exist on origin after the atomic push");
}

#[test]
fn push_branch_and_tags_atomic_in_nothing_to_push_is_noop() {
    use super::tags::{AtomicPushSpec, push_branch_and_tags_atomic_in};
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    let log = tags_quiet_log();
    // No branch and no tags: the "nothing to push" guard returns Ok before any
    // remote check (there is no origin, so reaching the remote check would err
    // under strict — proving the guard short-circuits first).
    push_branch_and_tags_atomic_in(
        tmp.path(),
        &AtomicPushSpec {
            remote: "origin",
            branch: None,
            tags: &[],
            dry_run: false,
            strict: true,
        },
        &log,
    )
    .expect("nothing-to-push short-circuits before the remote check");
}

#[test]
fn push_branch_and_tags_atomic_in_branch_only_empty_tags_pushes_branch() {
    use super::tags::{AtomicPushSpec, push_branch_and_tags_atomic_in};
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    let bare = tags_add_bare_origin(tmp.path());
    let log = tags_quiet_log();
    // branch = Some + empty tags: the tags-empty fork does a plain (non-atomic)
    // branch push. The branch ref must reach origin.
    push_branch_and_tags_atomic_in(
        tmp.path(),
        &AtomicPushSpec {
            remote: "origin",
            branch: Some("main"),
            tags: &[],
            dry_run: false,
            strict: true,
        },
        &log,
    )
    .expect("branch-only push must succeed");
    super::git_output_in(bare.path(), &["show-ref", "--verify", "refs/heads/main"])
        .expect("refs/heads/main must exist on origin after the branch-only push");
}

#[test]
fn push_branch_and_tags_atomic_in_strict_bails_without_remote() {
    use super::tags::{AtomicPushSpec, push_branch_and_tags_atomic_in};
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    let log = tags_quiet_log();
    let tags = vec!["v1.0.0".to_string()];
    tags_run_git(tmp.path(), &["tag", "v1.0.0"]);
    // No origin + strict: the missing-remote guard must error.
    let err = push_branch_and_tags_atomic_in(
        tmp.path(),
        &AtomicPushSpec {
            remote: "origin",
            branch: Some("main"),
            tags: &tags,
            dry_run: false,
            strict: true,
        },
        &log,
    )
    .expect_err("strict push with no remote must error");
    assert!(
        format!("{err:#}").contains("no 'origin' remote"),
        "strict-mode error must name the missing remote: {err:#}"
    );
}

#[test]
fn find_previous_tag_in_returns_none_when_repo_has_no_tags() {
    use super::tags::find_previous_tag_in;
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    // A repo with a commit but zero tags: the empty-tag-list early return yields
    // None (no previous tag to find).
    let prev = find_previous_tag_in(tmp.path(), "v1.0.0", None, None).unwrap();
    assert_eq!(prev, None, "a tagless repo has no previous tag");
}

#[test]
fn get_first_commit_in_returns_the_root_commit() {
    use super::tags::get_first_commit_in;
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    // A second commit so HEAD != root.
    std::fs::write(tmp.path().join("b"), "x").unwrap();
    tags_run_git(tmp.path(), &["add", "."]);
    tags_run_git(tmp.path(), &["commit", "-q", "-m", "second"]);
    let root = get_first_commit_in(tmp.path()).unwrap();
    // The reported root must match `git rev-list --max-parents=0 HEAD`.
    let expected = super::git_output_in(tmp.path(), &["rev-list", "--max-parents=0", "HEAD"])
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .to_string();
    assert_eq!(
        root, expected,
        "must return the repository's root commit sha"
    );
}

#[test]
fn tag_points_at_head_in_true_for_head_tag_false_otherwise() {
    use super::tags::tag_points_at_head_in;
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    tags_run_git(tmp.path(), &["tag", "at-head"]);
    // A tag on an EARLIER commit: advance HEAD past it.
    std::fs::write(tmp.path().join("b"), "x").unwrap();
    tags_run_git(tmp.path(), &["add", "."]);
    tags_run_git(tmp.path(), &["commit", "-q", "-m", "second"]);
    tags_run_git(tmp.path(), &["tag", "at-head-2"]);

    assert!(
        tag_points_at_head_in(tmp.path(), "at-head-2").unwrap(),
        "a tag on HEAD must report true"
    );
    assert!(
        !tag_points_at_head_in(tmp.path(), "at-head").unwrap(),
        "a tag on an earlier commit must report false"
    );
    assert!(
        tag_points_at_head_in(tmp.path(), "no-such-tag").is_err(),
        "a tag that does not resolve is an error"
    );
}

/// The four positions a tag can hold relative to HEAD. They drive opposite
/// decisions in a release gate, so a caller must be able to tell them apart —
/// `Missing` (the version about to be cut) from `AtHead` (a resume of that
/// exact version) from `AncestorOfHead` (a version already released and moved
/// past) from `UnrelatedToHead` (an older or divergent checkout).
#[test]
fn tag_position_in_distinguishes_missing_at_head_ancestor_and_unrelated() {
    use super::tags::{TagPosition, tag_position_in};
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    tags_run_git(tmp.path(), &["tag", "released"]);
    std::fs::write(tmp.path().join("b"), "x").unwrap();
    tags_run_git(tmp.path(), &["add", "."]);
    tags_run_git(tmp.path(), &["commit", "-q", "-m", "second"]);
    tags_run_git(tmp.path(), &["tag", "current"]);

    assert_eq!(
        tag_position_in(tmp.path(), "never-cut").unwrap(),
        TagPosition::Missing
    );
    assert_eq!(
        tag_position_in(tmp.path(), "current").unwrap(),
        TagPosition::AtHead
    );
    assert_eq!(
        tag_position_in(tmp.path(), "released").unwrap(),
        TagPosition::AncestorOfHead
    );

    // Rewind HEAD behind both tags: `current` is now ahead of HEAD, so it is
    // neither at HEAD nor an ancestor of it.
    tags_run_git(tmp.path(), &["reset", "--hard", "-q", "HEAD~1"]);
    assert_eq!(
        tag_position_in(tmp.path(), "current").unwrap(),
        TagPosition::UnrelatedToHead
    );
}

/// Real releases cut ANNOTATED tags, whose ref names a tag OBJECT that
/// points at the commit. The `^{}` deref is what keeps the comparison against `HEAD`
/// honest — without it an annotated tag at HEAD would compare unequal and read
/// as `UnrelatedToHead`, skipping a sweep that must run.
#[test]
fn tag_position_in_derefs_annotated_tags() {
    use super::tags::{TagPosition, tag_position_in};
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    tags_run_git(tmp.path(), &["tag", "-a", "-m", "released", "ann-released"]);
    std::fs::write(tmp.path().join("b"), "x").unwrap();
    tags_run_git(tmp.path(), &["add", "."]);
    tags_run_git(tmp.path(), &["commit", "-q", "-m", "second"]);
    tags_run_git(tmp.path(), &["tag", "-a", "-m", "current", "ann-current"]);

    // The tag ref resolves to a tag object whose id differs from the commit's,
    // which is why the deref is needed.
    let tag_obj =
        anodizer_core::test_helpers::git_test_stdout(tmp.path(), &["rev-parse", "ann-current"]);
    let head = anodizer_core::test_helpers::git_test_stdout(tmp.path(), &["rev-parse", "HEAD"]);
    assert_ne!(
        tag_obj, head,
        "an annotated tag ref must name a tag object, else this fixture proves nothing"
    );

    assert_eq!(
        tag_position_in(tmp.path(), "ann-current").unwrap(),
        TagPosition::AtHead
    );
    assert_eq!(
        tag_position_in(tmp.path(), "ann-released").unwrap(),
        TagPosition::AncestorOfHead
    );
}

/// Monorepo / per-crate configs resolve crate-prefixed tags (`core-v0.3.2`)
/// and slash-prefixed ones (`subproject1/v1.2.3`); both are ordinary ref names
/// to `git rev-parse`, so position resolution must not be special-cased to the
/// bare `vX.Y.Z` family.
#[test]
fn tag_position_in_handles_crate_prefixed_and_slashed_tags() {
    use super::tags::{TagPosition, tag_position_in};
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    tags_run_git(tmp.path(), &["tag", "core-v0.3.2"]);
    tags_run_git(tmp.path(), &["tag", "subproject1/v1.2.3"]);
    std::fs::write(tmp.path().join("b"), "x").unwrap();
    tags_run_git(tmp.path(), &["add", "."]);
    tags_run_git(tmp.path(), &["commit", "-q", "-m", "second"]);
    tags_run_git(tmp.path(), &["tag", "cli-v0.4.0"]);

    assert_eq!(
        tag_position_in(tmp.path(), "cli-v0.4.0").unwrap(),
        TagPosition::AtHead
    );
    assert_eq!(
        tag_position_in(tmp.path(), "core-v0.3.2").unwrap(),
        TagPosition::AncestorOfHead
    );
    assert_eq!(
        tag_position_in(tmp.path(), "subproject1/v1.2.3").unwrap(),
        TagPosition::AncestorOfHead
    );
    assert_eq!(
        tag_position_in(tmp.path(), "core-v9.9.9").unwrap(),
        TagPosition::Missing
    );
}

/// A detached HEAD — how CI checks out a tag — is still a resolvable commit,
/// so every position stays answerable there. The checked-out release tag reads
/// `AtHead` even though no branch points at it.
#[test]
fn tag_position_in_answers_on_a_detached_head() {
    use super::tags::{TagPosition, tag_position_in};
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    tags_run_git(tmp.path(), &["tag", "v0.1.0"]);
    std::fs::write(tmp.path().join("b"), "x").unwrap();
    tags_run_git(tmp.path(), &["add", "."]);
    tags_run_git(tmp.path(), &["commit", "-q", "-m", "second"]);
    tags_run_git(tmp.path(), &["tag", "v0.2.0"]);

    tags_run_git(tmp.path(), &["checkout", "-q", "--detach", "v0.1.0"]);
    assert_eq!(
        anodizer_core::test_helpers::git_test_stdout(
            tmp.path(),
            &["rev-parse", "--abbrev-ref", "HEAD"]
        ),
        "HEAD",
        "fixture must actually be detached"
    );
    assert_eq!(
        tag_position_in(tmp.path(), "v0.1.0").unwrap(),
        TagPosition::AtHead
    );
    assert_eq!(
        tag_position_in(tmp.path(), "v0.2.0").unwrap(),
        TagPosition::UnrelatedToHead
    );
}

/// `git merge-base --is-ancestor` exits 1 for the negative ANSWER and >=2 when
/// it could not answer at all. A tag naming a non-commit object drives the
/// latter, which must be returned as an error and never read as a position.
#[test]
fn tag_position_in_errors_when_the_reachability_query_fails() {
    use super::tags::tag_position_in;
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    // A tag on the TREE object: it resolves (so the deref succeeds) but is not
    // a commit, so the reachability query fails outright instead of answering.
    let tree =
        anodizer_core::test_helpers::git_test_stdout(tmp.path(), &["rev-parse", "HEAD^{tree}"]);
    tags_run_git(tmp.path(), &["tag", "tree-tag", &tree]);

    let err = tag_position_in(tmp.path(), "tree-tag")
        .expect_err("a failed reachability query must not read as a position");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("merge-base --is-ancestor") && msg.contains("not a commit"),
        "the error must carry git's own diagnosis: {msg}"
    );
}

#[test]
fn get_tags_at_head_in_lists_only_head_tags() {
    use super::tags::get_tags_at_head_in;
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    tags_run_git(tmp.path(), &["tag", "old"]);
    std::fs::write(tmp.path().join("b"), "x").unwrap();
    tags_run_git(tmp.path(), &["add", "."]);
    tags_run_git(tmp.path(), &["commit", "-q", "-m", "second"]);
    tags_run_git(tmp.path(), &["tag", "new"]);
    let at_head = get_tags_at_head_in(tmp.path()).unwrap();
    assert_eq!(
        at_head,
        vec!["new".to_string()],
        "only the tag on HEAD is returned"
    );
}

#[test]
fn list_tags_with_prefix_filters_and_sorts_by_reverse_semver() {
    use super::tags::list_tags_with_prefix;
    let tmp = tempfile::tempdir().unwrap();
    tags_init_commit_repo(tmp.path());
    for t in ["v1.0.0", "v1.2.0", "v2.0.0", "other-1"] {
        tags_run_git(tmp.path(), &["tag", t]);
    }
    let tags = list_tags_with_prefix(tmp.path(), "v").unwrap();
    // Only the `v`-prefixed tags, newest semver first; `other-1` excluded.
    assert_eq!(
        tags,
        vec![
            "v2.0.0".to_string(),
            "v1.2.0".to_string(),
            "v1.0.0".to_string()
        ],
    );
}

// tracing capture, shared by the git submodules' inline tests

// column.ui: a listing spawn's stdout stays one record per line

mod column_ui {
    use super::{tags_init_commit_repo, tags_run_git};
    use crate::git::detect_git_info_in;
    use crate::git::tags::{get_all_semver_tags_in, get_tags_at_sha_in, list_tags_with_prefix};

    /// A repository configured to columnize listing output, carrying two tags
    /// on HEAD and a multi-line annotated tag message.
    ///
    /// `column.ui = always` makes git pad `git tag` output into columns even
    /// when stdout is a pipe, which is exactly the user configuration that
    /// collapses a parsed listing onto one line.
    fn columnized_repo() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        tags_init_commit_repo(tmp.path());
        tags_run_git(tmp.path(), &["tag", "v1.0.0-rc1"]);
        tags_run_git(
            tmp.path(),
            &[
                "tag",
                "-a",
                "v1.0.0",
                "-m",
                "first version\n\nbody line one\nbody line two",
            ],
        );
        tags_run_git(tmp.path(), &["config", "column.ui", "always"]);
        tmp
    }

    #[test]
    fn tags_at_a_sha_stay_one_per_line_under_a_columnizing_config() {
        let repo = columnized_repo();
        let tags = get_tags_at_sha_in(repo.path(), "HEAD").unwrap();
        assert_eq!(
            tags,
            vec!["v1.0.0".to_string(), "v1.0.0-rc1".to_string()],
            "two tags on one commit must stay two entries"
        );
    }

    #[test]
    fn the_semver_tag_listing_stays_one_per_line_under_a_columnizing_config() {
        let repo = columnized_repo();
        let tags = get_all_semver_tags_in(repo.path(), "v", None, None).unwrap();
        assert_eq!(
            tags,
            vec!["v1.0.0".to_string(), "v1.0.0-rc1".to_string()],
            "the semver listing must not fold two tags into one padded line"
        );
    }

    #[test]
    fn the_prefixed_tag_listing_stays_one_per_line_under_a_columnizing_config() {
        let repo = columnized_repo();
        let tags = list_tags_with_prefix(repo.path(), "v").unwrap();
        assert_eq!(
            tags,
            vec!["v1.0.0-rc1".to_string(), "v1.0.0".to_string()],
            "the prefix listing must not fold two tags into one padded line"
        );
    }

    #[test]
    fn an_annotated_tag_body_keeps_its_lines_under_a_columnizing_config() {
        let repo = columnized_repo();
        let info = detect_git_info_in(repo.path(), "v1.0.0", false).unwrap();
        assert_eq!(info.tag_subject, "first version");
        assert_eq!(
            info.tag_body, "body line one\nbody line two",
            "a --format listing is columnized too: the body's newlines must survive"
        );
    }

    /// Whether an argv literal in `body` spawns a `git tag` form that LISTS —
    /// the forms whose stdout git will columnize. `git tag -d` and tag
    /// creation print nothing a caller parses, so they are not in the class.
    fn lists_tags(body: &str) -> bool {
        const LISTING: [&str; 7] = [
            "--list",
            "--points-at",
            "-l",
            "--merged",
            "--sort",
            "--format",
            "--contains",
        ];
        body.match_indices("\"tag\"").any(|(at, _)| {
            let window = &body[at..(at + 80).min(body.len())];
            LISTING
                .iter()
                .any(|flag| window.contains(&format!("\"{flag}")))
        })
    }

    /// Every `git tag` listing spawn passes `-c column.ui=never`, itself or
    /// through a wrapper that does.
    ///
    /// Every spawn is built by `git_command`, which passes the flag; this
    /// test reads every production body and also fails a listing spawn that names neither the helper nor the
    /// flag, so a user's `column.ui = always` cannot reach a parsed tag name.
    #[test]
    fn every_git_tag_listing_spawn_pins_column_ui() {
        const WRAPPERS: [&str; 4] = [
            "git_command(",
            "git_command_in(",
            "git_output_in(",
            "collect_semver_tags_in(",
        ];
        let mut checked = 0usize;
        let mut offenders = Vec::new();
        for source in crate::test_helpers::test_sources::production_corpus() {
            for body in &source.bodies {
                if !lists_tags(body) {
                    continue;
                }
                checked += 1;
                let passes_flag = body.contains("COLUMN_UI_NEVER")
                    || body.contains("column.ui=never")
                    || WRAPPERS.iter().any(|w| body.contains(w));
                if !passes_flag {
                    let name = body.lines().next().unwrap_or_default().trim().to_string();
                    offenders.push(format!("{}: {name}", source.path.display()));
                }
            }
        }
        assert!(
            checked >= 6,
            "the git tag listing population shrank to {checked}; a rename likely \
             hid a listing from the scan"
        );
        assert!(
            offenders.is_empty(),
            "these `git tag` listing spawns do not pass column.ui=never:\n{}",
            offenders.join("\n")
        );
    }

    /// The wrappers the scan above accepts pass the flag themselves, so a site
    /// that routes through one of them gets it.
    #[test]
    fn the_shared_git_wrapper_pins_column_ui() {
        let wrapper = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/git/mod.rs"),
        )
        .expect("read git/mod.rs");
        let bodies = crate::test_helpers::test_sources::function_bodies(&wrapper);
        let body_of = |name: &str| {
            bodies
                .iter()
                .find(|b| b.contains(&format!("fn {name}(")))
                .unwrap_or_else(|| panic!("{name} body"))
                .clone()
        };
        assert!(
            body_of("git_command").contains("COLUMN_UI_NEVER"),
            "git_command holds column.ui=never for every caller that routes through it"
        );
        assert!(
            body_of("git_command_in").contains("git_command()"),
            "git_command_in must build on git_command"
        );
        assert!(
            body_of("git_output_in").contains("git_capture_in("),
            "git_output_in must build on git_capture_in"
        );
        assert!(
            body_of("git_capture_in").contains("git_capture_limited("),
            "git_capture_in must build on git_capture_limited"
        );
        assert!(
            body_of("git_capture_limited").contains("git_command_in("),
            "git_capture_limited must build on git_command_in"
        );
    }
}

// git_command: the one constructor of a git spawn

mod git_command_one_home {
    use crate::git::{git_command, git_command_in};
    use std::ffi::OsStr;

    /// The helpers' own definitions, the one place `Command::new("git")`
    /// may stand.
    const HOME: &str = "core/src/git/mod.rs";

    fn env_of(cmd: &std::process::Command, key: &str) -> Option<String> {
        cmd.get_envs()
            .find(|(k, _)| *k == OsStr::new(key))
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned())
    }

    /// The constructor carries every setting the rule names, ahead of any
    /// argument a caller adds.
    #[test]
    fn git_command_sets_every_invariant() {
        let mut cmd = git_command();
        cmd.arg("status");
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(
            args,
            ["-c", "column.ui=never", "-c", "color.ui=never", "status"]
                .map(OsStr::new)
                .to_vec()
        );
        assert_eq!(cmd.get_program(), OsStr::new("git"));
        assert_eq!(env_of(&cmd, "GIT_TERMINAL_PROMPT").as_deref(), Some("0"));
        assert_eq!(env_of(&cmd, "LC_ALL").as_deref(), Some("C"));
        assert_eq!(cmd.get_current_dir(), None);

        let dir = std::path::Path::new("some/repo");
        let cmd = git_command_in(dir);
        assert_eq!(cmd.get_current_dir(), Some(dir));
        assert_eq!(env_of(&cmd, "LC_ALL").as_deref(), Some("C"));
    }

    /// A caller's own env sits on top of the constructor's, and a value it
    /// sets for one of the constructor's variables replaces it.
    #[test]
    fn a_caller_env_overrides_the_constructor_env() {
        let mut cmd = git_command();
        cmd.env("GIT_SSH_COMMAND", "ssh -i key")
            .env("GIT_TERMINAL_PROMPT", "1");
        assert_eq!(
            env_of(&cmd, "GIT_SSH_COMMAND").as_deref(),
            Some("ssh -i key")
        );
        assert_eq!(env_of(&cmd, "GIT_TERMINAL_PROMPT").as_deref(), Some("1"));
        assert_eq!(env_of(&cmd, "LC_ALL").as_deref(), Some("C"));
    }

    /// The two spellings of the git program a spawn can name.
    const GIT_PROGRAMS: [&str; 2] = ["git", "git.exe"];

    /// One string literal of a source text: its byte range, quotes
    /// included, and its contents.
    struct Literal {
        start: usize,
        end: usize,
        text: String,
    }

    /// A source text read once: which bytes are code (outside a string, a
    /// character literal and a comment), and every string literal in it.
    struct Lexed {
        code: Vec<bool>,
        literals: Vec<Literal>,
    }

    fn lex(src: &str) -> Lexed {
        let b = src.as_bytes();
        let mut code = vec![true; b.len()];
        let mut literals = Vec::new();
        let mut i = 0;
        while i < b.len() {
            let rest = &src[i..];
            if rest.starts_with("//") {
                let end = rest.find('\n').map_or(b.len(), |n| i + n);
                code[i..end].iter_mut().for_each(|c| *c = false);
                i = end;
            } else if let Some(inner) = rest.strip_prefix("/*") {
                let end = inner.find("*/").map_or(b.len(), |n| i + n + 4);
                code[i..end].iter_mut().for_each(|c| *c = false);
                i = end;
            } else if b[i] == b'r'
                && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'))
                && rest[1..].trim_start_matches('#').starts_with('"')
            {
                let hashes = rest[1..].len() - rest[1..].trim_start_matches('#').len();
                let close = format!("\"{}", "#".repeat(hashes));
                let open = i + 2 + hashes;
                let end = src[open..]
                    .find(&close)
                    .map_or(b.len(), |n| open + n + close.len());
                literals.push(Literal {
                    start: i,
                    end,
                    text: src[open..end.saturating_sub(close.len()).max(open)].to_string(),
                });
                code[i..end].iter_mut().for_each(|c| *c = false);
                i = end;
            } else if b[i] == b'"' {
                let mut j = i + 1;
                while j < b.len() && b[j] != b'"' {
                    j += if b[j] == b'\\' { 2 } else { 1 };
                }
                let end = (j + 1).min(b.len());
                literals.push(Literal {
                    start: i,
                    end,
                    text: src[i + 1..j.min(b.len())].to_string(),
                });
                code[i..end].iter_mut().for_each(|c| *c = false);
                i = end;
            } else if b[i] == b'\'' {
                // A character literal is `'x'` or an escape up to its closing
                // quote; anything else after a `'` is a lifetime.
                let end = if rest[1..].starts_with('\\') {
                    rest[2..].find('\'').map(|n| i + n + 3)
                } else {
                    let mut chars = rest[1..].char_indices();
                    match (chars.next(), chars.next()) {
                        (Some(_), Some((at, '\''))) => Some(i + 1 + at + 1),
                        _ => None,
                    }
                };
                match end {
                    Some(end) => {
                        code[i..end].iter_mut().for_each(|c| *c = false);
                        i = end;
                    }
                    None => i += 1,
                }
            } else {
                i += 1;
            }
        }
        Lexed { code, literals }
    }

    fn is_ident(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_'
    }

    /// The path written immediately before the `(` at `open`
    /// (`std::process::Command::new`, `run_git_in`, `matches!`), empty when
    /// the parenthesis opens no call.
    fn callee_before(src: &str, open: usize) -> &str {
        let b = src.as_bytes();
        let mut start = open;
        while start > 0 && (is_ident(b[start - 1]) || b[start - 1] == b':' || b[start - 1] == b'!')
        {
            start -= 1;
        }
        src[start..open].trim_start_matches(':')
    }

    /// The top-level arguments of the call whose `(` is at `open`, as byte
    /// ranges into `src`.
    fn call_args(src: &str, lexed: &Lexed, open: usize) -> Vec<(usize, usize)> {
        let b = src.as_bytes();
        let mut depth = 0usize;
        let mut args = Vec::new();
        let mut start = open + 1;
        for i in open..b.len() {
            if !lexed.code[i] {
                continue;
            }
            match b[i] {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        if !src[start..i].trim().is_empty() {
                            args.push((start, i));
                        }
                        break;
                    }
                }
                b',' if depth == 1 => {
                    args.push((start, i));
                    start = i + 1;
                }
                _ => {}
            }
        }
        args
    }

    fn is_git_literal(text: &str) -> bool {
        GIT_PROGRAMS.contains(&text)
    }

    /// The identifiers a source binds to an expression holding a git
    /// literal: `const`, `static` and `let` items, with any visibility.
    fn names_bound_to_git(src: &str) -> Vec<String> {
        src.lines()
            .filter_map(|line| {
                let mut rest = line.trim();
                if let Some(after) = rest.strip_prefix("pub") {
                    rest = after.trim_start();
                    if rest.starts_with('(') {
                        rest = rest[rest.find(')')? + 1..].trim_start();
                    }
                }
                let rest = ["const ", "static ", "let "]
                    .iter()
                    .find_map(|kw| rest.strip_prefix(kw))?;
                let rest = rest.trim_start().trim_start_matches("mut ").trim_start();
                let (lhs, rhs) = rest.split_once('=')?;
                let name: String = lhs
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                let holds_git = lex(rhs).literals.iter().any(|l| is_git_literal(&l.text));
                (!name.is_empty() && holds_git).then_some(name)
            })
            .collect()
    }

    /// The local names `use … as` binds to a `Command` type in `src`.
    fn command_aliases(src: &str) -> Vec<String> {
        let mut names = vec!["Command".to_string()];
        for (at, _) in src.match_indices("Command as ") {
            let name: String = src[at + "Command as ".len()..]
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                names.push(name);
            }
        }
        names
    }

    /// Every git spawn in `files` (path, production text) built outside
    /// `git_command`, as `path: fn head: shape`.
    ///
    /// Two shapes are found in every function body:
    ///
    /// - `<Command>::new(arg)`, where `<Command>` is a path ending in
    ///   `Command` or a `use … as` alias of it, and `arg` holds a `"git"` /
    ///   `"git.exe"` literal in any wrapping, or a name some file binds to
    ///   one (a `const` / `static` anywhere, a `let` in the same body);
    /// - any call handed `"git"` / `"git.exe"` as a whole top-level argument.
    fn git_spawn_findings(files: &[(String, String)]) -> Vec<String> {
        let shared: Vec<String> = files
            .iter()
            .flat_map(|(_, text)| {
                text.lines()
                    .filter(|l| !l.trim_start().starts_with("let "))
                    .flat_map(names_bound_to_git)
                    .collect::<Vec<_>>()
            })
            .collect();
        let mut findings = Vec::new();
        for (path, text) in files {
            let aliases = command_aliases(text);
            for body in crate::test_helpers::test_sources::function_bodies(text) {
                let head = body.lines().next().unwrap_or_default().trim().to_string();
                let lexed = lex(&body);
                let mut bound = shared.clone();
                bound.extend(
                    body.lines()
                        .filter(|l| l.trim_start().starts_with("let "))
                        .flat_map(names_bound_to_git),
                );
                let names_git =
                    |range: (usize, usize)| {
                        lexed.literals.iter().any(|l| {
                            l.start >= range.0 && l.end <= range.1 && is_git_literal(&l.text)
                        }) || body[range.0..range.1]
                            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                            .any(|word| bound.iter().any(|n| n == word))
                    };
                for (open, _) in body.match_indices('(') {
                    if !lexed.code[open] {
                        continue;
                    }
                    let callee = callee_before(&body, open);
                    if callee.is_empty() {
                        continue;
                    }
                    let args = call_args(&body, &lexed, open);
                    let segments: Vec<&str> = callee.split("::").collect();
                    let is_command_new = segments.len() >= 2
                        && segments[segments.len() - 1] == "new"
                        && aliases.iter().any(|a| a == segments[segments.len() - 2]);
                    if is_command_new && args.iter().any(|r| names_git(*r)) {
                        findings.push(format!("{path}: {head}: `{callee}(…)` spawns git"));
                        continue;
                    }
                    let last = segments.last().copied().unwrap_or_default();
                    if last == "git_command" || last == "git_command_in" {
                        continue;
                    }
                    if args.iter().any(|(s, e)| {
                        let arg = body[*s..*e].trim();
                        lexed
                            .literals
                            .iter()
                            .any(|l| &body[l.start..l.end] == arg && is_git_literal(&l.text))
                    }) {
                        findings.push(format!(
                            "{path}: {head}: `{callee}(…)` handed the git program"
                        ));
                    }
                }
            }
        }
        findings
    }

    /// Each shape a raw git spawn can take is found; the spellings that are
    /// not a git spawn are not.
    #[test]
    fn every_shape_of_a_raw_git_spawn_is_found() {
        let shapes: [(&str, &str, &str); 11] = [
            (
                "an alias of Command",
                "`C::new(…)` spawns git",
                "use std::process::Command as C;\nfn f() {\n    C::new(\"git\").output();\n}\n",
            ),
            (
                "a grouped alias",
                "`Cmd::new(…)` spawns git",
                "use std::process::{Command as Cmd, Output};\nfn f() {\n    Cmd::new(\"git\");\n}\n",
            ),
            (
                "a fully qualified Command",
                "`std::process::Command::new(…)` spawns git",
                "fn f() {\n    std::process::Command::new(\"git\");\n}\n",
            ),
            (
                "a String program",
                "`Command::new(…)` spawns git",
                "fn f() {\n    Command::new(\"git\".to_string());\n}\n",
            ),
            (
                "an OsStr program",
                "`Command::new(…)` spawns git",
                "fn f() {\n    Command::new(OsStr::new(\"git\"));\n}\n",
            ),
            (
                "the Windows file name",
                "`tokio::process::Command::new(…)` spawns git",
                "fn f() {\n    tokio::process::Command::new(\"git.exe\");\n}\n",
            ),
            (
                "a static",
                "`Command::new(…)` spawns git",
                "static GIT: &str = \"git\";\nfn f() {\n    Command::new(GIT);\n}\n",
            ),
            (
                "a pub(super) const",
                "`Command::new(…)` spawns git",
                "pub(super) const GIT_BIN: &str = \"git\";\nfn f() {\n    Command::new(GIT_BIN);\n}\n",
            ),
            (
                "a let binding",
                "`Command::new(…)` spawns git",
                "fn f() {\n    let program = String::from(\"git\");\n    Command::new(&program);\n}\n",
            ),
            (
                "a generic runner",
                "`run_tool(…)` handed the git program",
                "fn f() {\n    run_tool(\n        dir,\n        \"git\",\n        &[\"push\"],\n    )?;\n}\n",
            ),
            (
                "a runner handed git.exe",
                "`spawn_in(…)` handed the git program",
                "fn f() {\n    spawn_in(dir, \"git.exe\");\n}\n",
            ),
        ];
        for (shape, expected, text) in shapes {
            let found = git_spawn_findings(&[("fixture.rs".to_string(), text.to_string())]);
            assert!(
                found.iter().any(|f| f.ends_with(expected)),
                "{shape} must be found as {expected}, got {found:?}"
            );
        }

        // A const bound in one file and named by path in another.
        let found = git_spawn_findings(&[
            (
                "a.rs".to_string(),
                "pub const GIT: &str = \"git\";\n".to_string(),
            ),
            (
                "b.rs".to_string(),
                "fn f() {\n    Command::new(crate::a::GIT);\n}\n".to_string(),
            ),
        ]);
        assert_eq!(found, ["b.rs: fn f() {: `Command::new(…)` spawns git"]);

        let clean = "fn f() {\n    Command::new(\"gitx\");\n    Command::new(\"cargo\").arg(\"x\");\n    \
                     let s = \"run \\\"git\\\" now\";\n    // Command::new(\"git\")\n    \
                     git_command_in(dir).args([\"status\"]);\n    run_git_in(dir, &[\"add\"], \"git\x20add\");\n    \
                     let c = '\"';\n    Command::new(program);\n}\n";
        let found = git_spawn_findings(&[("clean.rs".to_string(), clean.to_string())]);
        assert!(
            found.is_empty(),
            "nothing in the clean fixture is a raw git spawn: {found:?}"
        );
    }

    /// No production code spawns `git` except through `git_command`.
    ///
    /// The settings every git spawn needs (`GIT_TERMINAL_PROMPT=0`,
    /// `LC_ALL=C`, `column.ui=never`, `color.ui=never`) live in one
    /// constructor; a git spawn built anywhere else, in any of the shapes
    /// `git_spawn_findings` reads, would run without them. Both call-site
    /// counts are held exactly, so a rename that empties the scan, or a new
    /// site, fails until the counts and
    /// `.claude/rules/git-command-one-home.md` are updated.
    #[test]
    fn every_production_git_spawn_is_built_by_git_command() {
        use crate::test_helpers::test_sources::production_corpus;
        const CALL_SITES: usize = 42;
        const RUNNER_CALL_SITES: usize = 17;
        const RUNNERS: [&str; 4] = [
            "run_git_in(",
            "run_git_in_envs(",
            "run_git_in_timeout(",
            "run_git_in_redacted(",
        ];
        // Calls handed the literal `"git"` that spawn nothing, each with the
        // reason; every entry must still match a finding.
        const NOT_A_SPAWN: [(&str, &str, &str); 4] = [
            (
                "core/src/test_helpers/spawn.rs",
                "`eq_ignore_ascii_case(…)`",
                "compares a program name against git to decide whether to isolate its config",
            ),
            (
                "core/src/test_helpers/spawn.rs",
                "`output_with_spawn_retry(…)`",
                "the label of the retried spawn; the command itself comes from git_command",
            ),
            (
                "stage-nfpm/src/filename.rs",
                "`starts_with(…)`",
                "reads a version's metadata for a VCS marker",
            ),
            (
                "stage-publish/src/cargo/already_published.rs",
                "`get_mut(…)`",
                "reads the `git` key of a crate's `.cargo_vcs_info.json`",
            ),
        ];
        // The one finding allowed: the constructor's own spawn.
        const CONSTRUCTOR: &str = "pub fn git_command() -> Command {: `Command::new(…)` spawns git";

        let files: Vec<(String, String)> = production_corpus()
            .iter()
            .map(|source| {
                let path = source.path.to_string_lossy().replace('\\', "/");
                (path, source.text.clone())
            })
            .collect();

        let mut constructor_spawns = 0usize;
        let mut offenders = Vec::new();
        let mut allowed_seen = vec![false; NOT_A_SPAWN.len()];
        for finding in git_spawn_findings(&files) {
            if finding.contains(&format!("{HOME}: {CONSTRUCTOR}")) {
                constructor_spawns += 1;
                continue;
            }
            let path = finding.split(": ").next().unwrap_or_default();
            if let Some(at) = NOT_A_SPAWN.iter().position(|(suffix, call, _)| {
                path.ends_with(suffix)
                    && finding.ends_with(&format!("{call} handed the git program"))
            }) {
                allowed_seen[at] = true;
                continue;
            }
            offenders.push(finding);
        }
        let stale: Vec<&str> = NOT_A_SPAWN
            .iter()
            .zip(&allowed_seen)
            .filter(|(_, seen)| !**seen)
            .map(|((suffix, _, _), _)| *suffix)
            .collect();
        assert!(
            stale.is_empty(),
            "NOT_A_SPAWN entries match no call: {stale:?}"
        );

        let mut call_sites = 0usize;
        let mut runner_call_sites = 0usize;
        for (source, (path, _)) in production_corpus().iter().zip(&files) {
            for body in &source.bodies {
                let head = body.lines().next().unwrap_or_default();
                if !RUNNERS.iter().any(|r| head.contains(&format!("fn {r}"))) {
                    runner_call_sites += RUNNERS
                        .iter()
                        .map(|r| body.matches(r).count())
                        .sum::<usize>();
                }
                if path.ends_with(HOME)
                    && (head.contains("fn git_command(") || head.contains("fn git_command_in("))
                {
                    continue;
                }
                call_sites += body.matches("git_command()").count();
                call_sites += body.matches("git_command_in(").count();
            }
        }
        assert!(
            offenders.is_empty(),
            "these spawn git without `anodizer_core::git::git_command`:\n{}",
            offenders.join("\n")
        );
        assert_eq!(
            constructor_spawns, 1,
            "`{HOME}` holds the one git spawn, inside `git_command`"
        );
        assert_eq!(
            call_sites, CALL_SITES,
            "the number of production call sites of git_command / git_command_in \
             changed; update CALL_SITES and the population table in \
             .claude/rules/git-command-one-home.md"
        );
        assert_eq!(
            runner_call_sites, RUNNER_CALL_SITES,
            "the number of production calls of the run_git_in runners changed; \
             update RUNNER_CALL_SITES and the population table in \
             .claude/rules/git-command-one-home.md"
        );
    }
}

mod secret_renders {
    use crate::test_helpers::test_sources::{
        cached_regex, production_corpus, workspace_crate_dirs,
    };
    use std::borrow::Cow;
    use std::collections::{BTreeMap, BTreeSet};

    /// The render calls a secret field could be handed to. `render_secret`
    /// renders through a closure that receives the template as a plain
    /// parameter, so a call inside it names no secret field.
    const RENDER_CALLS: &[&str] = &[
        "render_or_warn(",
        "render_or_warn_with_vars(",
        "render_template(",
        "render_template_opt(",
        "render_template_strict(",
        "render_template_with_env(",
        "render_template_for_version(",
        "render_with_env(",
        "render_strict(",
        "render_in_place(",
        "render_opt_in_place(",
        "template::render(",
        ".render(",
    ];

    /// The calls that render a credential: `render_secret` itself and the
    /// helpers that hand their field label on to it. The first string literal
    /// in a call's arguments is the label of the field it renders.
    const SECRET_RENDERERS: &[&str] = &[
        "render_secret(",
        "render_secret_opt(",
        "resolve_secret_name(",
        "config_or_env_secret(",
        "config_or_env_secret_from(",
        "resolve_token_with_ladder(",
    ];

    /// Functions whose returned literals are field labels another function
    /// hands to `render_secret` by variable: `first_configured` renders the
    /// `pull_request.token` / `repository.token` link that `config_field`
    /// names.
    const LABEL_FUNCTIONS: &[(&str, &str)] =
        &[("stage-publish/src/util/pr_token.rs", "fn config_field(")];

    /// A config field name that can hold a credential or a value carrying
    /// one. Every config struct field with such a name is either a
    /// credential below or listed in [`NOT_A_CREDENTIAL`] with its reason.
    const CREDENTIAL_NAME: &str = r"^(token|[a-z_]+_token|api_key|password|password_env|[a-z_]*passphrase|private_key|key|key_file|certificate|issuer_id|[a-z_]*secret[a-z_]*|stdin|[a-z_]*headers|webhook_url|endpoint_url|git_url|url)$";

    /// Every credential field of the config, as `Struct.field`, with the
    /// label (placeholders written `*`) each of its renders passes to
    /// `render_secret`.
    const CREDENTIAL_FIELDS: &[(&str, &[&str])] = &[
        ("ArtifactoryConfig.custom_headers", &["custom_headers[*]"]),
        ("ArtifactoryConfig.password", &["*.password"]),
        (
            "AurConfig.private_key",
            &["aur.private_key", "*.private_key"],
        ),
        ("AurSourceConfig.private_key", &["aur_source.private_key"]),
        ("ChocolateyConfig.api_key", &["chocolatey.api_key"]),
        ("CloudSmithConfig.secret_name", &["cloudsmith.secret_name"]),
        ("CommitSigningConfig.key", &["commit_author.signing.key"]),
        ("ContentFromUrl.headers", &["*.from_url.headers[*]"]),
        (
            "DiscordAnnounce.webhook_url",
            &["announce.discord.webhook_url"],
        ),
        ("DockerHubConfig.secret_name", &["dockerhub.secret_name"]),
        (
            "DockerHubFromUrl.headers",
            &["dockerhub.full_description.from_url.headers[*]"],
        ),
        ("DockerSignConfig.stdin", &["docker_signs[*].stdin"]),
        (
            "GemFuryConfig.api_secret_name",
            &["gemfury.api_secret_name"],
        ),
        ("GemFuryConfig.api_token", &["gemfury.api_token"]),
        ("GemFuryConfig.secret_name", &["gemfury.secret_name"]),
        ("GemFuryConfig.token", &["gemfury.token"]),
        ("GitRepoConfig.private_key", &["repository.git.private_key"]),
        ("GitRepoConfig.url", &["repository.git.url"]),
        ("IruConfig.api_token", &["iru.api_token"]),
        (
            "MacOSNotarizeApiConfig.issuer_id",
            &["notarize.macos[*].notarize.issuer_id"],
        ),
        (
            "MacOSNotarizeApiConfig.key",
            &["notarize.macos[*].notarize.key"],
        ),
        (
            "MacOSSignConfig.certificate",
            &["notarize.macos[*].sign.certificate"],
        ),
        (
            "MacOSSignConfig.password",
            &["notarize.macos[*].sign.password"],
        ),
        (
            "MattermostAnnounce.webhook_url",
            &["announce.mattermost.webhook_url"],
        ),
        ("McpAuth.token", &["mcp.auth.token"]),
        (
            "McpTransport.headers",
            &["mcp.packages[*].transport.headers[*]"],
        ),
        ("NfpmSignatureConfig.key_file", &["*.key_file"]),
        ("NfpmSignatureConfig.key_passphrase", &["*.key_passphrase"]),
        ("NpmConfig.token", &["npm.token"]),
        ("PullRequestConfig.token", &["pull_request.token"]),
        ("PypiConfig.token", &["pypi.token"]),
        ("RepositoryConfig.token", &["repository.token"]),
        ("ScmRepoConfig.token", &["release.*.token"]),
        ("SignConfig.stdin", &["*[*].stdin"]),
        ("SlackAnnounce.webhook_url", &["announce.slack.webhook_url"]),
        ("TeamsAnnounce.webhook_url", &["announce.teams.webhook_url"]),
        (
            "TelegramAnnounce.bot_token",
            &["announce.telegram.bot_token"],
        ),
        ("UploadConfig.custom_headers", &["custom_headers[*]"]),
        ("UploadConfig.password", &["*.password"]),
        (
            "WebhookConfig.endpoint_url",
            &["announce.webhook.endpoint_url"],
        ),
        ("WebhookConfig.headers", &["announce.webhook.headers[*]"]),
    ];

    /// The config fields whose name matches [`CREDENTIAL_NAME`] that hold no
    /// credential, with the reason.
    const NOT_A_CREDENTIAL: &[(&str, &str)] = &[
        (
            "AurConfig.git_url",
            "the AUR ssh remote; `private_key` authenticates",
        ),
        (
            "AurSourceConfig.git_url",
            "the AUR ssh remote; `private_key` authenticates",
        ),
        (
            "AuthenticodeConfig.password_env",
            "the name of the variable holding the password",
        ),
        (
            "AuthenticodeConfig.url",
            "the program URL written into the signature",
        ),
        ("CommitAuthorConfig.use_github_app_token", "a bool"),
        ("Config.force_token", "the forge whose token is used"),
        (
            "ContentFromUrl.url",
            "the address fetched; a credential goes in `headers`",
        ),
        (
            "DockerHubFromUrl.url",
            "the address fetched; a credential goes in `headers`",
        ),
        (
            "DockerSignConfig.certificate",
            "the path of a public certificate file",
        ),
        (
            "EnvFilesTokenConfig.gitea_token",
            "the path of the file holding the token",
        ),
        (
            "EnvFilesTokenConfig.github_token",
            "the path of the file holding the token",
        ),
        (
            "EnvFilesTokenConfig.gitlab_token",
            "the path of the file holding the token",
        ),
        ("GitLabUrlsConfig.use_job_token", "a bool"),
        ("HomebrewCaskConfig.url", "written into the published cask"),
        ("HomebrewCaskURL.headers", "written into the published cask"),
        (
            "HomebrewConfig.url_headers",
            "written into the published formula",
        ),
        (
            "HomebrewLivecheck.url",
            "written into the published formula or cask",
        ),
        (
            "IncludeUrlConfig.headers",
            "expanded from `${VAR}` when the config loads; the run does not render it",
        ),
        (
            "IncludeUrlConfig.url",
            "the address fetched; a credential goes in `headers`",
        ),
        (
            "IruConfig.url",
            "the Iru API base address; api_token authenticates",
        ),
        (
            "McpRepository.url",
            "the public repository URL in the server manifest",
        ),
        (
            "McpTransport.url",
            "the public server URL in the server manifest",
        ),
        ("SchemaEntry.url", "the public schema URL in the catalog"),
        (
            "SignConfig.certificate",
            "the path of a public certificate file",
        ),
        (
            "TagConfig.major_string_token",
            "a commit-message marker that picks the bump",
        ),
        (
            "TagConfig.minor_string_token",
            "a commit-message marker that picks the bump",
        ),
        (
            "TagConfig.none_string_token",
            "a commit-message marker that picks the bump",
        ),
        (
            "TagConfig.patch_string_token",
            "a commit-message marker that picks the bump",
        ),
        (
            "WingetDocumentation.url",
            "a public documentation link in the manifest",
        ),
    ];

    /// The text between the `(` that `rest` follows and its matching `)`,
    /// with string literals read whole so a parenthesis inside one is text.
    pub(super) fn call_arguments(rest: &str) -> &str {
        let mut depth = 1usize;
        let mut in_str = false;
        let mut prev = '\0';
        for (i, c) in rest.char_indices() {
            match c {
                '"' if prev != '\\' => in_str = !in_str,
                '(' if !in_str => depth += 1,
                ')' if !in_str => {
                    depth -= 1;
                    if depth == 0 {
                        return &rest[..i];
                    }
                }
                _ => {}
            }
            prev = c;
        }
        rest
    }

    /// Whether the call found at `idx` of `body` is a call of `call` itself
    /// and not of a longer name ending in it (`render_template(` inside
    /// `my_render_template(`).
    fn is_whole_call(body: &str, idx: usize, call: &str) -> bool {
        call.starts_with('.')
            || call.contains("::")
            || !body[..idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    }

    /// `label` with every `{…}` placeholder written `*`.
    fn normalized(label: &str) -> String {
        cached_regex(r"\{[^}]*\}")
            .replace_all(label, "*")
            .into_owned()
    }

    /// The `&str` constants among a source's items, by name.
    fn string_consts(items: &[String]) -> BTreeMap<String, String> {
        let constant =
            cached_regex(r#"const\s+([A-Z][A-Z0-9_]*)\s*:\s*&(?:'static\s+)?str\s*=\s*"([^"]+)""#);
        items
            .iter()
            .filter_map(|item| constant.captures(item))
            .map(|cap| (cap[1].to_string(), cap[2].to_string()))
            .collect()
    }

    /// The labels a body hands to the secret renderers: a string literal in
    /// the call, or the value of a `&str` constant of `consts` passed as the
    /// first argument.
    fn secret_labels(body: &str, consts: &BTreeMap<String, String>) -> Vec<String> {
        let literal = cached_regex(r#""([^"]+)""#);
        let mut out = Vec::new();
        for call in SECRET_RENDERERS {
            for (idx, _) in body.match_indices(call) {
                if !is_whole_call(body, idx, call) || body[..idx].ends_with("fn ") {
                    continue;
                }
                let args = call_arguments(&body[idx + call.len()..]);
                if let Some(cap) = literal.captures(args) {
                    out.push(normalized(&cap[1]));
                } else if let Some(value) = args
                    .split(',')
                    .next()
                    .and_then(|first| consts.get(first.trim()))
                {
                    out.push(normalized(value));
                }
            }
        }
        out
    }

    /// The render calls in `body` handed a credential field: one named in
    /// `names`, read as a field or named in a field label, either in the
    /// call's arguments or in the expression an argument variable is bound
    /// to, followed through a chain of bindings ([`reaches_credential`]),
    /// or a parameter in `params`, which a caller hands a credential
    /// ([`credential_parameters`]). So `Some(raw) => ctx.render_template(raw)`
    /// under `match cfg.webhook_url.as_deref()` is reported.
    fn secret_render_calls(
        body: &str,
        names: &BTreeSet<&str>,
        params: &BTreeSet<String>,
    ) -> Vec<String> {
        let mut out = Vec::new();
        if !RENDER_CALLS.iter().any(|call| body.contains(call)) {
            return out;
        }
        let carries_secret = secret_matcher(names);
        let bindings = Bindings::new(body);
        for call in RENDER_CALLS {
            for (idx, _) in body.match_indices(call) {
                if !is_whole_call(body, idx, call) || body[..idx].ends_with("fn ") {
                    continue;
                }
                let args = call_arguments(&body[idx + call.len()..]);
                let via_binding = argument_variables(args)
                    .into_iter()
                    .any(|(ident, projected)| {
                        reaches_credential(
                            &bindings,
                            idx,
                            &ident,
                            projected,
                            params,
                            &carries_secret,
                            MAX_HOPS,
                        )
                    });
                if carries_secret(args) || via_binding {
                    out.push(format!(
                        "{call}{})",
                        args.split_whitespace().collect::<Vec<_>>().join(" ")
                    ));
                }
            }
        }
        out
    }

    /// The most bindings [`reaches_credential`] follows from a render
    /// argument back to the field it was read from.
    const MAX_HOPS: usize = 8;

    /// A test of whether a piece of source reads a field named in `names`,
    /// with its `//` comment lines left out.
    fn secret_matcher(names: &BTreeSet<&str>) -> impl Fn(&str) -> bool {
        let alternatives = names.iter().copied().collect::<Vec<_>>().join("|");
        let secret = cached_regex(format!(r"\b({alternatives})\b(?:[^(]|$)"));
        move |text: &str| matches_outside_comments(secret, text)
    }

    /// A test of whether a piece of source reads a field named in `names`
    /// as a field (`cfg.token`, `entry.webhook_url`), with its `//` comment
    /// lines left out: what marks a call argument as a credential handed to
    /// another function, so a local variable that happens to be named
    /// `token` marks nothing.
    fn field_matcher(names: &BTreeSet<&str>) -> impl Fn(&str) -> bool {
        let alternatives = names.iter().copied().collect::<Vec<_>>().join("|");
        let field = cached_regex(format!(r"\.({alternatives})\b(?:[^(]|$)"));
        move |text: &str| matches_outside_comments(field, text)
    }

    /// Whether `re` matches `text` with its `//` comment lines left out. The
    /// text is copied only when it matches and holds a comment.
    fn matches_outside_comments(re: &regex::Regex, text: &str) -> bool {
        if !re.is_match(text) {
            return false;
        }
        if !text.contains("//") {
            return true;
        }
        re.is_match(&cached_regex(r"(?m)^\s*//.*$").replace_all(text, ""))
    }

    /// Whether the variable `ident`, read at offset `at` of `body`, holds a
    /// credential: its binding reads one, or binds it from another variable
    /// that does (`let hop = raw;`), up to `hops` bindings back, or it has no
    /// binding in the body and is one of the parameters in `params`. A
    /// variable read as a projection (`raw.trim()`, `pair.0`) holds one only
    /// when the [`value_part`] of its binding does, followed the same way,
    /// since a value only computed from a credential is a different value.
    fn reaches_credential(
        bindings: &Bindings<'_>,
        at: usize,
        ident: &str,
        projected: bool,
        params: &BTreeSet<String>,
        carries_secret: &dyn Fn(&str) -> bool,
        hops: usize,
    ) -> bool {
        follow_binding(
            bindings,
            at,
            ident,
            projected,
            params,
            carries_secret,
            hops,
            &mut BTreeSet::new(),
        )
    }

    /// [`reaches_credential`] with the bindings already asked about in
    /// `seen`, so a binding read by several later ones is followed once.
    #[allow(clippy::too_many_arguments)]
    fn follow_binding(
        bindings: &Bindings<'_>,
        at: usize,
        ident: &str,
        value_only: bool,
        params: &BTreeSet<String>,
        carries_secret: &dyn Fn(&str) -> bool,
        hops: usize,
        seen: &mut BTreeSet<(usize, String, bool)>,
    ) -> bool {
        match bindings.bound(at, ident) {
            Some((start, expr)) => {
                if !seen.insert((start, ident.to_string(), value_only)) {
                    return false;
                }
                let expr = if value_only {
                    Cow::Owned(value_part(&expr))
                } else {
                    expr
                };
                carries_secret(&expr)
                    || (hops > 0
                        && argument_variables(&expr)
                            .into_iter()
                            .any(|(next, projected)| {
                                follow_binding(
                                    bindings,
                                    start,
                                    &next,
                                    value_only || projected,
                                    params,
                                    carries_secret,
                                    hops - 1,
                                    seen,
                                )
                            }))
            }
            None => !value_only && params.contains(ident),
        }
    }

    /// The name of the function `body` opens with.
    fn function_name(body: &str) -> Option<&str> {
        cached_regex(r"\bfn\s+([a-z_][a-z0-9_]*)".to_string())
            .captures(body)
            .map(|c| c.get(1).expect("name").as_str())
    }

    /// The items of a parameter or argument list, split at the commas
    /// outside brackets, string literals and closure parameter lists, so
    /// `a, |b, c| d, Vec<(e, f)>` is three items.
    pub(super) fn top_level_items(list: &str) -> Vec<&str> {
        let mut items = Vec::new();
        let (mut depth, mut angle, mut start) = (0usize, 0usize, 0usize);
        let (mut in_str, mut in_closure) = (false, false);
        let mut prev = '\0';
        let mut chars = list.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            match c {
                '"' if prev != '\\' => in_str = !in_str,
                _ if in_str => {}
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                '<' if prev.is_alphanumeric() || prev == ':' || prev == '_' => angle += 1,
                '>' if angle > 0 && prev != '-' && prev != '=' => angle -= 1,
                '|' if depth == 0 && angle == 0 => {
                    if chars.peek().is_some_and(|(_, n)| *n == '|') {
                        chars.next();
                    } else {
                        in_closure = !in_closure;
                    }
                }
                ',' if depth == 0 && angle == 0 && !in_closure => {
                    items.push(&list[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
            prev = c;
        }
        if !list[start..].trim().is_empty() {
            items.push(&list[start..]);
        }
        items
    }

    /// The parameters of the function `body` opens with, a `self` receiver
    /// left out so the list lines up with the arguments of a method call
    /// and a free call alike. A parameter written as a pattern is `None`.
    fn signature_parameters(body: &str) -> Vec<Option<String>> {
        let Some(name) = function_name(body) else {
            return Vec::new();
        };
        let after_name = body.find(&format!("fn {name}")).expect("named fn") + 3 + name.len();
        let mut rest = &body[after_name..];
        if rest.starts_with('<') {
            let mut depth = 0usize;
            let mut prev = '\0';
            for (i, c) in rest.char_indices() {
                match c {
                    '<' => depth += 1,
                    '>' if prev != '-' => {
                        depth -= 1;
                        if depth == 0 {
                            rest = &rest[i + 1..];
                            break;
                        }
                    }
                    _ => {}
                }
                prev = c;
            }
        }
        let Some(open) = rest.find('(') else {
            return Vec::new();
        };
        let ident = cached_regex(r"^(?:mut\s+)?([a-z_][a-z0-9_]*)$".to_string());
        top_level_items(call_arguments(&rest[open + 1..]))
            .into_iter()
            .filter_map(|item| {
                let pattern = item.split(':').next().unwrap_or("").trim();
                if pattern
                    .trim_start_matches('&')
                    .trim_start_matches("mut ")
                    .trim()
                    == "self"
                {
                    return None;
                }
                Some(ident.captures(pattern).map(|c| c[1].to_string()))
            })
            .collect()
    }

    /// Every function parameter some caller hands a credential, keyed by the
    /// function's name: an argument that reads a field named in `names` as a
    /// field ([`field_matcher`]), or a variable holding one
    /// ([`reaches_credential`]), or a parameter of the caller that is itself
    /// in the result, followed until nothing new is found. A call is matched
    /// to its function by name, so only a name one function in the
    /// workspace carries is followed. A call of a secret renderer or a plain
    /// render is not followed: the first is where a credential belongs, and
    /// the second is reported where it is made.
    fn credential_parameters(
        bodies: &[String],
        names: &BTreeSet<&str>,
    ) -> BTreeMap<String, BTreeSet<String>> {
        let carries_secret = field_matcher(names);
        let call = cached_regex(r"(?:^|[^\w!])([a-z_][a-z0-9_]*)\(");
        let skipped: BTreeSet<&str> = RENDER_CALLS
            .iter()
            .chain(SECRET_RENDERERS)
            .map(|c| {
                c.trim_start_matches('.')
                    .trim_end_matches('(')
                    .rsplit("::")
                    .next()
                    .unwrap_or("")
            })
            .collect();
        let signatures: BTreeMap<&str, Vec<Vec<Option<String>>>> =
            bodies.iter().fold(BTreeMap::new(), |mut map, body| {
                if let Some(name) = function_name(body) {
                    map.entry(name)
                        .or_default()
                        .push(signature_parameters(body));
                }
                map
            });
        let mut tainted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut indexes: Vec<Option<Bindings<'_>>> = bodies.iter().map(|_| None).collect();
        loop {
            let mut grew = false;
            for (n, body) in bodies.iter().enumerate() {
                let empty = BTreeSet::new();
                let own = function_name(body)
                    .and_then(|n| tainted.get(n))
                    .unwrap_or(&empty)
                    .clone();
                if own.is_empty() && !carries_secret(body) {
                    continue;
                }
                for cap in call.captures_iter(body) {
                    let callee = cap.get(1).expect("callee");
                    let name = callee.as_str();
                    if skipped.contains(name) || body[..callee.start()].ends_with("fn ") {
                        continue;
                    }
                    let Some(shapes) = signatures.get(name).filter(|s| s.len() == 1) else {
                        continue;
                    };
                    let args = call_arguments(&body[callee.end() + 1..]);
                    let bindings = indexes[n].get_or_insert_with(|| Bindings::new(body));
                    for (i, arg) in top_level_items(args).into_iter().enumerate() {
                        if !root_reaches_credential(
                            bindings,
                            callee.start(),
                            arg,
                            &own,
                            &carries_secret,
                            MAX_HOPS,
                        ) {
                            continue;
                        }
                        for shape in shapes {
                            if let Some(Some(param)) = shape.get(i) {
                                grew |= tainted
                                    .entry(name.to_string())
                                    .or_default()
                                    .insert(param.clone());
                            }
                        }
                    }
                }
            }
            if !grew {
                return tainted;
            }
        }
    }

    /// Whether the root of `expr` holds a credential. The root is the
    /// leading path of the expression's [`value_part`] once `&`, `*`, `mut`
    /// and a constructor such as `Some(…)` are taken off: `cfg.token` in
    /// `&cfg.token.as_deref().unwrap_or("")`. It holds one when the path
    /// reads a credential field (`carries_secret`), or when it starts at a
    /// variable bound from such an expression (followed up to `hops`
    /// bindings back), or at a parameter in `params`. A struct literal that
    /// holds a credential field, a value computed by a call from one, and a
    /// variable such as `ctx` whose field is read are no credential.
    fn root_reaches_credential(
        bindings: &Bindings<'_>,
        at: usize,
        expr: &str,
        params: &BTreeSet<String>,
        carries_secret: &dyn Fn(&str) -> bool,
        hops: usize,
    ) -> bool {
        let value: String = value_part(expr).split_whitespace().collect();
        let mut root = value.as_str();
        loop {
            let before = root;
            root = root
                .trim_start_matches("&mut")
                .trim_start_matches(['&', '*'])
                .trim_start_matches("mut");
            let constructor = cached_regex(r"^[A-Z][A-Za-z0-9_:]*\((.*)\)$".to_string());
            if let Some(inner) = constructor.captures(root).and_then(|c| c.get(1)) {
                root = inner.as_str();
            }
            if root == before {
                break;
            }
        }
        let path = cached_regex(
            r"^([a-z_][a-z0-9_]*)(?:\.[a-z_][a-z0-9_]*(?:\(\))?|\.[0-9]+)*".to_string(),
        );
        let Some(found) = path.captures(root) else {
            return false;
        };
        let (whole, head) = (&found[0], &found[1]);
        if root[whole.len()..].starts_with(['(', '!', ':']) {
            return false;
        }
        if carries_secret(whole) {
            return true;
        }
        match bindings.bound(at, head) {
            Some((start, bound)) => {
                hops > 0
                    && root_reaches_credential(
                        bindings,
                        start,
                        &bound,
                        params,
                        carries_secret,
                        hops - 1,
                    )
            }
            None => params.contains(head),
        }
    }

    /// The plain renders of a credential in `bodies`, each with the index of
    /// the body it is in: [`secret_render_calls`] on every body, with the
    /// parameters its callers hand a credential.
    fn credential_render_calls(bodies: &[String], names: &BTreeSet<&str>) -> Vec<(usize, String)> {
        let tainted = credential_parameters(bodies, names);
        let empty = BTreeSet::new();
        bodies
            .iter()
            .enumerate()
            .flat_map(|(i, body)| {
                let params = function_name(body)
                    .and_then(|n| tainted.get(n))
                    .unwrap_or(&empty);
                secret_render_calls(body, names, params)
                    .into_iter()
                    .map(move |call| (i, call))
            })
            .collect()
    }

    /// The macros whose arguments reach a message: an error, a panic, a
    /// line written to a stream, a tracing event or a failed assertion.
    /// `format!` and `format_args!` build a value, which is a print only
    /// once it reaches one of these or a [`PRINT_METHODS`] call
    /// ([`PrintScan::value`] reads through it).
    const PRINT_MACROS: &str = r"(?:^|[^\w!])(bail|anyhow|ensure|panic|println|eprintln|print|eprint|write|writeln|warn|info|debug|error|trace|unreachable|todo|unimplemented|assert|assert_eq|assert_ne|debug_assert|debug_assert_eq|debug_assert_ne)!\s*\(";

    /// The method calls whose argument reaches a message: every line of the
    /// `StageLogger`, an error's context and the error or panic text of an
    /// adapter.
    const PRINT_METHODS: &str = r"\.\s*(warn|status|verbose|error|info|debug|detail|success|failure|kv|step|group|heartbeat|context|with_context|map_err|ok_or_else|ok_or|expect)\s*\(";

    /// The calls whose first argument is printed: the label of every retry
    /// line and of the error a retry loop ends with, and a preflight
    /// warning or blocker.
    const PRINT_LABELS: &str =
        r"\b(RetryLog::new|PreflightCheck::Warning|PreflightCheck::Blocker)\s*\(";

    /// The calls whose last argument is a closure building the error
    /// message of a failed request: the HTTP retry helpers.
    const PRINT_MESSAGE_CLOSURES: &str = r"\bretry_http_[a-z_]*\s*\(";

    /// The types `text` writes an `impl` block for: `Api` for `impl Api {`,
    /// `impl<'a> Api<'a> {` and `impl Trait for Api {`.
    fn implemented_types(text: &str) -> BTreeSet<String> {
        cached_regex(r"\bimpl\b(?:<[^>{]*>)?\s+(?:[\w:]+(?:<[^>{]*>)?\s+for\s+)?([A-Z]\w*)")
            .captures_iter(text)
            .map(|c| c[1].to_string())
            .collect()
    }

    /// The offset in the block text `block` just past its last top-level
    /// `;`, where its tail expression starts (0 for a block with none).
    fn top_level_statement_end(block: &str) -> usize {
        let (mut depth, mut in_str, mut prev, mut cut) = (0usize, false, '\0', 0);
        for (i, c) in block.char_indices() {
            match c {
                '"' if prev != '\\' => in_str = !in_str,
                '(' | '[' | '{' if !in_str => depth += 1,
                ')' | ']' | '}' if !in_str => depth = depth.saturating_sub(1),
                ';' if !in_str && depth == 0 => cut = i + 1,
                _ => {}
            }
            prev = c;
        }
        cut
    }

    /// A value that is no text of the credential it is read from.
    const NOT_TEXT: &str =
        r"\.(?:is_some|is_none|is_empty|is_ok|is_err|len|scheme|host_str|port|code)\(\)$";

    /// The marker that names a line [`PrintScan::prints`] reads as a print
    /// and that prints nothing secret, with its reason after the colon.
    const NOT_A_CREDENTIAL_MARKER: &str = "// not-a-credential:";

    /// Whether the byte range `range` of `body` carries
    /// [`NOT_A_CREDENTIAL_MARKER`] inside one of `comments` (the body's
    /// [`comment_spans`](crate::test_helpers::test_sources::comment_spans)):
    /// the marker spelled inside a string literal, one spread over several
    /// lines included, marks nothing.
    fn marked_in_a_comment(
        body: &str,
        comments: &[std::ops::Range<usize>],
        range: std::ops::Range<usize>,
    ) -> bool {
        body[range.clone()]
            .match_indices(NOT_A_CREDENTIAL_MARKER)
            .any(|(i, _)| comments.iter().any(|c| c.contains(&(range.start + i))))
    }

    /// Whether `value` (an expression's [`value_part`]) is the result of a
    /// call that yields a credential: a secret renderer, or
    /// `non_blank_token`, which hands back an env token trimmed.
    fn yields_a_secret(value: &str) -> bool {
        let names = SECRET_RENDERERS
            .iter()
            .map(|c| c.trim_end_matches('('))
            .chain(["non_blank_token"])
            .collect::<Vec<_>>()
            .join("|");
        cached_regex(format!(r"(?:^|[^\w])(?:{names})\s*\(")).is_match(value)
    }

    /// Whether `root` starts with a read of a credential variable from the
    /// environment (`std::env::var("GITHUB_TOKEN")`, `ctx.env_var("NPM_TOKEN")`),
    /// whose value is the credential itself.
    fn reads_a_credential_variable(root: &str) -> bool {
        cached_regex(
            r#"^(?:[a-z_][a-z0-9_]*(?:::|\.))*(?:var|var_os|env_var)\s*\(\s*"([A-Za-z0-9_]+)"\s*\)"#,
        )
        .captures(root)
        .is_some_and(|c| super::credential_env_reads::is_credential_name(&c[1]))
    }

    /// A config field name that reads as a URL: `url`, `*url`, `url_*`,
    /// `*_urls`, `index`, `api`, `upload`, `download`, `server`, `host`,
    /// `target`, `from_url`, and any name ending in `_repo`, `endpoint`,
    /// `registry`, `repository`, `documentation`, `homepage` or `source`.
    const URL_NAME: &str = r"^(urls|index|index_url|api|upload|download|server|host|target|from_url|[a-z_]*url|[a-z_]+_urls|url_[a-z_]+|[a-z_]+_repo|[a-z_]*(endpoint|registry|repository|documentation|homepage|source))$";

    /// Every config field whose value is a URL, as `Struct.field`, with what
    /// the URL is. A plain render whose arguments read one of these fields
    /// renders a URL ([`renders_a_url`]).
    const URL_FIELDS: &[(&str, &str)] = &[
        (
            "HomebrewCaskURL.template",
            "the cask download URL, written into the published cask",
        ),
        (
            "HomebrewCaskURL.referer",
            "the download's Referer header, written into the published cask",
        ),
        (
            "NpmConfig.bugs",
            "the bug tracker URL, written into package.json",
        ),
        (
            "NixConfig.changelog",
            "the changelog page, written into the nix package's meta",
        ),
        ("BlueskyAnnounce.pds_url", "the PDS posted to"),
        ("DiscourseAnnounce.server", "the Discourse server posted to"),
        ("MastodonAnnounce.server", "the Mastodon server posted to"),
        (
            "DiscordAnnounce.webhook_url",
            "a credential (`CREDENTIAL_FIELDS`)",
        ),
        (
            "DiscordAnnounce.icon_url",
            "written into the published manifest",
        ),
        (
            "WebhookConfig.endpoint_url",
            "a credential (`CREDENTIAL_FIELDS`)",
        ),
        (
            "TeamsAnnounce.webhook_url",
            "a credential (`CREDENTIAL_FIELDS`)",
        ),
        (
            "TeamsAnnounce.icon_url",
            "written into the published manifest",
        ),
        (
            "MattermostAnnounce.webhook_url",
            "a credential (`CREDENTIAL_FIELDS`)",
        ),
        (
            "MattermostAnnounce.icon_url",
            "written into the published manifest",
        ),
        ("EmailAnnounce.host", "the SMTP host sent through"),
        ("RedditAnnounce.url_template", "the link posted"),
        (
            "SlackAnnounce.webhook_url",
            "a credential (`CREDENTIAL_FIELDS`)",
        ),
        (
            "SlackAnnounce.icon_url",
            "written into the published manifest",
        ),
        ("ArtifactoryConfig.target", "the PUT URL of each artifact"),
        (
            "AurSourceConfig.homepage",
            "written into the published package",
        ),
        (
            "AurSourceConfig.url_template",
            "the asset URL written into the published manifest",
        ),
        ("AurSourceConfig.git_url", "the AUR ssh remote pushed to"),
        (
            "BinstallConfig.pkg_url",
            "written into the crate metadata, checked against the assets",
        ),
        (
            "BinstallOverride.pkg_url",
            "written into the crate metadata, checked against the assets",
        ),
        (
            "BlobConfig.endpoint",
            "the S3-compatible endpoint requested",
        ),
        ("ContentFromUrl.url", "the address fetched"),
        ("DockerHubFromUrl.url", "the address fetched"),
        (
            "HomebrewCoreConfig.download_url",
            "the archive URL fetched for its checksum",
        ),
        ("IruConfig.url", "the Iru API base requested"),
        ("McpConfig.homepage", "written into the published package"),
        ("McpConfig.registry", "the MCP registry published to"),
        ("McpRepository.url", "written into the server manifest"),
        ("McpTransport.url", "written into the server manifest"),
        ("IncludeUrlConfig.url", "the address fetched"),
        ("NfpmConfig.homepage", "written into the published package"),
        (
            "MacOSSignConfig.timestamp_url",
            "the timestamp server codesign asks",
        ),
        ("NpmConfig.homepage", "written into the published package"),
        (
            "NpmConfig.repository_url",
            "written into the package manifest",
        ),
        (
            "NpmConfig.url_template",
            "the asset URL written into the published manifest",
        ),
        ("NpmConfig.registry", "the registry published to"),
        ("AurConfig.homepage", "written into the published package"),
        (
            "AurConfig.url_template",
            "the asset URL written into the published manifest",
        ),
        ("AurConfig.git_url", "the AUR ssh remote pushed to"),
        (
            "ChocolateyConfig.package_source_url",
            "written into the published manifest",
        ),
        (
            "ChocolateyConfig.project_url",
            "written into the published manifest",
        ),
        (
            "ChocolateyConfig.url_template",
            "the asset URL written into the published manifest",
        ),
        (
            "ChocolateyConfig.icon_url",
            "written into the published manifest",
        ),
        (
            "ChocolateyConfig.license_url",
            "written into the published manifest",
        ),
        (
            "ChocolateyConfig.project_source_url",
            "written into the published manifest",
        ),
        (
            "ChocolateyConfig.docs_url",
            "written into the published manifest",
        ),
        (
            "ChocolateyConfig.bug_tracker_url",
            "written into the published manifest",
        ),
        (
            "HomebrewConfig.homepage",
            "written into the published package",
        ),
        (
            "HomebrewConfig.url_template",
            "the asset URL written into the published manifest",
        ),
        ("HomebrewLivecheck.url", "written into the formula"),
        (
            "HomebrewCaskConfig.url_template",
            "the asset URL written into the published manifest",
        ),
        (
            "HomebrewCaskConfig.homepage",
            "written into the published package",
        ),
        ("ScoopConfig.homepage", "written into the published package"),
        (
            "ScoopConfig.url_template",
            "the asset URL written into the published manifest",
        ),
        ("KrewConfig.homepage", "written into the published package"),
        (
            "KrewConfig.url_template",
            "the asset URL written into the published manifest",
        ),
        (
            "GitRepoConfig.url",
            "a credential (`CREDENTIAL_FIELDS`): the clone remote",
        ),
        (
            "CargoPublishConfig.index",
            "written into the published manifest",
        ),
        (
            "NixConfig.url_template",
            "the asset URL written into the published manifest",
        ),
        ("NixConfig.homepage", "written into the published package"),
        ("SchemaEntry.url", "the schema URL written into the catalog"),
        (
            "WingetConfig.publisher_url",
            "written into the published manifest",
        ),
        (
            "WingetConfig.publisher_support_url",
            "written into the published manifest",
        ),
        (
            "WingetConfig.privacy_url",
            "written into the published manifest",
        ),
        (
            "WingetConfig.copyright_url",
            "written into the published manifest",
        ),
        (
            "WingetConfig.license_url",
            "written into the published manifest",
        ),
        (
            "WingetConfig.homepage",
            "written into the published package",
        ),
        (
            "WingetConfig.url_template",
            "the asset URL written into the published manifest",
        ),
        (
            "WingetConfig.release_notes_url",
            "written into the published manifest",
        ),
        ("WingetDocumentation.url", "written into the manifest"),
        (
            "WingetLocaleConfig.publisher_url",
            "written into the published manifest",
        ),
        (
            "WingetLocaleConfig.publisher_support_url",
            "written into the published manifest",
        ),
        (
            "WingetLocaleConfig.privacy_url",
            "written into the published manifest",
        ),
        (
            "WingetLocaleConfig.homepage",
            "written into the published package",
        ),
        (
            "WingetLocaleConfig.license_url",
            "written into the published manifest",
        ),
        (
            "WingetLocaleConfig.copyright_url",
            "written into the published manifest",
        ),
        (
            "WingetLocaleConfig.release_notes_url",
            "written into the published manifest",
        ),
        ("PypiConfig.index_url", "the index uploaded to"),
        (
            "PypiConfig.project_urls",
            "written into the package metadata",
        ),
        ("PypiConfig.homepage", "written into the published package"),
        ("GitHubUrlsConfig.api", "the forge API requested"),
        ("GitHubUrlsConfig.upload", "the forge upload API requested"),
        ("GitHubUrlsConfig.download", "the forge download base"),
        ("GitLabUrlsConfig.api", "the forge API requested"),
        ("GitLabUrlsConfig.download", "the forge download base"),
        ("GiteaUrlsConfig.api", "the forge API requested"),
        ("GiteaUrlsConfig.download", "the forge download base"),
        (
            "MetadataConfig.homepage",
            "written into the published package",
        ),
        ("UploadConfig.target", "the PUT URL of each artifact"),
        (
            "AuthenticodeConfig.timestamp_url",
            "the timestamp server the signer asks",
        ),
        (
            "AuthenticodeConfig.url",
            "the program URL written into the signature",
        ),
        (
            "ChocolateyConfig.source_repo",
            "the NuGet feed pushed to, printed through `display_url`",
        ),
        (
            "MetadataConfig.documentation",
            "written into the published package through `Metadata.Documentation`",
        ),
        (
            "MetadataConfig.repository",
            "written into the published package through `Metadata.Repository`",
        ),
    ];

    /// The config fields whose name matches [`URL_NAME`] that hold no URL,
    /// with the reason.
    const NOT_A_URL: &[(&str, &str)] = &[
        (
            "HomebrewCaskURL.verified",
            "deprecated: parsed and never rendered, written or printed",
        ),
        ("ChocolateyConfig.license", "an SPDX license identifier"),
        ("NfpmConfig.changelog", "the path of a YAML changelog file"),
        ("NpmConfig.binary_version", "a version string"),
        ("SchemaEntry.slug", "a vendor file name"),
        (
            "ArtifactoryConfig.exclude",
            "artifact-name globs; its doc example names the target URL beside it",
        ),
        (
            "UploadConfig.exclude",
            "artifact-name globs; its doc example names the target URL beside it",
        ),
        (
            "NpmConfig.contributors",
            "`Name <email> (url)` person entries written verbatim into package.json; no request is sent to them",
        ),
        (
            "ChangelogAiPromptSource.from_url",
            "a block; its `ContentFromUrl.url` is the URL",
        ),
        (
            "DockerHubFullDescription.from_url",
            "a block; its `DockerHubFromUrl.url` is the URL",
        ),
        (
            "Config.github_urls",
            "a block; each of its fields is classified",
        ),
        (
            "Config.gitlab_urls",
            "a block; each of its fields is classified",
        ),
        (
            "Config.gitea_urls",
            "a block; each of its fields is classified",
        ),
        (
            "NfpmIpkAlternative.target",
            "the path an alternative points at",
        ),
        (
            "HomebrewConfig.url_headers",
            "header lines written into the formula",
        ),
        (
            "HomebrewCaskConfig.url",
            "a block; its `url_template` and the cask URL fields are the URL",
        ),
        (
            "CargoPublishConfig.registry",
            "the name of a registry in the cargo config",
        ),
        ("CargoPublishConfig.target", "a build target triple"),
        (
            "ChangelogConfig.use_source",
            "the changelog source name (`git`, `github`, `github-native`)",
        ),
        (
            "ChangelogConfig.format",
            "the commit line template; its doc quotes a GitHub profile link",
        ),
        (
            "ChocolateyConfig.repository",
            "a block (owner and name); its fields are classified",
        ),
        (
            "CloudSmithConfig.repository",
            "the Cloudsmith repository slug",
        ),
        ("Config.source", "a block: the source archive settings"),
        ("Defaults.source", "a block: the source archive settings"),
        ("GitLabUrlsConfig.use_package_registry", "a bool"),
        (
            "HomebrewCaskConfig.repository",
            "a block (owner and name); its fields are classified",
        ),
        (
            "HomebrewConfig.repository",
            "a block (owner and name); its fields are classified",
        ),
        (
            "HomebrewCoreConfig.repository",
            "a block (owner and name); its fields are classified",
        ),
        (
            "KrewConfig.repository",
            "a block (owner and name); its fields are classified",
        ),
        (
            "McpConfig.repository",
            "a block; its `McpRepository.url` is the URL",
        ),
        (
            "McpRepository.source",
            "the hosting service identifier (`github`)",
        ),
        (
            "NightlyConfig.publish_repo",
            "the `owner/name` of a GitHub repository",
        ),
        (
            "NixConfig.repository",
            "a block (owner and name); its fields are classified",
        ),
        (
            "PublishConfig.aur_source",
            "a block; its fields are classified",
        ),
        (
            "PublishDefaults.aur_source",
            "a block; its fields are classified",
        ),
        (
            "SchemastoreConfig.repository",
            "a block (owner and name); its fields are classified",
        ),
        (
            "ScoopConfig.repository",
            "a block (owner and name); its fields are classified",
        ),
        (
            "WingetConfig.repository",
            "a block (owner and name); its fields are classified",
        ),
    ];

    /// The field names of [`URL_FIELDS`] that do not spell `url`, which
    /// [`renders_a_url`] reads as a field access (`.endpoint`). A name that
    /// a [`NOT_A_URL`] field carries too (`repository`, a URL in
    /// `MetadataConfig` and an owner/name block elsewhere) cannot tell the
    /// two apart, so it is left out.
    fn url_field_names() -> String {
        let shared: BTreeSet<&str> = NOT_A_URL
            .iter()
            .filter_map(|(f, _)| f.split_once('.').map(|(_, n)| n))
            .collect();
        URL_FIELDS
            .iter()
            .filter_map(|(f, _)| f.split_once('.').map(|(_, n)| n))
            .filter(|n| !n.contains("url") && !shared.contains(n))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join("|")
    }

    /// Whether `root` renders a URL from a config template: a plain render
    /// (`render_template(&from_url.url)`, `.render(cfg.url_template…)`,
    /// `render_template(&cfg.endpoint)`) whose arguments name a field or
    /// variable holding `url` or read a field of [`URL_FIELDS`], or
    /// `Context::render_url`, whose raw text (`as_str()`) is the rendered URL.
    fn renders_a_url(root: &str) -> bool {
        if cached_regex(r"(?:^|[^\w])render_url\s*\(").is_match(root) {
            return true;
        }
        let field = cached_regex(format!(r"\.(?:{})\b", url_field_names()));
        RENDER_CALLS.iter().any(|call| {
            root.match_indices(call).any(|(idx, _)| {
                let args = call_arguments(&root[idx + call.len()..]);
                is_whole_call(root, idx, call)
                    && (cached_regex(r"(?i)\b[a-z_0-9]*url[a-z_0-9]*\b").is_match(args)
                        || field.is_match(args))
            })
        })
    }

    /// The text inside the bracket `rest` follows the opening `open` of,
    /// up to the matching close, string literals skipped.
    fn bracketed(rest: &str, open: char) -> &str {
        let close = match open {
            '(' => ')',
            '[' => ']',
            _ => '}',
        };
        let (mut depth, mut in_str, mut prev) = (1usize, false, '\0');
        for (i, c) in rest.char_indices() {
            match c {
                '"' if prev != '\\' => in_str = !in_str,
                _ if in_str => {}
                c if c == open => depth += 1,
                c if c == close => {
                    depth -= 1;
                    if depth == 0 {
                        return &rest[..i];
                    }
                }
                _ => {}
            }
            prev = c;
        }
        rest
    }

    /// The operands of a top-level `+` in `expr` (outside brackets, string
    /// and char literals), so `"bad ".to_string() + t` is two.
    fn sum_operands(expr: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let (mut depth, mut in_str, mut start, mut prev) = (0usize, false, 0usize, '\0');
        for (i, c) in expr.char_indices() {
            match c {
                '"' if prev != '\\' => in_str = !in_str,
                _ if in_str => {}
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                '+' if depth == 0 && prev != '\'' && !expr[i + 1..].starts_with('=') => {
                    out.push(&expr[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
            prev = c;
        }
        out.push(&expr[start..]);
        out
    }

    /// `expr` with any leading `&`, `&mut ` and `*` taken off.
    fn without_references(expr: &str) -> &str {
        let mut root = expr.trim();
        loop {
            let before = root;
            root = root
                .trim_start_matches("&mut ")
                .trim_start_matches(['&', '*'])
                .trim_start();
            if root == before {
                return root;
            }
        }
    }

    /// The expressions a format macro's argument list `args` prints: every
    /// argument but the format string (and, for `write!` / `writeln!`, the
    /// writer before it), with a `name =` and a tracing `%` / `?` taken
    /// off, and each `{name}` the format string captures.
    fn printed_expressions(args: &str) -> Vec<String> {
        let items = top_level_items(args);
        let literal = items.iter().position(|item| {
            let t = item.trim();
            t.starts_with('"') || t.starts_with("r\"") || t.starts_with("r#")
        });
        let mut out = Vec::new();
        for (i, item) in items.iter().enumerate() {
            if Some(i) == literal {
                let captured = cached_regex(r"\{([a-z_][a-z0-9_]*)(?::[^}]*)?\}");
                let text = item.replace("{{", "").replace("}}", "");
                out.extend(captured.captures_iter(&text).map(|c| c[1].to_string()));
                continue;
            }
            if literal.is_some_and(|at| i < at) && !item.contains('=') {
                continue;
            }
            let expr = cached_regex(r"^\s*[a-z_][a-z0-9_.]*\s*=\s*([^=].*)$")
                .captures(item)
                .map_or(item.trim().to_string(), |c| c[1].trim().to_string());
            out.push(expr.trim_start_matches(['%', '?']).trim().to_string());
        }
        out
    }

    /// The expressions a print macro `name` with the argument list `args`
    /// prints: [`printed_expressions`], with the condition of `assert!`,
    /// `debug_assert!` and `ensure!` left out (only its source text is
    /// printed) and both operands of an `assert_eq!` or `assert_ne!` kept
    /// (each is printed with `Debug` when they differ).
    fn macro_printed_expressions(name: &str, args: &str) -> Vec<String> {
        let items = top_level_items(args);
        let (operands, rest) = match name {
            "assert" | "debug_assert" | "ensure" => (0, 1),
            "assert_eq" | "assert_ne" | "debug_assert_eq" | "debug_assert_ne" => (2, 2),
            _ => return printed_expressions(args),
        };
        let mut out: Vec<String> = items
            .iter()
            .take(operands)
            .map(|i| i.trim().to_string())
            .collect();
        if items.len() > rest {
            out.extend(printed_expressions(&items[rest..].join(",")));
        }
        out
    }

    /// What a print scan looks for.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Printed {
        /// The text of a credential: a credential field, a secret
        /// renderer's result, a credential variable read from the
        /// environment.
        Credential,
        /// A URL rendered from a config template, which holds whatever a
        /// template put into it, a token in its query or path included.
        RenderedUrl,
    }

    /// One print [`PrintScan::prints`] found: the source line holding the
    /// printed expression, trimmed, and the sink with the expression.
    #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct FoundPrint {
        line: String,
        print: String,
    }

    /// Whether offset `at` of `body` sits inside a string, raw string or
    /// character literal, as the shared lexer reads them
    /// ([`literal_spans`](crate::test_helpers::test_sources::literal_spans)),
    /// so the `DELETE {url}` of a format string is no struct literal.
    fn inside_a_string(body: &str, at: usize) -> bool {
        crate::test_helpers::test_sources::literal_spans(body)
            .iter()
            .any(|r| r.start < at && at < r.end)
    }

    /// A print scan over a set of function bodies, each with its source
    /// file, with what it follows grown to a fixed point: the field names
    /// that hold the text anywhere (the credential fields), the fields a
    /// struct literal `Type { field: … }` fills from the text, read as
    /// `self.<field>` in the file of the literal and as `<value>.<field>` in
    /// a body that names `Type`, the free functions that return it, and the
    /// parameters some caller hands it, keyed by body.
    ///
    /// A call is matched to its function by name. A free call `check(…)`
    /// reaches the functions of that name in its own file, else those in
    /// its own directory (the module's siblings, which a `use super::…`
    /// names), else every one of that name; `self.check(…)` and `Self::check(…)`
    /// reach those of its own file; `Type::check(…)` reaches the one
    /// function of that name, or, when several carry it, those in the files
    /// that hold an `impl` of `Type`. Any other method call is not followed,
    /// since its receiver's type is unknown.
    struct PrintScan {
        kind: Printed,
        fields: BTreeSet<String>,
        own_fields: BTreeMap<String, BTreeSet<String>>,
        typed_fields: BTreeMap<String, BTreeSet<String>>,
        functions: BTreeSet<String>,
        parameters: BTreeMap<usize, BTreeSet<String>>,
        names: Vec<Option<String>>,
    }

    impl PrintScan {
        /// A scan of `kind` with the credential field names `names` (a
        /// rendered URL starts from no field) and nothing followed yet.
        fn new(kind: Printed, names: &BTreeSet<&str>) -> Self {
            let fields = match kind {
                Printed::Credential => names.iter().map(|n| n.to_string()).collect(),
                Printed::RenderedUrl => BTreeSet::new(),
            };
            Self {
                kind,
                fields,
                own_fields: BTreeMap::new(),
                typed_fields: BTreeMap::new(),
                functions: BTreeSet::new(),
                parameters: BTreeMap::new(),
                names: Vec::new(),
            }
        }

        /// The parameters handed the text of every function named `name`.
        fn parameters_of(&self, name: &str) -> BTreeSet<String> {
            self.names
                .iter()
                .enumerate()
                .filter(|(_, n)| n.as_deref() == Some(name))
                .flat_map(|(i, _)| self.parameters.get(&i).into_iter().flatten().cloned())
                .collect()
        }

        /// [`new`](Self::new), grown over `sources` (each a file and a
        /// function body) until nothing new is found.
        fn over(
            kind: Printed,
            names: &BTreeSet<&str>,
            sources: &[(String, String)],
            impls: &BTreeMap<String, BTreeSet<String>>,
        ) -> Self {
            let mut scan = Self::new(kind, names);
            scan.names = sources
                .iter()
                .map(|(_, body)| function_name(body).map(str::to_string))
                .collect();
            let call = cached_regex(r"(?:^|[^\w!])([a-z_][a-z0-9_]*)\(");
            let struct_literal = cached_regex(r"\b([A-Z][A-Za-z0-9_]*)\s*\{");
            let mut by_name: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
            for (i, name) in scan.names.iter().enumerate() {
                if let Some(name) = name {
                    by_name.entry(name.as_str()).or_default().push(i);
                }
            }
            let shapes: Vec<Vec<Option<String>>> = sources
                .iter()
                .map(|(_, body)| signature_parameters(body))
                .collect();
            let empty = BTreeSet::new();
            loop {
                let mut found_params: Vec<(usize, String)> = Vec::new();
                let mut found_fields: Vec<(String, String, String)> = Vec::new();
                let mut found_functions: Vec<String> = Vec::new();
                for (index, (file, body)) in sources.iter().enumerate() {
                    let own = scan.parameters.get(&index).unwrap_or(&empty);
                    if !scan.mentions(body, file, own) {
                        continue;
                    }
                    let bindings = Bindings::in_file(body, file);
                    for cap in call.captures_iter(body) {
                        let callee = cap.get(1).expect("callee");
                        let called = callee.as_str();
                        let before = &body[..callee.start()];
                        if scan.hides(called) || before.ends_with("fn ") {
                            continue;
                        }
                        let Some(defs) = by_name.get(called) else {
                            continue;
                        };
                        let same_file: Vec<usize> = defs
                            .iter()
                            .copied()
                            .filter(|&d| sources[d].0 == *file)
                            .collect();
                        let reached: Vec<usize> = if before.ends_with('.') {
                            if before.ends_with("self.") {
                                same_file
                            } else {
                                Vec::new()
                            }
                        } else if before.ends_with("Self::") {
                            same_file
                        } else if let Some(path) = before.strip_suffix("::") {
                            let ty = path
                                .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
                                .next()
                                .unwrap_or("");
                            if defs.len() == 1 {
                                defs.clone()
                            } else {
                                defs.iter()
                                    .copied()
                                    .filter(|&d| {
                                        impls.get(&sources[d].0).is_some_and(|t| t.contains(ty))
                                    })
                                    .collect()
                            }
                        } else if same_file.is_empty() {
                            let dir = |f: &str| {
                                std::path::Path::new(f)
                                    .parent()
                                    .map(std::path::Path::to_path_buf)
                            };
                            let same_dir: Vec<usize> = defs
                                .iter()
                                .copied()
                                .filter(|&d| dir(&sources[d].0) == dir(file))
                                .collect();
                            if same_dir.is_empty() {
                                defs.clone()
                            } else {
                                same_dir
                            }
                        } else {
                            same_file
                        };
                        if reached.is_empty() {
                            continue;
                        }
                        let args = call_arguments(&body[callee.end() + 1..]);
                        for (i, arg) in top_level_items(args).into_iter().enumerate() {
                            if !scan.text(&bindings, callee.start(), arg, own, false) {
                                continue;
                            }
                            for &d in &reached {
                                if let Some(Some(param)) = shapes[d].get(i) {
                                    found_params.push((d, param.clone()));
                                }
                            }
                        }
                    }
                    // A field or a returned value is followed only when the
                    // function fills it from text it reads itself: one filled
                    // from a parameter carries the text only for the callers
                    // that hand it some, and a print reads through the call
                    // for those.
                    let unhanded = Bindings::in_file(body, file);
                    for c in struct_literal.captures_iter(body) {
                        let m = c.get(0).expect("whole");
                        if inside_a_string(body, m.start()) {
                            continue;
                        }
                        let inner = bracketed(&body[m.end()..], '{');
                        for item in top_level_items(inner) {
                            let item = item.trim();
                            let (field, expr) = match item.split_once(':') {
                                Some((f, e)) if !e.starts_with(':') => (f.trim(), e),
                                _ => (item, item),
                            };
                            if cached_regex(r"^[a-z_][a-z0-9_]*$").is_match(field)
                                && scan.text(&unhanded, m.start(), expr, &empty, false)
                            {
                                found_fields.push((
                                    file.clone(),
                                    c[1].to_string(),
                                    field.to_string(),
                                ));
                            }
                        }
                    }
                    // A method is called on a receiver the scan cannot type,
                    // so only a free function is followed by its name.
                    if let Some(name) = function_name(body)
                        && !body[..body.find('{').unwrap_or(0)].contains("self")
                        && scan.returns_the_text(body, &unhanded, &empty)
                    {
                        found_functions.push(name.to_string());
                    }
                }
                let mut grew = false;
                for (d, p) in found_params {
                    grew |= scan.parameters.entry(d).or_default().insert(p);
                }
                for (file, ty, f) in found_fields {
                    grew |= scan.own_fields.entry(file).or_default().insert(f.clone());
                    if ty != "Self" {
                        grew |= scan.typed_fields.entry(ty).or_default().insert(f);
                    }
                }
                for f in found_functions {
                    grew |= scan.functions.insert(f);
                }
                if !grew {
                    return scan;
                }
            }
        }

        /// Whether `body`, whose function `own` parameters are handed the
        /// text, can print it at all, a cheap test that skips most bodies.
        fn mentions(&self, body: &str, file: &str, own: &BTreeSet<String>) -> bool {
            !own.is_empty()
                || self.is_field(body, body, file)
                || self.calls_a_returning_function(body)
                || match self.kind {
                    Printed::Credential => {
                        yields_a_secret(body)
                            || cached_regex(r#"(?:var|var_os|env_var)\s*\(\s*""#).is_match(body)
                    }
                    Printed::RenderedUrl => renders_a_url(body),
                }
        }

        /// Whether `text`, from `body` in the source `file`, reads one of the
        /// [`fields`](Self::fields) as a field (`cfg.token`), one of the
        /// [`own_fields`](Self::own_fields) of `file` as `self.<field>`, or
        /// one of the [`typed_fields`](Self::typed_fields) of a type `body`
        /// names, its `//` comment lines left out.
        fn is_field(&self, text: &str, body: &str, file: &str) -> bool {
            let reads = |names: &BTreeSet<String>, prefix: &str| {
                !names.is_empty() && {
                    let alternatives = names.iter().cloned().collect::<Vec<_>>().join("|");
                    matches_outside_comments(
                        cached_regex(format!(r"{prefix}\.({alternatives})\b(?:[^(]|$)")),
                        text,
                    )
                }
            };
            reads(&self.fields, "")
                || self
                    .own_fields
                    .get(file)
                    .is_some_and(|own| reads(own, r"\bself"))
                || self.typed_fields.iter().any(|(ty, fields)| {
                    cached_regex(format!(r"\b{ty}\b")).is_match(body) && reads(fields, "")
                })
        }

        /// Whether `value` calls a function that returns the text.
        fn calls_a_returning_function(&self, value: &str) -> bool {
            if self.functions.is_empty() {
                return false;
            }
            let alternatives = self.functions.iter().cloned().collect::<Vec<_>>().join("|");
            cached_regex(format!(r"(?:^|[^\w.])(?:{alternatives})\s*\(")).is_match(value)
        }

        /// Whether a call of `callee` prints no part of what its arguments
        /// carry: the URL printers (`display_url` and its twin for a URL as
        /// written, `display_written_url`, keep a URL's path and are each a
        /// print of their own, [`prints`](Self::prints)), the secret
        /// renderers, `non_blank_token` and the redactors (`redact`,
        /// `redact_*`), whose output is what may be printed. For a rendered
        /// URL, `url_file_name` too, which cuts the query a token is templated into; a credential
        /// URL such as a webhook holds its secret in the path, so there it
        /// hides nothing.
        fn hides(&self, callee: &str) -> bool {
            (self.kind == Printed::RenderedUrl && callee == "url_file_name")
                || matches!(
                    callee,
                    "display_secret_url" | "display_url" | "display_written_url"
                )
                || callee.starts_with("redact")
                || SECRET_RENDERERS
                    .iter()
                    .any(|c| c.trim_end_matches('(') == callee)
                || callee == "non_blank_token"
        }

        /// Whether the expression `root` (with its [`value_part`] `value`)
        /// is the result of a call that yields the text.
        fn yields(&self, root: &str, value: &str) -> bool {
            self.calls_a_returning_function(value)
                || match self.kind {
                    Printed::Credential => {
                        yields_a_secret(value) || reads_a_credential_variable(root)
                    }
                    Printed::RenderedUrl => renders_a_url(root),
                }
        }

        /// Whether the path `whole` reads the text in a form that prints
        /// none of it: a [`NOT_TEXT`] reading, and for a rendered URL its
        /// [`display`](anodizer_core::http::RenderedUrl::display).
        fn hidden(&self, whole: &str) -> bool {
            cached_regex(NOT_TEXT).is_match(whole)
                || (self.kind == Printed::RenderedUrl && whole.ends_with(".display()"))
        }

        /// Whether `expr`, read at offset `at` of the body `bindings`
        /// indexes, is the text: a field in [`fields`](Self::fields), the
        /// result of a call that [`yields`](Self::yields) it, a `format!`,
        /// `vec!` or sum that holds it, the argument of any other call but
        /// one that [`hides`](Self::hides) it, a variable bound from any of
        /// those, or filled with one by a `push`, `push_str`, `insert`,
        /// `extend` or `+=`, followed back through every binding, or a
        /// parameter in `params`. A [`hidden`](Self::hidden) reading of
        /// one is not.
        fn value(
            &self,
            bindings: &Bindings<'_>,
            at: usize,
            expr: &str,
            params: &BTreeSet<String>,
        ) -> bool {
            self.text(bindings, at, expr, params, true)
        }

        /// [`value`](Self::value), reading through the arguments of a call
        /// only when `through_calls`. A print shows what a call it makes
        /// returns, so a print reads through calls; a value handed to a
        /// parameter, stored in a field or returned is the text only when it
        /// is the text itself, a constructor or a move of it, since a value a
        /// call computes from the text is another value.
        fn text(
            &self,
            bindings: &Bindings<'_>,
            at: usize,
            expr: &str,
            params: &BTreeSet<String>,
            through_calls: bool,
        ) -> bool {
            let key = (at, format!("{through_calls}{}", expr.trim()));
            if let Some(answer) = bindings.answers.borrow().get(&key) {
                return *answer;
            }
            bindings.answers.borrow_mut().insert(key.clone(), false);
            let answer = self.text_uncached(bindings, at, expr, params, through_calls);
            bindings.answers.borrow_mut().insert(key, answer);
            answer
        }

        /// [`text`](Self::text) without the answers already given.
        fn text_uncached(
            &self,
            bindings: &Bindings<'_>,
            at: usize,
            expr: &str,
            params: &BTreeSet<String>,
            through_calls: bool,
        ) -> bool {
            let root = without_references(expr);
            if root.is_empty() {
                return false;
            }
            if let Some(m) = cached_regex(r"^(?:[a-z_][a-z0-9_]*::)*([a-z_][a-z0-9_]*)!\s*([(\[{])")
                .captures(root)
            {
                let open = m[2].chars().next().expect("bracket");
                let inner = bracketed(&root[m.get(0).expect("whole").end()..], open);
                let parts: Vec<String> = if matches!(&m[1], "format" | "format_args") {
                    printed_expressions(inner)
                } else {
                    top_level_items(inner)
                        .into_iter()
                        .map(str::to_string)
                        .collect()
                };
                return parts
                    .iter()
                    .any(|e| self.text(bindings, at, e, params, through_calls));
            }
            let operands = sum_operands(root);
            if operands.len() > 1 {
                return operands
                    .iter()
                    .any(|e| self.text(bindings, at, e, params, through_calls));
            }
            let value = value_part(root);
            if cached_regex(NOT_TEXT).is_match(value.trim()) {
                return false;
            }
            if self.yields(root, &value) {
                return true;
            }
            if let Some(c) = cached_regex(
                r"^(?:[A-Za-z_][A-Za-z0-9_]*::)*([A-Za-z_][A-Za-z0-9_]*)\s*(?:::<[^()]*>)?\s*\(",
            )
            .captures(root)
            {
                let callee = &c[1];
                let holds_its_argument = callee.starts_with(|c: char| c.is_ascii_uppercase())
                    || VALUE_MOVES
                        .iter()
                        .any(|m| m.trim_start_matches("::") == callee);
                if self.hides(callee) || !(through_calls || holds_its_argument) {
                    return false;
                }
                let args = call_arguments(&root[c.get(0).expect("whole").end()..]);
                return top_level_items(args)
                    .iter()
                    .any(|a| self.text(bindings, at, a, params, through_calls));
            }
            let value: String = value.split_whitespace().collect();
            let path = cached_regex(
                r"^([a-z_][a-z0-9_]*)(?:\.[a-z_][a-z0-9_]*(?:\(\))?|\.[0-9]+)*".to_string(),
            );
            let Some(found) = path.captures(&value) else {
                return false;
            };
            let (whole, head) = (&found[0], &found[1]);
            if value[whole.len()..].starts_with(['(', '!', ':']) || self.hidden(whole) {
                return false;
            }
            if self.is_field(whole, bindings.body, bindings.file) {
                return true;
            }
            let bound = bindings.bound(at, head);
            let since = bound.as_ref().map_or(0, |(start, _)| *start);
            if self.filled(bindings, since, at, head, params) {
                return true;
            }
            match bound {
                Some((start, expr)) => self.text(bindings, start, &expr, params, through_calls),
                None => params.contains(head),
            }
        }

        /// Whether the collection or string `head` is filled with the text
        /// between offsets `since` and `at` of the body: a `push`,
        /// `push_str`, `push_back`, `insert`, `extend`, `append` or `+=`
        /// whose argument is the text.
        fn filled(
            &self,
            bindings: &Bindings<'_>,
            since: usize,
            at: usize,
            head: &str,
            params: &BTreeSet<String>,
        ) -> bool {
            let window = &bindings.body[since..at];
            if !window.contains(head) {
                return false;
            }
            let fill = cached_regex(format!(
                r"\b{}\s*(?:\.\s*(?:push|push_str|push_back|push_front|insert|extend|append)\s*\(|\+=)",
                regex::escape(head)
            ));
            fill.find_iter(window).any(|m| {
                let rest = &bindings.body[since + m.end()..];
                let args = if m.as_str().ends_with('(') {
                    call_arguments(rest)
                } else {
                    &rest[..rest.find(';').unwrap_or(rest.len())]
                };
                // Asked at the fill's start, before the text it reads.
                top_level_items(args)
                    .iter()
                    .any(|a| self.text(bindings, since + m.start(), a, params, false))
            })
        }

        /// Whether the function `body` returns the text, from a `return` or
        /// its tail expression.
        fn returns_the_text(
            &self,
            body: &str,
            bindings: &Bindings<'_>,
            params: &BTreeSet<String>,
        ) -> bool {
            let Some(open) = body.find('{') else {
                return false;
            };
            // Only a function returning text can return the text: a `bool`,
            // a count or a unit result carries none of it.
            let Some((_, returned)) = body[..open].split_once("->") else {
                return false;
            };
            if !cached_regex(r"\b(?:String|str|Cow|RenderedUrl|Url)\b").is_match(returned) {
                return false;
            }
            let returns = cached_regex(r"\breturn\s+([^;]+);");
            if returns.captures_iter(body).any(|c| {
                let m = c.get(1).expect("value");
                self.text(bindings, m.start(), m.as_str(), params, false)
            }) {
                return true;
            }
            let Some(end) = body.rfind('}') else {
                return false;
            };
            let start = statement_start(body, end);
            let tail = body[start..end].trim();
            !tail.is_empty() && self.text(bindings, end, tail, params, false)
        }

        /// Each place in `body` that prints the text ([`value`](Self::value)):
        /// an argument of a [`PRINT_MACROS`] macro, of a [`PRINT_METHODS`]
        /// call (a closure's body for a closure argument), the label of a
        /// [`PRINT_LABELS`] call, and the argument of `display_url`, which
        /// keeps the path a webhook URL holds its secret in and a template
        /// can render a token into. `params` are the parameters a caller
        /// hands it. A line carrying [`NOT_A_CREDENTIAL_MARKER`], or under a
        /// comment line carrying it, is left out.
        fn prints(&self, body: &str, file: &str, params: &BTreeSet<String>) -> Vec<FoundPrint> {
            if !self.mentions(body, file, params) {
                return Vec::new();
            }
            let bindings = Bindings::in_file(body, file);
            let comments = crate::test_helpers::test_sources::comment_spans(body);
            let mut out = Vec::new();
            let mut report = |open: usize, sink: &str, expr: &str| {
                if !self.value(&bindings, open, expr, params) {
                    return;
                }
                let needle = expr.trim();
                // The first whole spelling of the expression inside the
                // call's arguments and outside a string literal, so `asset`
                // is not found inside `"… asset '{}'"` and `key` is not
                // found in a later `key_id`.
                let span = call_arguments(&body[open..]);
                let ident = |c: char| c.is_alphanumeric() || c == '_';
                let whole = |i: &usize| {
                    !span[..*i].ends_with(ident) && !span[i + needle.len()..].starts_with(ident)
                };
                let in_code = |i: &usize| {
                    let before = &span[..*i];
                    before.matches('"').count() % 2 == before.matches("\\\"").count() % 2
                };
                let at = span
                    .match_indices(needle)
                    .map(|(i, _)| i)
                    .find(|i| whole(i) && in_code(i))
                    .or_else(|| span.find(&format!("{{{needle}")))
                    .map_or(open, |i| open + i);
                let line_start = body[..at].rfind('\n').map_or(0, |i| i + 1);
                let line_end = body[at..].find('\n').map_or(body.len(), |i| at + i);
                let line = body[line_start..line_end].trim();
                let above_end = line_start.saturating_sub(1);
                let above_start = body[..above_end].rfind('\n').map_or(0, |i| i + 1);
                let above = body[above_start..above_end].trim();
                if marked_in_a_comment(body, &comments, line_start..line_end)
                    || (above.starts_with("//")
                        && marked_in_a_comment(body, &comments, above_start..above_end))
                {
                    return;
                }
                out.push(FoundPrint {
                    line: line.to_string(),
                    print: format!(
                        "{sink}: {}",
                        expr.split_whitespace().collect::<Vec<_>>().join(" ")
                    ),
                });
            };
            for m in cached_regex(PRINT_MACROS).captures_iter(body) {
                let open = m.get(0).expect("whole").end();
                let name = &m[1];
                for expr in macro_printed_expressions(name, call_arguments(&body[open..])) {
                    report(open, &format!("{name}!"), &expr);
                }
            }
            for m in cached_regex(PRINT_METHODS).captures_iter(body) {
                let open = m.get(0).expect("whole").end();
                let name = &m[1];
                for item in top_level_items(call_arguments(&body[open..])) {
                    let expr = cached_regex(r"^\s*(?:move\s+)?\|[^|]*\|\s*")
                        .find(item)
                        .map_or(item, |c| &item[c.end()..]);
                    report(open, &format!(".{name}("), expr);
                }
            }
            for m in cached_regex(PRINT_LABELS).captures_iter(body) {
                let open = m.get(0).expect("whole").end();
                if let Some(label) = top_level_items(call_arguments(&body[open..])).first() {
                    report(open, &format!("{}(", &m[1]), label);
                }
            }
            for m in cached_regex(PRINT_MESSAGE_CLOSURES).find_iter(body) {
                let open = m.end();
                let args = call_arguments(&body[open..]);
                let Some(last) = top_level_items(args).last().copied() else {
                    continue;
                };
                let Some(params) = cached_regex(r"^\s*(?:move\s+)?\|[^|]*\|\s*").find(last) else {
                    continue;
                };
                let closure = &last[params.end()..];
                let start = open + (last.as_ptr() as usize - args.as_ptr() as usize) + params.end();
                let (tail, at) = match closure.strip_prefix('{') {
                    Some(block) => {
                        let block = bracketed(block, '{');
                        let cut = top_level_statement_end(block);
                        (&block[cut..], start + 1 + cut)
                    }
                    None => (closure, start),
                };
                report(at, "error message", tail);
            }
            for printer in ["display_url(", "display_written_url("] {
                for (idx, _) in body.match_indices(printer) {
                    if !is_whole_call(body, idx, printer) || body[..idx].ends_with("fn ") {
                        continue;
                    }
                    let open = idx + printer.len();
                    report(open, printer, call_arguments(&body[open..]));
                }
            }
            out.sort();
            out.dedup();
            out
        }
    }

    /// The variables `args` reads, each with whether it is read as a
    /// projection (followed by a `.` or called: `raw.trim()`, `pair.0`,
    /// `pick()`). A macro (`m!`), the head of a path (`a::b`), a field name
    /// after a `.` and a parameter of a closure written in `args`
    /// (`.filter(|s| !s.is_empty())`, whose `s` is the closure's own) are
    /// left out.
    fn argument_variables(args: &str) -> Vec<(String, bool)> {
        let word = cached_regex(r"\b[a-z_][a-z0-9_]*\b");
        let closure_params: BTreeSet<&str> = cached_regex(CLOSURE_SHAPE)
            .captures_iter(args)
            .filter(|c| {
                let whole = c.get(0).expect("whole match");
                opens_closure(args, whole.start(), whole.end())
            })
            .flat_map(|c| word.find_iter(c.get(1).expect("params").as_str()))
            .map(|w| w.as_str())
            .collect();
        let ident = cached_regex(r"(?:^|[^\w.:])([a-z_][a-z0-9_]*)");
        let mut out = Vec::new();
        for cap in ident.captures_iter(args) {
            let end = cap.get(0).expect("whole match").end();
            let next = args[end..].chars().next();
            let skip = next.is_some_and(|c| matches!(c, '!' | ':'));
            if !skip && !closure_params.contains(&cap[1]) {
                out.push((cap[1].to_string(), matches!(next, Some('.' | '('))));
            }
        }
        out
    }

    /// The path calls whose value is the value of their argument:
    /// `std::mem::take(&mut cfg.webhook_url)`, `mem::replace(…)`,
    /// `String::from(…)`.
    const VALUE_MOVES: &[&str] = &["::take", "::replace", "::from"];

    /// The part of an expression that can be its value: `expr` with the
    /// arguments of every function, method and macro call taken out, so
    /// `cfg.webhook_url.as_deref()` and `(cfg.webhook_url.clone(), 1)` keep
    /// the field while `client.get(url).bearer_auth(&cfg.token)` and
    /// `list.iter().filter(|c| c.token.is_some())` lose it. A constructor
    /// (`Some(…)`, `Holder(…)`), a tuple, a struct literal and a call in
    /// [`VALUE_MOVES`] keep theirs.
    fn value_part(expr: &str) -> String {
        let mut out = String::with_capacity(expr.len());
        let mut rest = expr;
        while let Some(open) = rest.find('(') {
            let head = &rest[..open];
            let callee: String = head
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let moves_its_argument = VALUE_MOVES.iter().any(|m| head.ends_with(m));
            let is_call = !moves_its_argument
                && (head.ends_with('!')
                    || callee
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_lowercase() || c == '_'));
            out.push_str(head);
            out.push('(');
            rest = &rest[open + 1..];
            if is_call {
                rest = &rest[call_arguments(rest).len()..];
            }
        }
        out.push_str(rest);
        out
    }

    /// The shapes that bind a variable, each with its pattern group (the
    /// variables it binds) and, where it has one, its expression group.
    const BINDING_SHAPES: &[(&str, &str)] = &[
        (
            "let",
            r"\blet\s+(?:mut\s+)?([a-z_][a-z0-9_]*)\s*(?::[^=;]+)?=([^;]*)",
        ),
        (
            "tuple",
            r"\blet\s+(?:mut\s+)?\(([^()=;]*)\)\s*(?::[^=;]+)?=([^;]*)",
        ),
        ("if let", r"\b(?:if|while)\s+let\s+([^=;]*)=([^{;]*)\{"),
        ("for", r"\bfor\s+([^;{]*)\bin\b([^{;]*)\{"),
        (
            "arm",
            r"\b(?:Some|Ok)\(\s*(?:ref\s+)?(?:mut\s+)?([a-z_][a-z0-9_]*)\s*\)\s*(?:if\b[^{};]*?)?=>",
        ),
        ("let pattern", r"\blet\s+([A-Z][^=;]*)=([^;]*)"),
        (
            "array",
            r"\blet\s+(?:mut\s+)?\[([^\[\]=;]*)\]\s*(?::[^=;]+)?=([^;]*)",
        ),
        (
            "assign",
            r"(?:^|[;{}])\s*([a-z_][a-z0-9_]*)\s*=([^=;>][^;]*)",
        ),
        ("at arm", r"\b([a-z_][a-z0-9_]*)\s*@\s*[^=;{}]*?=>"),
        (
            "tuple arm",
            r"\(((?:[^();{}]|\([^();{}]*\))*,(?:[^();{}]|\([^();{}]*\))*)\)\s*(?:if\b[^{};]*?)?=>",
        ),
        ("closure", CLOSURE_SHAPE),
    ];

    /// The field a struct pattern binds `ident` from: `token` for
    /// `Holder { token: t, .. }` and for the shorthand `Holder { token, .. }`.
    fn struct_field<'p>(pattern: &'p str, ident: &str) -> Option<&'p str> {
        let inner = &pattern[pattern.find('{')? + 1..pattern.rfind('}')?];
        top_level_items(inner).into_iter().find_map(|item| {
            let (field, alias) = match item.split_once(':') {
                Some((f, a)) => (f.trim(), a.trim()),
                None => (item.trim(), item.trim()),
            };
            let alias = alias
                .trim_start_matches("ref ")
                .trim_start_matches("mut ")
                .trim();
            (alias == ident).then_some(field)
        })
    }

    /// The element of the tuple expression `expr` at the position `ident`
    /// holds in the tuple pattern `pattern` (the text inside its outer
    /// parentheses), so `(Some(u), _)` under `match (cfg.token, n)` binds `u`
    /// from `cfg.token`. An expression that is no tuple literal is returned
    /// whole.
    fn tuple_element<'e>(pattern: &str, expr: &'e str, ident: &str) -> Option<&'e str> {
        let word = cached_regex(r"\b[a-z_][a-z0-9_]*\b");
        let position = top_level_items(pattern)
            .iter()
            .position(|p| word.find_iter(p).any(|w| w.as_str() == ident))?;
        let element = expr
            .trim()
            .strip_prefix('(')
            .and_then(|t| t.strip_suffix(')'))
            .map(top_level_items)
            .filter(|items| items.len() > 1)
            .and_then(|items| items.get(position).copied());
        Some(element.unwrap_or(expr))
    }

    /// A closure's parameter list. It holds no `.`, `=`, `!`, quote or line
    /// break, so the text between a closure and a later `||` is no binding.
    const CLOSURE_SHAPE: &str = r#"\|([^|;{}.=!"\n]*)\|"#;

    /// One binding found in a function body.
    struct Binding {
        kind: &'static str,
        start: usize,
        end: usize,
        names: BTreeSet<String>,
        expression: Option<(usize, usize)>,
    }

    /// Every binding of a function body, read once so each variable lookup
    /// is a search of this list.
    struct Bindings<'a> {
        body: &'a str,
        /// The source file the body sits in, empty when the scan reads no
        /// file ([`PrintScan`] reads a struct's own fields per file).
        file: &'a str,
        all: Vec<Binding>,
        /// What [`PrintScan::value`] answered for each `(offset, expression)`
        /// asked of this body, `false` while the question is open, so a
        /// binding read by many later ones is followed once and a cycle
        /// ends.
        answers: std::cell::RefCell<BTreeMap<(usize, String), bool>>,
    }

    impl<'a> Bindings<'a> {
        /// [`new`](Self::new) for a body of the source `file`.
        fn in_file(body: &'a str, file: &'a str) -> Self {
            Self {
                file,
                ..Self::new(body)
            }
        }

        fn new(body: &'a str) -> Self {
            let word = cached_regex(r"\b[a-z_][a-z0-9_]*\b".to_string());
            // A struct pattern's `field:` names the field; the binding follows it.
            let field_label = cached_regex(r"\b[a-z_][a-z0-9_]*\s*:([^:]|$)".to_string());
            let mut all = Vec::new();
            for (kind, pattern) in BINDING_SHAPES {
                let shape = cached_regex(pattern.to_string());
                let mut from = 0;
                while let Some(c) = shape.captures_at(body, from) {
                    let whole = c.get(0).expect("whole match");
                    // `if let Some(t) =` is read by the `if let` shape.
                    let before = body[..whole.start()].trim_end();
                    let in_if = *kind == "let pattern"
                        && (before.ends_with(" if") || before.ends_with(" while"));
                    let names = c
                        .get(1)
                        .filter(|_| {
                            *kind != "closure" || opens_closure(body, whole.start(), whole.end())
                        })
                        .map(|g| {
                            let pattern = if g.as_str().contains('{') {
                                field_label.replace_all(g.as_str(), "$1")
                            } else {
                                Cow::Borrowed(g.as_str())
                            };
                            word.find_iter(&pattern)
                                .map(|w| w.as_str().to_string())
                                .collect::<Vec<_>>()
                        })
                        .into_iter()
                        .flatten()
                        .filter(|_| !in_if)
                        .collect();
                    all.push(Binding {
                        kind,
                        start: whole.start(),
                        end: whole.end(),
                        names,
                        expression: c.get(2).map(|g| (g.start(), g.end())),
                    });
                    from = whole.start()
                        + body[whole.start()..]
                            .chars()
                            .next()
                            .map_or(1, char::len_utf8);
                }
            }
            all.sort_by_key(|b| b.start);
            Self {
                body,
                file: "",
                all,
                answers: std::cell::RefCell::new(BTreeMap::new()),
            }
        }

        /// The last binding of the variable `ident` before offset `at`, as
        /// the offset it starts at and the expression it binds: a `let`, a
        /// `let Some(ident) = … else` (the text before the `else`), an
        /// `if let` or `while let`, a `for` pattern, a match arm
        /// `Some(ident) =>`, `Some(ref ident) =>` or `Some(ident) if … =>`
        /// (the scrutinee of the `match` the arm belongs to), a tuple arm
        /// `(Some(ident), _) =>` (the scrutinee's element at that position),
        /// a struct pattern `Holder { field: ident, .. }` (the expression's
        /// `field`), an array pattern `let [ident] = [...]` (the array), an
        /// assignment `ident = …;` after a deferred `let ident;`, an `@`
        /// binding `ident @ Some(_) =>` (the scrutinee), or a closure
        /// parameter (the statement text before the
        /// closure, or for a closure stored with `let r = |v| …` the
        /// arguments of every later call `r(…)`). A `let` whose expression
        /// runs past `at` binds the part before it.
        fn bound(&self, at: usize, ident: &str) -> Option<(usize, Cow<'a, str>)> {
            let body = self.body;
            let found = self.all.iter().rev().find(|b| {
                b.start < at
                    && b.names.contains(ident)
                    && match b.kind {
                        "let" | "tuple" | "let pattern" | "array" | "assign" => {
                            b.expression.is_some_and(|(s, _)| s <= at)
                        }
                        _ => b.end <= at,
                    }
            })?;
            let start = found.start;
            let pattern_and_expr = || {
                let (s, e) = found.expression?;
                Some((&body[start..s], &body[s..e.min(at.max(s))]))
            };
            // A struct pattern binds the field it names: `cfg.token` for
            // `let Holder { token: t, .. } = cfg`.
            let with_field = |pattern: &str, expr: &'a str| match struct_field(pattern, ident) {
                Some(field) if pattern.contains('{') => {
                    Cow::Owned(format!("{}.{field}", expr.trim()))
                }
                _ => Cow::Borrowed(expr),
            };
            match found.kind {
                "tuple" => {
                    let (pattern, expr) = pattern_and_expr()?;
                    let pattern = &pattern[pattern.find('(')? + 1..pattern.rfind(')')?];
                    Some((start, Cow::Borrowed(tuple_element(pattern, expr, ident)?)))
                }
                "let pattern" | "if let" => {
                    let (pattern, expr) = pattern_and_expr()?;
                    // `let Some(t) = cfg.token.as_deref() else { … }` binds
                    // the text before its `else`, and a `let` in a chain
                    // (`a && let Some(t) = x {`) the text before its block.
                    let expr = match [" else", "{"].iter().filter_map(|w| expr.find(w)).min() {
                        Some(i) if found.kind == "let pattern" => &expr[..i],
                        _ => expr,
                    };
                    Some((start, with_field(pattern, expr)))
                }
                "arm" | "at arm" | "tuple arm" => {
                    let brace = enclosing_brace(body, start)?;
                    let head = &body[statement_start(body, brace)..brace];
                    let scrutinee = &head[head.rfind("match ")? + "match ".len()..];
                    if found.kind != "tuple arm" {
                        return Some((start, Cow::Borrowed(scrutinee)));
                    }
                    let pattern = &body[start + 1..found.end];
                    let pattern = &pattern[..pattern.rfind(')')?];
                    Some((
                        start,
                        Cow::Borrowed(tuple_element(pattern, scrutinee, ident)?),
                    ))
                }
                "closure" => {
                    let statement = &body[statement_start(body, start)..start];
                    // A closure handed to `render_secret` is its renderer: the
                    // template it receives is the credential, already labelled.
                    if statement.contains("render_secret") {
                        return Some((start, Cow::Borrowed("")));
                    }
                    // A closure stored in a variable (`let r = |v| …`) is
                    // handed its parameters by the calls of that variable.
                    let stored = cached_regex(
                        r"^\s*let\s+(?:mut\s+)?([a-z_][a-z0-9_]*)\s*(?::[^=]+)?=\s*(?:move\s+)?$"
                            .to_string(),
                    );
                    let Some(name) = stored.captures(statement).map(|c| c[1].to_string()) else {
                        return Some((start, Cow::Borrowed(statement)));
                    };
                    let calls = cached_regex(format!(r"(?:^|[^\w.]){}\(", regex::escape(&name)));
                    let arguments: Vec<&str> = calls
                        .find_iter(&body[found.end..])
                        .map(|m| call_arguments(&body[found.end + m.end()..]))
                        .collect();
                    Some((start, Cow::Owned(arguments.join(", "))))
                }
                _ => found
                    .expression
                    .map(|(s, e)| (start, Cow::Borrowed(&body[s..e.min(at.max(s))]))),
            }
        }
    }

    /// Whether the `|…|` at `start..end` of `text` is a closure's parameter
    /// list: its `|` opens an argument, a binding or a block (after `(`,
    /// `,`, `=`, `{`, `move` or the start of the text) and neither `|` is
    /// half of a `||`, so the operands of a logical or bind nothing.
    fn opens_closure(text: &str, start: usize, end: usize) -> bool {
        let before = text[..start].trim_end();
        let opens =
            before.is_empty() || before.ends_with(['(', ',', '=', '{']) || before.ends_with("move");
        opens && !text[..start].ends_with('|') && !text[end..].starts_with('|')
    }

    /// The offset just past the last `;`, `{` or `}` before `at` in `body`
    /// outside a string literal, where the statement holding `at` begins.
    pub(super) fn statement_start(body: &str, at: usize) -> usize {
        let mut start = 0;
        let mut in_str = false;
        let mut prev = '\0';
        for (i, c) in body[..at].char_indices() {
            match c {
                '"' if prev != '\\' => in_str = !in_str,
                ';' | '{' | '}' if !in_str => start = i + 1,
                _ => {}
            }
            prev = c;
        }
        start
    }

    /// The offset of the `{` that opens the block holding offset `at`.
    fn enclosing_brace(body: &str, at: usize) -> Option<usize> {
        let mut depth = 0usize;
        for (i, c) in body[..at].char_indices().rev() {
            match c {
                '}' => depth += 1,
                '{' if depth == 0 => return Some(i),
                '{' => depth -= 1,
                _ => {}
            }
        }
        None
    }

    /// Every `Struct.field` of the config structs whose name matches
    /// [`CREDENTIAL_NAME`], read from `crates/core/src/config/**` and
    /// `crates/core/src/signing.rs`.
    fn credential_named_fields() -> BTreeSet<String> {
        config_fields_named(CREDENTIAL_NAME)
    }

    /// Every `pub` field of a config struct (`crates/core/src/config/`,
    /// `signing.rs`) whose name matches `pattern`, as `Struct.field`.
    fn config_fields_named(pattern: &str) -> BTreeSet<String> {
        let core = workspace_crate_dirs()
            .into_iter()
            .find(|d| d.ends_with("core"))
            .expect("the core crate");
        let (config, signing) = (core.join("src/config"), core.join("src/signing.rs"));
        let name = cached_regex(pattern);
        let field = cached_regex(r"^\s*pub ([a-z_0-9]+)\s*:");
        let strukt = cached_regex(r"^pub struct ([A-Za-z0-9_]+)");
        let mut out = BTreeSet::new();
        for source in production_corpus()
            .iter()
            .filter(|s| s.path.starts_with(&config) || s.path == signing)
        {
            let mut current = String::new();
            for line in source.text.lines() {
                if let Some(cap) = strukt.captures(line) {
                    current = cap[1].to_string();
                } else if let Some(cap) = field.captures(line)
                    && name.is_match(&cap[1])
                {
                    out.insert(format!("{current}.{}", &cap[1]));
                }
            }
        }
        out
    }

    /// The name endings of a field that holds a URL whatever its doc says:
    /// a registry, a repository, a documentation or homepage link, a source,
    /// a bug tracker, a changelog page or a `Referer` header.
    const URL_NAME_ENDINGS: &[&str] = &[
        "_url",
        "url",
        "endpoint",
        "registry",
        "repository",
        "documentation",
        "homepage",
        "source",
        "_repo",
        "bugs",
        "changelog",
        "referer",
    ];

    /// Every `Struct.field` of the config whose type holds a `String` and
    /// whose value reads as a URL: its doc comment holds `://` or names a
    /// URL as a word (`URL`, `url`, `URLs`), the body of its
    /// `#[serde(default = "…")]` function holds `://`, or its name ends the
    /// way a URL field's name does ([`URL_NAME_ENDINGS`]).
    fn config_fields_valued_as_url() -> BTreeSet<String> {
        let core = workspace_crate_dirs()
            .into_iter()
            .find(|d| d.ends_with("core"))
            .expect("the core crate");
        let (config, signing) = (core.join("src/config"), core.join("src/signing.rs"));
        production_corpus()
            .iter()
            .filter(|s| s.path.starts_with(&config) || s.path == signing)
            .flat_map(|source| url_valued_fields_in(&source.text, &source.bodies))
            .collect()
    }

    /// [`config_fields_valued_as_url`] over one source: its text and its
    /// function bodies, where a `serde(default)` function is looked up.
    fn url_valued_fields_in(text: &str, bodies: &[String]) -> BTreeSet<String> {
        let field = cached_regex(r"^\s*pub ([a-z_0-9]+)\s*:\s*(.+)$");
        let strukt = cached_regex(r"^pub struct ([A-Za-z0-9_]+)");
        let default_fn = cached_regex(r#"default\s*=\s*"([A-Za-z0-9_:]+)""#);
        let url_word = cached_regex(r"\b(?:URL|url)s?\b");
        // A string, a list of strings or a map to strings, optional or not:
        // each element of a list or each value of a map is a URL as much as a
        // single string is.
        let string_type = cached_regex(
            r"^(?:Option<\s*)?(?:String|Vec<\s*String\s*>|[\w:]*(?:HashMap|BTreeMap|IndexMap)<\s*String\s*,\s*String\s*>)(?:\s*>)?,?$",
        );
        let default_holds_a_url = |name: &str| {
            let name = name.rsplit("::").next().unwrap_or(name);
            bodies
                .iter()
                .any(|b| b.contains(&format!("fn {name}(")) && b.contains("://"))
        };
        let mut out = BTreeSet::new();
        let mut current = String::new();
        let mut above: Vec<&str> = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim_start();
            if let Some(cap) = strukt.captures(line) {
                current = cap[1].to_string();
                above.clear();
            } else if trimmed.starts_with("///") || trimmed.starts_with("#[") {
                above.push(trimmed);
            } else {
                if let Some(cap) = field.captures(line)
                    && string_type.is_match(cap[2].trim())
                    && (URL_NAME_ENDINGS.iter().any(|end| cap[1].ends_with(end))
                        || above.iter().any(|l| {
                            (l.starts_with("///") && (l.contains("://") || url_word.is_match(l)))
                                || default_fn
                                    .captures(l)
                                    .is_some_and(|d| default_holds_a_url(&d[1]))
                        }))
                {
                    out.insert(format!("{current}.{}", &cap[1]));
                }
                above.clear();
            }
        }
        out
    }

    #[test]
    fn a_url_valued_field_is_found_by_its_doc_its_default_or_its_name() {
        let text = "pub struct Mirror {\n    /// The download URL.\n    pub mirror: Option<String>,\n    \
                    /// Where the release is fetched, as `https://host/path`.\n    pub fetch: String,\n    \
                    #[serde(default = \"default_base\")]\n    pub base: String,\n    \
                    /// A bug tracker.\n    pub bugs: Option<String>,\n    \
                    pub changelog: Option<String>,\n    pub source: String,\n    \
                    pub docs_repo: Option<String>,\n    \
                    /// The display name, passed through urlencode.\n    pub name: String,\n    \
                    /// The number of URLs.\n    pub count: u32,\n    \
                    /// The fallback locations, each a URL.\n    pub mirrors: Option<Vec<String>>,\n    \
                    /// Extra URLs to try.\n    pub extra: Vec<String>,\n    \
                    /// A URL per platform.\n    pub per_os: Option<HashMap<String, String>>,\n    \
                    /// The tags, by URL count.\n    pub tags: Vec<u32>,\n}\n";
        let bodies = vec!["fn default_base() -> String {\n    \"https://x\".into()\n}".to_string()];
        let found: Vec<String> = url_valued_fields_in(text, &bodies).into_iter().collect();
        assert_eq!(
            found,
            [
                "Mirror.base",
                "Mirror.bugs",
                "Mirror.changelog",
                "Mirror.docs_repo",
                "Mirror.extra",
                "Mirror.fetch",
                "Mirror.mirror",
                "Mirror.mirrors",
                "Mirror.per_os",
                "Mirror.source",
            ]
        );
    }

    /// The labels every production render of a credential passes to
    /// `render_secret`, read from the call sites.
    fn observed_labels() -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let literal = cached_regex(r#"Some\("([^"]+)"\)"#);
        for source in production_corpus() {
            let bodies = &source.bodies;
            let consts = string_consts(&source.items);
            for body in bodies {
                out.extend(secret_labels(body, &consts));
            }
            let path = source.path.to_string_lossy().replace('\\', "/");
            for (file, function) in LABEL_FUNCTIONS {
                if !path.ends_with(file) {
                    continue;
                }
                let body = bodies
                    .iter()
                    .find(|b| b.contains(function))
                    .unwrap_or_else(|| panic!("{file} has no {function}"));
                out.extend(literal.captures_iter(body).map(|c| c[1].to_string()));
            }
        }
        out
    }

    /// The field names [`secret_render_calls`] looks for: the name of every
    /// credential field that no field in [`NOT_A_CREDENTIAL`] shares. A
    /// shared name (`url`, `headers`, `certificate`) is held by the label
    /// comparison alone.
    fn unshared_credential_names() -> BTreeSet<&'static str> {
        let field = |entry: &'static str| entry.split_once('.').expect("Struct.field").1;
        let shared: BTreeSet<&str> = NOT_A_CREDENTIAL.iter().map(|(f, _)| field(f)).collect();
        CREDENTIAL_FIELDS
            .iter()
            .map(|(f, _)| field(f))
            .filter(|name| !shared.contains(name))
            .collect()
    }

    #[test]
    fn a_secret_field_handed_to_a_plain_render_is_reported() {
        let names = BTreeSet::from(["api_key", "password", "token"]);
        let body = "fn f() {\n    let k = render_or_warn(ctx, log, \"api_key\", raw)?;\n    \
                    let t = ctx.render_template(&cfg.repository.token)?;\n    \
                    let p = ctx.render_template_opt(entry.password.as_deref())?;\n    \
                    let q = template::render(&entry.password, &vars)?;\n    \
                    let name = ctx.render_template(&cfg.name)?;\n    \
                    let kind = ctx.render_template(spec.token())?;\n}";
        assert_eq!(
            secret_render_calls(body, &names, &BTreeSet::new()),
            vec![
                "render_or_warn(ctx, log, \"api_key\", raw)".to_string(),
                "render_template(&cfg.repository.token)".to_string(),
                "render_template_opt(entry.password.as_deref())".to_string(),
                "template::render(&entry.password, &vars)".to_string(),
            ]
        );
    }

    /// A plain render handed a variable bound to a credential field is
    /// reported, whichever binding shape holds it, while a variable bound to
    /// another field in the same body is not.
    #[test]
    fn a_secret_field_reached_through_a_variable_is_reported() {
        let names = BTreeSet::from(["webhook_url", "password", "token"]);
        let body = r#"fn f() {
            let url = match (id, token_env) {
                (Some(a), Some(b)) => format!("{a}{b}"),
                _ => match cfg.webhook_url.as_deref() {
                    Some(raw) => ctx.render_template(raw)?,
                    None => return Ok(()),
                },
            };
            let color = match cfg.color.as_deref() {
                Some(raw) => {
                    let rendered = ctx.render_template(raw)?;
                    rendered
                }
                None => None,
            };
            let p = cfg.password.clone();
            ctx.render_template(&p)?;
            if let Some(t) = cfg.repository.token.as_deref() {
                ctx.render_or_warn(t)?;
            }
            cfg.password.as_deref().map(|v| ctx.render_template(v));
            let name = cfg.name.clone();
            ctx.render_template(&name)?;
            let flag = cfg.name.as_deref().unwrap_or_default();
            let set = cfg.password.is_some() || flag || other;
            ctx.render_template(flag)?;
            // the repository.token comment is no binding
            let id = pick(&|s| ctx.render_template(s));
            let k = render_secret("aur.private_key", raw, &|s| ctx.render_template(s))?;
            let t = render_secret(&format!("release.{forge}.token"), raw, &|s| {
                ctx.render_template(s)
            })?;
        }"#;
        assert_eq!(
            secret_render_calls(body, &names, &BTreeSet::new()),
            vec![
                "render_or_warn(t)".to_string(),
                "render_template(raw)".to_string(),
                "render_template(&p)".to_string(),
                "render_template(v)".to_string(),
            ]
        );
    }

    /// A credential reached through a guarded arm, a `ref` binding, a chain
    /// of `let`s, a helper function's parameter, a tuple field, a struct
    /// literal's field or a method called on the binding is reported, and a
    /// helper whose callers hand it no credential is not.
    #[test]
    fn a_credential_reached_through_a_guard_a_ref_a_chain_or_a_helper_is_reported() {
        let names = BTreeSet::from(["webhook_url", "password"]);
        let bodies = [
            r#"fn guarded() {
        match cfg.webhook_url.as_deref() {
            Some(raw) if !raw.is_empty() => ctx.render_template(raw)?,
            _ => {}
        }
    }"#,
            r#"fn by_ref() {
        match cfg.webhook_url {
            Some(ref raw) => ctx.render_template(raw)?,
            None => {}
        }
    }"#,
            r#"fn chained() {
        let raw = cfg.webhook_url.as_deref().unwrap_or_default();
        let hop = raw;
        let again = hop.trim();
        ctx.render_template(again)?;
        let color = cfg.color.clone();
        let shade = color;
        ctx.render_template(&shade)?;
    }"#,
            r#"fn send(ctx: &Context, cfg: &SlackAnnounce) -> Result<()> {
        post(ctx, cfg.webhook_url.as_deref())?;
        let p = cfg.password.clone();
        forward(ctx, &p, |a, b| a + b)?;
        log_name(ctx, &cfg.name);
    }"#,
            r#"fn post(ctx: &Context, url: Option<&str>) -> Result<()> {
        let rendered = ctx.render_template_opt(url)?;
    }"#,
            r#"fn forward<F: Fn(u8, u8) -> u8>(ctx: &Context, secret: &str, f: F) -> Result<()> {
        relay(ctx, secret)
    }"#,
            r#"fn relay(&self, ctx: &Context, value: &str) -> Result<()> {
        ctx.render_template(value)
    }"#,
            r#"fn log_name(ctx: &Context, name: &str) {
        ctx.render_template(name)?;
    }"#,
            r#"fn tupled() {
        let pair = (cfg.webhook_url.clone().unwrap_or_default(), 1);
        ctx.render_template(&pair.0)?;
    }"#,
            r#"fn held() {
        let holder = Holder { url: cfg.webhook_url.clone() };
        ctx.render_template(&holder.url)?;
    }"#,
            r#"fn adapted() {
        let raw = cfg.webhook_url.as_deref();
        ctx.render_template(raw.unwrap_or_default())?;
    }"#,
        ]
        .map(str::to_string);
        assert_eq!(
            credential_render_calls(&bodies, &names),
            vec![
                (0, "render_template(raw)".to_string()),
                (1, "render_template(raw)".to_string()),
                (2, "render_template(again)".to_string()),
                (4, "render_template_opt(url)".to_string()),
                (6, "render_template(value)".to_string()),
                (8, "render_template(&pair.0)".to_string()),
                (9, "render_template(&holder.url)".to_string()),
                (10, "render_template(raw.unwrap_or_default())".to_string()),
            ]
        );
    }

    /// A credential moved out with `mem::take`, destructured from a tuple,
    /// passed to a helper through a method chain or held in a stored closure
    /// is reported, while the other element of the tuple and a closure over
    /// another field are not.
    #[test]
    fn a_credential_moved_destructured_chained_into_a_helper_or_held_in_a_closure_is_reported() {
        let names = BTreeSet::from(["webhook_url", "password"]);
        let bodies = [
            r#"fn taken() {
        let t = std::mem::take(&mut cfg.webhook_url);
        ctx.render_template(t.as_deref().unwrap_or_default())?;
    }"#,
            r#"fn destructured() {
        let (url, n) = (cfg.webhook_url.clone().unwrap_or_default(), cfg.name.clone());
        ctx.render_template(&url)?;
        ctx.render_template(&n)?;
    }"#,
            r#"fn mapped() {
        let raw = cfg.webhook_url.as_ref().map(String::as_str);
        ctx.render_template(raw.unwrap_or(""))?;
    }"#,
            r#"fn chained_caller() {
        let raw = cfg.webhook_url.as_deref();
        relay_chained(ctx, raw.unwrap_or_default())?;
    }"#,
            r#"fn relay_chained(ctx: &Context, url: &str) -> Result<()> {
        ctx.render_template(url)
    }"#,
            r#"fn taken_whole() {
        let t = std::mem::take(&mut cfg.webhook_url).unwrap_or_default();
        ctx.render_template(&t)?;
    }"#,
            r#"fn stored_closure() {
        let pick = || cfg.webhook_url.clone().unwrap_or_default();
        ctx.render_template(&pick())?;
        let shade = || cfg.color.clone().unwrap_or_default();
        ctx.render_template(&shade())?;
    }"#,
        ]
        .map(str::to_string);
        assert_eq!(
            credential_render_calls(&bodies, &names),
            vec![
                (
                    0,
                    "render_template(t.as_deref().unwrap_or_default())".to_string()
                ),
                (1, "render_template(&url)".to_string()),
                (2, "render_template(raw.unwrap_or(\"\"))".to_string()),
                (4, "render_template(url)".to_string()),
                (5, "render_template(&t)".to_string()),
                (6, "render_template(&pick())".to_string()),
            ]
        );
    }

    /// A credential bound by a `let … else`, a tuple match arm, a struct
    /// pattern that renames or names its field, or handed to a closure
    /// stored in a variable that renders its parameter is reported, while
    /// the same shapes over another field are not.
    #[test]
    fn a_credential_bound_by_let_else_a_tuple_arm_a_struct_pattern_or_a_stored_renderer_is_reported()
     {
        let names = BTreeSet::from(["webhook_url", "password"]);
        let bodies = [
            r#"fn let_else() {
        let Some(raw) = cfg.webhook_url.as_deref() else {
            return Ok(());
        };
        ctx.render_template(raw)?;
        let Some(c) = cfg.color.as_deref() else {
            return Ok(());
        };
        ctx.render_template(c)?;
    }"#,
            r#"fn tuple_arm() {
        match (cfg.webhook_url.as_deref(), cfg.color.as_deref()) {
            (Some(u), _) => ctx.render_template(u)?,
            (None, Some(c)) => ctx.render_template(c)?,
            _ => {}
        }
    }"#,
            r#"fn renamed() {
        let SlackAnnounce { webhook_url: hook, color: shade, .. } = cfg;
        ctx.render_template(hook)?;
        ctx.render_template(shade)?;
    }"#,
            r#"fn shorthand() {
        if let Holder { password, .. } = entry {
            ctx.render_template(password)?;
        }
    }"#,
            r#"fn stored_renderer() {
        let r = |v: &str| ctx.render_template(v);
        r(&cfg.webhook_url)?;
        let paint = |v: &str| ctx.render_template(v);
        paint(&cfg.color)?;
    }"#,
        ]
        .map(str::to_string);
        assert_eq!(
            credential_render_calls(&bodies, &names),
            vec![
                (0, "render_template(raw)".to_string()),
                (1, "render_template(u)".to_string()),
                (2, "render_template(hook)".to_string()),
                (3, "render_template(password)".to_string()),
                (4, "render_template(v)".to_string()),
            ]
        );
    }

    /// An array pattern, an `@` binding in a match arm and a deferred
    /// `let` assigned later each bind the credential they are given.
    #[test]
    fn a_credential_bound_by_an_array_pattern_an_at_binding_or_a_deferred_let_is_reported() {
        let names = BTreeSet::from(["webhook_url", "password"]);
        let bodies = [
            r#"fn array() {
        let [u] = [cfg.webhook_url.clone().unwrap_or_default()];
        ctx.render_template(&u)?;
        let [c] = [cfg.color.clone().unwrap_or_default()];
        ctx.render_template(&c)?;
    }"#,
            r#"fn at_binding() {
        match cfg.webhook_url.as_deref() {
            s @ Some(_) => ctx.render_template(s.unwrap_or_default())?,
            None => {}
        }
        match cfg.color.as_deref() {
            c @ Some(_) => ctx.render_template(c.unwrap_or_default())?,
            None => {}
        }
    }"#,
            r#"fn deferred() {
        let u;
        u = cfg.webhook_url.clone().unwrap_or_default();
        ctx.render_template(&u)?;
        let c;
        c = cfg.color.clone().unwrap_or_default();
        ctx.render_template(&c)?;
    }"#,
        ]
        .map(str::to_string);
        assert_eq!(
            credential_render_calls(&bodies, &names),
            vec![
                (0, "render_template(&u)".to_string()),
                (1, "render_template(s.unwrap_or_default())".to_string()),
                (2, "render_template(&u)".to_string()),
            ]
        );
    }

    /// A value a call builds from a credential argument is reported when it
    /// is rendered whole, and passes when a method is called on it first,
    /// since a binding keeps a call's arguments only for a whole read.
    #[test]
    fn the_scan_does_not_see_a_projection_of_a_value_built_from_a_credential_argument() {
        let names = BTreeSet::from(["webhook_url", "password"]);
        let bodies = [
            "fn whole() {\n    let url = pick(cfg.webhook_url.as_deref());\n    ctx.render_template(&url)?;\n}",
            "fn projected() {\n    let url = pick(cfg.webhook_url.as_deref());\n    ctx.render_template(url.trim_end_matches('/'))?;\n}",
            "fn counted() {\n    let n = count(cfg.password.as_deref());\n    ctx.render_template(&n.to_string())?;\n}",
        ]
        .map(str::to_string);
        assert_eq!(
            credential_render_calls(&bodies, &names),
            vec![(0, "render_template(&url)".to_string())]
        );
    }

    #[test]
    fn a_label_is_read_from_every_secret_renderer() {
        let body = "fn f() {\n    ctx.render_secret(&format!(\"notarize.macos[{idx}].sign.key\"), k)?;\n    \
                    crate::util::render_secret(ctx, \"npm.token\", raw)?;\n    \
                    resolve_secret_name(ctx, \"gemfury.secret_name\", s, \"D\")?;\n    \
                    ctx.config_or_env_secret_from(\"iru.api_token\", raw, &[\"IRU_API_TOKEN\"])?;\n    \
                    render_secret(field, raw, render)?;\n}";
        assert_eq!(
            secret_labels(body, &BTreeMap::new()),
            vec![
                "notarize.macos[*].sign.key".to_string(),
                "npm.token".to_string(),
                "gemfury.secret_name".to_string(),
                "iru.api_token".to_string(),
            ]
        );
    }

    #[test]
    fn a_label_named_by_a_string_constant_is_read() {
        let consts = string_consts(&[
            "const TOKEN_FIELD: &str = \"iru.api_token\";".to_string(),
            "const LIMIT: usize = 3;".to_string(),
        ]);
        let body = "fn f() {\n    ctx.render_secret_opt(TOKEN_FIELD, cfg.api_token.as_deref())?;\n    \
                    ctx.render_secret_opt(UNKNOWN, raw)?;\n}";
        assert_eq!(
            secret_labels(body, &consts),
            vec!["iru.api_token".to_string()]
        );
    }

    /// The credential fields of the config are exactly the fields whose name
    /// can hold a credential, less the ones [`NOT_A_CREDENTIAL`] names: a
    /// new `token` or `password` field fails here until it is classified.
    #[test]
    fn every_credential_named_config_field_is_classified() {
        let found = credential_named_fields();
        let classified: BTreeSet<String> = CREDENTIAL_FIELDS
            .iter()
            .map(|(f, _)| *f)
            .chain(NOT_A_CREDENTIAL.iter().map(|(f, _)| *f))
            .map(str::to_string)
            .collect();
        assert_eq!(
            found.difference(&classified).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "these config fields have a credential name and are in neither \
             CREDENTIAL_FIELDS nor NOT_A_CREDENTIAL"
        );
        assert_eq!(
            classified.difference(&found).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "these classified fields are not config fields with a credential name"
        );
    }

    /// Every config field whose name reads as a URL is in [`URL_FIELDS`] or
    /// [`NOT_A_URL`], both ways, so a new URL field is classified before a
    /// render of it can print a secret.
    #[test]
    fn every_url_named_config_field_is_classified() {
        let mut found = config_fields_named(URL_NAME);
        found.extend(config_fields_valued_as_url());
        let classified: BTreeSet<String> = URL_FIELDS
            .iter()
            .chain(NOT_A_URL)
            .map(|(f, _)| f.to_string())
            .collect();
        assert_eq!(
            found.difference(&classified).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "these config fields have a URL name and are in neither URL_FIELDS nor NOT_A_URL"
        );
        assert_eq!(
            classified.difference(&found).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "these classified fields are not config fields with a URL name"
        );
    }

    /// A config struct that holds a credential prints it with `Debug` only
    /// as `<redacted>`: its `Debug` comes from `debug_redacted!`, whose
    /// `redact` list names each of its [`CREDENTIAL_FIELDS`], so a
    /// `{cfg:?}` or `?cfg` print of it shows no credential. A derived
    /// `Debug` would conflict with the macro's impl and fail to compile.
    #[test]
    fn every_struct_holding_a_credential_redacts_it_in_debug() {
        let mut expected: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for (entry, _) in CREDENTIAL_FIELDS {
            let (ty, field) = entry.split_once('.').expect("Struct.field");
            expected.entry(ty).or_default().insert(field);
        }
        let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for source in production_corpus() {
            for c in cached_regex(r"debug_redacted!\((\w+)\s*\{[^}]*\}\s*redact\s*\{([^}]*)\}")
                .captures_iter(&source.text)
            {
                found.entry(c[1].to_string()).or_default().extend(
                    c[2].split(',')
                        .map(str::trim)
                        .filter(|f| !f.is_empty())
                        .map(str::to_string),
                );
            }
        }
        let missing: Vec<String> = expected
            .iter()
            .flat_map(|(ty, fields)| {
                let redacted = found.get(*ty);
                fields
                    .iter()
                    .filter(move |f| !redacted.is_some_and(|r| r.contains(**f)))
                    .map(move |f| format!("{ty}.{f}"))
            })
            .collect();
        assert!(
            missing.is_empty(),
            "these credential fields print through Debug; give the struct \
             `crate::redact::debug_redacted!` with the field under `redact`: {missing:#?}"
        );
        let derived: Vec<String> = production_corpus()
            .iter()
            .flat_map(|source| {
                derived_debug_credential_fields(&source.text)
                    .into_iter()
                    .map(|f| format!("{}: {f}", source.path.display()))
            })
            .filter(|f| {
                let field = f.rsplit(": ").next().unwrap_or("");
                !NOT_A_CREDENTIAL.iter().any(|(n, _)| *n == field)
                    && !DERIVED_DEBUG_NOT_A_CREDENTIAL
                        .iter()
                        .any(|(n, _)| *n == field)
            })
            .collect();
        assert!(
            derived.is_empty(),
            "these structs derive Debug over a credential-named field; give them \
             `anodizer_core::debug_redacted!` (or a hand-written Debug) with the field \
             redacted, or name the field in DERIVED_DEBUG_NOT_A_CREDENTIAL with its \
             reason: {derived:#?}"
        );
        let urls: Vec<String> = production_corpus()
            .iter()
            .flat_map(|source| {
                derived_debug_url_fields(&source.text)
                    .into_iter()
                    .map(|f| format!("{}: {f}", source.path.display()))
            })
            .collect();
        assert!(
            urls.is_empty(),
            "these structs derive Debug over a URL a secret can be rendered into; give \
             them `anodizer_core::debug_redacted!` (or a hand-written Debug) with the URL \
             redacted: {urls:#?}"
        );
        for (field, _) in DERIVED_DEBUG_NOT_A_CREDENTIAL {
            assert!(
                production_corpus()
                    .iter()
                    .any(|s| derived_debug_credential_fields(&s.text)
                        .iter()
                        .any(|f| f == field)),
                "{field} is no longer a derived-Debug field with a credential name"
            );
        }
    }

    /// Fields of a non-config struct that derive `Debug` under a credential
    /// name and hold none, with the reason.
    const DERIVED_DEBUG_NOT_A_CREDENTIAL: &[(&str, &str)] = &[(
        "ReleaseToken.token",
        "a `--skip` vocabulary word, a `&'static str` in the binary",
    )];

    /// Every `Type.field` of a struct in `text` that derives `Debug` and
    /// holds a non-`bool` field whose name reads as a credential (`token`,
    /// `*_token`, `password`, `*passphrase`, `private_key`, `api_key`,
    /// `*secret`, `bearer`, `basic_auth`).
    fn derived_debug_credential_fields(text: &str) -> Vec<String> {
        derived_debug_fields(
            text,
            cached_regex(
                r"^(token|\w+_token|\w*password|\w*passphrase|private_key|api_key|\w*secret|\w*secret_\w*key|bearer|basic_auth)$",
            ),
            |ty| !ty.contains("bool"),
        )
    }

    /// The `Type.<flag>` of every struct in `text` that derives `Debug` and
    /// records whether a variable value was rendered into one of its URLs
    /// (a `*_carries_secret` field): a derived `Debug` prints that URL whole,
    /// the rendered secret included.
    fn derived_debug_url_fields(text: &str) -> Vec<String> {
        derived_debug_fields(text, cached_regex(r"^\w+_carries_secret$"), |_| true)
    }

    /// The `Type.field` of each struct in `text` deriving `Debug` whose field
    /// name `name` matches and whose type `keep` accepts.
    fn derived_debug_fields(
        text: &str,
        name: &regex::Regex,
        keep: impl Fn(&str) -> bool,
    ) -> Vec<String> {
        let head = cached_regex(
            r"^(\s*(#\[[^\]]*\]|//[^\n]*))*\s*(pub(\([^)]*\))?\s+)?struct\s+(\w+)[^{;(]*\{",
        );
        let field = cached_regex(r"(?m)^\s*(pub(\([^)]*\))?\s+)?(\w+)\s*:\s*([^\n]+)");
        let mut out = Vec::new();
        for derive in cached_regex(r"#\[derive\(([^)]*)\)\]").captures_iter(text) {
            if !derive[1].split(',').any(|d| d.trim() == "Debug") {
                continue;
            }
            let rest = &text[derive.get(0).expect("whole").end()..];
            let Some(h) = head.captures(rest) else {
                continue;
            };
            let body = &rest[h.get(0).expect("whole").end()..];
            let mut depth = 1usize;
            let end = body
                .char_indices()
                .find(|&(_, c)| {
                    match c {
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        _ => {}
                    }
                    depth == 0
                })
                .map_or(body.len(), |(i, _)| i);
            for f in field.captures_iter(&body[..end]) {
                if name.is_match(&f[3]) && keep(&f[4]) {
                    out.push(format!("{}.{}", &h[5], &f[3]));
                }
            }
        }
        out
    }

    /// The derived-`Debug` scan reads a credential-named field of any
    /// struct that derives `Debug`, and nothing else.
    #[test]
    fn a_derived_debug_over_a_credential_field_is_found() {
        let text = "#[derive(Debug, Clone)]\n/// doc\n#[serde(x)]\npub(crate) struct A<'a> {\n    \
                    /// doc\n    pub token: Option<String>,\n    bearer: &'a str,\n    \
                    use_job_token: bool,\n    name: String,\n}\n\
                    #[derive(Clone)]\nstruct B {\n    password: String,\n}\n\
                    #[derive(Debug)]\nenum C {\n    Token { token: String },\n}\n\
                    #[derive(Debug)]\nstruct D {\n    api_secret: String,\n    inner: E,\n}\n";
        assert_eq!(
            derived_debug_credential_fields(text),
            vec!["A.token", "A.bearer", "D.api_secret"]
        );
    }

    /// Every record holding a URL a secret can be rendered into prints that
    /// URL through `Debug` as `<redacted>`.
    #[test]
    fn a_record_with_a_secret_url_prints_none_of_it_in_debug() {
        use crate::publish_evidence::*;
        const URL: &str = "https://h.example/S3CRETpath42/x?t=S3CRETquery42";
        let shown = [
            format!(
                "{:?}",
                ArtifactoryTargetSnapshot {
                    url: URL.into(),
                    ..Default::default()
                }
            ),
            format!(
                "{:?}",
                McpTargetSnapshot {
                    registry_url: URL.into(),
                    ..Default::default()
                }
            ),
            format!(
                "{:?}",
                PypiFileSnapshot {
                    repository: URL.into(),
                    ..Default::default()
                }
            ),
            format!(
                "{:?}",
                NpmTargetSnapshot {
                    registry: URL.into(),
                    ..Default::default()
                }
            ),
            format!(
                "{:?}",
                IruTargetSnapshot {
                    url: URL.into(),
                    ..Default::default()
                }
            ),
            format!(
                "{:?}",
                BlobTargetSnapshot {
                    endpoint: Some(URL.into()),
                    ..Default::default()
                }
            ),
        ];
        for debug in &shown {
            assert!(!debug.contains("S3CRET"), "{debug}");
            assert!(debug.contains("<redacted>"), "{debug}");
        }
    }

    /// The derived-`Debug` scan reads a struct recording that a secret was
    /// rendered into its URL, and an AWS-style secret key name.
    #[test]
    fn a_derived_debug_over_a_secret_url_or_a_secret_key_is_found() {
        let text = "#[derive(Debug, Clone)]\nstruct A {\n    url: String,\n    url_carries_secret: bool,\n}\n\
                    #[derive(Clone)]\nstruct B {\n    url: String,\n    url_carries_secret: bool,\n}\n\
                    #[derive(Debug)]\nstruct C {\n    url: String,\n}\n\
                    #[derive(Debug)]\nstruct D {\n    secret_access_key: Option<String>,\n    access_key_id: String,\n}\n";
        assert_eq!(derived_debug_url_fields(text), vec!["A.url_carries_secret"]);
        assert_eq!(
            derived_debug_credential_fields(text),
            vec!["D.secret_access_key"]
        );
    }

    /// The redacted `Debug` of a credential struct names the field and
    /// whether it is set, and prints none of its value.
    #[test]
    fn a_credential_struct_debug_prints_no_credential() {
        let cfg = crate::config::WebhookConfig {
            endpoint_url: Some("https://hooks.example/SECRETPATH".to_string()),
            headers: Some(std::collections::HashMap::from([(
                "Authorization".to_string(),
                "Bearer SECRETHEADER".to_string(),
            )])),
            ..Default::default()
        };
        let shown = format!("{cfg:?}");
        assert!(!shown.contains("SECRET"), "{shown}");
        assert!(shown.contains("endpoint_url: <redacted>"), "{shown}");
        assert!(shown.contains("headers: <redacted>"), "{shown}");
        let unset = format!("{:?}", crate::config::WebhookConfig::default());
        assert!(unset.contains("endpoint_url: <unset>"), "{unset}");
    }

    /// Every production render of a credential field goes through
    /// `render_secret`, which refuses a template that fails to render in
    /// every mode. The labels the call sites pass are compared with the
    /// labels [`CREDENTIAL_FIELDS`] expects, both ways: a credential routed
    /// through a plain render takes its label away, and a new
    /// `render_secret` site whose field is not listed adds one. A plain
    /// render handed an unshared credential field is reported by name.
    #[test]
    fn every_secret_field_render_goes_through_render_secret() {
        let expected: BTreeSet<String> = CREDENTIAL_FIELDS
            .iter()
            .flat_map(|(_, labels)| labels.iter().map(|l| l.to_string()))
            .collect();
        let observed = observed_labels();
        assert_eq!(
            expected.difference(&observed).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "no render_secret call passes these labels; the credential is rendered \
             some other way"
        );
        assert_eq!(
            observed.difference(&expected).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "these render_secret labels belong to no field in CREDENTIAL_FIELDS"
        );

        let names = unshared_credential_names();
        let mut paths = Vec::new();
        let mut bodies = Vec::new();
        for source in production_corpus() {
            for body in &source.bodies {
                paths.push(&source.path);
                bodies.push(body.clone());
            }
        }
        let offenders: Vec<String> = credential_render_calls(&bodies, &names)
            .into_iter()
            .map(|(i, call)| format!("{}: {call}", paths[i].display()))
            .collect();
        assert!(
            offenders.is_empty(),
            "these render a credential field without `render_secret`:\n{}",
            offenders.join("\n")
        );
    }

    /// The prints a scan of `kind` finds in `bodies`, with the fixture
    /// credential names `endpoint_url`, `token` and `webhook_url`.
    /// A `Name {field}` inside a format string is no struct literal: a
    /// credential printed through a redactor there gives no field of that
    /// name to any other print, while a real struct literal still does.
    #[test]
    fn a_format_string_is_not_read_as_a_struct_literal() {
        let redacted = r#"fn a() {
            let url = cfg.token.clone();
            log.warn(&redact(format!("DELETE {url} failed")));
        }"#;
        let other = r#"fn b(job: &Job) {
            log.warn(&format!("DELETE {}", job.url));
        }"#;
        assert!(
            fixture_prints(Printed::Credential, &[redacted, other]).is_empty(),
            "a format string's placeholder is no struct field"
        );
        let filled = r#"fn a() {
            let job = Job { url: cfg.token.clone() };
            run(job);
        }"#;
        assert_eq!(
            fixture_prints(Printed::Credential, &[filled, other]).len(),
            1,
            "a struct literal filled from a credential still marks its field"
        );
        assert!(inside_a_string(r#"x("a {b}")"#, 5));
        assert!(!inside_a_string(r#"x('"', B {c})"#, 9));
        assert!(!inside_a_string(r#"x("a\"b", B {c})"#, 11));
        assert!(inside_a_string(r##"x(r#"a " {b}"#)"##, 10));
        assert!(!inside_a_string(r#"x(/* " */ B {c})"#, 12));
    }

    fn fixture_prints(kind: Printed, bodies: &[&str]) -> Vec<String> {
        let names = BTreeSet::from(["endpoint_url", "token", "webhook_url"]);
        let sources: Vec<(String, String)> = bodies
            .iter()
            .map(|b| ("fixture.rs".to_string(), b.to_string()))
            .collect();
        let scan = PrintScan::over(kind, &names, &sources, &BTreeMap::new());
        let empty = BTreeSet::new();
        sources
            .iter()
            .enumerate()
            .flat_map(|(i, (file, body))| {
                let params = scan.parameters.get(&i).unwrap_or(&empty);
                scan.prints(body, file, params)
                    .into_iter()
                    .map(|p| p.print)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn a_credential_printed_raw_or_through_display_url_is_reported() {
        let render = "let url = ctx.config_or_env_secret(\"announce.webhook.endpoint_url\", \
                      cfg.endpoint_url.as_deref(), &[])?;";
        let chain: String = (1..10)
            .map(|i| format!("    let a{i} = a{};\n", i - 1))
            .collect();
        let reported: Vec<(Vec<String>, &str)> = vec![
            (
                vec![format!("fn f() {{\n    {render}\n    bail!(\"bad {{url}}\");\n}}")],
                "bail!: url",
            ),
            (
                vec![format!(
                    "fn f() {{\n    {render}\n    let safe = display_url(&url);\n    \
                     bail!(\"bad {{safe}}\");\n}}"
                )],
                "display_url(: &url",
            ),
            (
                vec!["fn f() {\n    log.warn(&format!(\"hook {}\", cfg.webhook_url.as_deref().unwrap_or(\"\")));\n}".to_string()],
                ".warn(: &format!(\"hook {}\", cfg.webhook_url.as_deref().unwrap_or(\"\"))",
            ),
            (
                vec!["fn f() {\n    let t = ctx.render_secret_opt(\"npm.token\", cfg.token.as_deref())?;\n    \
                 let m = format!(\"token {}\", t);\n    log.status(&m);\n}"
                    .to_string()],
                ".status(: &m",
            ),
            (
                vec![format!(
                    "fn f() {{\n    {render}\n    let r = client.post(&url).send().with_context(|| format!(\"POST {{url}}\"))?;\n}}"
                )],
                ".with_context(: format!(\"POST {url}\")",
            ),
            (
                vec![format!("fn f() {{\n    {render}\n    tracing::warn!(url = %url, \"bad\");\n}}")],
                "warn!: url",
            ),
            (
                vec!["fn f() {\n    log.detail(&format!(\"hook {}\", cfg.webhook_url.as_deref().unwrap_or(\"\")));\n}".to_string()],
                ".detail(: &format!(\"hook {}\", cfg.webhook_url.as_deref().unwrap_or(\"\"))",
            ),
            (
                vec!["fn f() {\n    log.kv(\"hook\", cfg.webhook_url.as_deref().unwrap_or(\"\"), 4);\n}".to_string()],
                ".kv(: cfg.webhook_url.as_deref().unwrap_or(\"\")",
            ),
            (
                vec!["fn f() {\n    assert!(ok, \"bad {}\", cfg.token.as_deref().unwrap_or(\"\"));\n}".to_string()],
                "assert!: cfg.token.as_deref().unwrap_or(\"\")",
            ),
            (
                vec!["fn f() {\n    assert_eq!(cfg.token, None);\n}".to_string()],
                "assert_eq!: cfg.token",
            ),
            (
                vec!["fn f() {\n    eprintln!(\"{}\", render_error(&format!(\"bad {}\", cfg.token.as_deref().unwrap_or(\"\"))));\n}".to_string()],
                "eprintln!: render_error(&format!(\"bad {}\", cfg.token.as_deref().unwrap_or(\"\")))",
            ),
            (
                vec!["fn f() {\n    let v = vec![cfg.webhook_url.clone()];\n    for u in &v {\n        log.warn(&format!(\"bad {u}\"));\n    }\n}".to_string()],
                ".warn(: &format!(\"bad {u}\")",
            ),
            (
                vec!["fn f() {\n    let mut m = HashMap::new();\n    m.insert(\"a\", cfg.token.clone());\n    for t in m.values() {\n        bail!(\"{t:?}\");\n    }\n}".to_string()],
                "bail!: t",
            ),
            (
                vec!["fn f() {\n    let s = String::from(cfg.token.as_deref().unwrap_or(\"\"));\n    bail!(\"{s}\");\n}".to_string()],
                "bail!: s",
            ),
            (
                vec!["fn f() {\n    let s = \"bad \".to_string() + cfg.token.as_deref().unwrap_or(\"\");\n    bail!(\"{s}\");\n}".to_string()],
                "bail!: s",
            ),
            (
                vec!["fn f() {\n    let t = ctx.render_secret_opt(\"npm.token\", cfg.token.as_deref())?.unwrap_or_default();\n    \
                 let mut m = String::new();\n    m.push_str(&t);\n    log.warn(&m);\n}".to_string()],
                ".warn(: &m",
            ),
            (
                vec![
                    "fn hook(cfg: &C) -> String {\n    cfg.webhook_url.clone().unwrap_or_default()\n}".to_string(),
                    "fn go(cfg: &C) -> Result<()> {\n    bail!(\"bad {}\", hook(cfg))\n}".to_string(),
                ],
                "bail!: hook(cfg)",
            ),
            (
                vec![
                    "fn make(cfg: &C) -> Sender {\n    Sender { hook: cfg.webhook_url.clone().unwrap_or_default() }\n}".to_string(),
                    "fn go(&self) -> Result<()> {\n    bail!(\"{}\", self.hook)\n}".to_string(),
                ],
                "bail!: self.hook",
            ),
            (
                vec![
                    "fn send(cfg: &C) -> Result<()> {\n    check(cfg.webhook_url.as_deref().unwrap_or(\"\"))\n}".to_string(),
                    "fn check(url: &str) -> Result<()> {\n    anyhow::bail!(\"bad {url}\")\n}".to_string(),
                    "fn check(n: usize) -> bool {\n    n > 0\n}".to_string(),
                ],
                "bail!: url",
            ),
            (
                vec![format!(
                    "fn f() {{\n    let a0 = cfg.token.clone();\n{chain}    bail!(\"{{a9}}\");\n}}"
                )],
                "bail!: a9",
            ),
            (
                vec!["fn f() {\n    let t = std::env::var(\"GITHUB_TOKEN\").unwrap_or_default();\n    log.warn(&format!(\"t {t}\"));\n}".to_string()],
                ".warn(: &format!(\"t {t}\")",
            ),
            (
                vec!["fn f() {\n    let label = format!(\"hook {}\", cfg.webhook_url.as_deref().unwrap_or(\"\"));\n    \
                 retry(RetryLog::new(&label, log));\n}".to_string()],
                "RetryLog::new(: &label",
            ),
            (
                vec!["fn f() {\n    bail!(\"// not-a-credential: {}\", cfg.token.as_deref().unwrap_or(\"\"));\n}".to_string()],
                "bail!: cfg.token.as_deref().unwrap_or(\"\")",
            ),
            (
                vec!["fn f() {\n    let m = \"// not-a-credential: x\";\n    bail!(\"{} {m}\", cfg.token.as_deref().unwrap_or(\"\"));\n}".to_string()],
                "bail!: cfg.token.as_deref().unwrap_or(\"\")",
            ),            (
                vec!["fn f() {\n    bail!(\"first\n// not-a-credential: a line of the string\n{}\", cfg.token.as_deref().unwrap_or(\"\"));\n}".to_string()],
                "bail!: cfg.token.as_deref().unwrap_or(\"\")",
            ),
        ];
        for (bodies, print) in &reported {
            let bodies: Vec<&str> = bodies.iter().map(String::as_str).collect();
            assert_eq!(
                fixture_prints(Printed::Credential, &bodies),
                vec![print.to_string()],
                "{bodies:#?}"
            );
        }
        for body in [
            format!("fn f() {{\n    {render}\n    bail!(\"bad {{}}\", display_secret_url(&url));\n}}"),
            format!(
                "fn f() {{\n    {render}\n    let shown = display_secret_url(&url);\n    \
                 bail!(\"bad {{shown}}\");\n}}"
            ),
            "fn f() {\n    log.status(&format!(\"set: {}\", cfg.token.is_some()));\n}".to_string(),
            format!("fn f() {{\n    {render}\n    let r = client.post(&url).send()?;\n}}"),
            "fn f() {\n    let t = ctx.render_secret_opt(\"npm.token\", cfg.token.as_deref())?;\n    \
             let u = format!(\"{base}/bot{t}\");\n    let r = client.post(&u).send()?;\n}"
                .to_string(),
            "fn f() {\n    let name = cfg.name.clone();\n    bail!(\"bad {name}\");\n}".to_string(),
            "fn f() {\n    let v = vec![cfg.name.clone()];\n    for u in &v {\n        log.warn(&format!(\"bad {u}\"));\n    }\n}".to_string(),
            "fn f() {\n    assert!(cfg.token.is_some(), \"token missing\");\n}".to_string(),
            "fn f() {\n    log.kv(\"set\", cfg.token.is_some(), 4);\n}".to_string(),
            "fn f() {\n    let h = std::env::var(\"HOME\").unwrap_or_default();\n    bail!(\"{h}\");\n}".to_string(),
            "fn f() {\n    bail!(\"{}\", cfg.token.as_deref().unwrap_or(\"\")); // not-a-credential: a fixture word\n}".to_string(),
            "fn f() {\n    // not-a-credential: a fixture word\n    bail!(\"{}\", cfg.token.as_deref().unwrap_or(\"\"));\n}".to_string(),
        ] {
            assert!(fixture_prints(Printed::Credential, &[&body]).is_empty(), "{body}");
        }
        let sources = [
            "fn send(ctx: &Context, cfg: &C) -> Result<()> {\n    check(cfg.webhook_url.as_deref().unwrap_or(\"\"))\n}",
            "fn check(url: &str) -> Result<()> {\n    anyhow::bail!(\"bad {url}\")\n}",
        ]
        .map(|b| ("fixture.rs".to_string(), b.to_string()));
        let scan = PrintScan::over(
            Printed::Credential,
            &BTreeSet::from(["endpoint_url", "token", "webhook_url"]),
            &sources,
            &BTreeMap::new(),
        );
        assert_eq!(
            scan.parameters_of("check"),
            BTreeSet::from(["url".to_string()])
        );
    }

    /// A URL rendered from a config template is printed only through
    /// `RenderedUrl::display` or `display_secret_url`: its raw text, a plain
    /// render of a `url` field and `display_url`, which keeps the path a
    /// templated secret can sit in, are reported.
    #[test]
    fn a_rendered_url_printed_raw_or_through_display_url_is_reported() {
        let reported: Vec<(Vec<&str>, &str)> = vec![
            (
                vec![
                    "fn f() {\n    let url = ctx.render_template(&from_url.url)?;\n    bail!(\"GET {url} failed\");\n}",
                ],
                "bail!: url",
            ),
            (
                vec![
                    "fn f() {\n    let label = format!(\"fetch {}\", ctx.render_template(&cfg.url)?);\n    \
                  retry(RetryLog::new(&label, log));\n}",
                ],
                "RetryLog::new(: &label",
            ),
            (
                vec![
                    "fn f() {\n    let u = ctx.render_url(&from_url.url)?;\n    bail!(\"GET {} failed\", u.as_str());\n}",
                ],
                "bail!: u.as_str()",
            ),
            (
                vec![
                    "fn f() {\n    let u = ctx.render_template(&cfg.url)?;\n    let r = client.get(&u).send().with_context(|| display_url(&u))?;\n}",
                ],
                "display_url(: &u",
            ),
            (
                vec![
                    "fn f() {\n    let u = tmpl.render(&cfg.url_template)?;\n    log.warn(&format!(\"{u}\"));\n}",
                ],
                ".warn(: &format!(\"{u}\")",
            ),
            (
                vec![
                    "fn api_url(ctx: &Context, cfg: &C) -> Result<String> {\n    let url = ctx.render_template(cfg.url.as_deref().unwrap_or(\"\"))?;\n    Ok(url.trim().to_string())\n}",
                    "fn go(ctx: &Context, cfg: &C) -> Result<()> {\n    let u = api_url(ctx, cfg)?;\n    bail!(\"bad {u}\")\n}",
                ],
                "bail!: u",
            ),
            (
                vec![
                    "fn f() {\n    let u = ctx.render_template(&cfg.url)?;\n    retry_http_blocking(rlog, policy, |_| client.get(&u).send(), |status, body| {\n        let b = redact(body);\n        format!(\"GET {} returned {status}: {b}\", u)\n    })?;\n}",
                ],
                "error message: format!(\"GET {} returned {status}: {b}\", u)",
            ),
            (
                vec![
                    "fn f() {\n    let u = ctx.render_template(&cfg.url)?;\n    retry_http_async(rlog, policy, |_| client.get(&u).send(), |s, _| format!(\"GET {u}: {s}\")).await?;\n}",
                ],
                "error message: format!(\"GET {u}: {s}\")",
            ),
            (
                vec![
                    "fn go(ctx: &Context) -> Result<Target> {\n    let u = ctx.render_template(&cfg.url)?;\n    Ok(Target { registry: u })\n}",
                    "fn undo(t: &Target) -> Result<()> {\n    bail!(\"undo on {}\", t.registry)\n}",
                ],
                "bail!: t.registry",
            ),
        ];
        for (bodies, print) in &reported {
            assert_eq!(
                fixture_prints(Printed::RenderedUrl, bodies),
                vec![print.to_string()],
                "{bodies:#?}"
            );
        }
        for body in [
            "fn f() {\n    let u = ctx.render_url(&from_url.url)?;\n    bail!(\"GET {} failed\", u.display());\n}",
            "fn f() {\n    let u = ctx.render_url(&from_url.url)?;\n    let shown = u.display();\n    bail!(\"GET {shown} failed\");\n}",
            "fn f() {\n    let u = ctx.render_template(&cfg.url)?;\n    bail!(\"GET {} failed\", display_secret_url(&u));\n}",
            "fn f() {\n    let p = ctx.render_template(&from_file.path)?;\n    bail!(\"read {p}\");\n}",
            "fn f() {\n    let u = ctx.render_template(&cfg.url)?;\n    let r = client.get(&u).send()?;\n}",
            "fn f() {\n    let u = ctx.render_template(&cfg.url)?;\n    let asset = name_of(&u);\n    bail!(\n        \"no asset '{}'\",\n        // not-a-credential: a fixture word\n        asset,\n    );\n}",
            "fn f() {\n    let u = ctx.render_url(&cfg.url)?;\n    retry_http_blocking(rlog, policy, |_| client.get(u.as_str()).send(), |s, _| format!(\"GET {}: {s}\", u.display()))?;\n}",
            "fn f() {\n    let u = ctx.render_template(&cfg.url_template)?;\n    let file = url_file_name(&u);\n    log.verbose(&format!(\"skipped '{file}'\"));\n}",
        ] {
            assert!(
                fixture_prints(Printed::RenderedUrl, &[body]).is_empty(),
                "{body}"
            );
        }
        // A webhook URL holds its secret in the last segment, so the file
        // name of a credential URL is still the credential.
        assert_eq!(
            fixture_prints(
                Printed::Credential,
                &[
                    "fn f() {\n    let file = url_file_name(cfg.webhook_url.as_deref().unwrap_or(\"\"));\n    log.verbose(&format!(\"hook {file}\"));\n}"
                ]
            ),
            vec![".verbose(: &format!(\"hook {file}\")".to_string()]
        );
        // A field of the same name on another type is another value.
        assert!(
            fixture_prints(
                Printed::RenderedUrl,
                &[
                    "fn go(ctx: &Context) -> Result<Target> {\n    let u = ctx.render_template(&cfg.url)?;\n    Ok(Target { registry: u })\n}",
                    "fn other(t: &Other) -> Result<()> {\n    bail!(\"{}\", t.registry)\n}",
                ]
            )
            .is_empty()
        );
    }

    /// A `Type::name(…)` call reaches the `name` of the file that implements
    /// `Type` when several functions carry the name.
    #[test]
    fn a_path_call_reaches_the_function_of_the_type_it_names() {
        let sources = [
            ("a.rs", "fn new(url: &str) -> Result<Self> {\n    bail!(\"bad {url}\")\n}"),
            ("b.rs", "fn new(other: &str) -> Result<Self> {\n    bail!(\"bad {other}\")\n}"),
            (
                "c.rs",
                "fn go(ctx: &Context) -> Result<()> {\n    let u = ctx.render_template(&cfg.url)?;\n    Api::new(&u)?;\n    Ok(())\n}",
            ),
        ]
        .map(|(f, b)| (f.to_string(), b.to_string()));
        let impls = BTreeMap::from([
            ("a.rs".to_string(), implemented_types("impl<'a> Api<'a> {")),
            (
                "b.rs".to_string(),
                implemented_types("impl Display for Other {"),
            ),
        ]);
        let scan = PrintScan::over(Printed::RenderedUrl, &BTreeSet::new(), &sources, &impls);
        assert_eq!(
            scan.parameters_of("new"),
            BTreeSet::from(["url".to_string()])
        );
        let sources = [
            ("npm/auth.rs", "fn probe(registry: &str) -> Result<bool> {\n    bail!(\"bad {registry}\")\n}"),
            ("fury/publish.rs", "fn probe(version: &str) -> Result<bool> {\n    bail!(\"bad {version}\")\n}"),
            (
                "npm/publish.rs",
                "fn go(ctx: &Context) -> Result<()> {\n    let u = ctx.render_template(&cfg.url)?;\n    probe(&u)?;\n    Ok(())\n}",
            ),
            (
                "other/run.rs",
                "fn go(ctx: &Context) -> Result<()> {\n    let u = ctx.render_template(&cfg.url)?;\n    check(&u)?;\n    Ok(())\n}",
            ),
            ("x/a.rs", "fn check(a_url: &str) -> Result<()> {\n    bail!(\"bad {a_url}\")\n}"),
            ("y/b.rs", "fn check(b_url: &str) -> Result<()> {\n    bail!(\"bad {b_url}\")\n}"),
        ]
        .map(|(f, b)| (f.to_string(), b.to_string()));
        let scan = PrintScan::over(
            Printed::RenderedUrl,
            &BTreeSet::new(),
            &sources,
            &BTreeMap::new(),
        );
        assert_eq!(
            scan.parameters_of("probe"),
            BTreeSet::from(["registry".to_string()]),
            "a free call reaches its own directory's function first"
        );
        assert_eq!(
            scan.parameters_of("check"),
            BTreeSet::from(["a_url".to_string(), "b_url".to_string()]),
            "with none in its directory, every function of the name"
        );
    }

    /// The prints of `kind` the production sources make, each as
    /// `(path, print)`, with the scan grown over the whole workspace.
    fn production_prints(kind: Printed) -> (PrintScan, Vec<(String, FoundPrint)>) {
        let names = unshared_credential_names();
        let sources: Vec<(String, String)> = production_corpus()
            .iter()
            .flat_map(|source| {
                let path = source.path.to_string_lossy().replace('\\', "/");
                source
                    .bodies
                    .iter()
                    .map(move |body| (path.clone(), body.clone()))
            })
            .collect();
        let impls: BTreeMap<String, BTreeSet<String>> = production_corpus()
            .iter()
            .map(|source| {
                let path = source.path.to_string_lossy().replace('\\', "/");
                (path, implemented_types(&source.text))
            })
            .collect();
        let scan = PrintScan::over(kind, &names, &sources, &impls);
        let empty = BTreeSet::new();
        let found = sources
            .iter()
            .enumerate()
            .flat_map(|(i, (path, body))| {
                let params = scan.parameters.get(&i).unwrap_or(&empty);
                scan.prints(body, path, params)
                    .into_iter()
                    .map(|p| (path.clone(), p))
                    .collect::<Vec<_>>()
            })
            .collect();
        (scan, found)
    }

    /// No production message prints a credential past its origin: a
    /// credential field, a value a secret renderer returns, a credential
    /// variable read from the environment, and anything a binding, a
    /// collection, a struct field, a helper's parameter or its returned
    /// value carries from one, are printed only through
    /// `display_secret_url`, and never through `display_url`, which keeps
    /// the path a webhook URL holds its secret in.
    #[test]
    fn no_production_message_prints_a_credential_past_its_origin() {
        let (scan, found) = production_prints(Printed::Credential);
        assert!(
            scan.parameters_of("validate_webhook_endpoint_url")
                .contains("url"),
            "the webhook validator's parameter is the rendered endpoint_url, and the scan \
             must follow it there"
        );
        let offenders: Vec<String> = found
            .iter()
            .map(|(path, print)| format!("{path}: {} [{}]", print.line, print.print))
            .collect();
        assert!(
            offenders.is_empty(),
            "these print a credential; print a credential URL through \
             `anodizer_core::http::display_secret_url` and any other credential not at all, \
             or mark a print that holds none with a `// not-a-credential: <why>` comment:\n{}",
            offenders.join("\n")
        );
    }

    /// No production message prints a URL rendered from a config template
    /// raw: it is rendered through `Context::render_url` and printed through
    /// `RenderedUrl::display`, which keeps only the origin once a secret
    /// variable was rendered into it.
    #[test]
    fn no_production_message_prints_a_rendered_url_raw() {
        let (_, found) = production_prints(Printed::RenderedUrl);
        let offenders: Vec<String> = found
            .iter()
            .map(|(path, print)| format!("{path}: {} [{}]", print.line, print.print))
            .collect();
        assert!(
            offenders.is_empty(),
            "these print a rendered URL raw; render it with `Context::render_url` and print \
             `RenderedUrl::display()`, or mark a print that holds no URL with a \
             `// not-a-credential: <why>` comment:\n{}",
            offenders.join("\n")
        );
    }

    /// The parameters the helper scan follows are the ones a caller hands
    /// a credential field or a name bound from one. A context, a logger or
    /// a message is never one of them, and the set stays small: a taint
    /// spread through `ctx` would report every plain render the helper
    /// makes.
    #[test]
    fn the_tainted_helper_parameters_are_credentials_only() {
        let names = unshared_credential_names();
        let bodies: Vec<String> = production_corpus()
            .iter()
            .flat_map(|s| s.bodies.iter().cloned())
            .collect();
        let tainted = credential_parameters(&bodies, &names);
        let listed: Vec<String> = tainted
            .iter()
            .flat_map(|(f, ps)| ps.iter().map(move |p| format!("{f}.{p}")))
            .collect();
        let shared: Vec<&String> = listed
            .iter()
            .filter(|p| {
                let param = p.rsplit('.').next().unwrap_or("");
                matches!(param, "ctx" | "log" | "msg")
            })
            .collect();
        assert!(
            shared.is_empty() && listed.len() < 60,
            "the tainted parameters must hold no ctx, log or msg and number under 60; \
             {} found:\n{}",
            listed.len(),
            listed.join("\n")
        );
    }
}

mod credential_env_reads {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Component, Path};

    use crate::test_helpers::test_sources::{cached_regex, production_corpus};

    /// The endings of a variable name that holds a credential. A chat
    /// webhook URL carries its own secret, so `*_WEBHOOK` is one too.
    const CREDENTIAL_ENDINGS: &[&str] = &[
        "TOKEN",
        "KEY",
        "PASSPHRASE",
        "PASSWORD",
        "SECRET",
        "WEBHOOK",
    ];

    pub(super) fn is_credential_name(name: &str) -> bool {
        let name = name.trim_end_matches(['}', '{']);
        CREDENTIAL_ENDINGS.iter().any(|end| name.ends_with(end))
    }

    /// The offset of the first `;` or `{` in `text` outside a string literal.
    fn statement_end(text: &str) -> usize {
        let mut in_str = false;
        let mut prev = '\0';
        for (i, c) in text.char_indices() {
            match c {
                '"' if prev != '\\' => in_str = !in_str,
                ';' | '{' if !in_str => return i,
                _ => {}
            }
            prev = c;
        }
        text.len()
    }

    /// The calls that decide whether an env value is set without trimming
    /// it first: a whitespace-only value counts as set and a padded one is
    /// sent with its padding.
    const PRESENCE_TESTS: &[&str] = &[
        "is_empty()",
        "is_none()",
        "is_some()",
        "unwrap_or_default()",
        ".ok_or",
        ".filter(",
        "map_or(false",
        "is_some_and",
        "unwrap_or_else(",
        "!= \"\"",
        "== \"\"",
        "== Some(\"\")",
        "!= Some(\"\")",
        "len() > 0",
        "len() == 0",
        "len() != 0",
        "count() > 0",
        "count() == 0",
        "count() != 0",
        "unwrap_or(",
        "Ok(\"\")",
        "is_ok()",
        "is_err()",
    ];

    /// The [`PRESENCE_TESTS`] that take a closure holding the real test.
    const CLOSURE_COMBINATORS: &[&str] = &[".filter(", "is_some_and", "map_or(false"];

    /// The [`PRESENCE_TESTS`] that, written on a name a `let` binds, decide
    /// presence on a later line: `name.is_empty()`, `name != ""`.
    fn later_presence_test(name: &str, test: &str) -> Option<String> {
        match test {
            ".ok_or" | ".filter(" | "unwrap_or_else(" | "Ok(\"\")" => None,
            t if t.starts_with(['!', '=']) => Some(format!("{name} {t}")),
            t => Some(format!("{name}.{t}")),
        }
    }

    /// Words of a computed variable name (`&t.token_env_var`,
    /// `&secret_name`) that mark it as naming a credential.
    const CREDENTIAL_WORDS: &[&str] = &[
        "token",
        "secret",
        "password",
        "passphrase",
        "webhook",
        "apikey",
    ];

    /// Whether an identifier in `lower` holds `key` as one of its
    /// `_`-separated words beside another (`signing_key_env`, `api_key`,
    /// `key_file`), so a bare `key` or `monkey_x` is no credential name.
    fn has_key_word(lower: &str) -> bool {
        lower
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|ident| {
                let parts: Vec<&str> = ident.split('_').filter(|p| !p.is_empty()).collect();
                parts.len() > 1 && parts.contains(&"key")
            })
    }

    /// Whether a string literal in `text` has a credential ending.
    fn has_credential_literal(text: &str) -> bool {
        cached_regex(r#""([^"]*)""#)
            .captures_iter(text)
            .any(|c| is_credential_name(&c[1]))
    }

    /// Whether the argument `arg` of the env read at `at` in `body` names a
    /// credential variable: a literal (or the literal of a `format!`) with a
    /// credential ending; a computed name with a credential word
    /// ([`CREDENTIAL_WORDS`], or `key` beside another word); a variable the
    /// function takes as a parameter, since its callers decide what it
    /// names; or the parameter of a closure that iterates such a parameter
    /// or a list of credential literals; or a constant of the same crate
    /// whose literal has a credential ending (`consts`).
    fn names_a_credential(
        body: &str,
        at: usize,
        arg: &str,
        params: &[String],
        consts: &BTreeSet<String>,
    ) -> bool {
        let arg = arg.trim().trim_start_matches('&').trim();
        // `NAME.as_ref()` names what `NAME` names.
        let arg =
            cached_regex(r"(?:\.(?:as_ref|as_str|as_deref|to_string|to_owned|clone|into)\(\))+$")
                .replace(arg, "");
        let arg = arg.as_ref();
        // `concat!("NPM_TOK", "EN")` names the literal its pieces join to.
        if let Some(pieces) = arg.strip_prefix("concat!(") {
            let joined: String = cached_regex(r#""([^"]*)""#)
                .captures_iter(pieces)
                .map(|c| c[1].to_string())
                .collect();
            return is_credential_name(&joined);
        }
        if arg.contains('"') {
            return has_credential_literal(arg);
        }
        if consts.contains(arg.rsplit("::").next().unwrap_or(arg)) {
            return true;
        }
        let lower = arg.to_ascii_lowercase();
        let words: Vec<&str> = lower.split(|c: char| !c.is_ascii_alphanumeric()).collect();
        if words.iter().any(|w| CREDENTIAL_WORDS.contains(w)) || has_key_word(&lower) {
            return true;
        }
        if !arg.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return false;
        }
        if params.iter().any(|p| p == arg) {
            return true;
        }
        let closure = cached_regex(format!(
            r"\|[^|;{{}}]*\b{}\b[^|;{{}}]*\|",
            regex::escape(arg)
        ));
        let Some(m) = closure.find_iter(&body[..at]).last() else {
            return false;
        };
        if body[m.end()..at].contains(';') {
            return false;
        }
        let head = &body[super::secret_renders::statement_start(body, m.start())..m.start()];
        has_credential_literal(head)
            || params
                .iter()
                .any(|p| cached_regex(format!(r"\b{}\b", regex::escape(p))).is_match(head))
    }

    /// The names of the `const` and `static` string items in `text` whose
    /// literal has a credential ending (`const NPM_NAME: &str = "NPM_TOKEN"`).
    fn credential_consts(text: &str) -> BTreeSet<String> {
        cached_regex(r#"\b(?:const|static)\s+([A-Z][A-Z0-9_]*)\s*:[^=;]*=\s*"([^"]*)""#)
            .captures_iter(text)
            .filter(|c| is_credential_name(&c[2]))
            .map(|c| c[1].to_string())
            .collect()
    }

    /// The first trim in `text`: `.trim()`, `.trim_start()`, `.trim_end()`
    /// or a `str::trim` passed by path, with `name.` in front of the call
    /// when `name` is given. `trim_matches`, `trim_end_matches` and
    /// `strip_suffix` take away only the text they are given, so they are
    /// no trim.
    fn first_trim(text: &str, name: Option<&str>) -> Option<usize> {
        let call = r"\.trim(?:_start|_end)?\(\)";
        let pattern = match name {
            Some(n) => format!(r"(?:^|[^\w.]){}{call}", regex::escape(n)),
            None => format!(r"{call}|::trim\b"),
        };
        cached_regex(pattern).find(text).map(|m| m.start())
    }

    /// Whether every later use of the name a `let Some(name) =` pattern binds
    /// sets it on a child process under the variable it was read from
    /// (`command.env(VAR, name)` after `env.var(VAR)`), which hands the
    /// child the value it would have inherited: an empty `COSIGN_PASSWORD`
    /// is the password of an unencrypted key. The receiver must be a
    /// process command: `cmd`, `command`, or a name `body` binds from
    /// `Command::new`, `git_command` or `git_command_in`. A forward under
    /// another variable name (`GITHUB_TOKEN` set as `GH_TOKEN`) or onto any
    /// other receiver is a use like any other.
    fn forwarded_verbatim(body: &str, later: &str, name: &str, read: &str) -> bool {
        let read = read.trim().trim_start_matches('&').trim();
        let name = regex::escape(name);
        let uses = cached_regex(format!(r"\b{name}\b"))
            .find_iter(later)
            .count();
        let forwards = cached_regex(format!(
            r"\b([a-z_][a-z0-9_]*)\s*\.env\(\s*{}\s*,\s*&?{name}\s*\)",
            regex::escape(read)
        ))
        .captures_iter(later)
        .filter(|c| {
            let receiver = &c[1];
            matches!(receiver, "cmd" | "command")
                || cached_regex(format!(
                    r"\blet\s+(?:mut\s+)?{}\s*(?::[^=]+)?=\s*[\w:]*(?:Command::new|git_command|git_command_in)\(",
                    regex::escape(receiver)
                ))
                .is_match(body)
        })
        .count();
        forwards > 0 && uses == forwards
    }

    /// The offset of the first `?` in `text` outside a string or character
    /// literal and outside brackets opened in `text`, before a bracket
    /// closes that `text` did not open: the `?` that applies to the value
    /// `text` follows, and not one of an enclosing call.
    fn question_mark(text: &str) -> Option<usize> {
        let mut in_str = false;
        let mut depth = 0usize;
        let mut prev = '\0';
        for (i, c) in text.char_indices() {
            match c {
                '"' if prev != '\\' => in_str = !in_str,
                _ if in_str => {}
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' if depth == 0 => return None,
                ')' | ']' | '}' => depth -= 1,
                '?' if depth == 0 && prev != '\'' => return Some(i),
                _ => {}
            }
            prev = c;
        }
        None
    }

    /// The parameter names of the function `body` opens with.
    fn parameters(body: &str) -> Vec<String> {
        let ident = cached_regex(r"([a-z_][a-z0-9_]*)\s*:[^:]");
        let signature = &body[..body.find('{').unwrap_or(0)];
        ident
            .captures_iter(signature)
            .map(|c| c[1].to_string())
            .collect()
    }

    /// The env reads in `body` of a credential variable that decide whether
    /// the value is set without trimming it ([`PRESENCE_TESTS`]). A read is
    /// a call of an env reader, an `env::vars()` scan whose statement names
    /// a credential literal, or, in a body that scans `env::vars()`, a
    /// `.get(` of a credential literal on the map built from it. The
    /// statement holding the read is the text from the read to the next `;`
    /// or `{`; when it binds a name with `let`, a later test of that name in
    /// the body counts too. A read is sound when `non_blank_token` takes the
    /// value, or when a trim ([`first_trim`]) comes before the first
    /// presence test, so the test sees the trimmed value. A `let` that binds
    /// a closure (`let read = || env::var(…)`) makes each later call of it
    /// (`read()`) the bound name, and a `let Ok(t) =` or `let Some(t) =`
    /// pattern (in an `if let`, a `while let` or a `let … else`) tests
    /// presence when the statement ends. `consts` names the constants of
    /// the crate that hold a credential variable name ([`credential_consts`]).
    fn bare_empty_credential_reads(body: &str, consts: &BTreeSet<String>) -> Vec<String> {
        const TRIGGERS: &[&str] = &[
            "var(",
            "var_os(",
            "vars(",
            "vars_os(",
            "lookup(",
            "env(",
            "option_env!(",
        ];
        if !TRIGGERS.iter().any(|t| body.contains(t)) {
            return Vec::new();
        }
        let scans_env = body.contains("env::vars(") || body.contains("env::vars_os(");
        let read = cached_regex(if scans_env {
            r"(?:\benv_var|\benv::vars?(?:_os)?|\.var(?:_os)?|\bvar_os|\blookup|\benv|\boption_env!|\.get)\("
        } else {
            r"(?:\benv_var|\benv::vars?(?:_os)?|\.var(?:_os)?|\bvar_os|\blookup|\benv|\boption_env!)\("
        });
        let let_binding = cached_regex(
            r"let\s+(?:(Some|Ok)\(\s*)?(?:mut\s+)?([a-z_][a-z0-9_]*)\s*\)?\s*(?::[^=]+)?=([^=]*)$",
        );
        let adapter = cached_regex(r"\|[^|]*\|\s*[a-z_.]*$");
        let params = parameters(body);
        let mut out = Vec::new();
        for m in read.find_iter(body) {
            let start = m.start();
            if body[..start].ends_with("fn ")
                || (m.as_str() == "lookup(" && body[..start].ends_with('.'))
            {
                continue;
            }
            let arg = super::secret_renders::call_arguments(&body[m.end()..]);
            // `command.env(NAME, value)` sets a child's variable; it reads none.
            if m.as_str() == "env("
                && body[..start].ends_with('.')
                && super::secret_renders::top_level_items(arg).len() > 1
            {
                continue;
            }
            let rest = &body[start..];
            let end = statement_end(rest);
            let statement = &rest[..end];
            let scan = m.as_str().starts_with("env::vars");
            let names = if scan {
                has_credential_literal(statement)
            } else {
                names_a_credential(body, start, arg, &params, consts)
            };
            if !names {
                continue;
            }
            // `|key| env.var(key)` hands the raw lookup to a resolver that
            // trims it; only the resolver decides whether the value is set.
            let after = body[m.end() + arg.len() + 1..].trim_start();
            if !scan
                && adapter.is_match(&body[..start])
                && (after.starts_with([')', ',', ';', '}']) || after.starts_with(".or_else("))
            {
                continue;
            }
            // A call of a closure the body binds (`let lookup = |name| …`)
            // is checked where the closure reads the environment.
            let callee = m.as_str().trim_end_matches('(');
            if !callee.contains(['.', ':'])
                && cached_regex(format!(
                    r"let\s+{}\s*=\s*(?:move\s+)?\|",
                    regex::escape(callee)
                ))
                .is_match(body)
            {
                continue;
            }
            let opening = body[..start]
                .rfind([';', '{', '}'])
                .map_or(&body[..start], |i| &body[i + 1..start]);
            let first = |text: &str, needles: &mut dyn Iterator<Item = String>| {
                needles.filter_map(|n| text.find(&n)).min()
            };
            // A combinator that takes a closure (`.filter(|v| …)`) decides
            // presence through the test inside it, so the position that
            // counts is that test's, and the combinator's only when the
            // closure holds none.
            let direct = first(
                statement,
                &mut PRESENCE_TESTS
                    .iter()
                    .filter(|t| !CLOSURE_COMBINATORS.contains(t))
                    .map(|t| t.to_string()),
            );
            let mut presence = direct.or_else(|| {
                first(
                    statement,
                    &mut CLOSURE_COMBINATORS.iter().map(|t| t.to_string()),
                )
            });
            // A `?` in the statement after the read (`?`, `.ok()?`,
            // `.context(…)?`) returns early when it is unset, and a `match`
            // over the read decides presence in its arms.
            let read_end = m.end() + arg.len() + 1 - start;
            if let Some(q) = statement.get(read_end..).and_then(question_mark) {
                presence = presence.into_iter().chain([read_end + q]).min();
            }
            if cached_regex(r"\bmatch\s+[\w:]*$").is_match(opening) {
                presence = presence.into_iter().chain([end]).min();
            }
            let mut trim = first_trim(statement, None);
            let mut non_blank = statement.contains("non_blank_token");
            if let Some(bound) = let_binding.captures(opening.trim_end()) {
                let later = &body[start + end..];
                if bound.get(1).is_some() && !forwarded_verbatim(body, later, &bound[2], arg) {
                    presence = presence.into_iter().chain([end]).min();
                }
                let closure = bound[3].trim_start().starts_with('|');
                let name = if closure {
                    format!("{}()", &bound[2])
                } else {
                    bound[2].to_string()
                };
                let name = name.as_str();
                let at_later = |i: usize| end + i;
                let later_presence = first(
                    later,
                    &mut PRESENCE_TESTS
                        .iter()
                        .filter_map(|t| later_presence_test(name, t)),
                )
                .map(at_later);
                presence = presence.into_iter().chain(later_presence).min();
                let later_trim = first_trim(later, Some(name)).map(at_later);
                trim = trim.into_iter().chain(later_trim).min();
                non_blank |= later.contains(&format!("non_blank_token(&{name})"))
                    || later.contains(&format!("non_blank_token({name}"));
            }
            let sound = non_blank || matches!((trim, presence), (Some(t), Some(p)) if t < p);
            if presence.is_some() && !sound {
                out.push(statement.split_whitespace().collect::<Vec<_>>().join(" "));
            }
        }
        out
    }

    #[test]
    fn a_credential_env_read_with_a_bare_is_empty_is_reported() {
        let body = r#"fn f(token_env_var: &str, label: &str, vars: &[&str]) {
            let a = ctx.env_var("TELEGRAM_TOKEN").filter(|s| !s.is_empty());
            let b = ctx.env_var("CI_JOB_TOKEN").unwrap_or_default();
            if b.is_empty() { return; }
            if let Some(p) = ctx.env_var("SRPM_PASSPHRASE")
                && !p.is_empty()
            {
            }
            let c = ctx.env_var("GITLAB_TOKEN").as_deref().and_then(non_blank_token);
            let d = ctx.env_var("DOCKER_USERNAME").filter(|u| !u.is_empty());
            let e = ctx.env_var(&format!("ARTIFACTORY_{}_SECRET", n)).filter(|s| !s.is_empty());
            let f = ctx.env_var("SLACK_WEBHOOK").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            let g = if self.token.is_empty() {
                self.env.var("MCP_GITHUB_TOKEN").unwrap_or_default()
            } else {
                self.token.clone()
            };
            let h = env.var(&t.token_env_var).unwrap_or_default().to_string();
            if ctx.is_dry_run() && ctx.env_var(&secret_name).is_none() {}
            let i = env.var(&target.secret_env_var).ok_or_else(|| anyhow!("unset"))?;
            let j = env.var(token_env_var).filter(|v| !v.is_empty());
            let k = vars.iter().find_map(|name| self.env_var(name).filter(|s| !s.is_empty()));
            let l = ctx.env_var(label).filter(|s| !s.is_empty());
            let m = ctx.env_var(&var_name).filter(|s| !s.is_empty());
            let n = ctx.env_var("DISCORD_API").filter(|s| !s.is_empty());
            let o = vars.iter().find_map(|name| self.env_var(name).as_deref().and_then(non_blank_token));
            let q = resolve_github_token_with_env(None, &|key| ctx.env_var(key)).is_some();
            let r = ["ARTIFACTORY_TOKEN", "X"].iter().any(|var| ctx.env_var(var).is_some_and(|v| !v.is_empty()));
            let s2 = keys.iter().any(|key| lookup(key).is_some());
            let t2 = scopes.lookup(label).is_none();
            let value = env.var(label).ok_or_else(|| anyhow!("unset"))?;
            let u = non_blank_token(&value);
            let w = host.var(key).unwrap_or_default();
            let v1 = std::env::var_os("NPM_TOKEN").is_some();
            let v2 = ctx.env_var("GEMFURY_TOKEN").map_or(false, |v| v.len() > 0);
            let v3 = std::env::var("CHOCO_API_KEY").unwrap_or_else(|_| String::new());
            if v3 != "" {}
            let v4 = ctx.env_var(&self.signing_key_env).is_some_and(|v| v.starts_with('-'));
            let v5 = env::var("PYPI_TOKEN")?;
            if v5 == "" {}
            let v6 = env::var("CARGO_REGISTRY_TOKEN")?;
            if v6.len() == 0 {}
            let v7 = ctx.env_var(&key_name).unwrap_or_default();
            let v8 = ctx.env_var(&monkey_x).unwrap_or_default();
            let w1 = std::env::vars().find(|(k, _)| k == "NPM_TOKEN").map(|(_, v)| v).filter(|v| !v.is_empty());
            let envs: HashMap<String, String> = std::env::vars().collect();
            let w2 = envs.get("NPM_TOKEN").is_some_and(|v| !v.is_empty());
            let w3 = ctx.env_var("NPM_TOKEN").filter(|v| !v.is_empty()).map(|v| v.trim().to_string());
            let w4 = !matches!(env::var("NPM_TOKEN").as_deref(), Ok("") | Err(_));
            let w5 = ctx.env_var("NPM_TOKEN").map(|s| s.trim().is_empty());
            let w6 = envs.get("NPM_USER").is_some();
        }"#;
        assert_eq!(
            bare_empty_credential_reads(body, &BTreeSet::new()),
            vec![
                r#"env_var("TELEGRAM_TOKEN").filter(|s| !s.is_empty())"#.to_string(),
                r#"env_var("CI_JOB_TOKEN").unwrap_or_default()"#.to_string(),
                r#"env_var("SRPM_PASSPHRASE") && !p.is_empty()"#.to_string(),
                r#"env_var(&format!("ARTIFACTORY_{}_SECRET", n)).filter(|s| !s.is_empty())"#
                    .to_string(),
                r#".var("MCP_GITHUB_TOKEN").unwrap_or_default() } else"#.to_string(),
                r#".var(&t.token_env_var).unwrap_or_default().to_string()"#.to_string(),
                r#"env_var(&secret_name).is_none()"#.to_string(),
                r#".var(&target.secret_env_var).ok_or_else(|| anyhow!("unset"))?"#.to_string(),
                r#".var(token_env_var).filter(|v| !v.is_empty())"#.to_string(),
                r#"env_var(name).filter(|s| !s.is_empty()))"#.to_string(),
                r#"env_var(label).filter(|s| !s.is_empty())"#.to_string(),
                r#"env_var(var).is_some_and(|v| !v.is_empty()))"#.to_string(),
                r#"env::var_os("NPM_TOKEN").is_some()"#.to_string(),
                r#"env_var("GEMFURY_TOKEN").map_or(false, |v| v.len() > 0)"#.to_string(),
                r#"env::var("CHOCO_API_KEY").unwrap_or_else(|_| String::new())"#.to_string(),
                r#"env_var(&self.signing_key_env).is_some_and(|v| v.starts_with('-'))"#.to_string(),
                r#"env::var("PYPI_TOKEN")?"#.to_string(),
                r#"env::var("CARGO_REGISTRY_TOKEN")?"#.to_string(),
                r#"env_var(&key_name).unwrap_or_default()"#.to_string(),
                r#"env::vars().find(|(k, _)| k == "NPM_TOKEN").map(|(_, v)| v).filter(|v| !v.is_empty())"#.to_string(),
                r#".get("NPM_TOKEN").is_some_and(|v| !v.is_empty())"#.to_string(),
                r#"env_var("NPM_TOKEN").filter(|v| !v.is_empty()).map(|v| v.trim().to_string())"#.to_string(),
                r#"env::var("NPM_TOKEN").as_deref(), Ok("") | Err(_))"#.to_string(),
            ]
        );
    }

    /// The directory of the crate `path` belongs to: the path up to the
    /// component after `crates`.
    fn crate_dir(path: &Path) -> &Path {
        let mut prefix = 0usize;
        let mut after_crates = false;
        for (i, c) in path.components().enumerate() {
            if after_crates {
                prefix = i + 1;
                break;
            }
            after_crates = c == Component::Normal("crates".as_ref());
        }
        let mut dir = path;
        for _ in prefix..path.components().count() {
            dir = dir.parent().unwrap_or(dir);
        }
        dir
    }

    /// A credential read that `trim_end_matches` or `strip_suffix` cleans,
    /// that a constant names (whole or through `.as_ref()`), that
    /// `option_env!` or a stored closure makes, or whose presence
    /// `is_ok()`, `== Some("")`, a `match` over the read, an
    /// `if let Ok(…)` / `Some(…)` pattern or a `?` later in the statement
    /// (`.ok()?`, `.context(…)?`) decides is reported, and so is one forwarded to a
    /// child under another variable name or onto a receiver that is no
    /// process command, while one read through `non_blank_token` after such
    /// a pattern, or forwarded under its own name to a command, is not.
    #[test]
    fn a_credential_read_cleaned_by_a_suffix_strip_or_tested_by_a_pattern_is_reported() {
        let file = r#"const NPM_NAME: &str = "NPM_TOKEN";
const NPM_USER: &str = "NPM_USER";"#;
        let consts = credential_consts(file);
        assert_eq!(consts, BTreeSet::from(["NPM_NAME".to_string()]));
        let cases = [
            r#"fn e1() {
            if std::env::var(NPM_NAME).unwrap_or_default().is_empty() { return; }
            if std::env::var(NPM_USER).unwrap_or_default().is_empty() { return; }
        }"#,
            r#"fn e2() {
            let t = option_env!("NPM_TOKEN").unwrap_or_default();
            if t.is_empty() { return; }
        }"#,
            r#"fn e3() {
            let read = || std::env::var("NPM_TOKEN").ok();
            if read().is_some() { go(); }
        }"#,
            r#"fn e4() {
            let t = std::env::var("NPM_TOKEN").map(|v| v.trim_end_matches('\n').to_string()).unwrap_or_default();
            if t.is_empty() { return; }
            let u = std::env::var("NPM_TOKEN").unwrap_or_default();
            if u.strip_suffix('\n').unwrap_or(&u).is_empty() { return; }
        }"#,
            r#"fn e5() {
            if std::env::var("NPM_TOKEN").is_ok() { go(); }
        }"#,
            r#"fn e6() {
            if let Ok(t) = std::env::var("NPM_TOKEN") { send(t); }
        }"#,
            r#"fn e7() -> Option<String> {
            let t = ctx.env_var("NPM_TOKEN")?;
            Some(t)
        }"#,
            r#"fn context_question() -> Result<String> {
            let t = std::env::var("NPM_TOKEN").context("NPM_TOKEN is unset")?;
            Ok(t)
        }"#,
            r#"fn ok_question() -> Option<String> {
            let t = std::env::var("NPM_TOKEN").ok()?;
            Some(t)
        }"#,
            r#"fn matched() -> Option<String> {
            match std::env::var("NPM_TOKEN") {
                Ok(t) => Some(t),
                Err(_) => None,
            }
        }"#,
            r#"fn eq_some_empty() {
            if std::env::var("NPM_TOKEN").ok().as_deref() == Some("") { return; }
        }"#,
            r#"fn const_as_ref() {
            if env.var(NPM_NAME.as_ref()).is_some() { go(); }
        }"#,
            r#"fn renamed_forward() {
            if let Some(t) = env.var("GITHUB_TOKEN") {
                cmd.env("GH_TOKEN", t);
            }
        }"#,
            r#"fn builder_forward(b: Builder) -> Builder {
            let Some(t) = env.var("NPM_TOKEN") else { return b };
            b.env("NPM_TOKEN", t)
        }"#,
            r#"fn sound() {
            let t = std::env::var("NPM_TOKEN").map(|v| v.trim_end().to_string()).unwrap_or_default();
            if t.is_empty() { return; }
            let u = std::env::var("NPM_TOKEN").ok().map(|v| v.trim_start().to_string());
            if u.is_none() { return; }
            if let Some(p) = env.var("COSIGN_PASSWORD") {
                command.env("COSIGN_PASSWORD", p);
            }
            let mut spawn = std::process::Command::new("cosign");
            if let Some(q) = env.var(COSIGN_PASSWORD_ENV) {
                spawn.env(COSIGN_PASSWORD_ENV, &q);
            }
            let lookup = |name: &str| env.var(name).as_deref().and_then(non_blank_token);
            if let Some(v) = lookup("NPM_TOKEN") { send(v); }
        }"#,
            r#"fn sound_pattern() {
            if let Some(t) = ctx.env_var("NPM_TOKEN")
                && let Some(t) = non_blank_token(&t)
            {
                send(t);
            }
        }"#,
        ];
        let got: Vec<Vec<String>> = cases
            .iter()
            .map(|body| bare_empty_credential_reads(body, &consts))
            .collect();
        assert_eq!(
            got,
            vec![
                vec![r#"env::var(NPM_NAME).unwrap_or_default().is_empty()"#.to_string()],
                vec![r#"option_env!("NPM_TOKEN").unwrap_or_default()"#.to_string()],
                vec![r#"env::var("NPM_TOKEN").ok()"#.to_string()],
                vec![
                    r#"env::var("NPM_TOKEN").map(|v| v.trim_end_matches('\n').to_string()).unwrap_or_default()"#
                        .to_string(),
                    r#"env::var("NPM_TOKEN").unwrap_or_default()"#.to_string(),
                ],
                vec![r#"env::var("NPM_TOKEN").is_ok()"#.to_string()],
                vec![r#"env::var("NPM_TOKEN")"#.to_string()],
                vec![r#"env_var("NPM_TOKEN")?"#.to_string()],
                vec![r#"env::var("NPM_TOKEN").context("NPM_TOKEN is unset")?"#.to_string()],
                vec![r#"env::var("NPM_TOKEN").ok()?"#.to_string()],
                vec![r#"env::var("NPM_TOKEN")"#.to_string()],
                vec![r#"env::var("NPM_TOKEN").ok().as_deref() == Some("")"#.to_string()],
                vec![r#".var(NPM_NAME.as_ref()).is_some()"#.to_string()],
                vec![r#".var("GITHUB_TOKEN")"#.to_string()],
                vec![r#".var("NPM_TOKEN") else"#.to_string()],
                Vec::<String>::new(),
                Vec::<String>::new(),
            ]
        );
    }

    /// A read defaulted by `unwrap_or(…)`, a value counted with `len() != 0`
    /// or `.chars().count() > 0`, and a name joined by `concat!` are
    /// presence tests on a credential, and the trimmed control is not.
    #[test]
    fn a_credential_read_defaulted_counted_or_named_by_concat_is_reported() {
        let cases = [
            r#"fn defaulted() {
            let t = std::env::var("NPM_TOKEN").unwrap_or(String::new());
            if t.len() != 0 { send(t); }
        }"#,
            r#"fn counted() {
            if std::env::var("NPM_TOKEN").map(|v| v.chars().count()).unwrap_or(0) > 0 { go(); }
        }"#,
            r#"fn concatenated() {
            if std::env::var(concat!("NPM_TOK", "EN")).unwrap_or_default().is_empty() { return; }
            if std::env::var(concat!("NPM_US", "ER")).unwrap_or_default().is_empty() { return; }
        }"#,
            r#"fn control() {
            if std::env::var("NPM_TOKEN").map(|v| v.trim().chars().count()).unwrap_or(0) > 0 { go(); }
        }"#,
        ];
        let consts = BTreeSet::new();
        let got: Vec<Vec<String>> = cases
            .iter()
            .map(|body| bare_empty_credential_reads(body, &consts))
            .collect();
        assert_eq!(
            got,
            vec![
                vec![r#"env::var("NPM_TOKEN").unwrap_or(String::new())"#.to_string()],
                vec![
                    r#"env::var("NPM_TOKEN").map(|v| v.chars().count()).unwrap_or(0) > 0"#
                        .to_string()
                ],
                vec![
                    r#"env::var(concat!("NPM_TOK", "EN")).unwrap_or_default().is_empty()"#
                        .to_string()
                ],
                Vec::<String>::new(),
            ]
        );
    }

    /// The fewest production files the shared corpus holds. The workspace
    /// has about 750, so a corpus that lost a crate or a directory falls
    /// under it.
    const MIN_CORPUS_FILES: usize = 700;

    /// Production files across nine crates that read a credential variable
    /// through `non_blank_token`. Each must be in the corpus with its read,
    /// so a corpus that lost one of them fails.
    const KNOWN_CREDENTIAL_READERS: &[&str] = &[
        "crates/cli/src/commands/helpers/env.rs",
        "crates/cli/src/determinism_harness/run.rs",
        "crates/core/src/git/github_api.rs",
        "crates/stage-announce/src/helpers.rs",
        "crates/stage-changelog/src/ai/anthropic.rs",
        "crates/stage-nfpm/src/builders.rs",
        "crates/stage-publish/src/dockerhub/mod.rs",
        "crates/stage-publish/src/mcp/auth.rs",
        "crates/stage-publish/src/npm/publisher.rs",
        "crates/stage-publish/src/util/config.rs",
        "crates/stage-release/src/gitlab/auth.rs",
        "crates/stage-sign/src/process/authenticode.rs",
        "crates/stage-srpm/src/lib.rs",
    ];

    /// Every production env read of a credential variable trims the value
    /// and treats an empty one as unset, through
    /// [`crate::git::non_blank_token`]: GitHub Actions passes a missing
    /// secret as `""`, and a secret pasted with a trailing newline would be
    /// sent with it.
    #[test]
    fn every_credential_env_read_goes_through_non_blank_token() {
        let corpus = production_corpus();
        let mut consts: BTreeMap<&Path, BTreeSet<String>> = BTreeMap::new();
        for source in corpus {
            consts
                .entry(crate_dir(&source.path))
                .or_default()
                .extend(credential_consts(&source.text));
        }
        let mut offenders = Vec::new();
        let mut reading_files = BTreeSet::new();
        for source in corpus {
            let consts = &consts[crate_dir(&source.path)];
            for body in source.bodies.iter().chain(&source.items) {
                if body.contains("non_blank_token") {
                    reading_files.insert(source.path.to_string_lossy().replace('\\', "/"));
                }
                for read in bare_empty_credential_reads(body, consts) {
                    offenders.push(format!("{}: {read}", source.path.display()));
                }
            }
        }
        assert!(
            corpus.len() >= MIN_CORPUS_FILES,
            "the scan read {} production files, under {MIN_CORPUS_FILES}; the source list is wrong",
            corpus.len()
        );
        let missing: Vec<&&str> = KNOWN_CREDENTIAL_READERS
            .iter()
            .filter(|f| !reading_files.iter().any(|r| r.ends_with(*f)))
            .collect();
        assert!(
            missing.is_empty(),
            "these files read a credential through non_blank_token and the scan did not \
             see the read; the source list is wrong:\n{missing:#?}"
        );
        assert!(
            offenders.is_empty(),
            "these read a credential variable and decide whether it is set without \
             trimming it; read it through `anodizer_core::git::non_blank_token`:\n{}",
            offenders.join("\n")
        );
    }
}

mod remote_time_limits {
    use super::super::{
        GIT_PUSH_TIMEOUT, GIT_REMOTE_READ_TIMEOUT, git_capture_limited, remote_timeout,
    };

    #[test]
    fn a_command_that_talks_to_a_remote_takes_its_limit_and_a_local_one_none() {
        assert_eq!(
            remote_timeout(&["push", "origin", "v1"]),
            Some(GIT_PUSH_TIMEOUT)
        );
        for read in [
            &["fetch", "origin"][..],
            &["pull"],
            &["clone", "u"],
            &["ls-remote", "--tags", "origin"],
        ] {
            assert_eq!(
                remote_timeout(read),
                Some(GIT_REMOTE_READ_TIMEOUT),
                "{read:?}"
            );
        }
        for local in [
            &["ls-remote", "--get-url", "origin"][..],
            &["tag", "-d", "v1"],
            &["rev-parse", "HEAD"],
            &[],
        ] {
            assert_eq!(remote_timeout(local), None, "{local:?}");
        }
        assert_eq!(GIT_PUSH_TIMEOUT, std::time::Duration::from_secs(600));
        assert_eq!(GIT_REMOTE_READ_TIMEOUT, std::time::Duration::from_secs(300));
    }

    #[test]
    fn a_push_to_a_remote_that_never_answers_ends_at_its_limit() {
        let _offline = crate::test_helpers::network_guard::offline_process_locked();
        if !crate::run::ToolLimit::bounds_a_terminal_prompt() {
            eprintln!(
                "skipped: anodizer holds the terminal foreground, where a push runs unlimited"
            );
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        super::init_repo_with_tags(repo.path(), &["v1.0.0"]);
        let addr = crate::test_helpers::responder::spawn_silent_listener();
        let url = format!("http://{addr}/never.git");
        let started = std::time::Instant::now();
        let err = git_capture_limited(
            repo.path(),
            &["push", &url, "refs/tags/v1.0.0"],
            Some(std::time::Duration::from_millis(500)),
            &[],
        )
        .expect_err("the push outlives its limit");
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        let text = format!("{err:#}");
        assert!(
            text.contains(&format!("git push {url} refs/tags/v1.0.0")),
            "{text}"
        );
        assert!(text.contains("did not exit within"), "{text}");
    }
}

// Every git read takes the repository root from its caller

mod git_reads_take_the_root {
    use crate::test_helpers::test_sources::{production_corpus, without_comments};
    use std::collections::BTreeSet;

    /// The readers of `crate::git` that take a repository root: every
    /// `pub` / `pub(crate)` / `pub(super)` function whose name ends in `_in`.
    fn root_taking_readers() -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        for source in production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            if !path.contains("crates/core/src/git/") {
                continue;
            }
            for line in source.text.lines() {
                let line = line.trim_start();
                let Some(rest) = ["pub fn ", "pub(crate) fn ", "pub(super) fn "]
                    .iter()
                    .find_map(|p| line.strip_prefix(p))
                else {
                    continue;
                };
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if name.ends_with("_in") {
                    names.insert(name);
                }
            }
        }
        names
    }

    /// The text of the argument list that opens at `open` (the index of `(`).
    fn call_arguments(text: &str, open: usize) -> &str {
        let mut depth = 0usize;
        for (i, c) in text[open..].char_indices() {
            match c {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return &text[open + 1..open + i];
                    }
                }
                _ => {}
            }
        }
        &text[open + 1..]
    }

    /// A path built from the process working directory: `Path::new(".")`,
    /// `PathBuf::from(".")`, with or without a `std::path::` in front, and a
    /// bare `"."` (`unwrap_or(".")`, a `"."` handed to a function as its
    /// directory), which [`cwd_reads`] counts once wherever it stands.
    const CWD_PATH_SPELLINGS: &[&str] = &["Path::new(\".\")", "PathBuf::from(\".\")", BARE_DOT];

    /// The bare `"."` literal.
    const BARE_DOT: &str = "\".\"";

    /// The string methods a `"."` is a separator or a pattern for, never a
    /// directory: `parts.join(".")`, `v.split(".")`.
    const DOT_AS_TEXT: &[&str] = &[
        "join(",
        "split(",
        "rsplit(",
        "splitn(",
        "rsplitn(",
        "split_once(",
        "rsplit_once(",
        "contains(",
        "starts_with(",
        "ends_with(",
        "strip_prefix(",
        "strip_suffix(",
        "find(",
        "rfind(",
        "replace(",
        "trim_start_matches(",
        "trim_end_matches(",
        "trim_matches(",
        "matches(",
        "push_str(",
        "eq(",
    ];

    /// The calls in `body` of a reader in `names` handed the process cwd as
    /// a root: `std::env::current_dir()`, `Path::new(".")`,
    /// `PathBuf::from(".")` or a bare `"."`.
    fn cwd_rooted_calls(body: &str, names: &BTreeSet<String>) -> Vec<String> {
        let text = without_comments(body);
        let mut found = Vec::new();
        for name in names {
            let needle = format!("{name}(");
            let mut from = 0;
            while let Some(at) = text[from..].find(&needle) {
                let start = from + at;
                from = start + needle.len();
                let before = text[..start].chars().next_back();
                if before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                    || text[..start].trim_end().ends_with("fn")
                {
                    continue;
                }
                let args = call_arguments(&text, start + name.len());
                let cwd = args.contains("current_dir(")
                    || CWD_PATH_SPELLINGS
                        .iter()
                        .any(|spelling| args.contains(spelling))
                    || args
                        .split(',')
                        .any(|a| a.trim().trim_start_matches('&').starts_with("\".\""));
                if cwd {
                    found.push(format!(
                        "{name}({})",
                        args.split_whitespace().collect::<Vec<_>>().join(" ")
                    ));
                }
            }
        }
        found
    }

    /// A git read in production code reads the repository the run is about
    /// (`Context::project_dir`, the tag command's workspace root, the
    /// directory holding the config), never the directory anodizer happened
    /// to start in. The readers that read the cwd on their own are gone, so
    /// a call with no root does not compile, and this test fails a reader
    /// that is handed the cwd as its root and a cwd variant that comes back.
    #[test]
    fn every_git_read_takes_the_root_its_caller_names() {
        let names = root_taking_readers();
        assert!(
            names.len() >= 60,
            "only {} root-taking git readers found; a rename likely hid them from the scan",
            names.len()
        );

        // `git_command` names no repository: its callers pass `-C <dir>` or
        // set the command's directory, so it has no `_in` twin to replace it.
        const NO_ROOT: &[&str] = &["git_command"];
        let mut cwd_variants = Vec::new();
        let mut cwd_calls = Vec::new();
        for source in production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            if path.contains("crates/core/src/git/") {
                for name in &names {
                    let bare = name.trim_end_matches("_in");
                    if NO_ROOT.contains(&bare) {
                        continue;
                    }
                    for prefix in ["pub fn ", "pub(crate) fn ", "pub(super) fn "] {
                        for open in ["(", "<"] {
                            if source.text.contains(&format!("{prefix}{bare}{open}")) {
                                cwd_variants.push(format!("{path}: {bare}"));
                            }
                        }
                    }
                }
            }
            for body in &source.bodies {
                for call in cwd_rooted_calls(body, &names) {
                    cwd_calls.push(format!("{path}: {call}"));
                }
            }
        }
        assert!(
            cwd_variants.is_empty(),
            "these git readers read the process cwd; take the root as an argument \
             (the `_in` reader) instead:\n{}",
            cwd_variants.join("\n")
        );
        assert!(
            cwd_calls.is_empty(),
            "these git reads are handed the process cwd as the repository; pass \
             ctx.project_dir(), the workspace root or helpers::config_root:\n{}",
            cwd_calls.join("\n")
        );
    }

    #[test]
    fn a_git_read_handed_the_cwd_is_found_in_every_spelling() {
        let names: BTreeSet<String> = ["get_all_semver_tags_in", "resolve_github_slug_in"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        for body in [
            "fn f() { let t = git::get_all_semver_tags_in(&std::env::current_dir()?, \"v\"); }",
            "fn f() { get_all_semver_tags_in(Path::new(\".\"), p) }",
            "fn f() { get_all_semver_tags_in(&PathBuf::from(\".\"), p) }",
            "fn f() { get_all_semver_tags_in(\".\".as_ref(), p); get_all_semver_tags_in(&\".\", p) }",
            "fn f() { resolve_github_slug_in(None, None, Path::new(\".\")) }",
            "fn f() {\n    get_all_semver_tags_in(\n        &std::env::current_dir().unwrap(),\n        p,\n    )\n}",
        ] {
            assert!(
                !cwd_rooted_calls(body, &names).is_empty(),
                "not found in: {body}"
            );
        }
        for body in [
            "fn f() { get_all_semver_tags_in(&ctx.project_dir(), \"v\") }",
            "fn f() { resolve_github_slug_in(None, None, &root) }",
            "fn f() { my_get_all_semver_tags_in(Path::new(\".\"), p) }",
            "pub fn get_all_semver_tags_in(root: &Path, p: &str) {}",
            "fn f() { // get_all_semver_tags_in(Path::new(\".\"), p)\n }",
            "fn f() { get_all_semver_tags_in(&root, \"./v\") }",
        ] {
            assert!(
                cwd_rooted_calls(body, &names).is_empty(),
                "reported in: {body}"
            );
        }
    }

    /// Whether `body` builds a git command with [`crate::git::git_command`]
    /// (the constructor that names no repository) without naming one: no
    /// `-C` argument and no `.current_dir(`.
    fn bare_git_command_without_a_root(body: &str) -> bool {
        let text = without_comments(body);
        let calls_bare = text.match_indices("git_command()").any(|(at, _)| {
            !text[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        calls_bare
            && !text.contains("\"-C\"")
            && !text.contains(".current_dir(")
            && !text.trim_start().starts_with("pub fn git_command()")
    }

    /// The bodies that run a `git_command()` whose `-C` comes from an
    /// argument list built elsewhere, each with where the root comes from.
    const ROOTED_ELSEWHERE: &[(&str, &str)] = &[(
        "crates/stage-changelog/src/fetch/mod.rs",
        "run_git_log runs the argument list git_log_args builds, which opens with -C <workspace root>",
    )];

    /// Every production git spawn reads the repository the run is about: a
    /// body that builds its command with `git_command()` passes `-C <root>`
    /// or sets the command's directory, since a bare spawn reads whatever
    /// directory the process started in.
    #[test]
    fn every_bare_git_command_names_its_repository() {
        let mut bare = Vec::new();
        let mut used = BTreeSet::new();
        for source in production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            for body in &source.bodies {
                if !bare_git_command_without_a_root(body) {
                    continue;
                }
                if let Some((listed, _)) = ROOTED_ELSEWHERE.iter().find(|(f, _)| path.ends_with(f))
                {
                    used.insert(*listed);
                    continue;
                }
                let head = body.lines().next().unwrap_or("").trim();
                bare.push(format!("{path}: {head}"));
            }
        }
        assert!(
            bare.is_empty(),
            "these bodies spawn git with no repository; use git_command_in(root) or pass -C:\n{}",
            bare.join("\n")
        );
        let stale: Vec<&str> = ROOTED_ELSEWHERE
            .iter()
            .map(|(f, _)| *f)
            .filter(|f| !used.contains(f))
            .collect();
        assert!(
            stale.is_empty(),
            "stale ROOTED_ELSEWHERE entries: {stale:?}"
        );
    }

    #[test]
    fn a_bare_git_command_is_told_from_a_rooted_one() {
        for body in [
            "fn f() { let o = git_command().args([\"log\"]).output(); }",
            "fn f() { let mut c = crate::git::git_command(); c.arg(\"status\"); }",
        ] {
            assert!(
                bare_git_command_without_a_root(body),
                "not found in: {body}"
            );
        }
        for body in [
            "fn f(r: &Path) { git_command().arg(\"-C\").arg(r).arg(\"log\"); }",
            "fn f(r: &Path) { git_command().args([\"status\"]).current_dir(r); }",
            "fn f(r: &Path) { git_command_in(r).arg(\"log\"); }",
            "fn f() { // git_command()\n }",
            "fn f() { my_git_command(); }",
        ] {
            assert!(
                !bare_git_command_without_a_root(body),
                "reported in: {body}"
            );
        }
    }

    /// The production reads of the process working directory, each by file
    /// with its count and why it is the right directory. `main` calls
    /// `enter_config_root` before any command runs, so a run started with
    /// `-f <repo>/.anodizer.yaml` from another directory is in the config's
    /// directory by the time any of these reads it, and each reason holds
    /// because of that move. A library caller that skips it builds its
    /// context with `ContextOptions::project_root` set (`Context::project_dir`).
    const CWD_READS: &[(&str, usize, &str)] = &[
        (
            "crates/cli/src/pipeline/config_loader.rs",
            4,
            "anchors a config the search found in the current directory, and reads an include \
             or a config named by a bare file name from the directory it is found in, which \
             enter_config_root made the config's directory",
        ),
        (
            "crates/cli/src/commands/check/determinism/mod.rs",
            1,
            "where the search for the config starts, the config's directory after enter_config_root",
        ),
        (
            "crates/cli/src/commands/helpers/context_setup.rs",
            2,
            "a bare config file name is in the current directory, the config's directory after \
             enter_config_root; with no config found the command fails on it with its own message",
        ),
        (
            "crates/cli/src/commands/release/context_setup.rs",
            1,
            "a bare config file name is in the current directory, the config's directory after \
             enter_config_root",
        ),
        (
            "crates/cli/src/commands/release/run.rs",
            1,
            "the project root when the config's directory cannot be made absolute, the current \
             directory, which enter_config_root made the config's directory",
        ),
        (
            "crates/cli/src/commands/bump/cargo_edit.rs",
            1,
            "the directory of a manifest named by a bare file name, read from the current \
             directory, the config's directory after enter_config_root",
        ),
        (
            "crates/cli/src/commands/tag/rollback/run.rs",
            1,
            "where the search for the config starts, the config's directory after enter_config_root",
        ),
        (
            "crates/core/src/path_util.rs",
            2,
            "records the directory the command was typed in, read by enter_config_root before it \
             moves, so a path flag still names the file the operator meant; and the label of \
             a path equal to the root it is shown under",
        ),
        (
            "crates/core/src/context/state.rs",
            1,
            "the test-helpers build of project_dir for a context built without a root; the \
             shipped binary panics there instead",
        ),
        (
            "crates/core/src/fs_atomic.rs",
            1,
            "the directory of a file named by a bare file name, the directory the write was \
             handed it relative to",
        ),
        (
            "crates/core/src/tool_detect.rs",
            1,
            "a relative PATH entry is read against the current directory, as the system reads it",
        ),
        (
            "crates/core/src/artifact/registry.rs",
            1,
            "a registered path is kept relative to the directory the run writes from, the \
             config's directory after enter_config_root",
        ),
        (
            "crates/core/src/template/base_tera/path.rs",
            3,
            "the abs template function names a path against the directory the run writes from, \
             the config's directory after enter_config_root, and a relative path that normalizes \
             to nothing is that directory",
        ),
        (
            "crates/stage-msi/src/template.rs",
            1,
            "an output path the run wrote relative to its own directory, the config's directory \
             after enter_config_root",
        ),
        (
            "crates/stage-pkg/src/build.rs",
            3,
            "an output path the run wrote relative to its own directory, the config's directory \
             after enter_config_root; the other two name the payload root in the listing the \
             walk builds relative to the root it was handed",
        ),
        (
            "crates/stage-nsis/src/lib.rs",
            1,
            "an output path the run wrote relative to its own directory, the config's directory \
             after enter_config_root",
        ),
        (
            "crates/stage-publish/src/cargo/manifest.rs",
            1,
            "the directory of a manifest named by a bare file name, the directory it was read from",
        ),
        (
            "crates/cli/src/commands/bump/inference.rs",
            1,
            "the git pathspec of a crate at the workspace root, read by a git spawn rooted at \
             that workspace",
        ),
        (
            "crates/cli/src/commands/init.rs",
            4,
            "init writes its config into the directory it was started in, before any config \
             exists; the other three are a crate path at the repository root written into the \
             generated config, and a manifest read relative to the root it was handed",
        ),
        (
            "crates/cli/src/commands/tag/unit_bump.rs",
            1,
            "a pathspec handed to git -C <unit root>, so it names the unit's own directory \
             and never the process directory",
        ),
        (
            "crates/cli/src/commands/tag/version_plan.rs",
            1,
            "the repository-level manifest directory, written relative to the project root \
             its callers join it to",
        ),
        (
            "crates/cli/src/commands/version_files_resolve.rs",
            1,
            "the crate path of a repository with no declared crate, joined to the project root",
        ),
        (
            "crates/core/src/template_preprocess/go_blocks.rs",
            1,
            "the Go template's dot, the innermost block's context in template text",
        ),
        (
            "crates/stage-makeself/src/lib.rs",
            1,
            "makeself's archive directory, read by a spawn whose current directory is the \
             staging directory",
        ),
        (
            "crates/stage-publish/src/aur/git_ops.rs",
            1,
            "a git add pathspec in the cloned repository the spawn is rooted at",
        ),
        (
            "crates/stage-publish/src/aur_source/publish.rs",
            1,
            "a git add pathspec in the cloned repository the spawn is rooted at",
        ),
        (
            "crates/stage-publish/src/krew/publish.rs",
            1,
            "a git add pathspec in the cloned repository the spawn is rooted at",
        ),
        (
            "crates/stage-publish/src/schemastore/publish/execute.rs",
            1,
            "a git add pathspec in the cloned repository the spawn is rooted at",
        ),
        (
            "crates/stage-publish/src/winget/publish.rs",
            1,
            "a git add pathspec in the cloned repository the spawn is rooted at",
        ),
        (
            "crates/stage-publish/src/krew/artifacts.rs",
            3,
            "krew's `files` source and destination inside the extracted archive, written into \
             the plugin manifest",
        ),
        (
            "crates/stage-publish/src/nix/publish/build.rs",
            2,
            "the archive root of an archive that wraps nothing, written into the derivation",
        ),
        (
            "crates/stage-publish/src/schema_validation/acceptance.rs",
            1,
            "the crate path of a fixture config validated in memory",
        ),
    ];

    /// The number of reads of the process working directory in `text`:
    /// `current_dir()` with no argument (not a `Command`'s
    /// `get_current_dir()`), and a path built from `"."` in a spelling
    /// [`CWD_PATH_SPELLINGS`] names, which the git reader scan refuses too.
    fn cwd_reads(text: &str) -> usize {
        let text = without_comments(text);
        let calls = text
            .match_indices("current_dir()")
            .filter(|(at, _)| {
                !text[..*at]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            })
            .count();
        // Every spelling holds a `"."`, so the literal is counted once
        // wherever it stands, unless a string method reads it as text.
        let paths = text
            .match_indices(BARE_DOT)
            .filter(|(at, _)| {
                let before = text[..*at].trim_end();
                !before.ends_with('\\')
                    && !DOT_AS_TEXT.iter().any(|method| before.ends_with(method))
                    && !before.ends_with("==")
                    && !before.ends_with("!=")
                    && !text[*at + BARE_DOT.len()..].trim_start().starts_with("==")
                    && !text[*at + BARE_DOT.len()..].trim_start().starts_with("=>")
                    // a `"." | "$"` alternation in a match pattern
                    && !text[*at + BARE_DOT.len()..].trim_start().starts_with('|')
                    && (!before.ends_with('|') || before.ends_with("||"))
            })
            .count();
        calls + paths
    }

    /// A production body reads the source tree from `Context::project_dir`
    /// or a root its caller hands it. A read of the process working
    /// directory is listed in `CWD_READS` with its count and its reason, so
    /// a new one fails until it is either rooted or listed.
    #[test]
    fn every_read_of_the_process_directory_is_listed_with_its_reason() {
        let mut found = std::collections::BTreeMap::new();
        for source in production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            // The test helpers ship only under the test-helpers feature, never in the binary.
            if path.contains("/test_helpers/") {
                continue;
            }
            let n: usize = source
                .bodies
                .iter()
                .chain(&source.items)
                .map(|b| cwd_reads(b))
                .sum();
            if n > 0 {
                let key = path
                    .find("crates/")
                    .map_or(path.clone(), |at| path[at..].to_string());
                found.insert(key, n);
            }
        }
        let listed: std::collections::BTreeMap<String, usize> = CWD_READS
            .iter()
            .map(|(f, n, _)| (f.to_string(), *n))
            .collect();
        assert_eq!(
            found, listed,
            "the production reads of the process directory differ from CWD_READS; \
             root a new read at ctx.project_dir() or the root its caller names, \
             or list it with its reason"
        );
    }

    #[test]
    fn a_read_of_the_process_directory_is_told_from_a_command_setting() {
        assert_eq!(cwd_reads("fn f() { std::env::current_dir().unwrap(); }"), 1);
        assert_eq!(
            cwd_reads("fn f() { env::current_dir()?; current_dir(); }"),
            2
        );
        assert_eq!(
            cwd_reads("fn f(c: &Command) { c.get_current_dir(); c.current_dir(d); }"),
            0
        );
        assert_eq!(cwd_reads("fn f() { // std::env::current_dir()\n }"), 0);
        assert_eq!(
            cwd_reads("fn f(p: &Path) { p.parent().unwrap_or(Path::new(\".\")); }"),
            1
        );
        assert_eq!(
            cwd_reads("fn f() { std::path::PathBuf::from(\".\"); Path::new(\"./x\"); }"),
            1
        );
        assert_eq!(
            cwd_reads(
                "fn f(m: &Map) { root.join(m.get(\"a\").copied().unwrap_or(\".\")); scan(\".\", 1); }"
            ),
            2
        );
        assert_eq!(
            cwd_reads(
                "fn f(v: &[&str], s: &str) { v.join(\".\"); s.split(\".\"); s == \".\"; \
                 match s { \".\" => 1, _ => 2 }; \"a\\\".\"; \
                 match s { \".\" | \"$\" => 1, \"\" | \".\" => 2, _ => 3 }; }"
            ),
            0
        );
        assert_eq!(
            cwd_reads("fn f(o: Option<String>) { o.unwrap_or_else(|| \".\".to_string()); }"),
            1,
            "a closure's `||` is no alternation"
        );
    }
}

/// A GitHub remote is told by its host whatever its case, userinfo or port,
/// and a host that only starts or ends like github.com is another forge.
#[test]
fn a_github_remote_is_told_by_its_host_in_every_spelling() {
    let want = Some(("owner".to_string(), "repo".to_string()));
    for url in [
        "https://GitHub.com/owner/repo.git",
        "https://x-access-token:secret@github.com/owner/repo.git",
        "https://github.com:443/owner/repo",
        "git@GITHUB.COM:owner/repo.git",
        "ssh://git@SSH.GitHub.com:443/owner/repo.git",
    ] {
        assert_eq!(parse_github_remote(url), want, "github: {url}");
    }
    for url in [
        "https://github.com.evil.example/owner/repo",
        "https://notgithub.com/owner/repo",
        "https://github.com@ghe.example.com/owner/repo",
    ] {
        assert_eq!(parse_github_remote(url), None, "not github: {url}");
    }
}

/// The remote a repository releases from is the one whose URL names the
/// repository the release publishes to (as written or as `insteadOf`
/// expands it), `origin` first when both name it, and `origin` when the
/// config names no repository or no remote names it.
#[test]
fn the_release_remote_is_the_remote_naming_the_release_repository() {
    use crate::config::Config;
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &[]);
    let git = |args: &[&str]| {
        let out = crate::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = std::process::Command::new("git");
                cmd.args(args).current_dir(dir);
                cmd
            },
            "git",
        );
        assert!(out.status.success(), "git {args:?}");
    };
    let releasing_to = |owner: &str, name: &str| {
        serde_yaml_ng::from_str::<Config>(&format!(
            "project_name: p\nrelease:\n  github: {{ owner: \"{owner}\", name: \"{name}\" }}\n"
        ))
        .unwrap()
    };
    let config = releasing_to("o", "proj");
    assert_eq!(
        super::release_remote_in(dir, &config),
        "origin",
        "no remote"
    );
    git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/me/proj-fork.git",
    ]);
    git(&["remote", "add", "upstream", "git@github.com:O/Proj.git"]);
    assert_eq!(super::release_remote_in(dir, &config), "upstream");
    assert_eq!(
        super::release_remote_in(dir, &Config::default()),
        "origin",
        "no repository named"
    );
    assert_eq!(
        super::release_remote_in(dir, &releasing_to("", "proj")),
        "origin",
        "owner left to the origin inference"
    );
    assert_eq!(
        super::release_remote_in(dir, &releasing_to("x", "y")),
        "origin",
        "no remote names it"
    );
    git(&["remote", "add", "mirror", "gh:o/proj"]);
    git(&["config", "url.https://github.com/.insteadOf", "gh:"]);
    git(&["remote", "remove", "upstream"]);
    assert_eq!(
        super::release_remote_in(dir, &config),
        "mirror",
        "an insteadOf spelling"
    );
    git(&["remote", "set-url", "origin", "https://github.com/o/proj"]);
    assert_eq!(
        super::release_remote_in(dir, &config),
        "origin",
        "origin first"
    );
}

/// The release remote names the release repository on that forge's host:
/// a mirror holding the same owner and name on another host is not it, an
/// Enterprise remote matches the host `github_urls` names with or without a
/// port, and a GitLab or Gitea release reads `gitlab_urls` / `gitea_urls`.
#[test]
fn the_release_remote_names_the_release_repository_on_its_forges_host() {
    use crate::config::Config;
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &[]);
    let git = |args: &[&str]| {
        let out = crate::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = std::process::Command::new("git");
                cmd.args(args).current_dir(dir);
                cmd
            },
            "git",
        );
        assert!(out.status.success(), "git {args:?}");
    };
    let config = |yaml: &str| serde_yaml_ng::from_str::<Config>(yaml).unwrap();
    let github = config("project_name: p\nrelease:\n  github: { owner: o, name: proj }\n");
    git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/me/proj-fork.git",
    ]);
    git(&["remote", "add", "mirror", "https://gitlab.com/o/proj.git"]);
    assert_eq!(
        super::release_remote_in(dir, &github),
        "origin",
        "a GitLab mirror of a GitHub release repository is not the release remote"
    );
    git(&["remote", "add", "upstream", "git@github.com:o/proj.git"]);
    assert_eq!(super::release_remote_in(dir, &github), "upstream");
    let templated = config(
        "project_name: proj\nvariables:\n  org: o\nrelease:\n  github: { owner: \"{{ .Var.org }}\", name: \"{{ .ProjectName }}\" }\n",
    );
    let choice = super::release_remote_choice_in(dir, &templated);
    assert_eq!(
        (choice.name.as_str(), choice.fallback_warning()),
        ("upstream", None),
        "a templated owner and name are matched as they render"
    );
    let unrenderable =
        config("project_name: p\nrelease:\n  github: { owner: o, name: \"{{ .Tag }}\" }\n");
    let choice = super::release_remote_choice_in(dir, &unrenderable);
    assert_eq!(
        (choice.name.as_str(), choice.fallback_warning()),
        ("origin", None),
        "a name that renders only in a run leaves origin standing in unremarked"
    );
    let gitlab = config("project_name: p\nrelease:\n  gitlab: { owner: o, name: proj }\n");
    assert_eq!(super::release_remote_in(dir, &gitlab), "mirror");
    let enterprise = config(
        "project_name: p\ngithub_urls:\n  api: https://ghe.example.com:8443/api/v3/\nrelease:\n  github: { owner: o, name: proj }\n",
    );
    assert_eq!(
        super::release_remote_in(dir, &enterprise),
        "origin",
        "a github.com remote is not an Enterprise release's remote"
    );
    git(&[
        "remote",
        "add",
        "ghe",
        "ssh://git@ghe.example.com:2222/o/proj.git",
    ]);
    assert_eq!(super::release_remote_in(dir, &enterprise), "ghe");
    let gitea = config(
        "project_name: p\ngitea_urls:\n  api: https://git.example.org/api/v1\nrelease:\n  gitea: { owner: o, name: proj }\n",
    );
    assert_eq!(
        super::release_remote_in(dir, &gitea),
        "origin",
        "no remote on the Gitea host"
    );
    git(&["remote", "add", "forge", "https://git.example.org/o/proj"]);
    assert_eq!(super::release_remote_in(dir, &gitea), "forge");
    let self_hosted_gitlab = config(
        "project_name: p\ngitlab_urls:\n  api: https://gl.example.net/api/v4\n  download: https://gl.example.net\nrelease:\n  gitlab: { owner: o, name: proj }\n",
    );
    assert_eq!(
        super::release_remote_in(dir, &self_hosted_gitlab),
        "origin",
        "a gitlab.com remote is not a self-hosted GitLab release's remote"
    );
}

/// An `origin` that `url.<base>.insteadOf` rewrites to a local mirror still
/// names its repository by the URL written in the config.
#[test]
fn an_origin_rewritten_to_a_local_mirror_is_read_by_its_written_url() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &[]);
    let mirror = tempfile::TempDir::new().unwrap();
    for args in [
        vec![
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widget.git",
        ],
        vec![
            "config",
            &format!("url.{}.insteadOf", mirror.path().display()),
            "https://github.com/acme/widget.git",
        ],
    ] {
        let out = crate::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = std::process::Command::new("git");
                cmd.args(&args).current_dir(dir);
                cmd
            },
            "git",
        );
        assert!(out.status.success(), "git {args:?}");
    }
    let pair = ("acme".to_string(), "widget".to_string());
    assert_eq!(super::remote::detect_github_repo_in(dir).unwrap(), pair);
    assert_eq!(super::remote::detect_owner_repo_in(dir).unwrap(), pair);
    assert_eq!(
        super::detect_remote_web_base_in(dir).unwrap(),
        "https://github.com/acme/widget"
    );
    assert_eq!(
        super::detect_origin_remote_host_in(dir).as_deref(),
        Some("github.com")
    );
}

/// Each spelling a remote of the release repository is written in is the
/// release remote: a port, another case, GitHub's ssh host on port 443, a
/// trailing slash, an Enterprise host named by its API alone and one served
/// under a base path. A remote on a host the config does not name, and a
/// mirror on another forge, leave `origin` standing in, with the warning
/// naming the repository.
#[test]
fn every_spelling_of_the_release_repository_names_the_release_remote() {
    use crate::config::Config;
    let github = "release:\n  github: { owner: Acme, name: Proj }\n";
    let cases: &[(&str, &str, &str, &str)] = &[
        (
            "ssh-port22",
            "ssh://git@github.com:22/Acme/Proj.git",
            "",
            "up",
        ),
        ("https-case", "https://GitHub.com/ACME/proj.git", "", "up"),
        (
            "ssh443",
            "ssh://git@ssh.github.com:443/acme/proj.git",
            "",
            "up",
        ),
        ("trailing-slash", "https://github.com/acme/proj/", "", "up"),
        (
            "ghe-api-only",
            "https://ghe.corp/acme/proj.git",
            "github_urls:\n  api: https://ghe.corp/api/v3/\n",
            "up",
        ),
        (
            "ghe-no-urls",
            "https://ghe.corp/acme/proj.git",
            "",
            "origin",
        ),
        (
            "ghe-pathprefix",
            "https://corp.example/git/acme/proj.git",
            "github_urls:\n  api: https://corp.example/git/api/v3/\n  download: https://corp.example/git/\n",
            "up",
        ),
        (
            "gitlab-mirror",
            "git@gitlab.com:acme/proj.git",
            "",
            "origin",
        ),
    ];
    for (label, url, urls, expected) in cases {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path();
        init_repo_with_tags(dir, &[]);
        for (name, remote) in [("origin", "https://github.com/me/fork.git"), ("up", url)] {
            let out = crate::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = std::process::Command::new("git");
                    cmd.args(["remote", "add", name, remote]).current_dir(dir);
                    cmd
                },
                "git",
            );
            assert!(out.status.success(), "{label}: git remote add {name}");
        }
        let config: Config =
            serde_yaml_ng::from_str(&format!("project_name: p\n{urls}{github}")).unwrap();
        let choice = super::release_remote_choice_in(dir, &config);
        assert_eq!(choice.name, *expected, "{label}: {url}");
        assert_eq!(super::release_remote_in(dir, &config), *expected, "{label}");
        let warning = choice.fallback_warning();
        if *expected == "origin" {
            let host = if urls.is_empty() {
                "github.com"
            } else {
                "corp"
            };
            let warning = warning.unwrap_or_else(|| panic!("{label}: no fallback warning"));
            assert!(
                warning.starts_with(&format!(
                    "no remote names the release repository Acme/Proj ({host}), so tags are read from 'origin'"
                )),
                "{label}: {warning}"
            );
            assert!(
                warning.contains("--push-remote <remote>"),
                "{label}: {warning}"
            );
        } else {
            assert_eq!(warning, None, "{label}");
        }
    }
    // A clone with no `origin` reads its own tags; no remote is named.
    let tmp = tempfile::TempDir::new().unwrap();
    init_repo_with_tags(tmp.path(), &[]);
    let config: Config = serde_yaml_ng::from_str(&format!("project_name: p\n{github}")).unwrap();
    let choice = super::release_remote_choice_in(tmp.path(), &config);
    assert_eq!(choice.name, "origin");
    assert_eq!(choice.fallback_warning(), None, "no remote at all");
}

/// An ssh config alias (`git@github-work:acme/proj.git`) names the release
/// remote only when `ssh -G` resolves it to the forge's host: an alias for
/// another host, and an ssh that refuses the name, leave `origin` standing
/// in with the warning.
#[test]
#[serial_test::serial(path_env)]
fn an_ssh_alias_names_the_release_remote_only_when_ssh_resolves_it_to_the_forge() {
    use crate::config::Config;
    let config: Config = serde_yaml_ng::from_str(
        "project_name: p\nrelease:\n  github: { owner: acme, name: proj }\n",
    )
    .unwrap();
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    init_repo_with_tags(dir, &[]);
    for (name, remote) in [
        ("origin", "https://github.com/me/fork.git"),
        ("up", "git@github-work:acme/proj.git"),
    ] {
        let out = crate::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = std::process::Command::new("git");
                cmd.args(["remote", "add", name, remote]).current_dir(dir);
                cmd
            },
            "git",
        );
        assert!(out.status.success(), "git remote add {name}");
    }
    for (label, stdout, exit, expected) in [
        (
            "resolves to github.com",
            "user git\nhostname github.com\nport 22\n",
            0,
            "up",
        ),
        (
            "resolves to ssh.github.com",
            "hostname ssh.github.com\nport 443\n",
            0,
            "up",
        ),
        (
            "resolves elsewhere",
            "hostname git.example.org\n",
            0,
            "origin",
        ),
        ("ssh refuses the name", "", 255, "origin"),
    ] {
        let tools = crate::test_helpers::fake_tool::FakeToolDir::new();
        tools.tool("ssh").stdout(stdout).exit(exit).install();
        let _path = tools.activate();
        let choice = super::release_remote_choice_in(dir, &config);
        assert_eq!(choice.name, expected, "{label}");
        assert_eq!(
            choice.fallback_warning().is_some(),
            expected == "origin",
            "{label}"
        );
        let calls = tools.calls("ssh");
        assert!(
            !calls.is_empty() && calls.iter().all(|c| c == &["-G", "github-work"]),
            "{label}: {calls:?}"
        );
    }
    // An ssh whose `Match exec` never returns is ended at the limit and the
    // alias names no release remote.
    let tools = crate::test_helpers::fake_tool::FakeToolDir::new();
    tools
        .tool("ssh")
        .stdout("hostname github.com\n")
        .sleeps(5)
        .install();
    let _path = tools.activate();
    let _short = crate::run::shorten_fixed_limits(std::time::Duration::from_millis(500));
    let started = std::time::Instant::now();
    let choice = super::release_remote_choice_in(dir, &config);
    assert_eq!(choice.name, "origin", "an ssh past its limit");
    assert!(choice.fallback_warning().is_some(), "an ssh past its limit");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "the ssh read was not ended at its limit: {:?}",
        started.elapsed()
    );
}

/// Every production function that lists a remote's tags to read a tag
/// family's newest tag names the remote through the one resolver
/// ([`super::release_remote_in`], or `anodizer tag`'s `push_remote`, which
/// defers to it unless `--push-remote` is given), so `tag`, `check config`,
/// preflight and the release's make_latest and promote list one remote.
#[test]
fn every_remote_tag_listing_names_its_remote_through_the_release_remote_resolver() {
    use crate::test_helpers::test_sources::{production_corpus, without_comments};
    let mut listers = Vec::new();
    for source in production_corpus() {
        if source.path.ends_with("git/tags/discover.rs") {
            continue;
        }
        let path = &source.path;
        for body in source.bodies.iter().map(|b| without_comments(b)) {
            let lists = [
                "RemoteTags::read(",
                "RemoteTags::read_rehearsal(",
                "RemoteTags::read_for_a_tag_run(",
                "list_remote_tag_names_in(",
            ]
            .iter()
            .any(|call| body.contains(call));
            if !lists {
                continue;
            }
            let name = body.lines().next().unwrap_or_default().trim().to_string();
            listers.push(name.clone());
            // `check config` writes nothing, so a hung remote may hold it for
            // the rehearsal limit only.
            assert!(
                !name.contains("fn families_ahead_warnings(")
                    || (body.contains("RemoteTags::read_rehearsal(")
                        && !body.contains("RemoteTags::read(")),
                "{} `{name}` lists under the real-run limit",
                path.display()
            );
            assert!(
                body.contains("release_remote_in(")
                    || body.contains("release_remote_choice_in(")
                    || body.contains("push_remote("),
                "{} `{name}` lists a remote's tags without naming the remote through \
                 release_remote_in, release_remote_choice_in or push_remote",
                path.display()
            );
        }
    }
    assert!(
        listers.len() >= 5,
        "the scan found the listings it holds: {listers:#?}"
    );
    assert!(
        listers
            .iter()
            .any(|l| l.contains("fn families_ahead_warnings(")),
        "the check config listing is among them: {listers:#?}"
    );
}
