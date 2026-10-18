//! The one reader of a docker image reference.
//!
//! A reference names one repository in several spellings: `alpine`,
//! `library/alpine`, `docker.io/library/alpine:latest` and
//! `index.docker.io/library/alpine@sha256:…` are the same Docker Hub
//! repository. [`parse_image_ref`] reads them all to one [`ImageRef`], so two
//! spellings compare equal through [`ImageRef::canonical_repository`].

use anyhow::Result;

/// The registry a reference with no host component belongs to.
pub const DEFAULT_REGISTRY: &str = "docker.io";

/// The namespace a bare Docker Hub name (`alpine`) lives in.
pub const DOCKER_HUB_DEFAULT_NAMESPACE: &str = "library";

/// The tag a reference with neither tag nor digest means.
pub const DEFAULT_TAG: &str = "latest";

/// The digest algorithms a reference may name, each with the length of its
/// lowercase hex encoding: the set go-digest (`opencontainers/go-digest`)
/// validates, which docker refuses any other algorithm against.
const DIGEST_ALGORITHMS: &[(&str, usize)] = &[("sha256", 64), ("sha384", 96), ("sha512", 128)];

/// The digest forms [`DIGEST_ALGORITHMS`] admits, for a refusal:
/// `sha256:<64 lowercase hex>, sha384:<96 lowercase hex> or sha512:<128 lowercase hex>`.
fn digest_forms() -> String {
    let forms: Vec<String> = DIGEST_ALGORITHMS
        .iter()
        .map(|(name, len)| format!("{name}:<{len} lowercase hex>"))
        .collect();
    match forms.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => String::new(),
    }
}

/// Hosts that name Docker Hub besides [`DEFAULT_REGISTRY`].
const DOCKER_HUB_ALIASES: &[&str] = &["index.docker.io", "registry-1.docker.io"];

/// A docker image reference split into registry, repository, tag and digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRef {
    /// The registry (`ghcr.io`, `docker.io`), folded to lowercase; every
    /// Docker Hub host is `docker.io`.
    pub registry: String,
    /// The repository path (`owner/app`, `library/alpine`).
    pub repository: String,
    /// The manifest the reference names: its digest when it has one, else
    /// its tag, else [`DEFAULT_TAG`].
    pub reference: String,
    /// The tag as written (`v1` of `app:v1@sha256:…`), `None` when it has
    /// none.
    pub tag: Option<String>,
    /// The digest as written (`sha256:…`), `None` when it has none.
    pub digest: Option<String>,
}

impl ImageRef {
    /// `registry/repository`, the reference without its tag or digest, the
    /// same text for every spelling of one repository.
    ///
    /// ```
    /// use anodizer_core::image_ref::parse_image_ref;
    /// let a = parse_image_ref("alpine").unwrap();
    /// let b = parse_image_ref(&format!("index.docker.io/library/alpine@sha256:{}", "ab".repeat(32))).unwrap();
    /// assert_eq!(a.canonical_repository(), "docker.io/library/alpine");
    /// assert_eq!(a.canonical_repository(), b.canonical_repository());
    /// ```
    pub fn canonical_repository(&self) -> String {
        format!("{}/{}", self.registry, self.repository)
    }
}

