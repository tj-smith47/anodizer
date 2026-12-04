//! The leading `.SIGN.RSA.<key>` gzip member of an `.apk`.

use std::io::Read as _;

use anyhow::{Context as _, Result, bail};
use flate2::bufread::GzDecoder;

use super::EmbeddedSignature;

const GZIP_MAGIC: &[u8] = b"\x1f\x8b";
const SIGNATURE_PREFIX: &str = ".SIGN.";
const RSA_SHA1_PREFIX: &str = ".SIGN.RSA.";
const BLOCK: usize = 512;
/// The longest tar entry name an `.apk` signature can carry, in bytes:
/// `.SIGN.RSA.` and the key name with its `.rsa.pub` ending together.
pub const APK_ENTRY_NAME_MAX: usize = 100;

const NAME_FIELD: std::ops::Range<usize> = 0..APK_ENTRY_NAME_MAX;
const SIZE_FIELD: std::ops::Range<usize> = 124..136;
const CHECKSUM_FIELD: std::ops::Range<usize> = 148..156;

/// The tar entry name of an `.apk` signature made with the key published
/// as `<key_name>`: `.SIGN.RSA.<key_name>`, with `.rsa.pub` appended when
/// the name does not end in it, as nfpm names it.
///
/// ```
/// use anodizer_core::package_signature::apk_entry_name;
/// assert_eq!(apk_entry_name("releases@example.com"), ".SIGN.RSA.releases@example.com.rsa.pub");
/// assert_eq!(apk_entry_name("ci.rsa.pub"), ".SIGN.RSA.ci.rsa.pub");
/// ```
pub fn apk_entry_name(key_name: &str) -> String {
    let suffix = if key_name.ends_with(".rsa.pub") {
        ""
    } else {
        ".rsa.pub"
    };
    format!("{RSA_SHA1_PREFIX}{key_name}{suffix}")
}

/// The address of the `maintainer` line in the package's `.PKGINFO`, the
/// key name nfpm falls back to when `apk.signature.key_name` is unset.
///
/// `Name <a@b>` gives `a@b`; a value without angle brackets is returned
/// whole. `None` when `.PKGINFO` has no `maintainer` line.
///
/// # Errors
///
/// The package is not gzip members holding a control archive with a
/// `.PKGINFO` entry.
pub fn apk_maintainer_address(bytes: &[u8]) -> Result<Option<String>> {
    let package = split(bytes)?;
    let (control, _) = gunzip_member(package.control)?;
    let mut at = 0usize;
    while let Some(header) = at.checked_add(BLOCK).and_then(|end| control.get(at..end)) {
        if header.iter().all(|&b| b == 0) {
            break;
        }
        let size = entry_size(header)?;
        if entry_name(header) == ".PKGINFO" {
            let body = entry_body(&control, at, size)
                .context("apk: .PKGINFO runs past the end of the control archive")?;
            return Ok(String::from_utf8_lossy(body).lines().find_map(|line| {
                let value = line.strip_prefix("maintainer")?.trim_start();
                let value = value.strip_prefix('=')?.trim();
                let address = value
                    .rfind('<')
                    .zip(value.rfind('>'))
                    .and_then(|(open, close)| value.get(open + 1..close))
                    .unwrap_or(value);
                Some(address.trim().to_string())
            }));
        }
        // A size that overflows an offset ends the scan at the next read.
        at = size
            .checked_next_multiple_of(BLOCK)
            .and_then(|padded| padded.checked_add(BLOCK))
            .and_then(|entry| at.checked_add(entry))
            .unwrap_or(usize::MAX);
    }
    bail!("apk: the control archive has no .PKGINFO entry")
}

struct Package<'a> {
    /// The signature member as written, and its tar stream.
    signature: Option<(&'a [u8], Vec<u8>)>,
    /// The control member as written.
    control: &'a [u8],
    /// The data member, and anything after it, as written.
    data: &'a [u8],
}

/// Decompress the gzip member `bytes` starts with and return what follows it.
fn gunzip_member(bytes: &[u8]) -> Result<(Vec<u8>, &[u8])> {
    if !bytes.starts_with(GZIP_MAGIC) {
        bail!("apk: expected a gzip member, found none");
    }
    let mut decoder = GzDecoder::new(bytes);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .context("apk: a gzip member does not decompress")?;
    Ok((out, decoder.into_inner()))
}

