//! Signing one package: the keys of a run, the check that a package
//! already carries the release key, and the new signature.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context as _, Result, anyhow, bail};

use anodizer_core::config::NfpmSignatureConfig;
use anodizer_core::log::StageLogger;
use anodizer_core::package_signature::{
    self as sig, EmbeddedSignature, Messages, PackageFormat, RpmSignature, RpmTagStyle,
};
use anodizer_core::run::ToolLimit;
use anodizer_core::text::count_noun;

use super::gpg::GpgKey;
use super::openssl::ApkKey;
use super::record::{EmbeddedSignatureRecord, RecordedPackage, SignatureAction};
use super::{Block, Family, Package, Tools};

/// The key a package is signed with.
pub(super) enum Key {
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
pub(super) fn signed_pairs<'a>(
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

/// `none of A, B, C is set`, or `A is not set` for one variable.
pub(super) fn unset_clause(sources: &[String]) -> String {
    match sources {
        [one] => format!("{one} is not set"),
        many => format!("none of {} is set", many.join(", ")),
    }
}

/// What tells one gpg key of a run from another.
#[derive(PartialEq, Eq, Hash)]
pub(super) struct GpgKeySource {
    /// Whether `key` is a name in the runner's keyring (a source rpm's key)
    /// or the path of a key file: the same text names two different keys.
    in_runner_keyring: bool,
    key: String,
    key_id: Option<String>,
    passphrase: Option<String>,
}

/// The state of one stage run.
pub(super) struct Run<'t> {
    pub(super) tools: &'t Tools,
    pub(super) log: StageLogger,
    pub(super) dist: PathBuf,
    /// The source date, else the commit's time: the time every signature
    /// carries, so a second run over the same dist writes the same bytes.
    pub(super) wanted_time: Option<u64>,
    pub(super) gpg_keys: HashMap<GpgKeySource, Rc<GpgKey>>,
    pub(super) apk_keys: HashMap<(String, Option<String>), Rc<ApkKey>>,
    pub(super) record: EmbeddedSignatureRecord,
}

/// What signing a package came to.
pub(super) enum Signed {
    /// The package already carries a good signature by the named key and
    /// nothing else in its signature slot.
    Already(String),
    /// The package needs a new signature, which was not made
    /// ([`Depth::Decide`]).
    Wanted,
    /// The package's new bytes.
    Rewritten(Rewrite),
}

/// How far the stage goes with a package.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Depth {
    /// Sign or strip, record and write.
    Write,
    /// A dry run: everything a real run does up to the write, the signing
    /// included, so a key that cannot sign is found.
    Rehearse,
    /// Only what a run would do with the package: nothing is signed,
    /// written or printed.
    Decide,
}

