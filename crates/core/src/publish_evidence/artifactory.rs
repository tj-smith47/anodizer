//! Evidence the artifactory and uploads publishers record: one entry per
//! URL they wrote.

use super::carries_secret_by_default;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactoryTargetSnapshot {
    pub entry: String,
    pub url: String,
    /// Whether a variable value was rendered into `url`. A record written
    /// before the field existed reads `true`, so its URL prints as its
    /// origin alone.
    #[serde(default = "carries_secret_by_default")]
    pub url_carries_secret: bool,
}

/// A default snapshot reads as carrying a secret in its URL, as a record
/// written before the flag existed does.
impl Default for ArtifactoryTargetSnapshot {
    fn default() -> Self {
        Self {
            entry: Default::default(),
            url: Default::default(),
            url_carries_secret: carries_secret_by_default(),
        }
    }
}
impl ArtifactoryTargetSnapshot {
    /// The uploaded URL, for a request and, through
    /// [`RenderedUrl::display`](crate::http::RenderedUrl::display), for a
    /// message.
    pub fn rendered_url(&self) -> crate::http::RenderedUrl {
        crate::http::RenderedUrl::new(self.url.clone(), self.url_carries_secret)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ArtifactoryExtra {
    pub artifactory_targets: Vec<ArtifactoryTargetSnapshot>,
}
