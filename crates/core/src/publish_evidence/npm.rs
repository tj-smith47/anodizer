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
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NpmTargetSnapshot {
    /// Per-target label — the package name (scoped or unscoped).
    pub target: String,
    /// NPM package name as published (e.g. `@scope/foo`).
    pub package: String,
    /// Published version (semver string, no `v` prefix).
    pub version: String,
    /// Registry endpoint URL (e.g. `https://registry.npmjs.org`), as
    /// [`RenderedUrl::recorded`](crate::http::RenderedUrl::recorded) keeps
    /// it.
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
    /// The user `npm whoami` named for the publishing token. A rollback
    /// takes a whole-package `E404` as an absence only when the same token
    /// still names this user and its package listing named the package
    /// before the unpublish. `None` for an OIDC publish and for a record
    /// written before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher_user: Option<String>,
}

crate::redact::debug_redacted!(NpmTargetSnapshot {
    target,
    package,
    version,
    registry_carries_secret,
    dist_tag,
    token_env_var,
    publisher_user,
} redact { registry });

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
            publisher_user: Default::default(),
        }
    }
}
impl NpmTargetSnapshot {
    /// The registry URL as rendered, for a request: the recorded template rendered
    /// again against `vars`
    /// ([`render_recorded_url`](crate::template::render_recorded_url)).
    pub fn registry_url(
        &self,
        vars: &crate::template::TemplateVars,
    ) -> anyhow::Result<crate::http::RenderedUrl> {
        crate::template::render_recorded_url(&self.registry, self.registry_carries_secret, vars)
    }

    /// The registry URL as a message prints it
    /// ([`RenderedUrl::display_recorded`](crate::http::RenderedUrl::display_recorded)).
    pub fn shown_registry(&self) -> String {
        crate::http::RenderedUrl::display_recorded(&self.registry, self.registry_carries_secret)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct NpmExtra {
    pub npm_targets: Vec<NpmTargetSnapshot>,
}
