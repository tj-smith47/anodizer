//! Tests over packages nfpm 2.46.3 built from one file with
//! `SOURCE_DATE_EPOCH=1600000000`: `unsigned.*` with no signature block,
//! `signed.*` with an RSA key (deb type `origin`, apk `key_name: fixture`),
//! `signed2.*` with an Ed25519 key (deb type `maint`, apk key name taken
//! from the maintainer). Both apk fixtures use one RSA key.

use std::io::Read as _;

use super::*;

const FORMATS: [PackageFormat; 3] = [PackageFormat::Deb, PackageFormat::Rpm, PackageFormat::Apk];
const RSA_KEY_ID: &str = "756E1671132663A9";
const ED25519_KEY_ID: &str = "8ECEB6B015B46C21";

fn fixture(name: &str, format: PackageFormat) -> &'static [u8] {
    match (name, format) {
        ("unsigned", PackageFormat::Deb) => include_bytes!("fixtures/unsigned.deb"),
        ("unsigned", PackageFormat::Rpm) => include_bytes!("fixtures/unsigned.rpm"),
        ("unsigned", PackageFormat::Apk) => include_bytes!("fixtures/unsigned.apk"),
        ("signed", PackageFormat::Deb) => include_bytes!("fixtures/signed.deb"),
        ("signed", PackageFormat::Rpm) => include_bytes!("fixtures/signed.rpm"),
        ("signed", PackageFormat::Apk) => include_bytes!("fixtures/signed.apk"),
        ("signed2", PackageFormat::Deb) => include_bytes!("fixtures/signed2.deb"),
        ("signed2", PackageFormat::Rpm) => include_bytes!("fixtures/signed2.rpm"),
        ("signed2", PackageFormat::Apk) => include_bytes!("fixtures/signed2.apk"),
        other => panic!("no fixture {other:?}"),
    }
}

fn signature_of(name: &str, format: PackageFormat) -> EmbeddedSignature {
    read(format, fixture(name, format))
        .unwrap()
        .unwrap_or_else(|| panic!("{name}.{format} carries a signature"))
}

/// The decompressed gzip members of an apk, in file order.
fn apk_members(mut bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut members = Vec::new();
    while !bytes.is_empty() {
        let mut decoder = flate2::bufread::GzDecoder::new(bytes);
        let mut out = Vec::new();
        decoder.read_to_end(&mut out).unwrap();
        bytes = decoder.into_inner();
        members.push(out);
    }
    members
}

#[test]
fn writing_back_the_signature_a_package_carries_gives_the_same_bytes() {
    for name in ["signed", "signed2"] {
        for format in FORMATS {
            let package = fixture(name, format);
            let written = replace(format, package, &signature_of(name, format)).unwrap();
            assert!(written == package, "{name}.{format} changed");
        }
    }
}

#[test]
fn stripping_a_signature_gives_the_package_nfpm_builds_unsigned() {
    for name in ["signed", "signed2", "unsigned"] {
        for format in FORMATS {
            let stripped = strip(format, fixture(name, format)).unwrap();
            assert!(
                stripped == fixture("unsigned", format),
                "{name}.{format} stripped is not unsigned.{format}"
            );
            assert_eq!(read(format, &stripped).unwrap(), None, "{name}.{format}");
        }
    }
}

#[test]
fn a_signature_written_into_an_unsigned_package_gives_the_package_nfpm_signs() {
    for name in ["signed", "signed2"] {
        for format in [PackageFormat::Deb, PackageFormat::Rpm] {
            let stripped = strip(format, fixture(name, format)).unwrap();
            let written = replace(format, &stripped, &signature_of(name, format)).unwrap();
            assert!(written == fixture(name, format), "{name}.{format}");
        }
        // The signature member is compressed again, so its compressed bytes
        // differ from nfpm's; its tar stream and the two members after it
        // are compared instead.
        let format = PackageFormat::Apk;
        let signed = fixture(name, format);
        let written = replace(
            format,
            fixture("unsigned", format),
            &signature_of(name, format),
        )
        .unwrap();
        assert_eq!(apk_members(&written), apk_members(signed), "{name}.apk");
        let unsigned = fixture("unsigned", format);
        assert!(written.ends_with(unsigned), "{name}.apk control and data");
        let member = written.len() - unsigned.len();
        assert_eq!(
            (&written[..4], &written[4..10]),
            (&signed[..4], &unsigned[4..10]),
            "{name}.apk gzip header"
        );
        assert_eq!(
            read(format, &written).unwrap(),
            Some(signature_of(name, format))
        );
        assert!(member > 10);
    }
}

#[test]
fn a_second_signature_replaces_the_first_and_leaves_the_rest() {
    for format in FORMATS {
        let written = replace(
            format,
            fixture("signed", format),
            &signature_of("signed2", format),
        )
        .unwrap();
        if format == PackageFormat::Apk {
            assert_eq!(
                apk_members(&written),
                apk_members(fixture("signed2", format))
            );
        } else {
            assert!(written == fixture("signed2", format), "{format}");
        }
    }
}

#[test]
fn the_unsigned_digest_is_the_same_signed_resigned_and_stripped() {
    for format in FORMATS {
        let signed = fixture("signed", format);
        let resigned = replace(format, signed, &signature_of("signed2", format)).unwrap();
        assert_ne!(resigned, signed, "{format}");
        let want = crate::hashing::hex_lower(&Sha256::digest(fixture("unsigned", format)));
        for package in [signed, &resigned, &strip(format, signed).unwrap()] {
            assert_eq!(unsigned_sha256(format, package).unwrap(), want, "{format}");
        }
    }
}

