//! `<dist>/embedded-signatures.json`: which packages of a dist the
//! package-sign stage wrote again, and what each was before.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use anodizer_core::dist::EMBEDDED_SIGNATURES_JSON;

/// What the stage did to a package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignatureAction {
    /// The embedded signature was replaced, or added, with the release key.
    Resigned,
    /// The embedded signature was taken out.
    Stripped,
}

/// One package the stage wrote again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedPackage {
    /// The package's path under the dist root, with `/` separators.
    pub path: String,
    /// The packager format as the artifact names it (`deb`, `termux.deb`,
    /// `rpm`, `apk`, `src.rpm`).
    pub format: String,
    /// `sha256:<hex>` of the package as the dist first held it. A later run
    /// over the same dist keeps this value.
    pub preserved_sha256: String,
    /// `sha256:<hex>` of the package without its embedded signature
    /// (`anodizer_core::package_signature::unsigned_sha256`), which no run
    /// of the stage changes.
    pub unsigned_sha256: String,
    /// What the newest run did.
    pub action: SignatureAction,
    /// The key the package is signed with now: an OpenPGP key id for a deb
    /// or rpm, the public key file name for an apk. Absent when stripped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// The record file of one dist root.
///
/// ```json
/// {
///   "version": 1,
///   "packages": [
///     {
///       "path": "linux/app_1.2.0_linux_amd64.deb",
///       "format": "deb",
///       "preserved_sha256": "sha256:9f2c…",
///       "unsigned_sha256": "sha256:41ab…",
///       "action": "resigned",
///       "key": "F4E532E63F185460"
///     }
///   ]
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddedSignatureRecord {
    /// The file's layout version, 1.
    pub version: u32,
    /// The packages written again, in the order the first run reached them.
    pub packages: Vec<RecordedPackage>,
}

impl Default for EmbeddedSignatureRecord {
    fn default() -> Self {
        Self {
            version: 1,
            packages: Vec::new(),
        }
    }
}

impl EmbeddedSignatureRecord {
    /// Where the record of `dist` lives.
    pub fn path(dist: &Path) -> PathBuf {
        dist.join(EMBEDDED_SIGNATURES_JSON)
    }

    /// The record of `dist`, or `None` when no run of the stage has written
    /// a package there.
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
                        "package-sign: read {}",
                        anodizer_core::path_util::display_path(&path)
                    )
                });
            }
        };
        serde_json::from_str(&text).map(Some).with_context(|| {
            format!(
                "package-sign: {} is not a record of embedded signatures",
                anodizer_core::path_util::display_path(&path)
            )
        })
    }

    /// The entry of the package at `path` (relative to the dist root).
    pub fn package(&self, path: &str) -> Option<&RecordedPackage> {
        self.packages.iter().find(|p| p.path == path)
    }

    /// Record `entry`, keeping the `preserved_sha256` an earlier run
    /// recorded for the same path.
    pub(super) fn upsert(&mut self, entry: RecordedPackage) {
        match self.packages.iter_mut().find(|p| p.path == entry.path) {
            Some(existing) => {
                let preserved = std::mem::take(&mut existing.preserved_sha256);
                *existing = RecordedPackage {
                    preserved_sha256: preserved,
                    ..entry
                };
            }
            None => self.packages.push(entry),
        }
    }

    /// The record as the file holds it.
    ///
    /// # Errors
    ///
    /// The record cannot be serialized.
    pub(super) fn to_json(&self) -> Result<String> {
        let mut text = serde_json::to_string_pretty(self)
            .context("package-sign: serialize the record of embedded signatures")?;
        text.push('\n');
        Ok(text)
    }
}

/// `path`, a package's path below the dist root, as the record spells it:
/// with `/` separators on every host.
pub(super) fn recorded_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Remove what a run that was ended while it wrote `path` left beside it:
/// `fs_atomic::atomic_write` writes `<name>.<pid>.<nanos>.tmp` first and
/// renames it, and a run killed between the two leaves that file in the
/// dist, where a publisher's glob would pick it up.
pub(super) fn remove_interrupted_writes(path: &Path) {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file = entry.file_name();
        let leftover = file
            .to_str()
            .and_then(|f| f.strip_prefix(name))
            .and_then(|rest| rest.strip_prefix('.'))
            .and_then(|rest| rest.strip_suffix(".tmp"))
            .and_then(|ids| ids.split_once('.'))
            .is_some_and(|(pid, nanos)| {
                let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
                digits(pid) && digits(nanos)
            });
        if leftover {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
