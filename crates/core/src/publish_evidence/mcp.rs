//! Evidence the MCP publisher records: one entry per server version it
//! published to a registry.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpTargetSnapshot {
    pub target: String,
    pub server_name: String,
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
    /// The registry URL, for a request and, through
    /// [`RenderedUrl::display`](crate::http::RenderedUrl::display), for a
    /// message.
    pub fn registry(&self) -> crate::http::RenderedUrl {
        crate::http::RenderedUrl::new(self.registry_url.clone(), self.registry_carries_secret)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct McpExtra {
    pub mcp_targets: Vec<McpTargetSnapshot>,
}
