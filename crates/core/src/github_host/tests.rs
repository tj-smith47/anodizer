use super::*;
use crate::MapEnvSource;

fn urls(api: Option<&str>, download: Option<&str>) -> GitHubUrlsConfig {
    GitHubUrlsConfig {
        api: api.map(str::to_string),
        download: download.map(str::to_string),
        ..Default::default()
    }
}

#[test]
fn the_api_base_reads_the_config_then_the_test_hook_then_github_com() {
    let hook = MapEnvSource::new().with("ANODIZER_GITHUB_API_BASE", "http://127.0.0.1:9/");
    let ghes = urls(Some("https://ghe.example.com/api/v3/"), None);
    assert_eq!(
        api_base(Some(&ghes), &hook),
        "https://ghe.example.com/api/v3"
    );
    assert_eq!(api_base(None, &hook), "http://127.0.0.1:9");
    assert_eq!(
        api_base(Some(&urls(Some("  "), None)), &MapEnvSource::new()),
        GITHUB_API
    );
    assert_eq!(api_base(None, &MapEnvSource::new()), GITHUB_API);
}

#[test]
fn the_web_base_reads_the_download_url_then_the_api_host() {
    assert_eq!(web_base(None), GITHUB_WEB);
    assert_eq!(
        web_base(Some(&urls(
            Some("https://ghe.example.com/api/v3"),
            Some("https://dl.example.com/")
        ))),
        "https://dl.example.com"
    );
    assert_eq!(
        web_base(Some(&urls(Some("http://127.0.0.1:8080/api/v3"), None))),
        "http://127.0.0.1:8080"
    );
    assert_eq!(
        web_base(Some(&urls(Some("https://api.acme.ghe.com"), None))),
        "https://acme.ghe.com"
    );
    assert_eq!(web_base(Some(&urls(Some(GITHUB_API), None))), GITHUB_WEB);
}

#[test]
fn a_repository_and_its_clone_url_sit_under_the_web_base() {
    let ghes = urls(Some("https://ghe.example.com/api/v3"), None);
    assert_eq!(
        repo_url(Some(&ghes), "o", "r"),
        "https://ghe.example.com/o/r"
    );
    assert_eq!(clone_url(None, "o", "r"), "https://github.com/o/r.git");
}

#[test]
fn the_upload_base_reads_the_config() {
    assert_eq!(upload_base(None), GITHUB_UPLOADS);
    let cfg = GitHubUrlsConfig {
        upload: Some("https://ghe.example.com/api/uploads/".into()),
        ..Default::default()
    };
    assert_eq!(
        upload_base(Some(&cfg)),
        "https://ghe.example.com/api/uploads"
    );
}

#[test]
fn a_github_com_address_is_told_by_its_host() {
    assert!(is_github_com("https://github.com/o/r"));
    assert!(is_github_com("https://api.github.com"));
    assert!(!is_github_com("https://ghe.example.com/o/r"));
    assert!(!is_github_com("https://notgithub.com/o"));
}

/// The github.com literals of one production source, each as written.
/// A mention in a comment is no literal and is not read.
fn github_literals(text: &str) -> Vec<String> {
    use crate::test_helpers::test_sources::literal_spans;
    literal_spans(text)
        .into_iter()
        .map(|span| text[span].to_string())
        .filter(|literal| literal.contains("github.com"))
        .collect()
}

/// Each production literal naming github.com outside this module, by file and
/// a text the literal holds, with why it is not a host the run talks to.
/// An entry whose file is empty matches in every file.
const NOT_A_HOST_ADDRESS: &[(&str, &str, &str)] = &[
    (
        "crates/core/src/test_helpers/fake_tool.rs",
        "${GH_HOST:-github.com}",
        "the host a fake gh reads when GH_HOST is unset, as real gh does",
    ),
    (
        "",
        "github.com/tj-smith47/anodizer",
        "anodizer's own repository: the attribution, generated-file headers and feedback links",
    ),
    (
        "crates/stage-publish/src/homebrew_core/resolve.rs",
        "github.com remote",
        "prose: homebrew-core lives on github.com, whatever host the project uses",
    ),
    (
        "crates/core/src/git/github_api.rs",
        "anodizer@users.noreply.github.com",
        "the commit author address of anodizer's own bot identity",
    ),
    (
        "crates/core/src/git/remote.rs",
        "github.com",
        "the remote parser reads github.com's ssh spellings out of a remote URL",
    ),
    (
        "crates/core/src/git/gh_cli.rs",
        "github.com",
        "the gh host mapping: api.github.com and *.github.com are the host gh calls github.com",
    ),
    (
        "crates/stage-publish/src/krew/manifest.rs",
        "krew.googlecontainertools.github.com/v1alpha2",
        "the krew manifest's apiVersion, a name and no address",
    ),
    (
        "crates/stage-publish/src/schema_validation/acceptance.rs",
        "https://github.com/acme/widget/releases/download/",
        "a sample manifest the schema acceptance check validates, never fetched",
    ),
];

