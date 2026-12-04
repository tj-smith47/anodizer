//! OpenPGP signature packets: ASCII armor and the issuer key ids.

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

const ARMOR_BEGIN: &str = "-----BEGIN PGP SIGNATURE-----";
const ARMOR_END: &str = "-----END PGP SIGNATURE-----";

/// OpenPGP public-key algorithm id of RSA (encrypt or sign).
pub const ALGORITHM_RSA: u8 = 1;

/// OpenPGP public-key algorithm id of RSA (sign only).
pub const ALGORITHM_RSA_SIGN_ONLY: u8 = 3;

/// Wrap a binary OpenPGP signature in ASCII armor, in the layout nfpm's
/// OpenPGP library writes into a `.deb`.
///
/// The text is the begin line, an empty line, the base64 body in 64-column
/// lines, the `=` CRC-24 line and the end line, with no newline after the
/// end line.
///
/// ```
/// use anodizer_core::package_signature::{armor_signature, dearmor_signature};
/// let text = armor_signature(&[0xc2, 0x01, 0x04]);
/// assert_eq!(dearmor_signature(text.as_bytes()).unwrap(), vec![0xc2, 0x01, 0x04]);
/// ```
pub fn armor_signature(signature: &[u8]) -> String {
    let body = STANDARD.encode(signature);
    let mut out = String::with_capacity(body.len() + body.len() / 64 + 80);
    out.push_str(ARMOR_BEGIN);
    out.push_str("\n\n");
    let mut rest = body.as_str();
    while !rest.is_empty() {
        let (line, tail) = rest.split_at(rest.len().min(64));
        out.push_str(line);
        out.push('\n');
        rest = tail;
    }
    let crc = crc24(signature).to_be_bytes();
    out.push('=');
    out.push_str(&STANDARD.encode(crc.get(1..).unwrap_or_default()));
    out.push('\n');
    out.push_str(ARMOR_END);
    out
}

/// Decode an ASCII-armored OpenPGP signature to its binary packets.
///
/// Armor headers (`Version:`, `Comment:`) are skipped, either line ending
/// is read, and the CRC-24 line is checked when the armor carries one.
///
/// # Errors
///
/// The text has no `BEGIN PGP SIGNATURE` line, no end line, a body that is
/// not base64, or a CRC-24 that does not match the body.
pub fn dearmor_signature(armored: &[u8]) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(armored).context("OpenPGP armor: the text is not UTF-8")?;
    let mut lines = text.lines().map(str::trim_end);
    if !lines.any(|line| line == ARMOR_BEGIN) {
        bail!("OpenPGP armor: no '{ARMOR_BEGIN}' line");
    }
    let mut body = String::new();
    let mut crc: Option<&str> = None;
    let mut in_headers = true;
    let mut ended = false;
    for line in lines {
        if line == ARMOR_END {
            ended = true;
            break;
        }
        if in_headers {
            if line.is_empty() {
                in_headers = false;
                continue;
            }
            if line.contains(": ") {
                continue;
            }
            in_headers = false;
        }
        match line.strip_prefix('=') {
            Some(sum) if crc.is_none() && line.len() == 5 => crc = Some(sum),
            _ => body.push_str(line),
        }
    }
    if !ended {
        bail!("OpenPGP armor: no '{ARMOR_END}' line");
    }
    let signature = STANDARD
        .decode(body.as_bytes())
        .context("OpenPGP armor: the body is not base64")?;
    if let Some(sum) = crc {
        let want = STANDARD
            .decode(sum.as_bytes())
            .context("OpenPGP armor: the CRC-24 line is not base64")?;
        let have = crc24(&signature).to_be_bytes();
        if have.get(1..) != Some(want.as_slice()) {
            bail!("OpenPGP armor: the CRC-24 line does not match the body");
        }
    }
    Ok(signature)
}

