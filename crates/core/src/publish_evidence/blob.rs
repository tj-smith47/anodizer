//! Evidence the blob stage records: one entry per object it wrote to a
//! bucket.

use super::carries_secret_by_default;
use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlobTargetSnapshot {
    pub provider: String,
    pub bucket: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// The S3-compatible endpoint a rollback sends its DELETE to, as
    /// [`RenderedUrl::recorded`](crate::http::RenderedUrl::recorded) keeps
    /// it: the template as written when a variable value was rendered into
    /// it, so the record holds no secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Whether a secret value was rendered into `endpoint`. A record written
    /// before the field existed reads `true`, so its endpoint prints as its
    /// origin alone.
    #[serde(default = "carries_secret_by_default")]
    pub endpoint_carries_secret: bool,
    /// The key already held an object before this release wrote to it —
    /// different content, or content that could not be compared. A rollback
    /// leaves such an object in place and says so: deleting it would remove
    /// a key this release did not create, and the earlier content cannot be
    /// put back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub overwrote: bool,
}

crate::redact::debug_redacted!(BlobTargetSnapshot {
    provider,
    bucket,
    key,
    region,
    endpoint_carries_secret,
    overwrote,
} redact { endpoint });

/// A default snapshot reads as carrying a secret in its endpoint, as a
/// record written before the flag existed does.
impl Default for BlobTargetSnapshot {
    fn default() -> Self {
        Self {
            provider: Default::default(),
            bucket: Default::default(),
            key: Default::default(),
            region: Default::default(),
            endpoint: Default::default(),
            endpoint_carries_secret: carries_secret_by_default(),
            overwrote: Default::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct BlobExtra {
    pub blob_targets: Vec<BlobTargetSnapshot>,
}
