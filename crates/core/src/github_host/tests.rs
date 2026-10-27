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
fn the_upload_base_reads_the_config_then_the_test_hook_then_github_com() {
    let none = MapEnvSource::new();
    let hook = MapEnvSource::new().with("ANODIZER_GITHUB_API_BASE", "http://127.0.0.1:9/");
    assert_eq!(upload_base(None, &none), GITHUB_UPLOADS);
    assert_eq!(upload_base(None, &hook), "http://127.0.0.1:9");
    let cfg = GitHubUrlsConfig {
        upload: Some("https://ghe.example.com/api/uploads/".into()),
        ..Default::default()
    };
    assert_eq!(
        upload_base(Some(&cfg), &hook),
        "https://ghe.example.com/api/uploads"
    );
}

#[test]
fn a_github_com_address_is_told_by_its_host() {
    assert!(is_github_com("https://github.com/o/r"));
    assert!(is_github_com("https://api.github.com"));
    assert!(!is_github_com("https://ghe.example.com/o/r"));
    assert!(!is_github_com("https://notgithub.com/o"));
    assert!(is_github_com("https://GitHub.COM/o/r"));
    assert!(is_github_com("https://api.github.com:443/repos"));
    assert!(is_github_com(
        "https://x-access-token:secret@github.com/o/r.git"
    ));
    assert!(is_github_com("github.com"));
    assert!(is_github_com("github.com."));
    assert!(is_github_com("API.GitHub.com:8443"));
    assert!(!is_github_com("https://user:pass@ghe.example.com/o/r"));
    assert!(!is_github_com("https://github.com@ghe.example.com/o/r"));
    assert!(!is_github_com("https://github.com.evil.example/o"));
    assert!(!is_github_com("ghe.example.com:8443"));
    assert!(!is_github_com(""));
}

/// The GitHub host names a literal can hold: github.com and its
/// subdomains (`api.`, `uploads.`, `codeload.`), and GitHub's content hosts
/// (`raw.`, `objects.`, `gist.`, `token.actions.githubusercontent.com`).
const GITHUB_HOST_NAMES: &[&str] = &["github.com", "githubusercontent.com"];

/// The GitHub literals of one production source, each as written.
/// A mention in a comment is no literal and is not read.
fn github_literals(text: &str) -> Vec<String> {
    use crate::test_helpers::test_sources::literal_spans;
    literal_spans(text)
        .into_iter()
        .map(|span| text[span].to_string())
        .filter(|literal| {
            let lower = literal.to_ascii_lowercase();
            GITHUB_HOST_NAMES.iter().any(|host| lower.contains(host))
        })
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
        "crates/stage-publish/src/krew/manifest.rs",
        "krew.googlecontainertools.github.com/v1alpha2",
        "the krew manifest's apiVersion, a name and no address",
    ),
    (
        "crates/stage-sign/src/verify.rs",
        "https://token.actions.githubusercontent.com",
        "the OIDC issuer public Fulcio records for an Actions job, compared against a certificate and never requested; another issuer is set with sign verify's certificate_oidc_issuer",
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
        "    let e = \"https://raw.githubusercontent.com/o/r/main/x\";\n",
        "    let f = \"https://codeload.github.com/o/r/tar.gz/v1\";\n",
        "    let g = \"https://objects.githubusercontent.com/x\";\n",
        "    let h = \"https://GitHub.com/upper\";\n",
        "}\n",
    );
    let found = github_literals(text);
    assert_eq!(found.len(), 7, "{found:#?}");
    assert!(found[3].contains("raw.githubusercontent"));
    assert!(found[4].contains("codeload"));
    assert!(found[5].contains("objects.githubusercontent"));
    assert!(found[6].contains("/upper"));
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

/// The section a publisher page carries for the host its requests reach.
fn github_host_section(page: &str) -> Option<String> {
    let start = page.find("\n## GitHub host\n")?;
    let rest = &page[start + 1..];
    let end = rest[3..].find("\n## ").map_or(rest.len(), |i| i + 3);
    Some(rest[..end].to_string())
}

/// A publisher directory's page: `homebrew_core` is `homebrew-core.md`.
/// The homebrew publisher also writes casks, documented on their own page.
fn publisher_pages(dir: &str) -> Vec<String> {
    let page = format!("publish/{}.md", dir.replace('_', "-"));
    if dir == "homebrew" {
        vec![page, "publish/homebrew-casks.md".to_string()]
    } else {
        vec![page]
    }
}