#[test]
fn every_github_address_is_built_from_the_one_home() {
    use crate::test_helpers::test_sources::production_corpus;
    let mut offenders = Vec::new();
    let mut used = vec![false; NOT_A_HOST_ADDRESS.len()];
    let mut read = 0usize;
    for source in production_corpus() {
        let path = source.path.display().to_string().replace('\\', "/");
        let Some(start) = path.find("crates/") else {
            continue;
        };
        let rel = &path[start..];
        read += 1;
        if rel == "crates/core/src/github_host.rs" {
            continue;
        }
        for literal in github_literals(&source.text) {
            match NOT_A_HOST_ADDRESS.iter().position(|(file, needle, _)| {
                (file.is_empty() || *file == rel) && literal.contains(needle)
            }) {
                Some(i) => used[i] = true,
                None => offenders.push(format!("{rel}: {literal}")),
            }
        }
    }
    assert!(read > 700, "the scan read only {read} production sources");
    assert!(
        offenders.is_empty(),
        "build a GitHub address through anodizer_core::github_host (api_base, web_base, \
         repo_url, clone_url, GITHUB_WEB for a github.com-only index), or list the \
         literal in NOT_A_HOST_ADDRESS with its reason: {offenders:#?}"
    );
    let stale: Vec<_> = NOT_A_HOST_ADDRESS
        .iter()
        .zip(&used)
        .filter(|(_, u)| !**u)
        .map(|((file, needle, _), _)| format!("{file}: {needle}"))
        .collect();
    assert!(
        stale.is_empty(),
        "these entries match no literal: {stale:#?}"
    );
}

#[test]
fn the_github_literal_scan_reads_every_spelling_of_a_literal_and_no_comment() {
    let text = concat!(
        "// see https://github.com/a/b\n",
        "/// https://github.com/doc/link\n",
        "fn f() {\n",
        "    let a = \"https://github.com/plain\";\n",
        "    let b = r#\"https://github.com/raw\"#;\n",
        "    let c = \"first line \\\n             https://github.com/continued\";\n",
        "    let d = \"https://ghe.example.com/x\";\n",
        "}\n",
    );
    let found = github_literals(text);
    assert_eq!(found.len(), 3, "{found:#?}");
    assert!(found[0].contains("/plain"));
    assert!(found[1].contains("/raw"));
    assert!(found[2].contains("/continued"));
}

/// The calls in `text` that read the API base with no `github_urls`, each as
/// written. Comments are left out first, so a mention in prose is no call.
fn unconfigured_api_base_calls(text: &str) -> Vec<String> {
    use crate::test_helpers::test_sources::{cached_regex, without_comments};
    let code = without_comments(text);
    cached_regex(r"\bapi_base\(\s*None\b")
        .find_iter(&code)
        .map(|m| m.as_str().to_string())
        .collect()
}

#[test]
fn every_public_index_base_is_read_through_its_named_helper() {
    use crate::test_helpers::test_sources::production_corpus;
    let mut offenders = Vec::new();
    for source in production_corpus() {
        let path = source.path.display().to_string().replace('\\', "/");
        let Some(start) = path.find("crates/") else {
            continue;
        };
        let rel = &path[start..];
        if rel == "crates/core/src/github_host.rs" {
            continue;
        }
        for call in unconfigured_api_base_calls(&source.text) {
            offenders.push(format!("{rel}: {call}"));
        }
    }
    assert!(
        offenders.is_empty(),
        "an API base read with no github_urls ignores a GitHub Enterprise config: pass the \
         run's github_urls to api_base, or call public_index_api_base for an index that \
         lives on github.com: {offenders:#?}"
    );
}

#[test]
fn the_unconfigured_base_scan_reads_each_spelling_and_no_comment() {
    let text = concat!(
        "// api_base(None, env) in a comment\n",
        "fn f() {\n",
        "    let a = api_base(None, env);\n",
        "    let b = anodizer_core::github_host::api_base(\n        None,\n        env,\n    );\n",
        "    let c = api_base(Some(&urls), env);\n",
        "    let d = public_index_api_base(env);\n",
        "}\n",
    );
    assert_eq!(unconfigured_api_base_calls(text).len(), 2);
}

#[test]
fn the_public_index_base_ignores_the_config_and_reads_the_test_hook() {
    let env = crate::MapEnvSource::new();
    assert_eq!(public_index_api_base(&env), GITHUB_API);
    let env = crate::MapEnvSource::new().with("ANODIZER_GITHUB_API_BASE", "http://127.0.0.1:1/");
    assert_eq!(public_index_api_base(&env), "http://127.0.0.1:1");
}

/// The calls in `text` that read the `GITHUB_API` const itself, each as
/// written. Comments are left out first.
fn github_api_const_reads(text: &str) -> Vec<String> {
    use crate::test_helpers::test_sources::{cached_regex, without_comments};
    let code = without_comments(text);
    cached_regex(r"\bGITHUB_API\b")
        .find_iter(&code)
        .map(|m| m.as_str().to_string())
        .collect()
}

/// A base read from the const skips the `ANODIZER_GITHUB_API_BASE` hook a
/// test points at a loopback stub, so the call reaches api.github.com from
/// a test run: every base goes through `api_base` or `public_index_api_base`.
#[test]
fn no_production_base_reads_the_github_api_const_past_its_resolver() {
    use crate::test_helpers::test_sources::production_corpus;
    let mut offenders = Vec::new();
    for source in production_corpus() {
        let path = source.path.display().to_string().replace('\\', "/");
        let Some(start) = path.find("crates/") else {
            continue;
        };
        let rel = &path[start..];
        if rel == "crates/core/src/github_host.rs" {
            continue;
        }
        if !github_api_const_reads(&source.text).is_empty() {
            offenders.push(rel.to_string());
        }
    }
    assert!(
        offenders.is_empty(),
        "read the API base through github_host::api_base (the run's github_urls) or \
         public_index_api_base (an index on github.com), never GITHUB_API: {offenders:#?}"
    );
}

#[test]
fn the_const_scan_reads_a_use_and_no_comment() {
    let text = concat!(
        "// GITHUB_API in a comment\n",
        "fn f() { let a = anodizer_core::github_host::GITHUB_API; }\n",
        "fn g() { let b = GITHUB_API_BASE; }\n",
    );
    assert_eq!(github_api_const_reads(text).len(), 1);
}
