//! The signature a Linux package carries inside itself: reading it,
//! replacing it and taking it out.
//!
//! nfpm signs a package by writing the signature into the package file:
//!
//! | Format | Where the signature is | What it signs |
//! |---|---|---|
//! | deb | the last `ar` member, `_gpgorigin`, `_gpgmaint` or `_gpgarchive`: an ASCII-armored OpenPGP signature | the bodies of the first three members, joined |
//! | rpm | signature-header tags 268 (267) and 1002 (1005): binary OpenPGP signatures; tag 278 in a version 6 package: base64 OpenPGP signatures | the main header, and the main header with the payload |
//! | apk | the leading gzip member, a tar entry `.SIGN.RSA.<key name>`: an RSA PKCS#1 v1.5 SHA-1 signature | the control gzip member as written |
//!
//! Every function works on the package bytes in memory and starts no
//! process. A signer is given the bytes from [`messages`] and its output is
//! written back with [`replace`]; every byte outside the signature slot
//! stays as it was.
//!
//! ```no_run
//! use anodizer_core::package_signature::{self as sig, EmbeddedSignature, PackageFormat};
//! # fn sign(_: &[u8]) -> Vec<u8> { Vec::new() }
//! # fn main() -> anyhow::Result<()> {
//! let deb = std::fs::read("app_1.2.0_amd64.deb")?;
//! let sig::Messages::Deb(message) = sig::messages(PackageFormat::Deb, &deb)? else {
//!     unreachable!()
//! };
//! let resigned = sig::replace(
//!     PackageFormat::Deb,
//!     &deb,
//!     &EmbeddedSignature::Deb {
//!         member: sig::deb_member_name("origin")?,
//!         armored: sig::armor_signature(&sign(&message)).into_bytes(),
//!     },
//! )?;
//! assert_eq!(
//!     sig::unsigned_sha256(PackageFormat::Deb, &resigned)?,
//!     sig::unsigned_sha256(PackageFormat::Deb, &deb)?,
//! );
//! # Ok(()) }
//! ```

mod apk;
mod deb;
mod openpgp;
mod rpm;
#[cfg(test)]
mod tests;

use std::fmt;

use anyhow::{Result, bail};
use sha2::{Digest as _, Sha256};

use crate::artifact::{Artifact, ArtifactKind, FORMAT_META};

pub use apk::{APK_ENTRY_NAME_MAX, apk_entry_name, apk_maintainer_address};
pub use deb::{AR_MAGIC, ArMember, ar_member_at, deb_member_name};
pub use openpgp::{
    ALGORITHM_RSA, ALGORITHM_RSA_SIGN_ONLY, armor_signature, dearmor_signature, issuer_key_ids,
    public_key_algorithm, sole_signature_issuers,
};
pub use rpm::{
    RPM_LEAD_LEN, RPM_LEAD_MAGIC, RPM_TAG_HEADER_DSA, RPM_TAG_HEADER_RSA, RPM_TAG_OPENPGP,
    RPM_TAG_PAYLOAD_DSA, RPM_TAG_PAYLOAD_RSA, RpmTagStyle, rpm_header_section_end,
};

#[cfg(any(test, feature = "test-helpers"))]
pub use {apk::apk_with_second_signature_entry, deb::deb_with_member, rpm::rpm_with_signature_tag};

/// A package format whose signature lives inside the package file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PackageFormat {
    /// A Debian package, `termux.deb` included.
    Deb,
    /// An RPM package, a source rpm included.
    Rpm,
    /// An Alpine package.
    Apk,
}

impl PackageFormat {
    /// The format of an nfpm `formats:` value (`deb`, `termux.deb`, `rpm`,
    /// `apk`) or of a source rpm (`srpm`, or `src.rpm` as its artifact names
    /// it); `None` for a format that carries no signature this module
    /// handles (`archlinux`, `ipk`, `msix`).
    pub fn from_packager(format: &str) -> Option<Self> {
        match format {
            "deb" | "termux.deb" => Some(Self::Deb),
            "rpm" | "srpm" | "src.rpm" => Some(Self::Rpm),
            "apk" => Some(Self::Apk),
            _ => None,
        }
    }