#[test]
fn every_github_publisher_page_states_the_host_its_requests_reach() {
    use crate::test_helpers::docs_pages::{docs_pages, read_docs_page};
    use crate::test_helpers::test_sources::production_corpus;
    use std::collections::BTreeSet;
    let mut configured = BTreeSet::new();
    let mut public = BTreeSet::new();
    let mut publishers = BTreeSet::new();
    for source in production_corpus() {
        let path = source.path.display().to_string().replace('\\', "/");
        let Some(start) = path.find("crates/stage-publish/src/") else {
            continue;
        };
        let rel = &path[start + "crates/stage-publish/src/".len()..];
        let Some((dir, _)) = rel.split_once('/') else {
            continue;
        };
        if dir == "util" {
            continue;
        }
        if source.text.contains("Publisher for ") {
            publishers.insert(dir.to_string());
        }
        if source.text.contains("RepoHome::configured(") {
            configured.insert(dir.to_string());
        }
        if source.text.contains("RepoHome::PublicIndex")
            || source.text.contains("public_index_api_base(")
        {
            public.insert(dir.to_string());
        }
    }
    // A directory that holds no publisher (the shared preflight checkers)
    // has no page of its own; the publisher it serves states the host.
    configured.retain(|d| publishers.contains(d));
    public.retain(|d| publishers.contains(d) && !configured.contains(d));
    assert!(
        configured.len() >= 3 && public.len() >= 4,
        "the scan read the GitHub publishers: configured {configured:?}, public {public:?}"
    );
    let mut stated = BTreeSet::new();
    let mut problems = Vec::new();
    for (dirs, needles) in [
        (
            &configured,
            [
                "goes to the GitHub host `github_urls` names",
                "`github_urls.api`",
                "`github_urls.download`",
            ],
        ),
        (
            &public,
            [
                "lives on github.com",
                "to github.com",
                "whatever `github_urls` names",
            ],
        ),
    ] {
        for dir in dirs {
            for page in publisher_pages(dir) {
                stated.insert(page.clone());
                match github_host_section(&read_docs_page(&page)) {
                    None => problems.push(format!("{page}: no `## GitHub host` section ({dir})")),
                    Some(section) => {
                        for needle in needles {
                            if !section.contains(needle) {
                                problems.push(format!(
                                    "{page}: the GitHub host section does not say {needle:?}"
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    for page in docs_pages() {
        let page = page.display().to_string();
        if !stated.contains(&page) && github_host_section(&read_docs_page(&page)).is_some() {
            problems.push(format!(
                "{page}: a `## GitHub host` section on a page of no GitHub publisher"
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn the_github_host_section_is_read_up_to_the_next_heading() {
    let page = "# T\n\n## GitHub host\n\nto github.com\n\n## Authentication\n\nx\n";
    assert_eq!(
        github_host_section(page).as_deref(),
        Some("## GitHub host\n\nto github.com\n")
    );
    assert_eq!(github_host_section("# T\n\n## Other\n"), None);
    assert_eq!(
        github_host_section("x\n## GitHub host\n\nlast").as_deref(),
        Some("## GitHub host\n\nlast")
    );
}

#[test]
fn the_api_base_test_hook_is_read_only_in_a_test_helpers_build() {
    use crate::test_helpers::test_sources::{production_corpus, without_comments};
    let mut readers = Vec::new();
    for source in production_corpus() {
        let path = source.path.display().to_string().replace('\\', "/");
        // The test helpers set the variable on a child they spawn; they ship
        // only under the test-helpers feature and read nothing from it.
        if path.contains("/src/test_helpers/") {
            continue;
        }
        for body in &source.bodies {
            if without_comments(body).contains("\"ANODIZER_GITHUB_API_BASE\"") {
                let name = body.lines().next().unwrap_or_default().trim().to_string();
                readers.push(format!("{path}: {name}"));
            }
        }
    }
    assert_eq!(
        readers.len(),
        1,
        "only github_host's test_hook may read ANODIZER_GITHUB_API_BASE: {readers:#?}"
    );
    assert!(
        readers[0].contains("crates/core/src/github_host.rs")
            && readers[0].contains("fn test_hook"),
        "{readers:#?}"
    );
    let text = include_str!("../github_host.rs");
    let reader = text
        .find("configured(env.var(\"ANODIZER_GITHUB_API_BASE\")")
        .expect("the hook reader");
    let gate = text[..reader]
        .rfind("#[cfg(")
        .map(|i| &text[i..text[i..].find('\n').map_or(text.len(), |e| i + e)]);
    assert_eq!(gate, Some("#[cfg(feature = \"test-helpers\")]"));
}