/// Split a docker image reference (`[host/]path[:tag][@digest]`) into
/// registry, repository, tag and digest.
///
/// The grammar is the one docker applies (`splitDockerDomain` in
/// distribution's `reference` package): the digest is everything after the
/// `@`; the first path component is the registry when it looks like a host
/// (it holds a `.` or a `:`, is `localhost`, or holds an uppercase letter,
/// which a repository path never does), and the host is folded to
/// lowercase, as DNS reads it; otherwise the reference belongs to Docker
/// Hub, where a name with no namespace lives under `library/`. A `:` after
/// the last `/` starts the tag, so a registry port (`registry:5000/app`)
/// stays in the registry. A first component holding a template expression
/// (`{{ .Env.REGISTRY }}/app`) is a host whose name is known only once
/// rendered, so it is kept as written: two spellings of the same
/// unrendered template still compare equal.
///
/// A digest is `<algorithm>:<hex>`: `sha256` with 64 lowercase hex digits,
/// `sha384` with 96 or `sha512` with 128. A digest holding a template
/// expression (`@{{ .Env.DIGEST }}`) is known only once rendered and is kept
/// as written.
///
/// # Errors
///
/// The reference is empty, or names no repository, an empty tag, or a
/// digest that is not one of the forms above.
pub fn parse_image_ref(image: &str) -> Result<ImageRef> {
    let image = image.trim();
    anyhow::ensure!(!image.is_empty(), "empty image reference");
    let (name, digest) = match image.split_once('@') {
        Some((name, digest)) => (name, Some(digest.to_string())),
        None => (image, None),
    };
    let (registry, path) = match name.split_once('/') {
        Some((first, rest)) if first.contains("{{") => (first.to_string(), rest),
        Some((first, rest))
            if first.contains('.')
                || first.contains(':')
                || first == "localhost"
                || first.chars().any(|c| c.is_ascii_uppercase()) =>
        {
            let host = first.to_ascii_lowercase();
            let registry = if DOCKER_HUB_ALIASES.contains(&host.as_str()) {
                DEFAULT_REGISTRY.to_string()
            } else {
                host
            };
            (registry, rest)
        }
        _ => (DEFAULT_REGISTRY.to_string(), name),
    };
    let (repository, tag) = match path.rfind(':') {
        Some(idx) if !path[idx..].contains('/') => {
            (&path[..idx], Some(path[idx + 1..].to_string()))
        }
        _ => (path, None),
    };
    let repository = if registry == DEFAULT_REGISTRY && !repository.contains('/') {
        format!("{DOCKER_HUB_DEFAULT_NAMESPACE}/{repository}")
    } else {
        repository.to_string()
    };
    anyhow::ensure!(
        !repository.is_empty()
            && !repository.ends_with('/')
            && tag.as_deref() != Some("")
            && digest.as_deref() != Some(""),
        "unparseable image reference '{image}'"
    );
    if let Some(digest) = digest.as_deref() {
        anyhow::ensure!(
            digest.contains("{{") || is_valid_digest(digest),
            "image reference '{image}' names the digest '{digest}', which is not {}",
            digest_forms()
        );
    }
    let reference = digest
        .clone()
        .or_else(|| tag.clone())
        .unwrap_or_else(|| DEFAULT_TAG.to_string());
    Ok(ImageRef {
        registry,
        repository,
        reference,
        tag,
        digest,
    })
}

