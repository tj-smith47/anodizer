//! Evidence the MCP publisher records: one entry per server version it
//! published to a registry.

use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpTargetSnapshot {
    pub target: String,
    pub server_name: String,
    /// The registry URL, as
    /// [`RenderedUrl::recorded`](crate::http::RenderedUrl::recorded) keeps
    /// it.
    pub registry_url: String,
    /// Whether a secret value was rendered into `registry_url`. A record
    /// written before the field existed reads `true`, so its URL prints as
    /// its origin alone.
    #[serde(default = "carries_secret_by_default")]
    pub registry_carries_secret: bool,
    pub version: String,
    /// MCP auth method — operator-public; carries no credential bytes.
    /// Serializes as `"none"` / `"github"` / `"github-oidc"` per the
    /// rename annotations on [`crate::config::McpAuthMethod`].
    pub auth_method: crate::config::McpAuthMethod,
}

crate::redact::debug_redacted!(McpTargetSnapshot {
    target,
    server_name,
    registry_carries_secret,
    version,
    auth_method,
} redact { registry_url });

/// A default snapshot reads as carrying a secret in its URL, as a record
/// written before the flag existed does.
impl Default for McpTargetSnapshot {
    fn default() -> Self {
        Self {
            target: Default::default(),
            server_name: Default::default(),
            registry_url: Default::default(),
            registry_carries_secret: carries_secret_by_default(),
            version: Default::default(),
            auth_method: Default::default(),
        }
    }
}

/// A snapshot written before it recorded whether a secret was rendered into
/// its URL reads as carrying one, so its URL prints as its origin alone.
pub(crate) fn carries_secret_by_default() -> bool {
    true
}

impl McpTargetSnapshot {
    /// The registry URL as rendered, for a request: the recorded template rendered
    /// again against `vars`
    /// ([`render_recorded_url`](crate::template::render_recorded_url)).
    pub fn registry(
        &self,
        vars: &crate::template::TemplateVars,
    ) -> anyhow::Result<crate::http::RenderedUrl> {
        crate::template::render_recorded_url(&self.registry_url, self.registry_carries_secret, vars)
    }

    /// The registry URL as a message prints it
    /// ([`RenderedUrl::display_recorded`](crate::http::RenderedUrl::display_recorded)).
    pub fn shown_registry(&self) -> String {
        crate::http::RenderedUrl::display_recorded(&self.registry_url, self.registry_carries_secret)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct McpExtra {
    pub mcp_targets: Vec<McpTargetSnapshot>,
}
