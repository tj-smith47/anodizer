//! What the stage refuses to leave stale, without a signer.

use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::test_helpers::TestContextBuilder;

use super::{stages_left_stale, stale_digests};

fn ctx_skipping(skip: &[&str], attested: bool) -> anodizer_core::context::Context {
    let mut ctx = TestContextBuilder::new()
        .skip_stages(skip.iter().map(|s| s.to_string()).collect())
        .build();
    if attested {
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Metadata,
            name: "attestation-subjects.json".to_string(),
            path: "dist/attestation-subjects.json".into(),
            target: None,
            crate_name: "app".to_string(),
            metadata: [("attestation_subjects".to_string(), "true".to_string())].into(),
            size: None,
        });
    }
    ctx
}

/// A run that writes a package again needs the checksum stage, and the
/// attest stage when the dist holds an attestation file: each named in
/// `--skip` is a stage whose files would keep the old digest.
#[test]
fn a_skipped_stage_whose_files_name_a_package_digest_is_reported() {
    for (skip, attested, want) in [
        (&[][..], true, &[][..]),
        (&["checksum"][..], false, &["checksum"][..]),
        (&["attest"][..], false, &[][..]),
        (&["attest"][..], true, &["attest"][..]),
        (
            &["checksum", "attest"][..],
            true,
            &["checksum", "attest"][..],
        ),
    ] {
        assert_eq!(
            stages_left_stale(&ctx_skipping(skip, attested)),
            want,
            "--skip={skip:?} attested={attested}"
        );
    }
    assert_eq!(
        stale_digests("app.deb", "checksum"),
        "package-sign: this run writes the signature inside app.deb again, so the checksum \
         files must be rewritten; remove checksum from --skip"
    );
    assert_eq!(
        stale_digests("app.deb", "attest"),
        "package-sign: this run writes the signature inside app.deb again, so the attestation \
         files must be rewritten; remove attest from --skip"
    );
}
