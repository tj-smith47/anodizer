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

/// Hosts that name Docker Hub besides [`DEFAULT_REGISTRY`].
const DOCKER_HUB_ALIASES: &[&str] = &["index.docker.io", "registry-1.docker.io"];

/// A docker image reference split into registry, repository and tag/digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRef {
    /// The registry (`ghcr.io`, `docker.io`); every Docker Hub host is
    /// `docker.io`.
    pub registry: String,
    /// The repository path (`owner/app`, `library/alpine`).
    pub repository: String,
    /// The tag or digest the reference names.
    pub reference: String,
}

impl ImageRef {
    /// `registry/repository`, the reference without its tag or digest, the
    /// same text for every spelling of one repository.
    ///
    /// ```
    /// use anodizer_core::image_ref::parse_image_ref;
    /// let a = parse_image_ref("alpine").unwrap();
    /// let b = parse_image_ref("index.docker.io/library/alpine@sha256:ab").unwrap();
    /// assert_eq!(a.canonical_repository(), "docker.io/library/alpine");
    /// assert_eq!(a.canonical_repository(), b.canonical_repository());
    /// ```
    pub fn canonical_repository(&self) -> String {
        format!("{}/{}", self.registry, self.repository)
    }
}

/// Split a docker image reference into registry, repository and tag/digest.
///
/// The grammar is the one docker applies: the first path component is the
/// registry only when it looks like a host (it holds a `.` or a `:`, or is
/// `localhost`); otherwise the reference belongs to Docker Hub, where a name
/// with no namespace lives under `library/`. A `:` after the last `/` starts
/// the tag, so a registry port (`registry:5000/app`) stays in the registry.
///
/// # Errors
///
/// The reference is empty, or names no repository or no tag.
pub fn parse_image_ref(image: &str) -> Result<ImageRef> {
    let image = image.trim();
    anyhow::ensure!(!image.is_empty(), "empty image reference");
    let (registry, path) = match image.split_once('/') {
        Some((first, rest))
            if first.contains('.') || first.contains(':') || first == "localhost" =>
        {
            let registry = if DOCKER_HUB_ALIASES.contains(&first) {
                DEFAULT_REGISTRY
            } else {
                first
            };
            (registry.to_string(), rest.to_string())
        }
        Some(_) => (DEFAULT_REGISTRY.to_string(), image.to_string()),
        None => (DEFAULT_REGISTRY.to_string(), image.to_string()),
    };
    let (repository, reference) = if let Some((repo, digest)) = path.split_once('@') {
        (repo.to_string(), digest.to_string())
    } else {
        match path.rfind(':') {
            Some(idx) if !path[idx..].contains('/') => {
                (path[..idx].to_string(), path[idx + 1..].to_string())
            }
            _ => (path.clone(), DEFAULT_TAG.to_string()),
        }
    };
    let repository = if registry == DEFAULT_REGISTRY && !repository.contains('/') {
        format!("{DOCKER_HUB_DEFAULT_NAMESPACE}/{repository}")
    } else {
        repository
    };
    anyhow::ensure!(
        !repository.is_empty() && !reference.is_empty(),
        "unparseable image reference '{image}'"
    );
    Ok(ImageRef {
        registry,
        repository,
        reference,
    })
}

/// [`ImageRef::canonical_repository`] of `image`, or `image` as written when
/// it does not parse, so an unparseable spelling still matches itself.
pub fn canonical_repository(image: &str) -> String {
    parse_image_ref(image).map_or_else(|_| image.trim().to_string(), |r| r.canonical_repository())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_spelling_of_one_repository_reads_the_same() {
        let groups: &[&[&str]] = &[
            &[
                "alpine",
                "alpine:latest",
                "library/alpine",
                "docker.io/alpine",
                "docker.io/library/alpine:3.20",
                "index.docker.io/library/alpine@sha256:ab12",
                "registry-1.docker.io/library/alpine",
            ],
            &[
                "acme/app",
                "acme/app:{{ .Version }}",
                "docker.io/acme/app:v1",
                "index.docker.io/acme/app@sha256:cd",
            ],
            &[
                "ghcr.io/acme/app",
                "ghcr.io/acme/app:{{ .Version }}",
                "ghcr.io/acme/app@sha256:ef",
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