#[test]
fn the_issuer_is_the_key_that_signed_the_package() {
    for format in [PackageFormat::Deb, PackageFormat::Rpm] {
        assert_eq!(
            signature_of("signed", format).issuer_key_ids(),
            [RSA_KEY_ID],
            "{format}"
        );
        assert_eq!(
            signature_of("signed2", format).issuer_key_ids(),
            [ED25519_KEY_ID],
            "{format}"
        );
    }
    let apk = signature_of("signed", PackageFormat::Apk);
    assert!(apk.issuer_key_ids().is_empty());
    assert_eq!(apk.apk_key_name(), Some("fixture.rsa.pub"));
    assert_eq!(
        signature_of("signed2", PackageFormat::Apk).apk_key_name(),
        Some("fixture@example.com.rsa.pub")
    );
}

#[test]
fn a_signature_is_read_from_the_slot_its_format_names() {
    let EmbeddedSignature::Deb { member, armored } = signature_of("signed2", PackageFormat::Deb)
    else {
        panic!("a deb signature");
    };
    assert_eq!(member, "_gpgmaint");
    assert!(armored.starts_with(b"-----BEGIN PGP SIGNATURE-----\n\n"));

    let EmbeddedSignature::Rpm {
        header: Some(header),
        header_and_payload: Some(payload),
    } = signature_of("signed2", PackageFormat::Rpm)
    else {
        panic!("both rpm signatures");
    };
    // nfpm writes an Ed25519 signature under the RSA tags.
    assert_eq!((header.tag, payload.tag), (268, 1002));
    assert_eq!(public_key_algorithm(&header.packet), Some(22));
    assert_eq!(
        RpmSignature::header(header.packet.clone(), RpmTagStyle::Nfpm).tag,
        268
    );
    assert_eq!(
        RpmSignature::header(header.packet, RpmTagStyle::Rpmbuild).tag,
        267
    );
    assert_eq!(
        RpmSignature::header_and_payload(payload.packet, RpmTagStyle::Rpmbuild).tag,
        1005
    );
    let EmbeddedSignature::Rpm {
        header: Some(rsa), ..
    } = signature_of("signed", PackageFormat::Rpm)
    else {
        panic!("an rpm header signature");
    };
    assert_eq!(public_key_algorithm(&rsa.packet), Some(ALGORITHM_RSA));
    assert_eq!(
        RpmSignature::header(rsa.packet, RpmTagStyle::Rpmbuild).tag,
        268
    );

    let EmbeddedSignature::Apk { entry, signature } = signature_of("signed", PackageFormat::Apk)
    else {
        panic!("an apk signature");
    };
    assert_eq!(entry, apk_entry_name("fixture"));
    assert_eq!(signature.len(), 256, "an RSA 2048 signature");
}

#[test]
fn the_armor_is_the_text_nfpm_writes() {
    for name in ["signed", "signed2"] {
        let EmbeddedSignature::Deb { armored, .. } = signature_of(name, PackageFormat::Deb) else {
            panic!("a deb signature");
        };
        let packet = dearmor_signature(&armored).unwrap();
        assert_eq!(
            armor_signature(&packet),
            String::from_utf8(armored).unwrap(),
            "{name}"
        );
    }
    let gpg = "-----BEGIN PGP SIGNATURE-----\r\nVersion: GnuPG v2\r\n\r\nwgEE\r\n=hXle\r\n-----END PGP SIGNATURE-----\r\n";
    assert_eq!(
        dearmor_signature(gpg.as_bytes()).unwrap(),
        [0xc2, 0x01, 0x04]
    );
    for (bad, want) in [
        ("no armor here", "no '-----BEGIN"),
        ("-----BEGIN PGP SIGNATURE-----\n\nwgEE\n", "no '-----END"),
        (
            "-----BEGIN PGP SIGNATURE-----\n\nwgEE\n=AAAA\n-----END PGP SIGNATURE-----",
            "CRC-24",
        ),
        (
            "-----BEGIN PGP SIGNATURE-----\n\n!!!!\n-----END PGP SIGNATURE-----",
            "not base64",
        ),
    ] {
        let err = dearmor_signature(bad.as_bytes()).unwrap_err().to_string();
        assert!(err.contains(want), "{bad:?}: {err}");
    }
}

#[test]
fn the_messages_are_the_bytes_nfpm_signed() {
    for name in ["unsigned", "signed", "signed2"] {
        // deb: the three member bodies; the control and data archives are
        // the only gzip streams in the file.
        let deb = fixture(name, PackageFormat::Deb);
        let Messages::Deb(message) = messages(PackageFormat::Deb, deb).unwrap() else {
            panic!("a deb message");
        };
        assert!(message.starts_with(b"2.0\n\x1f\x8b"), "{name}.deb");
        let unsigned = fixture("unsigned", PackageFormat::Deb);
        // 8 magic bytes and three 60-byte headers; every body is of even
        // length in this fixture, so no padding byte is counted.
        assert_eq!(message.len(), unsigned.len() - 8 - 3 * 60, "{name}.deb");

        // rpm: the signature header's SHA-256 tag (273) is the digest of
        // the main header, which nfpm wrote as lower-case hex.
        let rpm = fixture(name, PackageFormat::Rpm);
        let Messages::Rpm {
            header,
            header_and_payload,
        } = messages(PackageFormat::Rpm, rpm).unwrap()
        else {
            panic!("rpm messages");
        };
        let digest = crate::hashing::hex_lower(&Sha256::digest(&header));
        assert!(
            rpm.windows(digest.len()).any(|w| w == digest.as_bytes()),
            "{name}.rpm does not name its header digest"
        );
        assert!(header_and_payload.starts_with(&header));
        assert!(rpm.ends_with(&header_and_payload), "{name}.rpm");

        // apk: the control member is the first member of the unsigned form.
        let apk = fixture(name, PackageFormat::Apk);
        let Messages::Apk(control) = messages(PackageFormat::Apk, apk).unwrap() else {
            panic!("an apk message");
        };
        assert!(fixture("unsigned", PackageFormat::Apk).starts_with(&control));
        assert!(
            String::from_utf8_lossy(&apk_members(&control)[0]).contains("pkgname = fixture"),
            "{name}.apk"
        );
    }
}

