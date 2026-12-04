//! The signature tags of an `.rpm` signature header.

use anyhow::{Context as _, Result, bail};

use super::openpgp::{ALGORITHM_RSA, ALGORITHM_RSA_SIGN_ONLY, public_key_algorithm};
use super::{EmbeddedSignature, RpmSignature};

/// RPM lead magic, the first four bytes of every `.rpm`.
pub const RPM_LEAD_MAGIC: &[u8; 4] = b"\xed\xab\xee\xdb";

/// Byte length of the fixed rpm lead.
pub const RPM_LEAD_LEN: usize = 96;

/// Signature-header tag of a DSA, ECDSA or EdDSA signature over the main
/// header (`RPMSIGTAG_DSA`).
pub const RPM_TAG_HEADER_DSA: u32 = 267;

/// Signature-header tag of an RSA signature over the main header
/// (`RPMSIGTAG_RSA`). nfpm writes every key algorithm here.
pub const RPM_TAG_HEADER_RSA: u32 = 268;

/// Signature-header tag of an RSA signature over the main header and the
/// payload (`RPMSIGTAG_PGP`). nfpm writes every key algorithm here.
pub const RPM_TAG_PAYLOAD_RSA: u32 = 1002;

/// Signature-header tag of a DSA, ECDSA or EdDSA signature over the main
/// header and the payload (`RPMSIGTAG_GPG`).
pub const RPM_TAG_PAYLOAD_DSA: u32 = 1005;

const HEADER_MAGIC: &[u8; 4] = b"\x8e\xad\xe8\x01";
const HEADER_TAGS: [u32; 2] = [RPM_TAG_HEADER_RSA, RPM_TAG_HEADER_DSA];
const PAYLOAD_TAGS: [u32; 2] = [RPM_TAG_PAYLOAD_RSA, RPM_TAG_PAYLOAD_DSA];
/// `HEADER_SIGNATURES`, the region tag that opens a signature header.
const REGION_TAG: u32 = 62;
const TYPE_BIN: u32 = 7;
const INDEX_ENTRY_LEN: usize = 16;

/// Which signature-header tags a package's builder writes signatures to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpmTagStyle {
    /// nfpm (rpmpack): tag 268 and tag 1002, whatever the key algorithm.
    Nfpm,
    /// rpmbuild and rpmsign: tags 268 and 1002 for an RSA signature, tags
    /// 267 and 1005 for any other algorithm.
    Rpmbuild,
}

impl RpmSignature {
    /// A signature over the main header, under the tag `style` gives a
    /// signature of this algorithm.
    ///
    /// ```
    /// use anodizer_core::package_signature::{RpmSignature, RpmTagStyle};
    /// let packet = vec![0xc2, 0x04, 0x04, 0x00, 0x16, 0x08];
    /// assert_eq!(RpmSignature::header(packet.clone(), RpmTagStyle::Nfpm).tag, 268);
    /// assert_eq!(RpmSignature::header(packet, RpmTagStyle::Rpmbuild).tag, 267);
    /// ```
    pub fn header(packet: Vec<u8>, style: RpmTagStyle) -> Self {
        let tag = pick(style, &packet, HEADER_TAGS);
        Self { tag, packet }
    }

    /// A signature over the main header and the payload, under the tag
    /// `style` gives a signature of this algorithm.
    pub fn header_and_payload(packet: Vec<u8>, style: RpmTagStyle) -> Self {
        let tag = pick(style, &packet, PAYLOAD_TAGS);
        Self { tag, packet }
    }
}

fn pick(style: RpmTagStyle, packet: &[u8], [rsa, other]: [u32; 2]) -> u32 {
    let is_rsa = matches!(
        public_key_algorithm(packet),
        Some(ALGORITHM_RSA | ALGORITHM_RSA_SIGN_ONLY)
    );
    if style == RpmTagStyle::Nfpm || is_rsa {
        rsa
    } else {
        other
    }
}