    /// The format of a package artifact: a
    /// [`LinuxPackage`](ArtifactKind::LinuxPackage) by its `format` metadata
    /// (`deb`, `termux.deb`, `rpm`, `apk`), a
    /// [`SourceRpm`](ArtifactKind::SourceRpm) as an rpm. `None` for any
    /// other kind and for a package format that carries no signature this
    /// module handles.
    ///
    /// ```
    /// use std::collections::HashMap;
    /// use anodizer_core::artifact::{Artifact, ArtifactKind};
    /// use anodizer_core::package_signature::PackageFormat;
    /// let package = |kind, format: &str| Artifact {
    ///     kind,
    ///     name: String::new(),
    ///     path: "dist/app".into(),
    ///     target: None,
    ///     crate_name: "app".into(),
    ///     metadata: HashMap::from([("format".to_string(), format.to_string())]),
    ///     size: None,
    /// };
    /// let deb = package(ArtifactKind::LinuxPackage, "termux.deb");
    /// assert_eq!(PackageFormat::of_artifact(&deb), Some(PackageFormat::Deb));
    /// let srpm = package(ArtifactKind::SourceRpm, "src.rpm");
    /// assert_eq!(PackageFormat::of_artifact(&srpm), Some(PackageFormat::Rpm));
    /// let ipk = package(ArtifactKind::LinuxPackage, "ipk");
    /// assert_eq!(PackageFormat::of_artifact(&ipk), None);
    /// ```
    pub fn of_artifact(artifact: &Artifact) -> Option<Self> {
        match artifact.kind {
            ArtifactKind::LinuxPackage => Self::from_packager(artifact.metadata.get(FORMAT_META)?),
            ArtifactKind::SourceRpm => Some(Self::Rpm),
            _ => None,
        }
    }
}

impl fmt::Display for PackageFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Deb => "deb",
            Self::Rpm => "rpm",
            Self::Apk => "apk",
        })
    }
}

/// One OpenPGP signature in an rpm signature header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpmSignature {
    /// The signature-header tag holding it: [`RPM_TAG_HEADER_RSA`],
    /// [`RPM_TAG_HEADER_DSA`] or [`RPM_TAG_OPENPGP`] for a header signature,
    /// [`RPM_TAG_PAYLOAD_RSA`] or [`RPM_TAG_PAYLOAD_DSA`] for a header and
    /// payload signature.
    pub tag: u32,
    /// The binary OpenPGP signature packet; under [`RPM_TAG_OPENPGP`], every
    /// packet the tag holds, joined.
    pub packet: Vec<u8>,
}

/// The signature inside a package, as [`read`] finds it and [`replace`]
/// writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbeddedSignature {
    /// The signature member of a `.deb`.
    Deb {
        /// The `ar` member name: `_gpgorigin`, `_gpgmaint` or `_gpgarchive`
        /// (see [`deb_member_name`]).
        member: String,
        /// The member body, an ASCII-armored detached OpenPGP signature
        /// (see [`armor_signature`]).
        armored: Vec<u8>,
    },
    /// The signature tags of an `.rpm`.
    Rpm {
        /// The signature over the main header.
        header: Option<RpmSignature>,
        /// The signature over the main header and the payload. nfpm always
        /// writes one; rpmbuild writes one only for some configurations.
        header_and_payload: Option<RpmSignature>,
    },
    /// The signature entry of an `.apk`.
    Apk {
        /// The tar entry name, `.SIGN.RSA.<key name>` (see
        /// [`apk_entry_name`]).
        entry: String,
        /// The raw RSA signature.
        signature: Vec<u8>,
    },
}

impl EmbeddedSignature {
    /// The OpenPGP key ids that made the signature, as 16 upper-case hex
    /// digits each. Empty for an apk, whose signature names its key through
    /// [`EmbeddedSignature::apk_key_name`], and for an armor that does not
    /// decode.
    pub fn issuer_key_ids(&self) -> Vec<String> {
        match self {
            Self::Deb { armored, .. } => dearmor_signature(armored)
                .map(|packet| issuer_key_ids(&packet))
                .unwrap_or_default(),
            Self::Rpm {
                header,
                header_and_payload,
            } => {
                let mut ids = Vec::new();
                for signature in [header, header_and_payload].into_iter().flatten() {
                    for id in issuer_key_ids(&signature.packet) {
                        if !ids.contains(&id) {
                            ids.push(id);
                        }
                    }
                }
                ids
            }
            Self::Apk { .. } => Vec::new(),
        }
    }

    /// The public key file name an apk signature names, the part of the
    /// entry name after `.SIGN.<algorithm>.` (`releases@example.com.rsa.pub`),
    /// which `apk` looks up under `/etc/apk/keys`. `None` for a deb or rpm.
    pub fn apk_key_name(&self) -> Option<&str> {
        match self {
            Self::Apk { entry, .. } => entry
                .strip_prefix(".SIGN.")
                .and_then(|rest| rest.split_once('.'))
                .map(|(_, key)| key),
            _ => None,
        }
    }

    /// The key the signature names: the public key file name of an apk, the
    /// first OpenPGP issuer of a deb or rpm. `None` when it names none.
    pub fn named_key(&self) -> Option<String> {
        self.apk_key_name()
            .map(str::to_string)
            .or_else(|| self.issuer_key_ids().into_iter().next())
    }
}

