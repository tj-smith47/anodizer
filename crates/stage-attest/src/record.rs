//! `<dist>/attestation-outputs.json`: the state a publish-only run left each
//! attestation output of a preserved dist in.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use anodizer_core::context::Context;
use anodizer_core::dist::ATTESTATION_OUTPUTS_JSON;

/// One attestation output a publish-only run wrote or removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedOutput {
    /// The output's path under the dist root, with `/` separators.
    pub path: String,
    /// `sha256:<hex>` of the file as the newest run that handled it left it
    /// on disk. Absent when that run removed the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// The record file of one dist root.
///
/// ```json
/// {
///   "version": 1,
///   "outputs": [
///     { "path": "core.attestation-subjects.json", "sha256": "sha256:9f2c…" },
///     { "path": "app.attestation-subjects.json" }
///   ]
/// }
/// ```
///
/// The second entry has no `sha256`: the run removed that file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttestationOutputRecord {
    /// The file's layout version, 1.
    pub version: u32,
    /// The outputs handled, in the order the first run reached them.
    pub outputs: Vec<RecordedOutput>,
}

impl Default for AttestationOutputRecord {
    fn default() -> Self {
        Self {
            version: 1,
            outputs: Vec::new(),
        }
    }
}

impl AttestationOutputRecord {
    /// Where the record of `dist` lives.
    pub fn path(dist: &Path) -> PathBuf {
        dist.join(ATTESTATION_OUTPUTS_JSON)
    }

    /// The record of `dist`, or `None` when no publish-only run has written
    /// or removed an attestation output there.
    ///
    /// ```no_run
    /// # fn main() -> anyhow::Result<()> {
    /// use anodizer_stage_attest::AttestationOutputRecord;
    /// if let Some(record) = AttestationOutputRecord::read(std::path::Path::new("./dist"))? {
    ///     for output in &record.outputs {
    ///         println!("{}: {:?}", output.path, output.sha256);
    ///     }
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The file exists and cannot be read or is not a record.
    pub fn read(dist: &Path) -> Result<Option<Self>> {
        let path = Self::path(dist);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "attest: read {}",
                        anodizer_core::path_util::display_path(&path)
                    )
                });
            }
        };
        serde_json::from_str(&text).map(Some).with_context(|| {
            format!(
                "attest: {} is not a record of attestation outputs",
                anodizer_core::path_util::display_path(&path)
            )
        })
    }

    /// The entry of the output at `path` (relative to the dist root).
    pub fn output(&self, path: &str) -> Option<&RecordedOutput> {
        self.outputs.iter().find(|o| o.path == path)
    }
}

/// Add the state this run left each of `handled` in to the record of `dist`:
/// a path with `true` was written and is recorded with the digest of the
/// file on disk, a path with `false` was removed. Entries of outputs this
/// run did not handle are kept. Only a publish-only run records, since only
/// its dist is hash-checked by a later run; a dry run writes nothing.
///
/// # Errors
///
/// The record cannot be read or written, or a written output cannot be
/// hashed.
pub(crate) fn record_outputs(
    ctx: &Context,
    dist: &Path,
    handled: &[(PathBuf, bool)],
) -> Result<()> {
    if ctx.is_dry_run() {
        return Ok(());
    }
    if !ctx.is_publish_only() || handled.is_empty() {
        return Ok(());
    }
    let mut record = AttestationOutputRecord::read(dist)?.unwrap_or_default();
    for (path, written) in handled {
        let sha256 = if *written {
            let hex = anodizer_core::hashing::sha256_file(path).with_context(|| {
                format!(
                    "attest: hashing {} for the record of attestation outputs",
                    anodizer_core::path_util::display_path(path)
                )
            })?;
            Some(format!("sha256:{hex}"))
        } else {
            None
        };
        let entry = RecordedOutput {
            path: anodizer_core::dist::dist_relative(path, dist),
            sha256,
        };
        match record.outputs.iter_mut().find(|o| o.path == entry.path) {
            Some(existing) => *existing = entry,
            None => record.outputs.push(entry),
        }
    }
    let mut text = serde_json::to_string_pretty(&record)
        .context("attest: serialize the record of attestation outputs")?;
    text.push('\n');
    let record_path = AttestationOutputRecord::path(dist);
    anodizer_core::fs_atomic::remove_interrupted_writes(&record_path);
    anodizer_core::fs_atomic::atomic_write_str(&record_path, &text).with_context(|| {
        format!(
            "attest: write {}",
            anodizer_core::path_util::display_path(&record_path)
        )
    })
}