fn split(bytes: &[u8]) -> Result<Package<'_>> {
    let (first, rest) = gunzip_member(bytes)?;
    let first_len = bytes.len() - rest.len();
    let first_bytes = bytes.get(..first_len).unwrap_or_default();
    let signed = first
        .get(..BLOCK)
        .is_some_and(|header| entry_name(header).starts_with(SIGNATURE_PREFIX));
    let (signature, control, data) = if signed {
        let (_, after_control) =
            gunzip_member(rest).context("apk: no control member after the signature member")?;
        let control_len = rest.len() - after_control.len();
        (
            Some((first_bytes, first)),
            rest.get(..control_len).unwrap_or_default(),
            after_control,
        )
    } else {
        (None, first_bytes, rest)
    };
    if !data.starts_with(GZIP_MAGIC) {
        bail!("apk: no data member after the control member");
    }
    Ok(Package {
        signature,
        control,
        data,
    })
}

fn entry_name(header: &[u8]) -> String {
    let field = header.get(NAME_FIELD).unwrap_or_default();
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(field.get(..end).unwrap_or_default()).into_owned()
}

fn entry_size(header: &[u8]) -> Result<usize> {
    let field = header.get(SIZE_FIELD).unwrap_or_default();
    let text = String::from_utf8_lossy(field);
    usize::from_str_radix(text.trim_matches(|c| c == '\0' || c == ' '), 8).with_context(|| {
        format!(
            "apk: tar entry '{}' has a malformed size",
            entry_name(header)
        )
    })
}

/// The `size` bytes of the tar entry whose header starts at `at`, or `None`
/// when they run past the end of `tar` or the size overflows an offset.
pub(super) fn entry_body(tar: &[u8], at: usize, size: usize) -> Option<&[u8]> {
    let start = at.checked_add(BLOCK)?;
    tar.get(start..start.checked_add(size)?)
}

pub(super) fn read(bytes: &[u8]) -> Result<Option<EmbeddedSignature>> {
    let Some((_, tar)) = split(bytes)?.signature else {
        return Ok(None);
    };
    let header = tar.get(..BLOCK).unwrap_or_default();
    let size = entry_size(header)?;
    let signature = entry_body(&tar, 0, size)
        .context("apk: the signature entry runs past the end of its member")?;
    Ok(Some(EmbeddedSignature::Apk {
        entry: entry_name(header),
        signature: signature.to_vec(),
    }))
}

pub(super) fn message(bytes: &[u8]) -> Result<Vec<u8>> {
    Ok(split(bytes)?.control.to_vec())
}

pub(super) fn strip(bytes: &[u8]) -> Result<Vec<u8>> {
    let package = split(bytes)?;
    Ok([package.control, package.data].concat())
}

pub(super) fn replace(bytes: &[u8], entry: &str, signature: &[u8]) -> Result<Vec<u8>> {
    if !entry.starts_with(SIGNATURE_PREFIX) || entry.len() > NAME_FIELD.len() {
        bail!(
            "apk: '{entry}' is not a signature entry name (it starts with {SIGNATURE_PREFIX} and is at most {} bytes)",
            NAME_FIELD.len()
        );
    }
    let package = split(bytes)?;
    let mut tar = match &package.signature {
        Some((_, old)) => old.get(..BLOCK).unwrap_or_default().to_vec(),
        None => go_ustar_header(),
    };
    write_header(&mut tar, entry, signature.len())?;
    tar.extend_from_slice(signature);
    // nfpm ends the member at a block boundary, with no end-of-archive blocks.
    tar.resize(tar.len().div_ceil(BLOCK) * BLOCK, 0);

    let member = match &package.signature {
        // The member nfpm wrote is kept when it already holds this
        // signature, since a second compression would change its bytes.
        Some((written, old)) if *old == tar => written.to_vec(),
        _ => gzip_like(package.control, &tar)?,
    };
    Ok([member.as_slice(), package.control, package.data].concat())
}

