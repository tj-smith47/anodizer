use std::collections::HashMap;
use std::path::PathBuf;

use anodizer_core::artifact::{
    Artifact, ArtifactKind, COMBINED_CHECKSUM_META, COMBINED_CHECKSUM_VALUE, SIGN_JOB_META,
    SUBJECT_NAME_META, SUBJECT_TARGET_META,
};
use anodizer_core::context::Context;
use anodizer_core::test_helpers::{TestContextBuilder, test_logger};

use super::*;

const T: &str = "x86_64-unknown-linux-gnu";

struct Fixture {
    dir: tempfile::TempDir,
    ctx: Context,
    entries: Vec<AssetEntry>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("tempdir"),
            ctx: TestContextBuilder::new().tag("v1.0.0").build(),
            entries: Vec::new(),
        }
    }

    /// Write `name` with `body`, register it and queue it for upload.
    fn add(
        &mut self,
        kind: ArtifactKind,
        name: &str,
        body: &str,
        meta: &[(&str, &str)],
    ) -> PathBuf {
        let path = self.dir.path().join(name);
        std::fs::write(&path, body).expect("write");
        let target = matches!(
            kind,
            ArtifactKind::Archive | ArtifactKind::Binary | ArtifactKind::Signature
        )
        .then(|| T.to_string());
        self.ctx.artifacts.add(Artifact {
            kind,
            path: path.clone(),
            name: name.to_string(),
            target,
            crate_name: "app".to_string(),
            metadata: meta
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            size: None,
        });
        if kind != ArtifactKind::Binary {
            self.entries.push((path.clone(), None));
        }
        path
    }

    fn run(&self, live: &HashMap<String, LiveAsset>, overwrite: Overwrite) -> Reconciled {
        reconcile(&self.ctx, test_logger(), &self.entries, live, overwrite).expect("reconcile")
    }
}

fn held(body: &str) -> LiveAsset {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("remote");
    std::fs::write(&path, body).expect("write");
    LiveAsset {
        size: Some(body.len() as u64),
        digest: Some(format!(
            "sha256:{}",
            anodizer_core::hashing::sha256_file(&path).expect("hash")
        )),
        partial: false,
    }
}

fn names(entries: &[AssetEntry]) -> Vec<String> {
    entries
        .iter()
        .map(|(p, n)| crate::forge::asset_file_name(p, n.as_deref()))
        .collect()
}

fn last_names(last: &[LastAsset]) -> Vec<(String, bool)> {
    last.iter()
        .map(|l| {
            (
                crate::forge::asset_file_name(&l.entry.0, l.entry.1.as_deref()),
                l.present,
            )
        })
        .collect()
}

/// A binary_signs signature of a binary the archive ships.
fn binary_sign_fixture() -> Fixture {
    let mut f = Fixture::new();
    f.add(ArtifactKind::Binary, "demo", "bin", &[("binary", "demo")]);
    f.add(
        ArtifactKind::Archive,
        "demo_1.0.0_linux_amd64.tar.gz",
        "archive",
        &[("extra_binaries", "demo")],
    );
    f.add(
        ArtifactKind::Signature,
        "demo_1.0.0_linux_amd64.sig",
        "sig-of-this-run",
        &[
            (SUBJECT_NAME_META, "demo"),
            (SUBJECT_TARGET_META, T),
            (SIGN_JOB_META, "binary_signs[0] demo"),
        ],
    );
    f
}

#[test]
fn a_binary_signature_is_left_alone_while_the_archive_shipping_its_binary_is_held() {
    let f = binary_sign_fixture();
    let live = HashMap::from([
        ("demo_1.0.0_linux_amd64.tar.gz".to_string(), held("archive")),
        (
            "demo_1.0.0_linux_amd64.sig".to_string(),
            held("sig-of-an-earlier-run"),
        ),
    ]);
    let r = f.run(&live, Overwrite::Refuse);
    assert!(
        r.upload.is_empty() && r.replace.is_empty() && r.differing.is_empty(),
        "{r:?}"
    );
    assert_eq!(
        r.status_line(),
        "skipped artifact uploads — release already live with assets attached"
    );
}

#[test]
fn a_binary_signature_follows_the_archive_it_is_decided_by() {
    let f = binary_sign_fixture();
    let live = HashMap::from([
        (
            "demo_1.0.0_linux_amd64.tar.gz".to_string(),
            held("archive-of-another-build"),
        ),
        (
            "demo_1.0.0_linux_amd64.sig".to_string(),
            held("sig-of-an-earlier-run"),
        ),
    ]);
    let r = f.run(&live, Overwrite::Replace);
    assert_eq!(
        names(&r.replace),
        [
            "demo_1.0.0_linux_amd64.tar.gz",
            "demo_1.0.0_linux_amd64.sig"
        ],
        "the subject comes before its signature"
    );
    let refused = f.run(&live, Overwrite::Refuse);
    assert_eq!(refused.differing, ["demo_1.0.0_linux_amd64.tar.gz"]);
}