/// `<algorithm>:<hex>` of a [`DIGEST_ALGORITHMS`] algorithm, its hex lowercase
/// and of the algorithm's length.
fn is_valid_digest(digest: &str) -> bool {
    let Some((algorithm, hex)) = digest.split_once(':') else {
        return false;
    };
    DIGEST_ALGORITHMS
        .iter()
        .any(|(name, len)| *name == algorithm && hex.len() == *len)
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// [`ImageRef::canonical_repository`] of `image`, or `image` as written when
/// it does not parse, so an unparseable spelling still matches itself.
pub fn canonical_repository(image: &str) -> String {
    parse_image_ref(image).map_or_else(|_| image.trim().to_string(), |r| r.canonical_repository())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every spelling a review named, and the cases the parser before this
    /// one read, as (reference, registry, repository, tag, digest).
    #[test]
    fn each_spelling_splits_into_registry_repository_tag_and_digest() {
        type Row = (
            &'static str,
            &'static str,
            &'static str,
            Option<&'static str>,
            Option<&'static str>,
        );
        let rows: &[Row] = &[
            (
                "ghcr.io/o/x:tag@sha256:d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1",
                "ghcr.io",
                "o/x",
                Some("tag"),
                Some("sha256:d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1"),
            ),
            (
                "ghcr.io/o/x@sha256:d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1",
                "ghcr.io",
                "o/x",
                None,
                Some("sha256:d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1"),
            ),
            ("ghcr.io/o/x:tag", "ghcr.io", "o/x", Some("tag"), None),
            ("ghcr.io/o/x", "ghcr.io", "o/x", None, None),
            (
                "o/x:tag@sha256:d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1",
                "docker.io",
                "o/x",
                Some("tag"),
                Some("sha256:d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1"),
            ),
            (
                "alpine:3.20@sha256:d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1",
                "docker.io",
                "library/alpine",
                Some("3.20"),
                Some("sha256:d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1"),
            ),
            ("Docker.IO/o/x", "docker.io", "o/x", None, None),
            ("GHCR.io/o/x:v1", "ghcr.io", "o/x", Some("v1"), None),
            (
                "Index.Docker.IO/library/alpine",
                "docker.io",
                "library/alpine",
                None,
                None,
            ),
            ("MyRegistry/o/x", "myregistry", "o/x", None, None),
            (
                "registry:5000/o/x:v1@sha256:d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1",
                "registry:5000",
                "o/x",
                Some("v1"),
                Some("sha256:d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1"),
            ),
            ("registry:5000/o/x", "registry:5000", "o/x", None, None),
            ("localhost:5000/app", "localhost:5000", "app", None, None),
            ("localhost/app:1", "localhost", "app", Some("1"), None),
            (
                "[::1]:5000/app:1.0.0",
                "[::1]:5000",
                "app",
                Some("1.0.0"),
                None,
            ),
            ("alpine", "docker.io", "library/alpine", None, None),
            (
                "library/alpine:latest",
                "docker.io",
                "library/alpine",
                Some("latest"),
                None,
            ),
            (
                "index.docker.io/library/alpine@sha256:ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12",
                "docker.io",
                "library/alpine",
                None,
                Some("sha256:ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12"),
            ),
            (
                "registry-1.docker.io/acme/app",
                "docker.io",
                "acme/app",
                None,
                None,
            ),
            (
                "acme/app:{{ .Version }}",
                "docker.io",
                "acme/app",
                Some("{{ .Version }}"),
                None,
            ),
            (
                "{{ .Env.REGISTRY }}/acme/app:v1",
                "{{ .Env.REGISTRY }}",
                "acme/app",
                Some("v1"),
                None,
            ),
            (
                "{{ .Env.REGISTRY }}/acme/app@sha256:d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1",
                "{{ .Env.REGISTRY }}",
                "acme/app",
                None,
                Some("sha256:d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1"),
            ),
        ];
        for (image, registry, repository, tag, digest) in rows {
            let parsed = parse_image_ref(image).unwrap_or_else(|e| panic!("{image}: {e:#}"));
            assert_eq!(
                (
                    parsed.registry.as_str(),
                    parsed.repository.as_str(),
                    parsed.tag.as_deref(),
                    parsed.digest.as_deref(),
                ),
                (*registry, *repository, *tag, *digest),
                "{image}"
            );
            let want_reference = digest.or(*tag).unwrap_or(DEFAULT_TAG);
            assert_eq!(parsed.reference, want_reference, "{image}");
        }
        for bad in ["", "  ", "o/x:", "o/x@", "ghcr.io/", "ghcr.io/o/"] {
            assert!(parse_image_ref(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_digest_is_accepted_only_as_a_known_algorithm_with_hex_of_its_length() {
        let hex = |n: usize| "0123456789abcdef".repeat(8)[..n].to_string();
        for good in [
            format!("sha256:{}", hex(64)),
            format!("sha384:{}", hex(96)),
            format!("sha512:{}", hex(128)),
        ] {
            let image = format!("ghcr.io/o/x@{good}");
            let parsed = parse_image_ref(&image).unwrap_or_else(|e| panic!("{image}: {e:#}"));
            assert_eq!(parsed.digest.as_deref(), Some(good.as_str()));
        }
        let templated = parse_image_ref("ghcr.io/o/x@{{ .Env.DIGEST }}").unwrap();
        assert_eq!(templated.digest.as_deref(), Some("{{ .Env.DIGEST }}"));
        for bad in [
            "sha256:ab".to_string(),
            format!("sha256:{}", hex(63)),
            format!("sha256:{}", hex(65)),
            format!("sha256:{}", hex(128)),
            format!("sha512:{}", hex(64)),
            format!("sha256:{}", hex(64).to_uppercase()),
            format!("sha256:{}g", hex(63)),
            format!("md5:{}", hex(32)),
            format!("sha256{}", hex(64)),
            hex(64),
            "sha256:".to_string(),
        ] {
            let image = format!("ghcr.io/o/x:v1@{bad}");
            let err = parse_image_ref(&image).expect_err(&image);
            assert_eq!(
                format!("{err:#}"),
                format!(
                    "image reference '{image}' names the digest '{bad}', which is not sha256:<64 lowercase hex>, sha384:<96 lowercase hex> or sha512:<128 lowercase hex>"
                ),
            );
        }
    }

    #[test]
    fn every_spelling_of_one_repository_reads_the_same() {
        let groups: &[&[&str]] = &[
            &[
                "alpine",
                "alpine:latest",
                "library/alpine",
                "docker.io/alpine",
                "docker.io/library/alpine:3.20",
                "index.docker.io/library/alpine@sha256:ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12",
                "registry-1.docker.io/library/alpine",
            ],
            &[
                "acme/app",
                "acme/app:{{ .Version }}",
                "docker.io/acme/app:v1",
                "index.docker.io/acme/app@sha256:cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd",
            ],
            &[
                "ghcr.io/acme/app",
                "ghcr.io/acme/app:{{ .Version }}",
                "ghcr.io/acme/app@sha256:efefefefefefefefefefefefefefefefefefefefefefefefefefefefefefefef",
                "ghcr.io/acme/app:v1@sha256:efefefefefefefefefefefefefefefefefefefefefefefefefefefefefefefef",
                "GHCR.IO/acme/app",
            ],
            &["registry:5000/acme/app", "registry:5000/acme/app:latest"],
            &["localhost/app", "localhost/app:1"],
        ];
        let canon: Vec<String> = groups
            .iter()
            .map(|g| {
                let first = canonical_repository(g[0]);
                for spelling in *g {
                    assert_eq!(canonical_repository(spelling), first, "{spelling}");
                }
                first
            })
            .collect();
        assert_eq!(
            canon,
            [
                "docker.io/library/alpine",
                "docker.io/acme/app",
                "ghcr.io/acme/app",
                "registry:5000/acme/app",
                "localhost/app",
            ]
        );
        assert_ne!(
            canonical_repository("ghcr.io/acme/app"),
            canonical_repository("acme/app")
        );
    }
}
