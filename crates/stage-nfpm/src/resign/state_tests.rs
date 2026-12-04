//! What the stage refuses to leave stale and what it tells the later stages
//! through `Context::package_sign`, without a signer.

use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::test_helpers::TestContextBuilder;

use super::tests::{Fixture, app_crate, signing_config};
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

/// A publish run under `--skip=sign` over the three signed fixtures, which
/// takes each signature out and needs no key.
fn stripping_run(builder: TestContextBuilder) -> Fixture {
    let config = signing_config("{{ .Env.NO_SUCH_KEY }}", "{{ .Env.NO_SUCH_KEY }}");
    let mut f = Fixture::new(
        builder
            .crates(vec![app_crate(&config)])
            .skip_stages(vec!["sign".to_string()]),
    );
    f.add_all("signed");
    f
}

fn package_paths(f: &Fixture) -> Vec<std::path::PathBuf> {
    ["deb", "rpm", "apk"]
        .iter()
        .map(|ext| f.path(&format!("app.{ext}")))
        .collect()
}

/// A package the run writes is named in `rewritten`, so the checksum and
/// attest stages know a file of theirs may hold an old digest.
#[test]
fn a_package_the_run_writes_is_named_to_the_later_stages() {
    let mut f = stripping_run(TestContextBuilder::new());
    f.run().unwrap();
    assert_eq!(f.ctx.package_sign.rewritten, package_paths(&f));
    assert!(!f.ctx.package_sign.no_consumer);
}

/// A package an earlier run over the dist wrote and recorded is named again
/// by a run that finds it as it should be and writes nothing: the files made
/// from its digest may still be the build's.
#[test]
fn a_package_an_earlier_run_recorded_is_named_by_a_run_that_leaves_it() {
    let mut f = stripping_run(TestContextBuilder::new());
    f.run().unwrap();
    let written: Vec<Vec<u8>> = package_paths(&f)
        .iter()
        .map(|p| std::fs::read(p).unwrap())
        .collect();

    f.ctx.package_sign = Default::default();
    f.run().unwrap();
    let after: Vec<Vec<u8>> = package_paths(&f)
        .iter()
        .map(|p| std::fs::read(p).unwrap())
        .collect();
    assert_eq!(after, written, "the second run writes no package");
    assert_eq!(f.ctx.package_sign.rewritten, package_paths(&f));
    assert!(!f.ctx.package_sign.no_consumer);
}

/// A run whose selected publishers upload no package says so through
/// `no_consumer` and names no package.
#[test]
fn a_run_no_publisher_takes_a_package_from_sets_no_consumer() {
    let mut f =
        stripping_run(TestContextBuilder::new().publisher_allowlist(vec!["cargo".to_string()]));
    f.run().unwrap();
    assert!(f.ctx.package_sign.no_consumer);
    assert!(f.ctx.package_sign.rewritten.is_empty());
}

/// A dry run names each package a real run would write and writes none.
#[test]
fn a_dry_run_names_the_packages_a_real_run_would_write() {
    let mut f = stripping_run(TestContextBuilder::new().dry_run(true));
    let before: Vec<Vec<u8>> = package_paths(&f)
        .iter()
        .map(|p| std::fs::read(p).unwrap())
        .collect();
    f.run().unwrap();
    let after: Vec<Vec<u8>> = package_paths(&f)
        .iter()
        .map(|p| std::fs::read(p).unwrap())
        .collect();
    assert_eq!(after, before);
    assert_eq!(f.ctx.package_sign.rewritten, package_paths(&f));
    assert!(!f.ctx.package_sign.no_consumer);
}

/// A dist with no package leaves the state as it was, whoever is selected:
/// the attest stage then leaves nothing out.
#[test]
fn a_dist_with_no_package_sets_nothing() {
    for allowlist in [vec![], vec!["cargo".to_string()]] {
        let mut f = Fixture::new(
            TestContextBuilder::new()
                .crates(vec![app_crate("- formats: [deb]\n")])
                .publisher_allowlist(allowlist),
        );
        f.run().unwrap();
        assert!(!f.ctx.package_sign.no_consumer);
        assert!(f.ctx.package_sign.rewritten.is_empty());
    }
}
