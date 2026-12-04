//! `PackageSignStage` — sets the signature inside each deb, rpm and apk of a
//! preserved dist to one made with the release key.
//!
//! A dist the determinism harness built carries packages nfpm signed with
//! the harness's own throwaway keys. A publish run over that dist signs
//! each package again with the key its `signature:` block names, takes the
//! signature out under `--skip=sign`, and leaves a package that already
//! carries the release key as it is.
//!
//! | Package | Signed by | Key from |
//! |---|---|---|
//! | `deb`, `termux.deb` | `gpg` | `nfpms[i].deb.signature.key_file` |
//! | `rpm` | `gpg` | `nfpms[i].rpm.signature.key_file` |
//! | `apk` | `openssl` | `nfpms[i].apk.signature.key_file` |
//! | source rpm | `gpg`, the runner's own keyring | `srpms.signature.key_file` (a key name) |
//!
//! Module layout:
//! - `gpg`     — the keyring and the gpg runs
//! - `openssl` — the apk key and the openssl runs
//! - `record`  — `<dist>/embedded-signatures.json`

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context as _, Result, anyhow, bail};

use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::config::{NfpmConfig, NfpmSignatureConfig};
use anodizer_core::context::Context;
use anodizer_core::crate_scope::{own_crate_scope, own_crate_scope_if_tagged};
use anodizer_core::log::StageLogger;
use anodizer_core::package_signature::{
    self as sig, EmbeddedSignature, Messages, PackageFormat, RpmSignature, RpmTagStyle,
};
use anodizer_core::run::ToolLimit;
use anodizer_core::stage::Stage;
use anodizer_core::text::count_noun;

mod consumers;
mod gpg;
mod openssl;
mod record;

#[cfg(test)]
mod tests;

use consumers::UNSIGNED_SKIP_WORD;
pub use consumers::{package_consumers, packages_fully_deselected, publish_env_requirements};
pub use record::{EmbeddedSignatureRecord, RecordedPackage, SignatureAction};

use gpg::GpgKey;
use openssl::ApkKey;

/// The stage's name and the prefix of its errors. It is no `--skip` word:
/// a stage named in `--skip` never runs, and this one has to run under
/// `--skip=sign` to take the build's signature out.
pub(crate) const STAGE: &str = "package-sign";

/// The artifact metadata key holding the key a package's embedded signature
/// was made with: an OpenPGP key id (16 hex digits) for a deb or rpm, the
/// public key file name for an apk.
pub const EMBEDDED_SIGNATURE_KEY_META: &str = "embedded_signature_key";

/// The line a run prints when it uploads no package anywhere.
pub const SKIPPED_NO_CONSUMER: &str =
    "skipped package-sign — no selected publisher uploads a package";

/// The file an msix holds once it is signed.
const MSIX_SIGNATURE_ENTRY: &[u8] = b"AppxSignature.p7x";

/// Sets or removes the signature inside every deb, rpm, apk and source rpm
/// the run's registry holds. See the module docs.
pub struct PackageSignStage;

impl Stage for PackageSignStage {
    fn name(&self) -> &str {
        STAGE
    }

    fn run(&self, ctx: &mut Context) -> Result<()> {
        run_with(ctx, &Tools::default())
    }
}

/// The programs the stage runs.
pub(crate) struct Tools {
    pub(crate) gpg: String,
    pub(crate) openssl: String,
}

impl Default for Tools {
    fn default() -> Self {
        Self {
            gpg: "gpg".to_string(),
            openssl: "openssl".to_string(),
        }
    }
}

/// Which signer and config block a package belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    /// A deb, rpm or apk nfpm built.
    Nfpm(PackageFormat),
    /// The source rpm `rpmbuild` built.
    Srpm,
    /// An msix, which this stage cannot sign.
    Msix,
}

/// One package of the registry the stage looks at.
struct Package {
    /// Its index in the artifact registry.
    index: usize,
    name: String,
    path: PathBuf,
    crate_name: String,
    id: Option<String>,
    /// The format as the artifact names it (`termux.deb`, `src.rpm`).
    format: String,
    family: Family,
}