#[test]
fn an_rpm_keeps_only_the_signatures_it_is_given() {
    let rpm = fixture("signed2", PackageFormat::Rpm);
    let EmbeddedSignature::Rpm {
        header: Some(header),
        ..
    } = signature_of("signed2", PackageFormat::Rpm)
    else {
        panic!("an rpm header signature");
    };
    let header = RpmSignature::header(header.packet, RpmTagStyle::Rpmbuild);
    let only_header = EmbeddedSignature::Rpm {
        header: Some(header.clone()),
        header_and_payload: None,
    };
    let written = replace(PackageFormat::Rpm, rpm, &only_header).unwrap();
    assert_eq!(
        read(PackageFormat::Rpm, &written).unwrap(),
        Some(only_header)
    );
    assert_eq!(
        messages(PackageFormat::Rpm, &written).unwrap(),
        messages(PackageFormat::Rpm, rpm).unwrap()
    );

    let misplaced = EmbeddedSignature::Rpm {
        header: None,
        header_and_payload: Some(header),
    };
    let err = replace(PackageFormat::Rpm, rpm, &misplaced).unwrap_err();
    assert!(
        err.to_string()
            .contains("tag 267 does not hold a header and payload signature"),
        "{err}"
    );
}

#[test]
fn a_deb_signature_member_is_named_for_one_of_three_types() {
    assert_eq!(deb_member_name("archive").unwrap(), "_gpgarchive");
    let err = deb_member_name("builder").unwrap_err().to_string();
    assert!(err.contains("origin, maint, archive"), "{err}");

    let deb = fixture("signed", PackageFormat::Deb);
    let EmbeddedSignature::Deb { armored, .. } = signature_of("signed", PackageFormat::Deb) else {
        panic!("a deb signature");
    };
    for member in ["_gpgbuilder", "control.tar.gz"] {
        let signature = EmbeddedSignature::Deb {
            member: member.to_string(),
            armored: armored.clone(),
        };
        assert!(
            replace(PackageFormat::Deb, deb, &signature).is_err(),
            "{member}"
        );
    }
    // A body of odd length is followed by the ar padding byte.
    let odd = EmbeddedSignature::Deb {
        member: "_gpgarchive".to_string(),
        armored: b"odd".to_vec(),
    };
    let written = replace(PackageFormat::Deb, deb, &odd).unwrap();
    assert!(written.ends_with(b"odd\n"));
    assert_eq!(read(PackageFormat::Deb, &written).unwrap(), Some(odd));
}

#[test]
fn the_apk_key_name_comes_from_the_name_given_or_the_maintainer() {
    assert_eq!(apk_entry_name("a.rsa.pub"), ".SIGN.RSA.a.rsa.pub");
    for name in ["unsigned", "signed", "signed2"] {
        let apk = fixture(name, PackageFormat::Apk);
        let address = apk_maintainer_address(apk).unwrap();
        assert_eq!(address.as_deref(), Some("fixture@example.com"), "{name}");
    }
    assert_eq!(
        apk_entry_name("fixture@example.com"),
        ".SIGN.RSA.fixture@example.com.rsa.pub"
    );
    let apk = fixture("unsigned", PackageFormat::Apk);
    for entry in ["control", &format!(".SIGN.RSA.{}", "k".repeat(100))] {
        let signature = EmbeddedSignature::Apk {
            entry: entry.to_string(),
            signature: vec![0; 256],
        };
        assert!(
            replace(PackageFormat::Apk, apk, &signature).is_err(),
            "{entry}"
        );
    }
}

#[test]
fn a_signature_of_another_format_is_refused() {
    let err = replace(
        PackageFormat::Rpm,
        fixture("signed", PackageFormat::Rpm),
        &signature_of("signed", PackageFormat::Deb),
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "rpm: the signature given is of another package format"
    );
    assert_eq!(
        PackageFormat::from_packager("termux.deb"),
        Some(PackageFormat::Deb)
    );
    assert_eq!(
        PackageFormat::from_packager("srpm"),
        Some(PackageFormat::Rpm)
    );
    assert_eq!(
        PackageFormat::from_packager("apk"),
        Some(PackageFormat::Apk)
    );
    assert_eq!(PackageFormat::from_packager("msix"), None);
}

#[test]
fn issuer_key_ids_reads_each_packet_and_length_form() {
    let id = [0xA0, 0x29, 0x67, 0xE6, 0x7A, 0x0C, 0x46, 0x70];
    // A version 4 body: the issuer in the unhashed area, behind a critical
    // creation time in the hashed area.
    let mut v4 = vec![4, 0, 1, 8, 0, 6, 5, 0x82, 0, 0, 0, 1, 0, 10, 9, 16];
    v4.extend_from_slice(&id);
    v4.extend_from_slice(&[0, 0]);
    let len = u8::try_from(v4.len()).unwrap();
    let want = ["A02967E67A0C4670"];

    let new_format = [&[0xc2, len][..], &v4].concat();
    let old_one_octet = [&[0x88, len][..], &v4].concat();
    let old_two_octets = [&[0x89, 0, len][..], &v4].concat();
    let old_four_octets = [&[0x8a, 0, 0, 0, len][..], &v4].concat();
    let old_to_the_end = [&[0x8b][..], &v4].concat();
    let new_five_octets = [&[0xc2, 255, 0, 0, 0, len][..], &v4].concat();
    for packet in [
        &new_format,
        &old_one_octet,
        &old_two_octets,
        &old_four_octets,
        &old_to_the_end,
        &new_five_octets,
    ] {
        assert_eq!(issuer_key_ids(packet), want, "{packet:02x?}");
        assert_eq!(public_key_algorithm(packet), Some(1));
    }

    // A new-format two-octet length: the body padded past 191 bytes with an
    // unhashed notation-sized subpacket of an ignored type.
    let mut long = vec![4, 0, 22, 8, 0, 0, 0, 212, 9, 16];
    long.extend_from_slice(&id);
    long.extend_from_slice(&[192, 9, 20]);
    long.extend_from_slice(&[0; 200]);
    long.extend_from_slice(&[0, 0]);
    assert_eq!(long.len(), 223);
    let long = [&[0xc2, 192, 31][..], &long].concat();
    assert_eq!(issuer_key_ids(&long), want);

    // The fingerprint subpacket of a version 4 key ends in the key id; two
    // packets naming one key give it once.
    let mut fingerprint = vec![4, 0, 22, 8, 0, 23, 22, 33, 4];
    fingerprint.extend_from_slice(&[0x11; 12]);
    fingerprint.extend_from_slice(&id);
    fingerprint.extend_from_slice(&[0, 0, 0, 0]);
    let fp_len = u8::try_from(fingerprint.len()).unwrap();
    let both = [&[0xc2, fp_len][..], &fingerprint, &new_format].concat();
    assert_eq!(issuer_key_ids(&both), want);

    // A version 3 body carries the key id at a fixed offset.
    let mut v3 = vec![3, 5, 0, 0, 0, 0, 1];
    v3.extend_from_slice(&id);
    v3.extend_from_slice(&[17, 2, 0, 0]);
    let v3 = [&[0x88, u8::try_from(v3.len()).unwrap()][..], &v3].concat();
    assert_eq!(issuer_key_ids(&v3), want);
    assert_eq!(public_key_algorithm(&v3), Some(17));

    for malformed in [
        &b""[..],
        b"plain text",
        &[0xc2],
        &[0xc2, 200],
        &[0xc2, 40, 4, 0, 1, 8, 0, 200],
        &new_format[..new_format.len() - 4],
    ] {
        assert!(issuer_key_ids(malformed).is_empty(), "{malformed:02x?}");
    }
    assert_eq!(public_key_algorithm(b"plain text"), None);
}

