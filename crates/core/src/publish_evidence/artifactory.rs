//! Evidence the artifactory and uploads publishers record: one entry per
//! URL they wrote.

use super::carries_secret_by_default;
use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactoryTargetSnapshot {
    pub entry: String,
    /// The URL written, as
    /// [`RenderedUrl::recorded`](crate::http::RenderedUrl::recorded) keeps
    /// it.
    pub url: String,
    /// Whether a variable value was rendered into `url`. A record written
    /// before the field existed reads `true`, so its URL prints as its
    /// origin alone.
    #[serde(default = "carries_secret_by_default")]
    pub url_carries_secret: bool,
    /// Whether the upload sent credentials. The rollback's DELETE sends
    /// them, and needs them, only when the upload did. `None` on a record
    /// written before the field existed: the DELETE then sends whatever
    /// credential resolves, and a 404 to it cannot tell an absent file from
    /// one that credential cannot see.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_used: Option<bool>,
    /// The username the upload authenticated as, when it sent credentials.
    /// A 404 to the rollback's DELETE counts as already absent only when the
    /// credential it sends names the same user: a server that hides what a
    /// user may not read answers 404 to another user as well. `None` on an
    /// anonymous upload and on a record written before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uploader: Option<String>,
}

crate::redact::debug_redacted!(ArtifactoryTargetSnapshot {
    entry,
    url_carries_secret,
    auth_used,
    uploader,
} redact { url });

/// A default snapshot reads as carrying a secret in its URL, as a record
/// written before the flag existed does.
impl Default for ArtifactoryTargetSnapshot {
    fn default() -> Self {
        Self {
            entry: Default::default(),
            url: Default::default(),
            url_carries_secret: carries_secret_by_default(),
            auth_used: None,
            uploader: None,
        }
    }
}
impl ArtifactoryTargetSnapshot {
    /// The uploaded URL as rendered, for a request: the recorded template rendered
    /// again against `vars`
    /// ([`render_recorded_url`](crate::template::render_recorded_url)).
    pub fn rendered_url(
        &self,
        vars: &crate::template::TemplateVars,
    ) -> anyhow::Result<crate::http::RenderedUrl> {
        crate::template::render_recorded_url(&self.url, self.url_carries_secret, vars)
    }

    /// The uploaded URL as a message prints it
    /// ([`RenderedUrl::display_recorded`](crate::http::RenderedUrl::display_recorded)).
    pub fn shown_url(&self) -> String {
        crate::http::RenderedUrl::display_recorded(&self.url, self.url_carries_secret)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ArtifactoryExtra {
    pub artifactory_targets: Vec<ArtifactoryTargetSnapshot>,
}
