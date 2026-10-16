use std::collections::HashMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{StringOrBool, deserialize_string_or_bool_opt};

/// Docker Hub description sync configuration.
/// Pushes image descriptions and README content to Docker Hub repositories.
#[derive(Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DockerHubConfig {
    /// Docker Hub username for authentication.
    pub username: Option<String>,
    /// Environment variable name containing the Docker Hub token.
    pub secret_name: Option<String>,
    /// Docker Hub image names to update (e.g. `myorg/myapp`).
    pub images: Option<Vec<String>>,
    /// Short description for the Docker Hub repository (max 100 chars).
    pub description: Option<String>,
    /// Full description (README) source for the Docker Hub repository.
    pub full_description: Option<DockerHubFullDescription>,
    /// Skip this publisher. Accepts bool or template string.
    /// Accepts the legacy `disable:` spelling via serde alias for back-compat
    /// with imported configs (the legacy `disable:` spelling).
    #[serde(
        deserialize_with = "deserialize_string_or_bool_opt",
        default,
        alias = "disable"
    )]
    pub skip: Option<StringOrBool>,
    /// Override whether this publisher failing should fail the overall release.
    ///
    /// Default: `false` — a failure here is logged but does not abort the release.
    /// Set to `true` to fail the release on any error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    /// Template-conditional gate: when the rendered result is falsy
    /// (`"false"` / `"0"` / `"no"` / empty), the Docker Hub publisher is
    /// skipped. Render failure hard-errors. Exposes the `dockerhub[].if:`
    /// conditional gate; distinct from `skip:` (which expresses "always
    /// skip") and provides config-import parity.
    /// An absent, empty or blank `if:` imposes no gate and always runs; the
    /// falsy test applies to what a non-blank gate renders.
    #[serde(rename = "if")]
    pub if_condition: Option<String>,
    /// When `true`, a triggered rollback leaves this publisher's work in
    /// place and does not try to undo it. Default `false`.
    pub retain_on_rollback: Option<bool>,
}

crate::redact::debug_redacted!(DockerHubConfig {
    username,
    images,
    description,
    full_description,
    skip,
    required,
    if_condition,
    retain_on_rollback,
} redact {
    secret_name,
});

/// Full description source for Docker Hub: either from a URL or a local file.
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DockerHubFullDescription {
    /// Fetch full description content from a URL.
    pub from_url: Option<DockerHubFromUrl>,
    /// Read full description content from a local file.
    pub from_file: Option<DockerHubFromFile>,
}

/// Fetch Docker Hub full description content from a URL.
#[derive(Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DockerHubFromUrl {
    /// URL to fetch the full description from.
    pub url: String,
    /// Optional HTTP headers for the request. Each value is a template, read
    /// as a credential: trimmed, and a value that fails to render stops the
    /// run with an error naming its header.
    pub headers: Option<HashMap<String, String>>,
}

crate::redact::debug_redacted!(DockerHubFromUrl {
    url,
} redact {
    headers,
});

/// Read Docker Hub full description content from a local file.
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DockerHubFromFile {
    /// Path to the file containing the full description.
    pub path: String,
}