/// The header Go's `archive/tar` writes for `{Mode: 0600}` with every other
/// field left at its zero value; name, size and checksum are filled in later.
fn go_ustar_header() -> Vec<u8> {
    let mut header = vec![0u8; BLOCK];
    let mut put = |at: usize, value: &[u8]| {
        if let Some(slot) = header.get_mut(at..at + value.len()) {
            slot.copy_from_slice(value);
        }
    };
    put(100, b"0000600\0");
    put(108, b"0000000\0");
    put(116, b"0000000\0");
    put(136, b"00000000000\0");
    put(156, b"0");
    put(257, b"ustar\x0000");
    put(329, b"0000000\0");
    put(337, b"0000000\0");
    header
}

/// Set the name, size and checksum of a 512-byte tar header.
fn write_header(header: &mut [u8], name: &str, size: usize) -> Result<()> {
    let short = || anyhow::anyhow!("apk: the signature member is shorter than a tar header");
    if header.len() < BLOCK {
        return Err(short());
    }
    let field = header.get_mut(NAME_FIELD).ok_or_else(short)?;
    field.fill(0);
    for (to, from) in field.iter_mut().zip(name.bytes()) {
        *to = from;
    }
    let digits = format!("{size:011o}\0");
    header
        .get_mut(SIZE_FIELD)
        .filter(|field| field.len() == digits.len())
        .ok_or_else(short)?
        .copy_from_slice(digits.as_bytes());
    header.get_mut(CHECKSUM_FIELD).ok_or_else(short)?.fill(b' ');
    let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    // Go writes the checksum as six octal digits, a NUL and a space.
    let digits = format!("{sum:06o}\0 ");
    header
        .get_mut(CHECKSUM_FIELD)
        .filter(|field| field.len() == digits.len())
        .ok_or_else(short)?
        .copy_from_slice(digits.as_bytes());
    Ok(())
}

/// Wrap `tar` as one gzip member of stored (uncompressed) deflate blocks
/// whose header carries the modification time and operating system of
/// `sibling`, the control member, so the three members of the package keep
/// one gzip header. Every byte is written here, so the member is the same
/// whatever compression library the build links.
fn gzip_like(sibling: &[u8], tar: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(tar.len() + 32);
    // Magic, deflate, no flags.
    out.extend_from_slice(&[0x1f, 0x8b, 8, 0]);
    out.extend_from_slice(sibling.get(4..8).unwrap_or(&[0; 4]));
    // No extra flags, then the operating system.
    out.extend_from_slice(&[0, sibling.get(9).copied().unwrap_or(255)]);
    // A stored block holds at most 65535 bytes; the last one is marked final.
    let mut blocks = tar.chunks(usize::from(u16::MAX)).peekable();
    if blocks.peek().is_none() {
        out.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    while let Some(block) = blocks.next() {
        let len = u16::try_from(block.len()).context("apk: a stored block over 65535 bytes")?;
        out.push(u8::from(blocks.peek().is_none()));
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    let mut crc = flate2::Crc::new();
    crc.update(tar);
    out.extend_from_slice(&crc.sum().to_le_bytes());
    let size = u32::try_from(tar.len()).context("apk: a signature member over 4 GiB")?;
    out.extend_from_slice(&size.to_le_bytes());
    Ok(out)
}

/// The package with a second tar entry, `entry` holding `body`, after the
/// signature in its signature member: a package edited after it was
/// signed, for a test.
///
/// # Errors
///
/// The bytes are not an apk with a signature member.
#[cfg(any(test, feature = "test-helpers"))]
pub fn apk_with_second_signature_entry(bytes: &[u8], entry: &str, body: &[u8]) -> Result<Vec<u8>> {
    let package = split(bytes)?;
    let (_, mut tar) = package
        .signature
        .context("apk: the package has no signature member")?;
    let mut header = go_ustar_header();
    write_header(&mut header, entry, body.len())?;
    tar.extend_from_slice(&header);
    tar.extend_from_slice(body);
    tar.resize(tar.len().div_ceil(BLOCK) * BLOCK, 0);
    let member = gzip_like(package.control, &tar)?;
    Ok([member.as_slice(), package.control, package.data].concat())
}
