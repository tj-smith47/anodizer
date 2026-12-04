//! The `_gpg<type>` member of a `.deb`, and the `ar` container around it.

use anyhow::{Context as _, Result, bail};

use super::EmbeddedSignature;

/// The global header every `ar` archive starts with.
pub const AR_MAGIC: &[u8] = b"!<arch>\n";

const HEADER_LEN: usize = 60;
const NAME_LEN: usize = 16;
const SIZE_FIELD: std::ops::Range<usize> = 48..58;
const SIGNATURE_PREFIX: &str = "_gpg";

/// The signature types nfpm accepts for `deb.signature.type`.
const SIGNATURE_TYPES: [&str; 3] = ["origin", "maint", "archive"];

/// One member of an `ar` archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArMember<'a> {
    /// The member name, without its space padding or a trailing `/`.
    pub name: String,
    /// The 60-byte member header as written.
    pub header: &'a [u8],
    /// The member body, without its padding byte.
    pub body: &'a [u8],
    /// Offset of the header in the archive.
    pub start: usize,
    /// Offset just past the body and its padding byte, where the next
    /// member's header starts.
    pub end: usize,
}

/// Read the `ar` member whose header starts at `pos`.
///
/// Returns `Ok(None)` when fewer than 60 bytes remain at `pos`, which is the
/// end of the archive when `pos` equals its length. The first member starts
/// at `AR_MAGIC.len()`.
///
/// # Errors
///
/// The size field is not a decimal number, or the body runs past the end of
/// `bytes`.
pub fn ar_member_at(bytes: &[u8], pos: usize) -> Result<Option<ArMember<'_>>> {
    let Some(header) = pos
        .checked_add(HEADER_LEN)
        .and_then(|end| bytes.get(pos..end))
    else {
        return Ok(None);
    };
    let name = String::from_utf8_lossy(header.get(..NAME_LEN).unwrap_or_default())
        .trim_end_matches(' ')
        .trim_end_matches('/')
        .to_string();
    let size: usize = header
        .get(SIZE_FIELD)
        .and_then(|field| std::str::from_utf8(field).ok())
        .and_then(|field| field.trim().parse().ok())
        .with_context(|| format!("deb: the size of ar member '{name}' is not a number"))?;
    let body_start = pos + HEADER_LEN;
    let body = body_start
        .checked_add(size)
        .and_then(|end| bytes.get(body_start..end))
        .with_context(|| format!("deb: ar member '{name}' runs past the end of the archive"))?;
    // A body of odd length is followed by one padding byte.
    let end = (body_start + size + (size & 1)).min(bytes.len());
    Ok(Some(ArMember {
        name,
        header,
        body,
        start: pos,
        end,
    }))
}

/// The `ar` member name of a `.deb` signature of the given type: `_gpgorigin`,
/// `_gpgmaint` or `_gpgarchive`.
///
/// # Errors
///
/// `signature_type` is none of `origin`, `maint` and `archive`, the three
/// nfpm accepts.
pub fn deb_member_name(signature_type: &str) -> Result<String> {
    if !SIGNATURE_TYPES.contains(&signature_type) {
        bail!(
            "deb: signature type '{signature_type}' is not one of {}",
            SIGNATURE_TYPES.join(", ")
        );
    }
    Ok(format!("{SIGNATURE_PREFIX}{signature_type}"))
}

fn members(bytes: &[u8]) -> Result<Vec<ArMember<'_>>> {
    if !bytes.starts_with(AR_MAGIC) {
        bail!("deb: the file does not start with the ar magic '!<arch>'");
    }
    let mut found = Vec::new();
    let mut pos = AR_MAGIC.len();
    while let Some(member) = ar_member_at(bytes, pos)? {
        if member.header.get(58..) != Some(b"`\n") {
            bail!(
                "deb: the header of ar member '{}' does not end with its terminator",
                member.name
            );
        }
        pos = member.end;
        found.push(member);
    }
    if pos != bytes.len() {
        bail!(
            "deb: a truncated ar header ({} of {HEADER_LEN} bytes) at offset {pos}",
            bytes.len() - pos
        );
    }
    Ok(found)
}