fn package_of(index: usize, artifact: &Artifact) -> Option<Package> {
    let format = artifact.metadata.get("format").cloned().unwrap_or_default();
    let family = match artifact.kind {
        ArtifactKind::LinuxPackage => Family::Nfpm(PackageFormat::from_packager(&format)?),
        ArtifactKind::SourceRpm => Family::Srpm,
        ArtifactKind::Installer if format == "msix" => Family::Msix,
        _ => return None,
    };
    Some(Package {
        index,
        name: artifact.name().to_string(),
        path: artifact.path.clone(),
        crate_name: artifact.crate_name.clone(),
        id: artifact.metadata.get("id").cloned(),
        format,
        family,
    })
}

/// The signature block a package was built under, read in its crate's scope.
struct Block {
    /// The block's config path (`nfpms[0].deb.signature`, `srpms.signature`).
    path: String,
    /// `key_file` as the config writes it.
    raw_key_file: Option<String>,
    /// The block with its templates rendered and its passphrase resolved.
    rendered: Result<NfpmSignatureConfig>,
    /// The variables the passphrase is read from when the block sets none.
    passphrase_sources: Vec<String>,
    limit: ToolLimit,
}

/// The nfpm entry that built `package`: the entry of its crate with the
/// package's `id` (none for an entry without one) and its format.
fn nfpm_entry<'c>(ctx: &'c Context, package: &Package) -> Option<(usize, &'c NfpmConfig)> {
    ctx.config
        .find_crate(&package.crate_name)?
        .nfpms
        .as_ref()?
        .iter()
        .enumerate()
        .find(|(_, n)| n.id == package.id && n.formats.iter().any(|f| f == &package.format))
}

/// Read the signature block of `package` in its crate's scope, or `None`
/// when its config has none.
fn resolve_block(ctx: &mut Context, package: &Package) -> Result<Option<Block>> {
    if package.family == Family::Srpm {
        let Some(srpm) = ctx.config.srpms.clone() else {
            return Ok(None);
        };
        let Some(raw) = srpm.signature else {
            return Ok(None);
        };
        let scope = own_crate_scope_if_tagged(ctx, &package.crate_name)?;
        return Ok(Some(Block {
            path: "srpms.signature".to_string(),
            raw_key_file: raw.key_file.clone(),
            rendered: anodizer_stage_srpm::rendered_signature(&scope)
                .map(Option::unwrap_or_default),
            passphrase_sources: vec!["SRPM_PASSPHRASE".to_string()],
            limit: ToolLimit::new(
                "gpg",
                "srpms.timeout",
                srpm.timeout.as_ref(),
                anodizer_core::config::SrpmConfig::DEFAULT_TIMEOUT,
            ),
        }));
    }

    let Some((entry, nfpm)) = nfpm_entry(ctx, package) else {
        return Ok(None);
    };
    let nfpm = nfpm.clone();
    let crate_name = &package.crate_name;
    let limit = |tool: &str| {
        ToolLimit::new(
            tool,
            format!("nfpms[{entry}].timeout (crate '{crate_name}')"),
            nfpm.timeout.as_ref(),
            NfpmConfig::DEFAULT_TIMEOUT,
        )
    };
    let (block_name, raw, tool) = match package.family {
        Family::Nfpm(PackageFormat::Deb) => (
            "deb",
            nfpm.deb.as_ref().and_then(|f| f.signature.clone()),
            "gpg",
        ),
        Family::Nfpm(PackageFormat::Rpm) => (
            "rpm",
            nfpm.rpm.as_ref().and_then(|f| f.signature.clone()),
            "gpg",
        ),
        Family::Nfpm(PackageFormat::Apk) => (
            "apk",
            nfpm.apk.as_ref().and_then(|f| f.signature.clone()),
            "openssl",
        ),
        Family::Msix | Family::Srpm => {
            let pfx = nfpm
                .msix
                .as_ref()
                .and_then(|m| m.signature.as_ref())
                .and_then(|s| s.pfx_file.clone());
            return Ok(pfx.map(|pfx| Block {
                path: format!("nfpms[{entry}].msix.signature"),
                raw_key_file: Some(pfx),
                rendered: Ok(NfpmSignatureConfig::default()),
                passphrase_sources: Vec::new(),
                limit: limit("nfpm"),
            }));
        }
    };
    let Some(raw) = raw else {
        return Ok(None);
    };
    let path = format!("nfpms[{entry}].{block_name}.signature");
    let nfpm_id = nfpm.id.as_deref().unwrap_or("default");
    let scope = own_crate_scope(ctx, crate_name)?;
    let rendered = raw
        .render(&path, &|s| scope.render_template(s))
        .map(|mut rendered| {
            if rendered.key_passphrase.is_none() {
                rendered.key_passphrase = crate::builders::resolve_passphrase_from_env(
                    scope.template_vars().all_env(),
                    nfpm_id,
                    Some(&package.format),
                );
            }
            rendered
        });
    Ok(Some(Block {
        path,
        raw_key_file: raw.key_file.clone(),
        rendered,
        passphrase_sources: crate::builders::passphrase_env_names(nfpm_id, Some(&package.format)),
        limit: limit(tool),
    }))
}