/// The bytes a signer signs to make a package's embedded signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Messages {
    /// The bodies of the first three `ar` members (`debian-binary`, the
    /// control archive, the data archive), joined.
    Deb(Vec<u8>),
    /// The two messages of an rpm.
    Rpm {
        /// The main header.
        header: Vec<u8>,
        /// The main header followed by the payload.
        header_and_payload: Vec<u8>,
    },
    /// The control gzip member as written, of which the signature covers
    /// the SHA-1 digest.
    Apk(Vec<u8>),
}

/// The signature the package carries, or `None` when it carries none.
///
/// # Errors
///
/// The bytes are not a package of `format`; the message names the format
/// and what was malformed.
pub fn read(format: PackageFormat, bytes: &[u8]) -> Result<Option<EmbeddedSignature>> {
    match format {
        PackageFormat::Deb => deb::read(bytes),
        PackageFormat::Rpm => rpm::read(bytes),
        PackageFormat::Apk => apk::read(bytes),
    }
}

/// The bytes a signer must sign for the package's embedded signature.
/// They are the same whether or not the package is signed.
///
/// # Errors
///
/// The bytes are not a package of `format`.
pub fn messages(format: PackageFormat, bytes: &[u8]) -> Result<Messages> {
    Ok(match format {
        PackageFormat::Deb => Messages::Deb(deb::message(bytes)?),
        PackageFormat::Rpm => {
            let (header, header_and_payload) = rpm::messages(bytes)?;
            Messages::Rpm {
                header,
                header_and_payload,
            }
        }
        PackageFormat::Apk => Messages::Apk(apk::message(bytes)?),
    })
}

/// The package with `signature` in its signature slot, added when the
/// package has none, and every other byte as it was.
///
/// - deb: every `_gpg*` member is removed and the new one is written last,
///   under `member`.
/// - rpm: tags 267, 268, 278, 1002 and 1005 are removed and the given
///   signatures written under their own tags; a `None` leaves that signature
///   out. A package rpmbuild built keeps the length of its signature header:
///   the reserved space (tag 999 or 1008) shrinks and grows by what the
///   signatures take, as `rpmsign` writes it.
/// - apk: the signature member is written first, under `entry`. A package
///   that already holds exactly this signature is returned unchanged;
///   otherwise the member is written again as stored (uncompressed) gzip,
///   so its bytes differ from nfpm's while its tar stream is the one nfpm
///   writes, and no compression library decides them.
///
/// Writing back what [`read`] returned gives the input bytes.
///
/// # Errors
///
/// The bytes are not a package of `format`, `signature` is of another
/// format, or it names a member, tag or entry the format does not have.
pub fn replace(
    format: PackageFormat,
    bytes: &[u8],
    signature: &EmbeddedSignature,
) -> Result<Vec<u8>> {
    match (format, signature) {
        (PackageFormat::Deb, EmbeddedSignature::Deb { member, armored }) => {
            deb::replace(bytes, member, armored)
        }
        (
            PackageFormat::Rpm,
            EmbeddedSignature::Rpm {
                header,
                header_and_payload,
            },
        ) => rpm::replace(bytes, header.as_ref(), header_and_payload.as_ref()),
        (PackageFormat::Apk, EmbeddedSignature::Apk { entry, signature }) => {
            apk::replace(bytes, entry, signature)
        }
        _ => bail!("{format}: the signature given is of another package format"),
    }
}

/// The package with no embedded signature. A package that has none comes
/// back byte for byte, as does one nfpm built unsigned; a `.deb` whose last
/// member has an odd size and no padding byte gains that byte.
///
/// # Errors
///
/// The bytes are not a package of `format`.
pub fn strip(format: PackageFormat, bytes: &[u8]) -> Result<Vec<u8>> {
    match format {
        PackageFormat::Deb => deb::strip(bytes),
        PackageFormat::Rpm => rpm::strip(bytes),
        PackageFormat::Apk => apk::strip(bytes),
    }
}

/// The lower-case hex SHA-256 of the package without its embedded
/// signature: equal for a package before and after it is signed again, and
/// for its unsigned form.
///
/// A deb and an apk are hashed as [`strip`] leaves them. An rpm is hashed
/// without its reserved space as well (tag 999 or 1008, which only a
/// package rpmbuild built has): a signature larger than the reserve takes
/// it out, and [`strip`] cannot put it back, so the digest leaves it out
/// on every side.
///
/// # Errors
///
/// The bytes are not a package of `format`.
pub fn unsigned_sha256(format: PackageFormat, bytes: &[u8]) -> Result<String> {
    let unsigned = match format {
        PackageFormat::Rpm => rpm::signature_free(bytes)?,
        PackageFormat::Deb | PackageFormat::Apk => strip(format, bytes)?,
    };
    Ok(package_sha256(&unsigned))
}

/// The lower-case hex SHA-256 of a package's bytes as given.
pub fn package_sha256(bytes: &[u8]) -> String {
    crate::hashing::hex_lower(&Sha256::digest(bytes))
}