fn is_signature(member: &ArMember<'_>) -> bool {
    member.name.starts_with(SIGNATURE_PREFIX)
}

pub(super) fn read(bytes: &[u8]) -> Result<Option<EmbeddedSignature>> {
    Ok(members(bytes)?
        .into_iter()
        .find(is_signature)
        .map(|member| EmbeddedSignature::Deb {
            member: member.name,
            armored: member.body.to_vec(),
        }))
}

pub(super) fn message(bytes: &[u8]) -> Result<Vec<u8>> {
    let members = members(bytes)?;
    let signed = members.get(..3).filter(|m| !m.iter().any(is_signature));
    let Some(signed) = signed else {
        bail!(
            "deb: expected debian-binary, the control archive and the data archive before any signature, found {}",
            if members.is_empty() {
                "no member".to_string()
            } else {
                members
                    .iter()
                    .map(|m| m.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        );
    };
    Ok(signed.iter().map(|m| m.body).collect::<Vec<_>>().concat())
}

pub(super) fn strip(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut out = AR_MAGIC.to_vec();
    for member in members(bytes)?.iter().filter(|m| !is_signature(m)) {
        out.extend_from_slice(bytes.get(member.start..member.end).unwrap_or_default());
        // A last member of odd size may come without its padding byte; the
        // member written after it has to start at an even offset.
        if out.len() % 2 == 1 {
            out.push(b'\n');
        }
    }
    Ok(out)
}

pub(super) fn replace(bytes: &[u8], member: &str, armored: &[u8]) -> Result<Vec<u8>> {
    let signature_type = member.strip_prefix(SIGNATURE_PREFIX).unwrap_or(member);
    if deb_member_name(signature_type)? != member {
        bail!("deb: '{member}' is not a signature member name");
    }
    let members = members(bytes)?;
    // The new header takes its owner, mode and time from the signature
    // member the package has, else from the last member, as nfpm writes
    // every member with one set of them.
    let template = members
        .iter()
        .find(|m| is_signature(m))
        .or(members.last())
        .context("deb: the archive has no member")?;
    let mut header = template.header.to_vec();
    write_field(&mut header, 0..NAME_LEN, member)?;
    write_field(&mut header, SIZE_FIELD, &armored.len().to_string())?;

    let mut out = strip(bytes)?;
    out.extend_from_slice(&header);
    out.extend_from_slice(armored);
    if armored.len() % 2 == 1 {
        out.push(b'\n');
    }
    Ok(out)
}

/// Write `value` left-justified and space-padded into a header field.
fn write_field(header: &mut [u8], field: std::ops::Range<usize>, value: &str) -> Result<()> {
    let slot = header
        .get_mut(field)
        .context("deb: an ar header shorter than 60 bytes")?;
    if value.len() > slot.len() {
        bail!(
            "deb: '{value}' does not fit a {}-byte ar header field",
            slot.len()
        );
    }
    slot.fill(b' ');
    for (to, from) in slot.iter_mut().zip(value.bytes()) {
        *to = from;
    }
    Ok(())
}

/// The archive with one more member, `name` holding `body`, written after
/// the last: a package edited after it was signed, for a test.
///
/// # Errors
///
/// The bytes are not an `ar` archive with a member, or `name` does not fit
/// a header.
#[cfg(any(test, feature = "test-helpers"))]
pub fn deb_with_member(bytes: &[u8], name: &str, body: &[u8]) -> Result<Vec<u8>> {
    let members = members(bytes)?;
    let template = members.last().context("deb: the archive has no member")?;
    let mut header = template.header.to_vec();
    write_field(&mut header, 0..NAME_LEN, name)?;
    write_field(&mut header, SIZE_FIELD, &body.len().to_string())?;
    let mut out = bytes.to_vec();
    if out.len() % 2 == 1 {
        out.push(b'\n');
    }
    out.extend_from_slice(&header);
    out.extend_from_slice(body);
    if body.len() % 2 == 1 {
        out.push(b'\n');
    }
    Ok(out)
}
