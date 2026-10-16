//! Evidence the npm publisher records: one entry per package version it
//! published.

use super::carries_secret_by_default;
use serde::{Deserialize, Serialize};

/// Operator-public snapshot of a single NPM `package@version` publish.
/// Stored in [`NpmExtra::npm_targets`] so a later `anodizer tag rollback`
/// has the exact coordinates required to attempt `npm unpublish` within
/// the 72-hour window.
///
/// **CREDENTIAL CONTRACT**: no token field — the auth token is resolved
/// at publish/rollback time from the env var named by `token_env_var`
/// (default `NPM_TOKEN`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NpmTargetSnapshot {
    /// Per-target label — the package name (scoped or unscoped).
    pub target: String,
    /// NPM package name as published (e.g. `@scope/foo`).
    pub package: String,
    /// Published version (semver string, no `v` prefix).
    pub version: String,
    /// Registry endpoint URL (e.g. `https://registry.npmjs.org`).
    pub registry: String,
    /// Whether a variable value was rendered into `registry`. A record
    /// written before the field existed reads `true`, so its URL prints as
    /// its origin alone.
    #[serde(default = "carries_secret_by_default")]
    pub registry_carries_secret: bool,
    /// Dist-tag the version was pushed under (default `latest`).
    pub dist_tag: String,
    /// Env var NAME to consult for the rollback `npm unpublish` token.
    /// NEVER the token VALUE.
    pub token_env_var: String,
}

/// A default snapshot reads as carrying a secret in its URL, as a record
/// written before the flag existed does.
impl Default for NpmTargetSnapshot {
    fn default() -> Self {
        Self {
            target: Default::default(),
            package: Default::default(),
            version: Default::default(),
            registry: Default::default(),
            registry_carries_secret: carries_secret_by_default(),
            dist_tag: Default::default(),
            token_env_var: Default::default(),
        }
    }
}
impl NpmTargetSnapshot {
    /// The registry URL, for a request and, through
    /// [`RenderedUrl::display`](crate::http::RenderedUrl::display), for a
    /// message.
    pub fn registry_url(&self) -> crate::http::RenderedUrl {
        crate::http::RenderedUrl::new(self.registry.clone(), self.registry_carries_secret)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct NpmExtra {
    pub npm_targets: Vec<NpmTargetSnapshot>,
}