/// End offset (exclusive) of the rpm header section starting at `start`, or
/// `None` when the bytes there are not a whole header section.
///
/// A header section is the 8-byte magic, a big-endian index-entry count and
/// data size, that many 16-byte index entries, and the data.
///
/// # Errors
///
/// The sizes the section declares overflow an offset.
pub fn rpm_header_section_end(bytes: &[u8], start: usize) -> Result<Option<usize>> {
    let Some(fixed) = start.checked_add(16).and_then(|end| bytes.get(start..end)) else {
        return Ok(None);
    };
    if fixed.get(..4) != Some(HEADER_MAGIC.as_slice()) {
        return Ok(None);
    }
    let (Some(nindex), Some(hsize)) = (be32(fixed, 8), be32(fixed, 12)) else {
        return Ok(None);
    };
    let end = (nindex as usize)
        .checked_mul(INDEX_ENTRY_LEN)
        .and_then(|index| index.checked_add(hsize as usize))
        .and_then(|rest| rest.checked_add(start + 16))
        .context("rpm: header size overflows")?;
    Ok((end <= bytes.len()).then_some(end))
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    let field = bytes.get(at..at.checked_add(4)?)?;
    Some(field.iter().fold(0u32, |n, &b| (n << 8) | u32::from(b)))
}

/// One signature-header entry with its data taken out of the store.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    tag: u32,
    kind: u32,
    count: u32,
    data: Vec<u8>,
}

struct Package<'a> {
    lead: &'a [u8],
    /// Whether the signature header opens with its region entry.
    region: bool,
    entries: Vec<Entry>,
    main_header: &'a [u8],
    payload: &'a [u8],
}

fn parse(bytes: &[u8]) -> Result<Package<'_>> {
    let lead = bytes
        .get(..RPM_LEAD_LEN)
        .filter(|lead| lead.starts_with(RPM_LEAD_MAGIC))
        .context("rpm: the file does not start with a 96-byte lead carrying the rpm magic")?;
    let sig_end = rpm_header_section_end(bytes, RPM_LEAD_LEN)?
        .context("rpm: no whole signature header after the lead")?;
    let (region, entries) = parse_entries(bytes.get(RPM_LEAD_LEN..sig_end).unwrap_or_default())?;
    // Only the signature header is padded to an 8-byte boundary.
    let main_start = sig_end.div_ceil(8) * 8;
    let main_end = rpm_header_section_end(bytes, main_start)?
        .context("rpm: no whole main header after the signature header")?;
    Ok(Package {
        lead,
        region,
        entries,
        main_header: bytes.get(main_start..main_end).unwrap_or_default(),
        payload: bytes.get(main_end..).unwrap_or_default(),
    })
}

fn parse_entries(section: &[u8]) -> Result<(bool, Vec<Entry>)> {
    let nindex = be32(section, 8).unwrap_or(0) as usize;
    let store = section
        .get(16 + nindex * INDEX_ENTRY_LEN..)
        .context("rpm: the signature header index runs past its end")?;
    let mut region = false;
    let mut entries = Vec::with_capacity(nindex);
    for i in 0..nindex {
        let at = 16 + i * INDEX_ENTRY_LEN;
        let (Some(tag), Some(kind), Some(offset), Some(count)) = (
            be32(section, at),
            be32(section, at + 4),
            be32(section, at + 8),
            be32(section, at + 12),
        ) else {
            bail!("rpm: the signature header index runs past its end");
        };
        if i == 0 && tag == REGION_TAG && kind == TYPE_BIN && count == 16 {
            // The region trailer is written again from the entry count.
            region = true;
            continue;
        }
        let from = store
            .get(offset as usize..)
            .with_context(|| format!("rpm: signature tag {tag} points past the header data"))?;
        let len = data_len(kind, count, from)
            .with_context(|| format!("rpm: signature tag {tag} has malformed data"))?;
        let data = from
            .get(..len)
            .with_context(|| format!("rpm: signature tag {tag} runs past the header data"))?;
        entries.push(Entry {
            tag,
            kind,
            count,
            data: data.to_vec(),
        });
    }
    Ok((region, entries))
}

/// Byte length of an entry's data, by its type.
fn data_len(kind: u32, count: u32, from: &[u8]) -> Option<usize> {
    let count = count as usize;
    match kind {
        0 => Some(0),
        1 | 2 | 7 => Some(count),
        3 => count.checked_mul(2),
        4 => count.checked_mul(4),
        5 => count.checked_mul(8),
        6 | 8 | 9 => {
            let strings = if kind == 6 { 1 } else { count };
            let mut len = 0usize;
            for _ in 0..strings {
                len += from.get(len..)?.iter().position(|&b| b == 0)? + 1;
            }
            Some(len)
        }
        _ => None,
    }
}