/// What a package's new bytes are, and what to say about them.
pub(super) struct Rewrite {
    pub(super) bytes: Vec<u8>,
    pub(super) action: SignatureAction,
    pub(super) key: Option<String>,
    pub(super) line: String,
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
        let cache_key = GpgKeySource {
            in_runner_keyring: package.family == Family::Srpm,
            key: key_file.to_string(),
            key_id: rendered.key_id.clone(),
            passphrase: rendered.key_passphrase.clone(),
        };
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
    /// carries that key's signature and nothing beside it. At
    /// [`Depth::Decide`] a package that needs a signature is reported as
    /// [`Signed::Wanted`] and none is made.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn sign(
        &mut self,
        block: &Block,
        package: &Package,
        format: PackageFormat,
        rendered: &NfpmSignatureConfig,
        key_file: &str,
        bytes: &[u8],
        existing: Option<&EmbeddedSignature>,
        depth: Depth,
    ) -> Result<Signed> {
        let located = || block.located(package);
        let messages = sig::messages(format, bytes).with_context(located)?;
        let (key, wanted, key_ids) = match &messages {
            Messages::Apk(_) => {
                let key_name = match rendered.key_name.as_deref().filter(|n| !n.is_empty()) {
                    Some(name) => name.to_string(),
                    None => sig::apk_maintainer_address(bytes)
                        .with_context(located)?
                        .ok_or_else(|| {
                            anyhow!(
                                "package-sign: {} names no maintainer, so its signature has no \
                                 key name; set {}.key_name (crate '{}')",
                                package.name,
                                block.path,
                                package.crate_name
                            )
                        })?,
                };
                let entry = sig::apk_entry_name(&key_name);
                if entry.len() > sig::APK_ENTRY_NAME_MAX {
                    bail!(
                        "package-sign: {}.key_name (crate '{}') gives {} the signature entry \
                         name '{entry}', which is {} long; a tar entry name holds at most {}, \
                         so set a shorter key_name",
                        block.path,
                        package.crate_name,
                        package.name,
                        count_noun(entry.len(), "byte", "bytes"),
                        sig::APK_ENTRY_NAME_MAX
                    );
                }
                let key = self.apk_key(block, package, rendered, key_file)?;
                let wanted = EmbeddedSignature::Apk {
                    entry,
                    signature: Vec::new(),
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
                (
                    EmbeddedSignature::Apk { entry: a, .. },
                    EmbeddedSignature::Apk { entry: b, .. },
                ) => a == b,
                _ => false,
            };
            let issuers = existing.issuer_key_ids();
            let by_this_key = match &key {
                Key::Apk(_) => true,
                Key::Gpg(_) => !issuers.is_empty() && issuers.iter().all(|id| key_ids.contains(id)),
            };
            // The package is left alone only when writing the verified
            // signature back changes no byte: a second signature tag, member
            // or tar entry beside it is outside the unsigned digest and
            // would be uploaded unverified.
            if same_slot
                && by_this_key
                && self.all_verify(&key, block, package, &messages, existing)?
                && sig::replace(format, bytes, existing).with_context(located)? == bytes
            {
                return Ok(Signed::Already(existing.named_key().unwrap_or_default()));
            }
        }
        if depth == Depth::Decide {
            return Ok(Signed::Wanted);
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
                // the key; rpmbuild picks the tags by the package's format
                // version and the algorithm, and writes a header and payload
                // signature only in some configurations.
                let srpm = package.family == Family::Srpm;
                let style = if srpm {
                    RpmTagStyle::of_rpmbuild_package(bytes).with_context(located)?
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
            (Key::Apk(apk), Messages::Apk(control), EmbeddedSignature::Apk { entry, .. }) => {
                EmbeddedSignature::Apk {
                    entry,
                    signature: apk.sign(
                        control,
                        &block.limit,
                        &self.log,
                        &format!("signing {}", package.name),
                    )?,
                }
            }
            (_, _, wanted) => wanted,
        };

        let signed = sig::replace(format, bytes, &wanted).with_context(located)?;
        let written = sig::read(format, &signed).with_context(located)?;
        let verified = match &written {
            Some(written) => self.all_verify(
                &key,
                block,
                package,
                &sig::messages(format, &signed).with_context(located)?,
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
        let new_key = wanted.named_key().unwrap_or_default();
        let old_key = existing
            .and_then(EmbeddedSignature::named_key)
            .filter(|old| old != &new_key);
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

    /// The record entry of `rewrite`, added to the record under `path`, the
    /// package's path below the dist root. The record is written before the
    /// package, so a run ended between the two leaves a record naming a
    /// package the dist still holds as preserved, which the next run signs.
    pub(super) fn record_rewrite(
        &mut self,
        block: &Block,
        package: &Package,
        path: &Path,
        format: PackageFormat,
        preserved: &[u8],
        rewrite: &Rewrite,
    ) -> Result<String> {
        let unsigned =
            sig::unsigned_sha256(format, preserved).with_context(|| block.located(package))?;
        self.record.upsert(RecordedPackage {
            path: super::record::recorded_path(path),
            format: package.format.clone(),
            preserved_sha256: format!("sha256:{}", sig::package_sha256(preserved)),
            unsigned_sha256: format!("sha256:{unsigned}"),
            action: rewrite.action,
            key: rewrite.key.clone(),
        });
        self.record.to_json()
    }
}
