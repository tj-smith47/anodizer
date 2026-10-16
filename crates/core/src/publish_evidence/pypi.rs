//! Evidence the PyPI publisher records: one entry per file it uploaded.

use super::carries_secret_by_default;
use serde::{Deserialize, Serialize};

/// Operator-public snapshot of a single file uploaded to a PyPI-compatible
/// index (one wheel or one sdist). Stored in [`PypiExtra::pypi_files`].
/// PyPI uploads are one-way — a published filename can NEVER be re-uploaded,
/// even after deletion — so these snapshots exist for the audit trail and
/// the run report, not for a programmatic rollback.
///
/// **CREDENTIAL CONTRACT**: no token field — the upload token is resolved
/// at publish time from config / `PYPI_TOKEN` / `MATURIN_PYPI_TOKEN` and is
/// never persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PypiFileSnapshot {
    /// Uploaded filename (e.g. `my_tool-1.2.3-py3-none-manylinux_2_28_x86_64.whl`).
    pub filename: String,
    /// Wheel platform tag (e.g. `manylinux_2_28_x86_64`), or `source` for an
    /// sdist.
    pub platform_tag: String,
    /// Hex SHA-256 of the uploaded file.
    pub sha256: String,
    /// Upload endpoint URL the file was sent to.
    pub repository: String,
    /// Whether a variable value was rendered into `repository`. A record
    /// written before the field existed reads `true`, so its URL prints as
    /// its origin alone.
    #[serde(default = "carries_secret_by_default")]
    pub repository_carries_secret: bool,
    /// `true` when the index rejected the file as already existing and the
    /// entry's `skip_existing` treated that as an idempotent skip — the file
    /// was already live from an earlier run, not placed by this one.
    pub skipped_existing: bool,
}

/// A default snapshot reads as carrying a secret in its URL, as a record
/// written before the flag existed does.
impl Default for PypiFileSnapshot {
    fn default() -> Self {
        Self {
            filename: Default::default(),
            platform_tag: Default::default(),
            sha256: Default::default(),
            repository: Default::default(),
            repository_carries_secret: carries_secret_by_default(),
            skipped_existing: Default::default(),
        }
    }
}
impl PypiFileSnapshot {
    /// The upload endpoint, for a request and, through
    /// [`RenderedUrl::display`](crate::http::RenderedUrl::display), for a
    /// message.
    pub fn repository_url(&self) -> crate::http::RenderedUrl {
        crate::http::RenderedUrl::new(self.repository.clone(), self.repository_carries_secret)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PypiExtra {
    pub pypi_files: Vec<PypiFileSnapshot>,
}