fn alignment(kind: u32) -> usize {
    match kind {
        3 => 2,
        4 => 4,
        5 => 8,
        _ => 1,
    }
}

/// Write the package with `entries` as its signature header, in the layout
/// rpmpack and rpm both write: tags ascending, integers aligned, the region
/// trailer last in the data and first in the index.
fn serialize(package: &Package<'_>, mut entries: Vec<Entry>) -> Result<Vec<u8>> {
    entries.sort_by_key(|entry| entry.tag);
    let mut index = Vec::new();
    let mut store = Vec::new();
    for entry in &entries {
        let align = alignment(entry.kind);
        store.resize(store.len().div_ceil(align) * align, 0);
        for field in [entry.tag, entry.kind, as_u32(store.len())?, entry.count] {
            index.extend_from_slice(&field.to_be_bytes());
        }
        store.extend_from_slice(&entry.data);
    }
    let mut count = entries.len();
    if package.region {
        count += 1;
        let region = [REGION_TAG, TYPE_BIN, as_u32(store.len())?, 16];
        let back = as_u32(count * INDEX_ENTRY_LEN)?.wrapping_neg();
        for field in [REGION_TAG, TYPE_BIN, back, 16] {
            store.extend_from_slice(&field.to_be_bytes());
        }
        let mut first = Vec::with_capacity(index.len() + INDEX_ENTRY_LEN);
        for field in region {
            first.extend_from_slice(&field.to_be_bytes());
        }
        first.append(&mut index);
        index = first;
    }

    let mut out = package.lead.to_vec();
    out.extend_from_slice(HEADER_MAGIC);
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&as_u32(count)?.to_be_bytes());
    out.extend_from_slice(&as_u32(store.len())?.to_be_bytes());
    out.extend_from_slice(&index);
    out.extend_from_slice(&store);
    out.resize(out.len().div_ceil(8) * 8, 0);
    out.extend_from_slice(package.main_header);
    out.extend_from_slice(package.payload);
    Ok(out)
}

fn as_u32(n: usize) -> Result<u32> {
    u32::try_from(n).context("rpm: the signature header is larger than 4 GiB")
}

fn is_signature(entry: &Entry) -> bool {
    HEADER_TAGS.contains(&entry.tag) || PAYLOAD_TAGS.contains(&entry.tag)
}

pub(super) fn read(bytes: &[u8]) -> Result<Option<EmbeddedSignature>> {
    let package = parse(bytes)?;
    let find = |tags: [u32; 2]| {
        tags.iter().find_map(|tag| {
            package
                .entries
                .iter()
                .find(|entry| entry.tag == *tag)
                .map(|entry| RpmSignature {
                    tag: entry.tag,
                    packet: entry.data.clone(),
                })
        })
    };
    let (header, header_and_payload) = (find(HEADER_TAGS), find(PAYLOAD_TAGS));
    if header.is_none() && header_and_payload.is_none() {
        return Ok(None);
    }
    Ok(Some(EmbeddedSignature::Rpm {
        header,
        header_and_payload,
    }))
}

pub(super) fn messages(bytes: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let package = parse(bytes)?;
    let header = package.main_header.to_vec();
    let mut both = header.clone();
    both.extend_from_slice(package.payload);
    Ok((header, both))
}

pub(super) fn strip(bytes: &[u8]) -> Result<Vec<u8>> {
    replace(bytes, None, None)
}

pub(super) fn replace(
    bytes: &[u8],
    header: Option<&RpmSignature>,
    header_and_payload: Option<&RpmSignature>,
) -> Result<Vec<u8>> {
    let package = parse(bytes)?;
    let mut entries: Vec<Entry> = package
        .entries
        .iter()
        .filter(|entry| !is_signature(entry))
        .cloned()
        .collect();
    for (signature, tags, what) in [
        (header, HEADER_TAGS, "header"),
        (header_and_payload, PAYLOAD_TAGS, "header and payload"),
    ] {
        let Some(signature) = signature else { continue };
        let [rsa, other] = tags;
        if !tags.contains(&signature.tag) {
            bail!(
                "rpm: tag {} does not hold a {what} signature (expected {rsa} or {other})",
                signature.tag
            );
        }
        entries.push(Entry {
            tag: signature.tag,
            kind: TYPE_BIN,
            count: as_u32(signature.packet.len())?,
            data: signature.packet.clone(),
        });
    }
    serialize(&package, entries)
}