/// The key a package is signed with.
enum Key {
    Gpg(Rc<GpgKey>),
    Apk(Rc<ApkKey>),
}

impl Key {
    fn verifies(
        &self,
        message: &[u8],
        signature: &[u8],
        limit: &ToolLimit,
        log: &StageLogger,
        what: &str,
    ) -> Result<bool> {
        match self {
            Self::Gpg(key) => key.verifies(message, signature, limit, log, what),
            Self::Apk(key) => key.verifies(message, signature, limit, log, what),
        }
    }
}

/// Each signature of `signature` beside the bytes it signs.
fn signed_pairs<'a>(
    messages: &'a Messages,
    signature: &'a EmbeddedSignature,
) -> Vec<(&'a [u8], &'a [u8])> {
    match (messages, signature) {
        (Messages::Deb(message), EmbeddedSignature::Deb { armored, .. }) => {
            vec![(message.as_slice(), armored.as_slice())]
        }
        (
            Messages::Rpm {
                header: header_message,
                header_and_payload: payload_message,
            },
            EmbeddedSignature::Rpm {
                header,
                header_and_payload,
            },
        ) => header
            .iter()
            .map(|s| (header_message.as_slice(), s.packet.as_slice()))
            .chain(
                header_and_payload
                    .iter()
                    .map(|s| (payload_message.as_slice(), s.packet.as_slice())),
            )
            .collect(),
        (Messages::Apk(control), EmbeddedSignature::Apk { signature, .. }) => {
            vec![(control.as_slice(), signature.as_slice())]
        }
        _ => Vec::new(),
    }
}

/// The key a signature names: the first OpenPGP issuer of a deb or rpm, the
/// public key file name of an apk.
fn named_key(signature: &EmbeddedSignature) -> Option<String> {
    signature
        .apk_key_name()
        .map(str::to_string)
        .or_else(|| signature.issuer_key_ids().into_iter().next())
}

/// `none of A, B, C is set`, or `A is not set` for one variable.
fn unset_clause(sources: &[String]) -> String {
    match sources {
        [one] => format!("{one} is not set"),
        many => format!("none of {} is set", many.join(", ")),
    }
}

/// The state of one stage run.
struct Run<'t> {
    tools: &'t Tools,
    log: StageLogger,
    dist: PathBuf,
    /// The source date, else the commit's time: the time every signature
    /// carries, so a second run over the same dist writes the same bytes.
    wanted_time: Option<u64>,
    gpg_keys: HashMap<(String, Option<String>, Option<String>), Rc<GpgKey>>,
    apk_keys: HashMap<(String, Option<String>), Rc<ApkKey>>,
    record: EmbeddedSignatureRecord,
}

/// What signing a package came to.
enum Signed {
    /// The package already carries a good signature by the named key.
    Already(String),
    /// The package's new bytes.
    Rewritten(Rewrite),
}

/// What a package's new bytes are, and what to say about them.
struct Rewrite {
    bytes: Vec<u8>,
    action: SignatureAction,
    key: Option<String>,
    line: String,
}