#[test]
fn a_malformed_package_is_an_error_naming_its_format() {
    let deb = fixture("signed", PackageFormat::Deb);
    let rpm = fixture("signed", PackageFormat::Rpm);
    let apk = fixture("signed", PackageFormat::Apk);
    let control_only = {
        let Messages::Apk(control) = messages(PackageFormat::Apk, apk).unwrap() else {
            panic!("an apk message");
        };
        control
    };
    let mut bad_magic = rpm.to_vec();
    bad_magic[0] = 0;
    let mut bad_size = deb.to_vec();
    bad_size[8 + 48..8 + 58].copy_from_slice(b"notanumber");
    let mut bad_terminator = deb.to_vec();
    bad_terminator[8 + 58] = b'x';
    let mut bad_sig_offset = rpm.to_vec();
    // The offset field of the second signature-header index entry.
    bad_sig_offset[96 + 16 + 16 + 8..96 + 16 + 16 + 12].copy_from_slice(&[0xff; 4]);

    let cases: Vec<(PackageFormat, Vec<u8>, &str)> = vec![
        (
            PackageFormat::Deb,
            b"not a deb".to_vec(),
            "deb: the file does not start with the ar magic",
        ),
        (
            PackageFormat::Deb,
            deb[..8 + 30].to_vec(),
            "deb: a truncated ar header (30 of 60 bytes) at offset 8",
        ),
        (
            PackageFormat::Deb,
            deb[..200].to_vec(),
            "deb: ar member 'control.tar.gz' runs past the end",
        ),
        (
            PackageFormat::Deb,
            bad_size,
            "deb: the size of ar member 'debian-binary' is not a number",
        ),
        (
            PackageFormat::Deb,
            bad_terminator,
            "deb: the header of ar member 'debian-binary' does not end",
        ),
        (
            PackageFormat::Rpm,
            bad_magic,
            "rpm: the file does not start with a 96-byte lead",
        ),
        (
            PackageFormat::Rpm,
            rpm[..50].to_vec(),
            "rpm: the file does not start with a 96-byte lead",
        ),
        (
            PackageFormat::Rpm,
            rpm[..120].to_vec(),
            "rpm: no whole signature header",
        ),
        (
            PackageFormat::Rpm,
            rpm[..1100].to_vec(),
            "rpm: no whole main header",
        ),
        (
            PackageFormat::Rpm,
            bad_sig_offset,
            "rpm: signature tag 268 points past the header data",
        ),
        (
            PackageFormat::Apk,
            b"not an apk".to_vec(),
            "apk: expected a gzip member",
        ),
        (
            PackageFormat::Apk,
            Vec::new(),
            "apk: expected a gzip member",
        ),
        (
            PackageFormat::Apk,
            control_only,
            "apk: no data member after the control member",
        ),
        (
            PackageFormat::Apk,
            apk[..300].to_vec(),
            "apk: a gzip member does not decompress",
        ),
    ];
    for (format, bytes, want) in cases {
        let signature = signature_of("signed", format);
        let errors = [
            read(format, &bytes).map(drop),
            messages(format, &bytes).map(drop),
            strip(format, &bytes).map(drop),
            unsigned_sha256(format, &bytes).map(drop),
            replace(format, &bytes, &signature).map(drop),
        ];
        for result in errors {
            let err = format!("{:#}", result.expect_err(want));
            assert!(err.contains(want), "{want:?}: {err}");
        }
    }

    // A deb holding only debian-binary has no three members to sign.
    let err = messages(PackageFormat::Deb, &deb[..8 + 60 + 4]).unwrap_err();
    assert!(err.to_string().contains("found debian-binary"), "{err}");
    let err = apk_maintainer_address(b"not an apk").unwrap_err();
    assert!(
        err.to_string().contains("apk: expected a gzip member"),
        "{err}"
    );
}

#[test]
fn every_truncation_of_a_package_is_read_without_a_panic() {
    for format in FORMATS {
        let package = fixture("signed", format);
        let signature = signature_of("signed", format);
        for end in 0..package.len() {
            let cut = &package[..end];
            let _ = read(format, cut);
            let _ = messages(format, cut);
            let _ = strip(format, cut);
            let _ = replace(format, cut, &signature);
        }
    }
    let _ = apk_maintainer_address(&fixture("signed", PackageFormat::Apk)[..500]);
}