#[test]
fn a_missing_certificate_is_uploaded_and_its_signature_replaced_with_it() {
    let mut f = Fixture::new();
    f.add(ArtifactKind::Archive, "a.tar.gz", "archive", &[]);
    let job = [
        (SUBJECT_NAME_META, "a.tar.gz"),
        (SIGN_JOB_META, "signs[0] a.tar.gz"),
    ];
    f.add(ArtifactKind::Signature, "a.tar.gz.sig", "sig-new", &job);
    f.add(ArtifactKind::Certificate, "a.tar.gz.pem", "pem-new", &job);
    let live = HashMap::from([
        ("a.tar.gz".to_string(), held("archive")),
        ("a.tar.gz.sig".to_string(), held("sig-old")),
    ]);
    let r = f.run(&live, Overwrite::Refuse);
    assert_eq!(names(&r.upload), ["a.tar.gz.pem"]);
    assert_eq!(
        names(&r.replace),
        ["a.tar.gz.sig"],
        "the pair stays one unit"
    );
    assert!(r.differing.is_empty());
    assert_eq!(
        r.status_line(),
        "uploading 1 asset the live release does not hold yet and replacing 1 it holds"
    );
}

#[test]
fn the_checksums_file_and_its_signature_are_placed_last() {
    let mut f = Fixture::new();
    f.add(ArtifactKind::Archive, "a.tar.gz", "archive", &[]);
    f.add(
        ArtifactKind::Checksum,
        "checksums.txt",
        "merged",
        &[(COMBINED_CHECKSUM_META, COMBINED_CHECKSUM_VALUE)],
    );
    f.add(
        ArtifactKind::Signature,
        "checksums.txt.sig",
        "sig-new",
        &[
            (SUBJECT_NAME_META, "checksums.txt"),
            (SIGN_JOB_META, "signs[0] checksums.txt"),
        ],
    );
    let live = HashMap::from([
        ("checksums.txt".to_string(), held("older")),
        ("checksums.txt.sig".to_string(), held("sig-old")),
    ]);
    let r = f.run(&live, Overwrite::Refuse);
    assert_eq!(names(&r.upload), ["a.tar.gz"]);
    assert!(
        r.differing.is_empty(),
        "the checksums file is merged, never refused"
    );
    assert_eq!(
        last_names(&r.last),
        [
            ("checksums.txt".to_string(), true),
            ("checksums.txt.sig".to_string(), true)
        ]
    );
    assert!(r.last[0].checksums && !r.last[1].checksums);
}

#[test]
fn a_differing_asset_is_refused_replaced_or_resumed_as_the_run_allows() {
    let mut f = Fixture::new();
    f.add(ArtifactKind::Archive, "a.tar.gz", "archive", &[]);
    let live = HashMap::from([("a.tar.gz".to_string(), held("other"))]);
    assert_eq!(f.run(&live, Overwrite::Refuse).differing, ["a.tar.gz"]);
    assert_eq!(
        names(&f.run(&live, Overwrite::Replace).replace),
        ["a.tar.gz"]
    );
    assert_eq!(names(&f.run(&live, Overwrite::Resume).upload), ["a.tar.gz"]);
}

#[test]
fn an_asset_with_no_size_and_no_digest_is_never_taken_as_held() {
    let mut f = Fixture::new();
    f.add(ArtifactKind::Archive, "a.tar.gz", "archive", &[]);
    let unknown = LiveAsset {
        size: None,
        digest: None,
        partial: false,
    };
    let r = f.run(
        &HashMap::from([("a.tar.gz".to_string(), unknown)]),
        Overwrite::Refuse,
    );
    assert_eq!(r.differing, ["a.tar.gz"]);
    let partial = LiveAsset {
        partial: true,
        ..held("archive")
    };
    let r = f.run(
        &HashMap::from([("a.tar.gz".to_string(), partial)]),
        Overwrite::Refuse,
    );
    assert_eq!(
        names(&r.upload),
        ["a.tar.gz"],
        "an unfinished upload counts as missing"
    );
}

#[test]
fn a_fresh_release_uploads_everything_and_the_checksums_last() {
    let mut f = Fixture::new();
    f.add(ArtifactKind::Archive, "a.tar.gz", "archive", &[]);
    f.add(
        ArtifactKind::Checksum,
        "checksums.txt",
        "sums",
        &[(COMBINED_CHECKSUM_META, COMBINED_CHECKSUM_VALUE)],
    );
    let r = Reconciled::fresh(&f.ctx, test_logger(), &f.entries).expect("fresh");
    assert_eq!(names(&r.upload), ["a.tar.gz"]);
    assert_eq!(last_names(&r.last), [("checksums.txt".to_string(), false)]);
    assert_eq!(
        r.status_line(),
        "uploading 2 assets the live release does not hold yet"
    );
}