impl Run<'_> {
    fn key_label(&self, block: &Block, package: &Package) -> String {
        format!("{}.key_file (crate '{}')", block.path, package.crate_name)
    }

    fn gpg_key(
        &mut self,
        block: &Block,
        package: &Package,
        rendered: &NfpmSignatureConfig,
        key_file: &str,
    ) -> Result<Rc<GpgKey>> {
        let cache_key = (
            key_file.to_string(),
            rendered.key_id.clone(),
            rendered.key_passphrase.clone(),
        );
        if let Some(key) = self.gpg_keys.get(&cache_key) {
            return Ok(Rc::clone(key));
        }
        let label = self.key_label(block, package);
        let key = if package.family == Family::Srpm {
            GpgKey::ambient(
                &self.tools.gpg,
                key_file,
                rendered.key_passphrase.clone(),
                &block.limit,
                &self.log,
                &label,
            )?
        } else {
            GpgKey::import(
                &self.tools.gpg,
                Path::new(key_file),
                rendered.key_id.as_deref(),
                rendered.key_passphrase.clone(),
                &block.limit,
                &self.log,
                &label,
            )?
        };
        let key = Rc::new(key);
        self.gpg_keys.insert(cache_key, Rc::clone(&key));
        Ok(key)
    }

    fn apk_key(
        &mut self,
        block: &Block,
        package: &Package,
        rendered: &NfpmSignatureConfig,
        key_file: &str,
    ) -> Result<Rc<ApkKey>> {
        let cache_key = (key_file.to_string(), rendered.key_passphrase.clone());
        if let Some(key) = self.apk_keys.get(&cache_key) {
            return Ok(Rc::clone(key));
        }
        let label = self.key_label(block, package);
        let loaded = ApkKey::load(
            &self.tools.openssl,
            Path::new(key_file),
            rendered.key_passphrase.clone(),
            &block.limit,
            &self.log,
            &label,
        )?;
        let key = loaded.map_err(|detail| {
            let lower = detail.to_lowercase();
            let locked = rendered.key_passphrase.is_none()
                && ["password", "passphrase", "decrypt"]
                    .iter()
                    .any(|word| lower.contains(word));
            let reason = if locked {
                format!(
                    "the key is passphrase-protected and {}",
                    unset_clause(&block.passphrase_sources)
                )
            } else {
                detail
            };
            anyhow!(
                "package-sign: openssl could not read {label} to sign {}: {reason}",
                package.name
            )
        })?;
        let key = Rc::new(key);
        self.apk_keys.insert(cache_key, Rc::clone(&key));
        Ok(key)
    }

    fn gpg_sign(
        &self,
        key: &GpgKey,
        block: &Block,
        package: &Package,
        message: &[u8],
    ) -> Result<Vec<u8>> {
        let signed = key.sign(
            message,
            key.signing_time(self.wanted_time),
            &block.limit,
            &self.log,
            &format!("signing {}", package.name),
        )?;
        signed.map_err(|detail| {
            let locked = !key.has_passphrase() && detail.to_lowercase().contains("passphrase");
            let reason = if locked {
                format!(
                    "the key is passphrase-protected and {}",
                    unset_clause(&block.passphrase_sources)
                )
            } else {
                detail
            };
            anyhow!(
                "package-sign: gpg could not sign {} with {}: {reason}",
                package.name,
                self.key_label(block, package)
            )
        })
    }

    /// Whether every signature of `signature` is a good one by `key`.
    fn all_verify(
        &self,
        key: &Key,
        block: &Block,
        package: &Package,
        messages: &Messages,
        signature: &EmbeddedSignature,
    ) -> Result<bool> {
        let pairs = signed_pairs(messages, signature);
        if pairs.is_empty() {
            return Ok(false);
        }
        let what = format!("verifying {}", package.name);
        for (message, signature) in pairs {
            if !key.verifies(message, signature, &block.limit, &self.log, &what)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The package signed with the key of `rendered`, unless it already
    /// carries that key's signature.
    #[allow(clippy::too_many_arguments)]
    fn sign(
        &mut self,
        block: &Block,
        package: &Package,
        format: PackageFormat,
        rendered: &NfpmSignatureConfig,
        key_file: &str,
        bytes: &[u8],
        existing: Option<&EmbeddedSignature>,
    ) -> Result<Signed> {
        let messages = sig::messages(format, bytes)?;
        let (key, wanted, key_ids) = match &messages {
            Messages::Apk(control) => {
                let key = self.apk_key(block, package, rendered, key_file)?;
                let key_name = match rendered.key_name.as_deref().filter(|n| !n.is_empty()) {
                    Some(name) => name.to_string(),
                    None => sig::apk_maintainer_address(bytes)?.ok_or_else(|| {
                        anyhow!(
                            "package-sign: {} names no maintainer, so its signature has no key \
                             name; set {}.key_name (crate '{}')",
                            package.name,
                            block.path,
                            package.crate_name
                        )
                    })?,
                };
                let wanted = EmbeddedSignature::Apk {
                    entry: sig::apk_entry_name(&key_name),
                    signature: key.sign(
                        control,
                        &block.limit,
                        &self.log,
                        &format!("signing {}", package.name),
                    )?,
                };
                (Key::Apk(key), wanted, Vec::new())
            }
            Messages::Deb(_) | Messages::Rpm { .. } => {
                let key = self.gpg_key(block, package, rendered, key_file)?;
                let key_ids = key.key_ids().to_vec();
                // The slot the new signature goes in; its packets are made
                // only once the package is known to need them.
                let wanted = match &messages {
                    Messages::Deb(_) => EmbeddedSignature::Deb {
                        member: sig::deb_member_name(
                            rendered.type_.as_deref().unwrap_or("origin"),
                        )?,
                        armored: Vec::new(),
                    },
                    _ => EmbeddedSignature::Rpm {
                        header: None,
                        header_and_payload: None,
                    },
                };
                (Key::Gpg(key), wanted, key_ids)
            }
        };

        if let Some(existing) = existing {
            let same_slot = match (existing, &wanted) {
                (
                    EmbeddedSignature::Deb { member: a, .. },
                    EmbeddedSignature::Deb { member: b, .. },
                ) => a == b,
                (
                    EmbeddedSignature::Rpm {
                        header,
                        header_and_payload,
                    },
                    EmbeddedSignature::Rpm { .. },
                ) => {
                    header.is_some()
                        && (package.family == Family::Srpm || header_and_payload.is_some())
                }
                (EmbeddedSignature::Apk { .. }, EmbeddedSignature::Apk { .. }) => {
                    existing == &wanted
                }
                _ => false,
            };
            let issuers = existing.issuer_key_ids();
            let by_this_key = match &key {
                Key::Apk(_) => true,
                Key::Gpg(_) => !issuers.is_empty() && issuers.iter().all(|id| key_ids.contains(id)),
            };
            if same_slot
                && by_this_key
                && self.all_verify(&key, block, package, &messages, existing)?
            {
                return Ok(Signed::Already(named_key(existing).unwrap_or_default()));
            }
        }

        let wanted = match (&key, &messages, wanted) {
            (Key::Gpg(gpg), Messages::Deb(message), EmbeddedSignature::Deb { member, .. }) => {
                EmbeddedSignature::Deb {
                    member,
                    armored: sig::armor_signature(&self.gpg_sign(gpg, block, package, message)?)
                        .into_bytes(),
                }
            }
            (
                Key::Gpg(gpg),
                Messages::Rpm {
                    header,
                    header_and_payload,
                },
                _,
            ) => {
                // nfpm writes both signatures under the RSA tags whatever
                // the key; rpmbuild picks the tags by algorithm and writes a
                // header and payload signature only in some configurations.
                let srpm = package.family == Family::Srpm;
                let style = if srpm {
                    RpmTagStyle::Rpmbuild
                } else {
                    RpmTagStyle::Nfpm
                };
                let had_payload_signature = matches!(
                    existing,
                    Some(EmbeddedSignature::Rpm {
                        header_and_payload: Some(_),
                        ..
                    })
                );
                let header_packet = self.gpg_sign(gpg, block, package, header)?;
                let payload_packet = if !srpm || had_payload_signature {
                    Some(self.gpg_sign(gpg, block, package, header_and_payload)?)
                } else {
                    None
                };
                EmbeddedSignature::Rpm {
                    header: Some(RpmSignature::header(header_packet, style)),
                    header_and_payload: payload_packet
                        .map(|packet| RpmSignature::header_and_payload(packet, style)),
                }
            }
            (_, _, wanted) => wanted,
        };

        let signed = sig::replace(format, bytes, &wanted)?;
        let written = sig::read(format, &signed)?;
        let verified = match &written {
            Some(written) => self.all_verify(
                &key,
                block,
                package,
                &sig::messages(format, &signed)?,
                written,
            )?,
            None => false,
        };
        if !verified {
            bail!(
                "package-sign: {} does not verify against {} after re-signing",
                package.name,
                self.key_label(block, package)
            );
        }
        let new_key = named_key(&wanted).unwrap_or_default();
        let old_key = existing.and_then(named_key).filter(|old| old != &new_key);
        let line = format!(
            "{} {} ({}, key {new_key}{})",
            if existing.is_some() {
                "re-signed"
            } else {
                "signed"
            },
            package.name,
            package.format,
            old_key
                .map(|old| format!("; was {old}"))
                .unwrap_or_default()
        );
        Ok(Signed::Rewritten(Rewrite {
            bytes: signed,
            action: SignatureAction::Resigned,
            key: Some(new_key),
            line,
        }))
    }

    /// The package's path as the record names it.
    fn recorded_path(&self, package: &Package) -> String {
        anodizer_core::dist::dist_relative(&package.path, &self.dist)
    }

    /// The record entry of `rewrite`, added to the record. The record is
    /// written before the package, so a run ended between the two leaves a
    /// record naming a package the dist still holds as preserved.
    fn record_rewrite(
        &mut self,
        package: &Package,
        format: PackageFormat,
        preserved: &[u8],
        rewrite: &Rewrite,
    ) -> Result<String> {
        let preserved_sha256 = anodizer_core::hashing::sha256_file(&package.path)?;
        self.record.upsert(RecordedPackage {
            path: self.recorded_path(package),
            format: package.format.clone(),
            preserved_sha256: format!("sha256:{preserved_sha256}"),
            unsigned_sha256: format!("sha256:{}", sig::unsigned_sha256(format, preserved)?),
            action: rewrite.action,
            key: rewrite.key.clone(),
        });
        self.record.to_json()
    }
}

/// Why a package that carries a signature cannot be signed again.
fn key_unavailable(block: &Block, package: &Package, why: &str, carried: &str) -> anyhow::Error {
    let refs = block
        .raw_key_file
        .as_deref()
        .map(anodizer_core::env_preflight::template_env_refs)
        .unwrap_or_default();
    let remedy = if refs.is_empty() {
        format!("Set {}.key_file to the release key", block.path)
    } else {
        format!("Set {} on the publish runner", refs.join(", "))
    };
    anyhow!(
        "package-sign: {}.key_file (crate '{}') {why}; {} carries a signature made by key \
         {carried}, which is not the release key. {remedy}, or pass --skip=sign to publish the \
         packages unsigned.",
        block.path,
        package.crate_name,
        package.name
    )
}

/// Why a run that skips the checksum stage cannot write `package` again:
/// the checksum files would keep the digest of the bytes the dist held.
fn stale_checksums(package: &str) -> String {
    format!(
        "package-sign: this run writes the signature inside {package} again, so the checksum \
         files must be rewritten; remove checksum from --skip"
    )
}

/// The part of a render error after its field name.
fn render_cause(error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    match text.split_once(" does not render: ") {
        Some((_, cause)) => format!("does not render: {cause}"),
        None => format!("does not render: {text}"),
    }
}

/// Run the stage with `tools` as its signers.
pub(crate) fn run_with(ctx: &mut Context, tools: &Tools) -> Result<()> {
    let log = ctx.logger(STAGE);
    let packages: Vec<Package> = ctx
        .artifacts
        .all()
        .iter()
        .enumerate()
        .filter_map(|(index, artifact)| package_of(index, artifact))
        .collect();
    if packages.is_empty() {
        return Ok(());
    }
    if packages_fully_deselected(ctx) {
        log.status(SKIPPED_NO_CONSUMER);
        return Ok(());
    }
    let unsigned = ctx.should_skip(UNSIGNED_SKIP_WORD);
    let checksum_skipped = ctx.should_skip("checksum");
    let dry_run = ctx.is_dry_run();
    let dist = ctx.config.dist.clone();
    let wanted_time = anodizer_core::sde::reproducible_epoch_with_env(
        ctx.env_source(),
        ctx.template_vars()
            .get("CommitTimestamp")
            .map(String::as_str),
    )?;
    let mut run = Run {
        tools,
        log: log.clone(),
        record: EmbeddedSignatureRecord::read(&dist)?.unwrap_or_default(),
        dist,
        wanted_time,
        gpg_keys: HashMap::new(),
        apk_keys: HashMap::new(),
    };
    let (mut would_sign, mut would_strip) = (0usize, 0usize);

    for package in &packages {
        let Some(block) = resolve_block(ctx, package)? else {
            continue;
        };
        let bytes = std::fs::read(&package.path).with_context(|| {
            format!(
                "package-sign: read {}",
                anodizer_core::path_util::display_path(&package.path)
            )
        })?;
        let format = match package.family {
            Family::Nfpm(format) => format,
            Family::Srpm => PackageFormat::Rpm,
            Family::Msix => {
                let signed = bytes
                    .windows(MSIX_SIGNATURE_ENTRY.len())
                    .any(|w| w == MSIX_SIGNATURE_ENTRY);
                if !unsigned && !signed {
                    bail!(
                        "package-sign: {} was built without the release certificate and \
                         anodizer cannot sign an msix at publish; build it with {}.pfx_file \
                         available, or pass --skip=sign",
                        package.name,
                        block.path
                    );
                }
                continue;
            }
        };
        let existing = sig::read(format, &bytes)?;

        let rewrite = if unsigned {
            if existing.is_none() {
                continue;
            }
            if dry_run {
                would_strip += 1;
                continue;
            }
            Rewrite {
                bytes: sig::strip(format, &bytes)?,
                action: SignatureAction::Stripped,
                key: None,
                line: format!(
                    "stripped the embedded signature of {} (--skip={UNSIGNED_SKIP_WORD})",
                    package.name
                ),
            }
        } else {
            let carried = existing.as_ref().and_then(named_key).unwrap_or_default();
            let unavailable = match &block.rendered {
                Err(e) if existing.is_some() => {
                    Some(key_unavailable(&block, package, &render_cause(e), &carried))
                }
                Err(e) => Some(anyhow!(
                    "package-sign: {e:#} (crate '{}')",
                    package.crate_name
                )),
                Ok(rendered) if rendered.key_file.is_none() && existing.is_some() => {
                    Some(key_unavailable(&block, package, "renders blank", &carried))
                }
                Ok(_) => None,
            };
            if let Some(error) = unavailable {
                if dry_run {
                    log.warn(&format!("a real run fails here: {error:#}"));
                    continue;
                }
                return Err(error);
            }
            let Ok(rendered) = &block.rendered else {
                continue;
            };
            let Some(key_file) = rendered.key_file.as_deref() else {
                continue;
            };
            if dry_run {
                would_sign += 1;
                continue;
            }
            match run.sign(
                &block,
                package,
                format,
                rendered,
                key_file,
                &bytes,
                existing.as_ref(),
            )? {
                Signed::Rewritten(rewrite) => rewrite,
                Signed::Already(key) => {
                    log.status(&format!("{} already carries key {key}", package.name));
                    if let Some(artifact) = ctx.artifacts.all_mut().get_mut(package.index) {
                        artifact
                            .metadata
                            .insert(EMBEDDED_SIGNATURE_KEY_META.to_string(), key);
                    }
                    continue;
                }
            }
        };

        if dry_run {
            continue;
        }
        if checksum_skipped {
            bail!(stale_checksums(&package.name));
        }
        let record = run.record_rewrite(package, format, &bytes, &rewrite)?;
        let record_path = EmbeddedSignatureRecord::path(&run.dist);
        anodizer_core::fs_atomic::atomic_write_str(&record_path, &record).with_context(|| {
            format!(
                "package-sign: write {}",
                anodizer_core::path_util::display_path(&record_path)
            )
        })?;
        anodizer_core::fs_atomic::atomic_write(&package.path, &rewrite.bytes).with_context(
            || {
                format!(
                    "package-sign: write {}",
                    anodizer_core::path_util::display_path(&package.path)
                )
            },
        )?;
        if let Some(artifact) = ctx.artifacts.all_mut().get_mut(package.index) {
            // The digest recorded for the preserved bytes no longer names
            // the file; the checksum stage computes the new one.
            artifact.metadata.remove("sha256");
            artifact.metadata.remove("Checksum");
            match &rewrite.key {
                Some(key) => artifact
                    .metadata
                    .insert(EMBEDDED_SIGNATURE_KEY_META.to_string(), key.clone()),
                None => artifact.metadata.remove(EMBEDDED_SIGNATURE_KEY_META),
            };
            if artifact.size.is_some() {
                artifact.size = u64::try_from(rewrite.bytes.len()).ok();
            }
        }
        log.status(&rewrite.line);
    }

    if checksum_skipped && would_sign + would_strip > 0 {
        log.warn(&format!(
            "a real run fails here: {}",
            stale_checksums("each package")
        ));
    }
    if would_sign > 0 {
        log.status(&format!(
            "(dry-run) would re-sign {}",
            count_noun(would_sign, "package", "packages")
        ));
    }
    if would_strip > 0 {
        log.status(&format!(
            "(dry-run) would strip the embedded signature of {}",
            count_noun(would_strip, "package", "packages")
        ));
    }
    Ok(())
}