/// Source rpms rpm 6.0.1 built with `rpmbuild -bs` under
/// `SOURCE_DATE_EPOCH=1600000000` (`rpmbuild-v6`, and `rpmbuild-v4` with
/// `_rpmformat 4`), each beside the copy `rpm --addsign` signed with an RSA
/// or an Ed25519 key. Returns the unsigned package, the signed one and the
/// tag `rpm --addsign` wrote the signature under.
fn rpmbuild_fixtures() -> [(&'static [u8], &'static [u8], u32, &'static str); 3] {
    [
        (
            include_bytes!("fixtures/rpmbuild-v4.src.rpm"),
            include_bytes!("fixtures/rpmbuild-v4.rsa.src.rpm"),
            RPM_TAG_HEADER_RSA,
            "79AEFD646B41BC7C",
        ),
        (
            include_bytes!("fixtures/rpmbuild-v4.src.rpm"),
            include_bytes!("fixtures/rpmbuild-v4.ed25519.src.rpm"),
            RPM_TAG_HEADER_DSA,
            "593D33E23B63BC2F",
        ),
        (
            include_bytes!("fixtures/rpmbuild-v6.src.rpm"),
            include_bytes!("fixtures/rpmbuild-v6.rsa.src.rpm"),
            RPM_TAG_OPENPGP,
            "79AEFD646B41BC7C",
        ),
    ]
}

#[test]
fn a_source_rpm_rpmbuild_built_is_signed_and_stripped_as_rpmsign_writes_it() {
    let format = PackageFormat::Rpm;
    for (unsigned, signed, tag, key) in rpmbuild_fixtures() {
        assert_eq!(read(format, unsigned).unwrap(), None, "tag {tag}");
        let Some(EmbeddedSignature::Rpm {
            header: Some(header),
            header_and_payload: None,
        }) = read(format, signed).unwrap()
        else {
            panic!("tag {tag}: rpm --addsign writes a header signature alone");
        };
        assert_eq!(header.tag, tag);
        assert_eq!(issuer_key_ids(&header.packet), [key], "tag {tag}");

        // The tag this module picks for the packet is the one rpm picked.
        let style = RpmTagStyle::of_rpmbuild_package(unsigned).unwrap();
        assert_eq!(
            style,
            if tag == RPM_TAG_OPENPGP {
                RpmTagStyle::RpmV6
            } else {
                RpmTagStyle::Rpmbuild
            }
        );
        assert_eq!(RpmTagStyle::of_rpmbuild_package(signed).unwrap(), style);
        let wanted = RpmSignature::header(header.packet.clone(), style);
        assert_eq!(wanted.tag, tag);

        // Written into the unsigned package, the signature gives rpm's own
        // bytes: the reserved space shrinks by what the signature takes.
        let written = replace(
            format,
            unsigned,
            &EmbeddedSignature::Rpm {
                header: Some(wanted),
                header_and_payload: None,
            },
        )
        .unwrap();
        assert!(
            written == signed,
            "tag {tag}: not the bytes rpm --addsign wrote"
        );
        assert_eq!(written.len(), unsigned.len(), "tag {tag}");
        // Taken out again, the package is the one rpmbuild wrote.
        assert!(strip(format, signed).unwrap() == unsigned, "tag {tag}");
        assert!(strip(format, unsigned).unwrap() == unsigned, "tag {tag}");
        assert_eq!(
            messages(format, signed).unwrap(),
            messages(format, unsigned).unwrap()
        );
    }
    // A package nfpm built is no version 6 package.
    assert_eq!(
        RpmTagStyle::of_rpmbuild_package(fixture("signed", format)).unwrap(),
        RpmTagStyle::Rpmbuild
    );
}

#[test]
fn a_signature_larger_than_the_reserved_space_takes_the_reserve_out() {
    let format = PackageFormat::Rpm;
    let (unsigned, ..) = rpmbuild_fixtures()[0];
    // A packet that parses and is larger than the 4128 reserved bytes.
    let mut packet = vec![0xc2, 255, 0, 0, 0x13, 0x88];
    packet.extend_from_slice(&[4, 0, 1, 8, 0, 0, 0, 0]);
    packet.resize(6 + 5000, 0);
    let written = replace(
        format,
        unsigned,
        &EmbeddedSignature::Rpm {
            header: Some(RpmSignature {
                tag: RPM_TAG_HEADER_RSA,
                packet: packet.clone(),
            }),
            header_and_payload: None,
        },
    )
    .unwrap();
    assert!(written.len() > unsigned.len());
    assert_eq!(
        read(format, &written).unwrap(),
        Some(EmbeddedSignature::Rpm {
            header: Some(RpmSignature {
                tag: RPM_TAG_HEADER_RSA,
                packet
            }),
            header_and_payload: None,
        })
    );
    assert_eq!(
        messages(format, &written).unwrap(),
        messages(format, unsigned).unwrap()
    );
}

#[test]
fn the_issuer_of_a_version_5_or_6_signature_packet_is_read() {
    let id = [0xA0, 0x29, 0x67, 0xE6, 0x7A, 0x0C, 0x46, 0x70];
    let want = ["A02967E67A0C4670"];
    // Version 5: two-octet area lengths, a 32-byte fingerprint that starts
    // with the key id.
    let mut v5 = vec![5, 0, 1, 8, 0, 35, 34, 33, 5];
    v5.extend_from_slice(&id);
    v5.extend_from_slice(&[0x22; 24]);
    v5.extend_from_slice(&[0, 0]);
    // Version 6: four-octet area lengths.
    let mut v6 = vec![6, 0, 22, 8, 0, 0, 0, 35, 34, 33, 6];
    v6.extend_from_slice(&id);
    v6.extend_from_slice(&[0x22; 24]);
    v6.extend_from_slice(&[0, 0, 0, 0]);
    for (body, algorithm) in [(&v5, 1), (&v6, 22)] {
        let packet = [&[0xc2, u8::try_from(body.len()).unwrap()][..], body].concat();
        assert_eq!(issuer_key_ids(&packet), want, "{packet:02x?}");
        assert_eq!(public_key_algorithm(&packet), Some(algorithm));
        assert_eq!(sole_signature_issuers(&packet).unwrap(), want);
        // A version 5 RSA packet goes under the RSA tag rpmbuild picks.
        let tag = RpmSignature::header(packet, RpmTagStyle::Rpmbuild).tag;
        assert_eq!(tag, if algorithm == 1 { 268 } else { 267 });
    }
}

#[test]
fn a_signers_output_that_is_not_one_binary_packet_naming_its_key_is_refused() {
    let Some(EmbeddedSignature::Rpm {
        header: Some(header),
        ..
    }) = read(PackageFormat::Rpm, fixture("signed", PackageFormat::Rpm)).unwrap()
    else {
        panic!("signed.rpm carries a header signature");
    };
    let packet = header.packet;
    assert_eq!(sole_signature_issuers(&packet).unwrap(), [RSA_KEY_ID]);

    let error = |bytes: &[u8]| sole_signature_issuers(bytes).unwrap_err().to_string();
    assert_eq!(
        error(armor_signature(&packet).as_bytes()),
        "OpenPGP signature: the bytes are ASCII armor where a binary packet is expected"
    );
    assert_eq!(
        error(b"plain text"),
        "OpenPGP signature: the bytes do not start with a whole OpenPGP packet"
    );
    assert_eq!(
        error(&[&packet[..], &[0u8; 3]].concat()),
        "OpenPGP signature: 3 bytes follow the signature packet"
    );
    assert_eq!(
        error(&[&packet[..], &packet[..]].concat()),
        format!(
            "OpenPGP signature: {} bytes follow the signature packet",
            packet.len()
        )
    );
    // A literal data packet (tag 11).
    assert_eq!(
        error(&[0xcb, 1, 0]),
        "OpenPGP signature: the first packet has tag 11 where a signature packet (tag 2) is expected"
    );
    assert_eq!(
        error(&[0xc2, 2, 7, 0]),
        "OpenPGP signature: packet version 7 is not one of 3, 4, 5 and 6"
    );
    assert_eq!(
        error(&[0xc2, 8, 4, 0, 1, 8, 0, 0, 0, 0]),
        "OpenPGP signature: the packet names no issuer key"
    );
}

#[test]
fn a_deb_whose_last_member_lacks_its_padding_byte_gets_an_aligned_signature_member() {
    let format = PackageFormat::Deb;
    // debian-binary, control and an odd-sized data member with no padding.
    let mut deb = AR_MAGIC.to_vec();
    for (name, body) in [
        ("debian-binary", &b"2.0\n"[..]),
        ("control.tar.gz", b"cc"),
        ("data.tar.gz", b"ddd"),
    ] {
        deb.extend_from_slice(
            format!(
                "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                0,
                0,
                0,
                100644,
                body.len()
            )
            .as_bytes(),
        );
        deb.extend_from_slice(body);
    }
    assert_eq!(deb.len() % 2, 1, "the last member is unpadded");
    assert_eq!(read(format, &deb).unwrap(), None);

    let signature = EmbeddedSignature::Deb {
        member: deb_member_name("origin").unwrap(),
        armored: b"armor".to_vec(),
    };
    let signed = replace(format, &deb, &signature).unwrap();
    let data_end = deb.len() + 1;
    assert_eq!(&signed[..deb.len()], &deb[..]);
    assert_eq!(signed[deb.len()], b'\n', "the padding byte");
    assert!(signed[data_end..].starts_with(b"_gpgorigin"));
    assert_eq!(read(format, &signed).unwrap(), Some(signature));
    assert_eq!(
        messages(format, &signed).unwrap(),
        Messages::Deb(b"2.0\nccddd".to_vec())
    );
    assert_eq!(
        unsigned_sha256(format, &signed).unwrap(),
        unsigned_sha256(format, &deb).unwrap()
    );
}

#[test]
fn a_written_apk_signature_member_is_stored_gzip_with_the_control_members_header() {
    let format = PackageFormat::Apk;
    let unsigned = fixture("unsigned", format);
    let signature = signature_of("signed", format);
    let written = replace(format, unsigned, &signature).unwrap();
    let member = &written[..written.len() - unsigned.len()];
    let tar = &apk_members(fixture("signed", format))[0];
    assert_eq!(tar.len(), 1024);

    // Every byte of the member, built here by hand: the gzip header with
    // the control member's time and operating system, one final stored
    // block, the CRC-32 and the length.
    let mut want = vec![0x1f, 0x8b, 8, 0];
    want.extend_from_slice(&unsigned[4..8]);
    want.extend_from_slice(&[0, unsigned[9]]);
    want.push(1);
    want.extend_from_slice(&1024u16.to_le_bytes());
    want.extend_from_slice(&(!1024u16).to_le_bytes());
    want.extend_from_slice(tar);
    let mut crc = flate2::Crc::new();
    crc.update(tar);
    want.extend_from_slice(&crc.sum().to_le_bytes());
    want.extend_from_slice(&1024u32.to_le_bytes());
    assert!(
        member == want,
        "the signature member is not the stored form"
    );
    assert_eq!(apk_members(&written)[0], *tar);
}

/// Every rpm fixture: the three nfpm built and the five rpmbuild built.
fn rpm_fixtures() -> Vec<(&'static str, &'static [u8])> {
    vec![
        ("unsigned.rpm", fixture("unsigned", PackageFormat::Rpm)),
        ("signed.rpm", fixture("signed", PackageFormat::Rpm)),
        ("signed2.rpm", fixture("signed2", PackageFormat::Rpm)),
        (
            "rpmbuild-v4.src.rpm",
            include_bytes!("fixtures/rpmbuild-v4.src.rpm"),
        ),
        (
            "rpmbuild-v4.rsa.src.rpm",
            include_bytes!("fixtures/rpmbuild-v4.rsa.src.rpm"),
        ),
        (
            "rpmbuild-v4.ed25519.src.rpm",
            include_bytes!("fixtures/rpmbuild-v4.ed25519.src.rpm"),
        ),
        (
            "rpmbuild-v6.src.rpm",
            include_bytes!("fixtures/rpmbuild-v6.src.rpm"),
        ),
        (
            "rpmbuild-v6.rsa.src.rpm",
            include_bytes!("fixtures/rpmbuild-v6.rsa.src.rpm"),
        ),
    ]
}

/// A signature packet of `len` bytes that parses.
fn rpm_packet(len: usize) -> Vec<u8> {
    let body = u32::try_from(len - 6).unwrap().to_be_bytes();
    let mut packet = vec![0xc2, 255, body[0], body[1], body[2], body[3]];
    packet.extend_from_slice(&[4, 0, 1, 8, 0, 0, 0, 0]);
    packet.resize(len, 0);
    packet
}

#[test]
fn the_unsigned_digest_of_an_rpm_is_the_same_whatever_its_signatures_did_to_the_reserve() {
    let format = PackageFormat::Rpm;
    let signed_with = |package: &[u8], len: usize| {
        replace(
            format,
            package,
            &EmbeddedSignature::Rpm {
                header: Some(RpmSignature {
                    tag: RPM_TAG_HEADER_RSA,
                    packet: rpm_packet(len),
                }),
                header_and_payload: Some(RpmSignature {
                    tag: RPM_TAG_PAYLOAD_RSA,
                    packet: rpm_packet(len),
                }),
            },
        )
        .unwrap()
    };
    let mut reserve_used_up = 0;
    for (name, preserved) in rpm_fixtures() {
        let want = unsigned_sha256(format, preserved).unwrap();
        // Two 100-byte signatures fit the 4128 reserved bytes of an
        // rpmbuild package; two of 2064 or of 5000 bytes do not.
        for len in [100, 2064, 5000] {
            let resigned = signed_with(preserved, len);
            let stripped = strip(format, &resigned).unwrap();
            let resigned_again = signed_with(&resigned, 300);
            let stripped_again = strip(format, &resigned_again).unwrap();
            for (what, package) in [
                ("re-signed", &resigned),
                ("stripped", &stripped),
                ("re-signed twice", &resigned_again),
                ("stripped after two signatures", &stripped_again),
            ] {
                assert_eq!(
                    unsigned_sha256(format, package).unwrap(),
                    want,
                    "{name}, {what}, a {len}-byte signature"
                );
            }
            if name.starts_with("rpmbuild") && len >= 2064 {
                // The case the digest is built for: strip no longer gives
                // the package rpmbuild wrote.
                assert_ne!(
                    strip(format, &stripped).unwrap(),
                    strip(format, preserved).unwrap(),
                    "{name}: a {len}-byte signature left the reserve in place"
                );
                reserve_used_up += 1;
            }
        }
    }
    assert_eq!(
        reserve_used_up, 10,
        "five rpmbuild fixtures, two sizes each"
    );

    // A package nfpm built has no reserved space, so its digest is the
    // sha256 of the unsigned package nfpm writes.
    let unsigned = fixture("unsigned", format);
    for name in ["unsigned", "signed", "signed2"] {
        assert_eq!(
            unsigned_sha256(format, fixture(name, format)).unwrap(),
            package_sha256(unsigned),
            "{name}.rpm"
        );
    }
}

#[test]
fn writing_a_signature_removes_every_other_signature_the_package_held() {
    // An rpm: junk under tag 267 beside the signature under tag 268.
    let format = PackageFormat::Rpm;
    let signed = fixture("signed", format);
    let edited = rpm_with_signature_tag(signed, RPM_TAG_HEADER_DSA, b"junk").unwrap();
    assert_ne!(edited, signed);
    let carried = read(format, &edited).unwrap().unwrap();
    assert_eq!(
        carried,
        signature_of("signed", format),
        "tag 268 is read first"
    );
    assert!(replace(format, &edited, &carried).unwrap() == signed);
    assert_eq!(
        unsigned_sha256(format, &edited).unwrap(),
        unsigned_sha256(format, signed).unwrap()
    );

    // A deb: a second signature member after the first.
    let format = PackageFormat::Deb;
    let signed = fixture("signed", format);
    let edited = deb_with_member(signed, "_gpgmaint", b"junk").unwrap();
    let carried = read(format, &edited).unwrap().unwrap();
    assert_eq!(carried, signature_of("signed", format));
    assert!(replace(format, &edited, &carried).unwrap() == signed);

    // An apk: a second tar entry in the signature member.
    let format = PackageFormat::Apk;
    let signed = fixture("signed", format);
    let edited =
        apk_with_second_signature_entry(signed, ".SIGN.RSA.other.rsa.pub", b"junk").unwrap();
    let carried = read(format, &edited).unwrap().unwrap();
    assert_eq!(carried, signature_of("signed", format));
    let written = replace(format, &edited, &carried).unwrap();
    assert_ne!(written, edited);
    assert_eq!(apk_members(&written), apk_members(signed));
}

/// `apk` with the size field of the first tar entry of its gzip member
/// `member` (0 the signature, 1 the control archive) set to `size`.
fn apk_with_entry_size(apk: &[u8], member: usize, size: &[u8; 12]) -> Vec<u8> {
    use std::io::Write as _;
    let mut out = Vec::new();
    for (i, mut tar) in apk_members(apk).into_iter().enumerate() {
        if i == member {
            tar[124..136].copy_from_slice(size);
        }
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&tar).unwrap();
        out.extend(encoder.finish().unwrap());
    }
    out
}

