use std::collections::HashMap;
use std::path::PathBuf;

use super::*;

fn artifact(
    kind: ArtifactKind,
    name: &str,
    target: Option<&str>,
    meta: &[(&str, &str)],
) -> Artifact {
    Artifact {
        kind,
        path: PathBuf::from(format!("/somewhere/{name}")),
        name: name.to_string(),
        target: target.map(str::to_string),
        crate_name: "app".to_string(),
        metadata: meta
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<HashMap<_, _>>(),
        size: None,
    }
}

const T: &str = "x86_64-unknown-linux-gnu";

#[test]
fn a_binary_signature_is_decided_by_the_archives_that_ship_the_binary() {
    let all = vec![
        artifact(ArtifactKind::Binary, "demo", Some(T), &[("binary", "demo")]),
        artifact(
            ArtifactKind::Archive,
            "demo_1.0.0_linux_amd64.tar.gz",
            Some(T),
            &[("extra_binaries", "demo")],
        ),
        artifact(
            ArtifactKind::Archive,
            "demo_1.0.0_linux_arm64.tar.gz",
            Some("aarch64-unknown-linux-gnu"),
            &[("extra_binaries", "demo")],
        ),
        artifact(
            ArtifactKind::Signature,
            "demo_1.0.0_linux_amd64.sig",
            Some(T),
            &[(SUBJECT_NAME_META, "demo"), (SUBJECT_TARGET_META, T)],
        ),
    ];
    let uploaded = |a: &Artifact| a.kind != ArtifactKind::Binary;
    let SidecarSubject::Assets(subjects) = sidecar_subject(&all, &all[3], uploaded) else {
        panic!("the archive ships the signed binary");
    };
    let names: Vec<&str> = subjects.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["demo_1.0.0_linux_amd64.tar.gz"]);
}

#[test]
fn an_uploaded_subject_is_its_own_asset_wherever_the_dist_moved() {
    let mut checksums = artifact(
        ArtifactKind::Checksum,
        "demo_1.0.0_checksums.txt",
        None,
        &[],
    );
    checksums.path = PathBuf::from("/elsewhere/dist/demo_1.0.0_checksums.txt");
    let sig = artifact(
        ArtifactKind::Signature,
        "demo_1.0.0_checksums.txt.sig",
        None,
        &[(SUBJECT_NAME_META, "demo_1.0.0_checksums.txt")],
    );
    let all = vec![checksums, sig];
    assert_eq!(
        describe(sidecar_subject(&all, &all[1], |_| true)),
        "demo_1.0.0_checksums.txt"
    );
}

#[test]
fn a_sidecar_whose_subject_ships_in_no_upload_is_unanchored() {
    let all = vec![
        artifact(ArtifactKind::Binary, "demo", Some(T), &[("binary", "demo")]),
        artifact(
            ArtifactKind::Signature,
            "demo.sig",
            Some(T),
            &[(SUBJECT_NAME_META, "demo"), (SUBJECT_TARGET_META, T)],
        ),
        artifact(ArtifactKind::Signature, "legacy.sig", None, &[]),
    ];
    let uploaded = |a: &Artifact| a.kind == ArtifactKind::Signature;
    assert_eq!(
        describe(sidecar_subject(&all, &all[1], uploaded)),
        "unanchored"
    );
    assert_eq!(
        describe(sidecar_subject(&all, &all[2], uploaded)),
        "unanchored"
    );
    assert_eq!(
        describe(sidecar_subject(&all, &all[0], uploaded)),
        "not a sidecar"
    );
}

#[test]
fn a_signature_and_its_certificate_share_one_family() {
    let sig = artifact(
        ArtifactKind::Signature,
        "a.sig",
        None,
        &[(SIGN_JOB_META, "signs[0] a")],
    );
    let pem = artifact(
        ArtifactKind::Certificate,
        "a.pem",
        None,
        &[(SIGN_JOB_META, "signs[0] a")],
    );
    assert_eq!(sidecar_family(&sig), sidecar_family(&pem));
    assert_eq!(
        sidecar_family(&artifact(ArtifactKind::Archive, "a", None, &[])),
        None
    );
}

fn describe(subject: SidecarSubject<'_>) -> String {
    match subject {
        SidecarSubject::NotASidecar => "not a sidecar".to_string(),
        SidecarSubject::Unanchored => "unanchored".to_string(),
        SidecarSubject::Assets(assets) => assets
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(","),
    }
}