/// The key ids named as the issuer of every signature packet in `signature`,
/// as 16 upper-case hex digits, each id once, in the order found.
///
/// Reads version 4 packets (the issuer subpacket 16 and the issuer
/// fingerprint subpacket 33, hashed or unhashed) and version 3 packets (the
/// fixed key id field), in the old and the new packet length format. Bytes
/// that are not OpenPGP packets give an empty list.
pub fn issuer_key_ids(signature: &[u8]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut add = |id: &[u8]| {
        let id = crate::hashing::hex_lower(id).to_uppercase();
        if !ids.contains(&id) {
            ids.push(id);
        }
    };
    for body in signature_packets(signature) {
        match body.first() {
            Some(3) => {
                if let Some(id) = body.get(7..15) {
                    add(id);
                }
            }
            Some(4) => {
                for (kind, data) in v4_subpackets(body) {
                    match (kind, data.first(), data.len()) {
                        (16, _, 8) => add(data),
                        // A version 4 fingerprint ends in the key id; later
                        // versions start with it.
                        (33, Some(4), 21) => add(data.get(13..).unwrap_or_default()),
                        (33, Some(5 | 6), 33) => add(data.get(1..9).unwrap_or_default()),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    ids
}

/// The OpenPGP public-key algorithm id of the first signature packet in
/// `signature` (1 and 3 are RSA, 17 DSA, 19 ECDSA, 22 EdDSA), or `None`
/// when the bytes hold no version 3 or 4 signature packet.
pub fn public_key_algorithm(signature: &[u8]) -> Option<u8> {
    let body = signature_packets(signature).into_iter().next()?;
    match body.first()? {
        3 => body.get(15).copied(),
        4 => body.get(2).copied(),
        _ => None,
    }
}

/// The bodies of the signature packets (tag 2) in a packet sequence, up to
/// the first byte that does not start a packet.
fn signature_packets(mut bytes: &[u8]) -> Vec<&[u8]> {
    let mut found = Vec::new();
    while let Some((tag, body, rest)) = next_packet(bytes) {
        if tag == 2 {
            found.push(body);
        }
        bytes = rest;
    }
    found
}

/// Split the first packet off `bytes`: its tag, its body and what follows.
fn next_packet(bytes: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&first, rest) = bytes.split_first()?;
    if first & 0x80 == 0 {
        return None;
    }
    let be = |b: &[u8]| b.iter().fold(0usize, |n, &o| (n << 8) | usize::from(o));
    let (tag, len, rest) = if first & 0x40 != 0 {
        let (&o1, after) = rest.split_first()?;
        match o1 {
            0..=191 => (first & 0x3f, usize::from(o1), after),
            192..=223 => {
                let (&o2, after) = after.split_first()?;
                let len = ((usize::from(o1) - 192) << 8) + usize::from(o2) + 192;
                (first & 0x3f, len, after)
            }
            255 => (first & 0x3f, be(after.get(..4)?), after.get(4..)?),
            // A partial body length; a signature packet never uses one.
            _ => return None,
        }
    } else {
        let tag = (first >> 2) & 0x0f;
        match first & 0x03 {
            0 => (tag, be(rest.get(..1)?), rest.get(1..)?),
            1 => (tag, be(rest.get(..2)?), rest.get(2..)?),
            2 => (tag, be(rest.get(..4)?), rest.get(4..)?),
            _ => (tag, rest.len(), rest),
        }
    };
    Some((tag, rest.get(..len)?, rest.get(len..)?))
}

/// Every subpacket (type with the critical bit cleared, data) of a version
/// 4 signature packet body, hashed area first.
fn v4_subpackets(body: &[u8]) -> Vec<(u8, &[u8])> {
    let mut found = Vec::new();
    let mut rest = body.get(4..).unwrap_or_default();
    for _ in 0..2 {
        let Some(len) = rest
            .get(..2)
            .map(|l| l.iter().fold(0usize, |n, &o| (n << 8) | usize::from(o)))
        else {
            break;
        };
        let Some(mut area) = rest.get(2..2 + len) else {
            break;
        };
        rest = rest.get(2 + len..).unwrap_or_default();
        while let Some((&o1, after)) = area.split_first() {
            let (len, after) = match o1 {
                0..=191 => (usize::from(o1), after),
                192..=254 => match after.split_first() {
                    Some((&o2, after)) => (
                        ((usize::from(o1) - 192) << 8) + usize::from(o2) + 192,
                        after,
                    ),
                    None => break,
                },
                255 => match (after.get(..4), after.get(4..)) {
                    (Some(l), Some(after)) => (
                        l.iter().fold(0usize, |n, &o| (n << 8) | usize::from(o)),
                        after,
                    ),
                    _ => break,
                },
            };
            let Some(sub) = after.get(..len) else { break };
            if let Some((&kind, data)) = sub.split_first() {
                found.push((kind & 0x7f, data));
            }
            area = after.get(len..).unwrap_or_default();
        }
    }
    found
}

/// The CRC-24 of RFC 4880 section 6.1.
fn crc24(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0x00B7_04CE;
    for &byte in bytes {
        crc ^= u32::from(byte) << 16;
        for _ in 0..8 {
            crc <<= 1;
            if crc & 0x0100_0000 != 0 {
                crc ^= 0x0186_4CFB;
            }
        }
    }
    crc & 0x00FF_FFFF
}