#[test]
fn a_tar_entry_size_that_overflows_an_offset_is_a_malformed_package() {
    // No offset is formed past the end of the address space.
    let tar = [0u8; 1024];
    assert_eq!(apk::entry_body(&tar, 0, usize::MAX), None);
    assert_eq!(apk::entry_body(&tar, 0, usize::MAX - 511), None);
    assert_eq!(apk::entry_body(&tar, usize::MAX - 100, 4), None);
    assert_eq!(apk::entry_body(&tar, 0, 512).map(<[u8]>::len), Some(512));
    assert_eq!(apk::entry_body(&tar, 512, 513), None);

    // The largest size a tar header can spell, 8^12 - 1, which is past
    // usize on a 32-bit host and past any package on a 64-bit one.
    let signed = fixture("signed", PackageFormat::Apk);
    let huge = apk_with_entry_size(signed, 0, b"777777777777");
    let error = read(PackageFormat::Apk, &huge).unwrap_err().to_string();
    assert!(
        error == "apk: the signature entry runs past the end of its member"
            || error.contains("has a malformed size"),
        "{error}"
    );
    // The control archive's first entry is .PKGINFO.
    let huge = apk_with_entry_size(signed, 1, b"777777777777");
    let error = apk_maintainer_address(&huge).unwrap_err().to_string();
    assert!(
        error == "apk: .PKGINFO runs past the end of the control archive"
            || error.contains("has a malformed size"),
        "{error}"
    );
}

#[test]
fn a_package_artifact_is_read_as_the_format_its_signature_uses() {
    use crate::artifact::{Artifact, ArtifactKind};
    let artifact = |kind, format: Option<&str>| Artifact {
        kind,
        name: String::new(),
        path: "dist/app".into(),
        target: None,
        crate_name: "app".to_string(),
        metadata: format
            .map(|f| ("format".to_string(), f.to_string()))
            .into_iter()
            .collect(),
        size: None,
    };
    for (kind, format, want) in [
        (
            ArtifactKind::LinuxPackage,
            Some("deb"),
            Some(PackageFormat::Deb),
        ),
        (
            ArtifactKind::LinuxPackage,
            Some("termux.deb"),
            Some(PackageFormat::Deb),
        ),
        (
            ArtifactKind::LinuxPackage,
            Some("rpm"),
            Some(PackageFormat::Rpm),
        ),
        (
            ArtifactKind::LinuxPackage,
            Some("apk"),
            Some(PackageFormat::Apk),
        ),
        (ArtifactKind::LinuxPackage, Some("archlinux"), None),
        (ArtifactKind::LinuxPackage, Some("ipk"), None),
        (ArtifactKind::LinuxPackage, None, None),
        (
            ArtifactKind::SourceRpm,
            Some("src.rpm"),
            Some(PackageFormat::Rpm),
        ),
        (ArtifactKind::SourceRpm, None, Some(PackageFormat::Rpm)),
        (ArtifactKind::Installer, Some("msix"), None),
        (ArtifactKind::Archive, Some("deb"), None),
    ] {
        assert_eq!(
            PackageFormat::of_artifact(&artifact(kind, format)),
            want,
            "{kind:?} {format:?}"
        );
    }
    for (packager, want) in [
        ("srpm", Some(PackageFormat::Rpm)),
        ("src.rpm", Some(PackageFormat::Rpm)),
        ("msix", None),
    ] {
        assert_eq!(PackageFormat::from_packager(packager), want, "{packager}");
    }
}

#[test]
fn the_key_a_signature_names_is_its_first_issuer_or_its_apk_key_file() {
    assert_eq!(
        signature_of("signed", PackageFormat::Deb)
            .named_key()
            .as_deref(),
        Some(RSA_KEY_ID)
    );
    assert_eq!(
        signature_of("signed2", PackageFormat::Rpm)
            .named_key()
            .as_deref(),
        Some(ED25519_KEY_ID)
    );
    assert_eq!(
        signature_of("signed", PackageFormat::Apk)
            .named_key()
            .as_deref(),
        Some("fixture.rsa.pub")
    );
    let names_none = EmbeddedSignature::Deb {
        member: "_gpgorigin".to_string(),
        armored: b"not an armor".to_vec(),
    };
    assert_eq!(names_none.named_key(), None);
}

/// The reserved space of a signature header is zeros in every rpmbuild and
/// rpmsign fixture and in everything written here, and it is outside the
/// unsigned digest. A reserve holding anything else is therefore not written
/// back as it is: writing the package's own signature back zeroes it, which
/// is how a publish run tells such a package from one that already carries
/// the key and nothing else.
#[test]
fn the_reserve_of_an_rpm_is_zeros_and_other_bytes_in_it_are_not_written_back() {
    use crate::test_helpers::package_signing::{package_fixture, rpm_reserve};
    let format = PackageFormat::Rpm;
    let mut with_reserve = 0;
    for name in [
        "rpmbuild-v4.src.rpm",
        "rpmbuild-v4.rsa.src.rpm",
        "rpmbuild-v4.ed25519.src.rpm",
        "rpmbuild-v6.src.rpm",
        "rpmbuild-v6.rsa.src.rpm",
    ] {
        let rpm = package_fixture(name);
        let Some(reserve) = rpm_reserve(&rpm) else {
            continue;
        };
        with_reserve += 1;
        assert!(!reserve.is_empty(), "{name}");
        assert!(
            rpm[reserve.clone()].iter().all(|b| *b == 0),
            "{name}: the reserve rpm wrote is zeros"
        );

        let mut filled = rpm.clone();
        filled[reserve.clone()].fill(0xAA);
        assert_eq!(
            unsigned_sha256(format, &filled).unwrap(),
            unsigned_sha256(format, &rpm).unwrap(),
            "{name}: the reserve is outside the unsigned digest"
        );
        assert_eq!(
            read(format, &filled).unwrap(),
            read(format, &rpm).unwrap(),
            "{name}"
        );
        let rewritten = match read(format, &filled).unwrap() {
            Some(existing) => replace(format, &filled, &existing).unwrap(),
            None => strip(format, &filled).unwrap(),
        };
        assert_ne!(rewritten, filled, "{name}: the filled reserve is not kept");
        assert_eq!(rewritten, rpm, "{name}: the reserve is written as zeros");
    }
    assert_eq!(with_reserve, 5, "every rpmbuild fixture holds a reserve");
    for name in ["signed.rpm", "signed2.rpm", "unsigned.rpm"] {
        assert_eq!(rpm_reserve(&package_fixture(name)), None, "{name}");
    }
}
