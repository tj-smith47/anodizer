//! Tests of the embedded-signature checks over packages nfpm built from one
//! source: `signed.*` with an RSA key, which stands for the release key here,
//! `signed2.*` with an Ed25519 key, which stands for the determinism build's
//! throwaway key, and `unsigned.*`.

use std::collections::HashMap;
use std::net::SocketAddr;

use anodizer_core::artifact::{Artifact, FORMAT_META, SUBJECT_NAME_META};
use anodizer_core::config::{Config, ReleaseConfig};
use anodizer_core::context::ContextOptions;
use anodizer_core::package_signature::PackageFormat;
use anodizer_core::test_helpers::tag_families::{
    SCOPE_MODES, in_workspaces, scope_mode_config, scope_mode_ctx, scope_mode_version,
    two_family_repo,
};
use anodizer_stage_nfpm::EMBEDDED_SIGNATURE_KEY_META;
use anodizer_stage_release::PublishedAsset;

use super::*;

const FORMATS: [PackageFormat; 3] = [PackageFormat::Deb, PackageFormat::Rpm, PackageFormat::Apk];
const RELEASE_KEY: &str = "756E1671132663A9";
const THROWAWAY_KEY: &str = "8ECEB6B015B46C21";

fn fixture(name: &str, format: PackageFormat) -> &'static [u8] {
    match (name, format) {
        ("unsigned", PackageFormat::Deb) => {
            include_bytes!("../../core/src/package_signature/fixtures/unsigned.deb")
        }
        ("signed", PackageFormat::Deb) => {
            include_bytes!("../../core/src/package_signature/fixtures/signed.deb")
        }
        ("signed", PackageFormat::Rpm) => {
            include_bytes!("../../core/src/package_signature/fixtures/signed.rpm")
        }
        ("signed", PackageFormat::Apk) => {
            include_bytes!("../../core/src/package_signature/fixtures/signed.apk")
        }
        ("signed2", PackageFormat::Deb) => {
            include_bytes!("../../core/src/package_signature/fixtures/signed2.deb")
        }
        ("signed2", PackageFormat::Rpm) => {
            include_bytes!("../../core/src/package_signature/fixtures/signed2.rpm")
        }
        ("signed2", PackageFormat::Apk) => {
            include_bytes!("../../core/src/package_signature/fixtures/signed2.apk")
        }
        other => panic!("no fixture {other:?}"),
    }
}

/// The key each fixture set names inside a package of `format`.
fn key_of(name: &str, format: PackageFormat) -> &'static str {
    match (name, format) {
        ("signed", PackageFormat::Apk) => "fixture.rsa.pub",
        ("signed2", PackageFormat::Apk) => "fixture@example.com.rsa.pub",
        ("signed", _) => RELEASE_KEY,
        _ => THROWAWAY_KEY,
    }
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    anodizer_core::hashing::hex_lower(&sha2::Sha256::digest(bytes))
}

/// Serve each `(path, body)` to a `GET` of that path, and 404 otherwise.
fn serve(listener: std::net::TcpListener, routes: Vec<(String, Vec<u8>)>) {
    std::thread::spawn(move || {
        use std::io::{Read as _, Write as _};
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let line = String::from_utf8_lossy(&request);
            let path = line
                .split_whitespace()
                .nth(1)
                .and_then(|target| target.split('?').next())
                .unwrap_or_default()
                .to_string();
            let (status, body) = match routes.iter().find(|(route, _)| *route == path) {
                Some((_, body)) => ("200 OK", body.as_slice()),
                None => ("404 Not Found", &b"{\"message\":\"Not Found\"}"[..]),
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
    });
}

fn bind() -> (std::net::TcpListener, SocketAddr) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    (listener, addr)
}

/// Every config shape a crate's packages are verified in: a single crate, a
/// lockstep pair and per-crate tags, each with top-level `crates:` and with
/// each crate in a `workspaces:` group.
fn shapes() -> Vec<(String, &'static str, Config)> {
    SCOPE_MODES
        .iter()
        .flat_map(|&mode| {
            let plain = scope_mode_config(mode, |c| c.release = Some(ReleaseConfig::default()));
            [
                (mode.to_string(), mode, plain.clone()),
                (
                    format!("{mode} in workspaces"),
                    mode,
                    in_workspaces(plain, "", &[]),
                ),
            ]
        })
        .collect()
}

fn add(
    ctx: &mut Context,
    dir: &std::path::Path,
    kind: ArtifactKind,
    name: &str,
    crate_name: &str,
    bytes: &[u8],
    metadata: &[(&str, &str)],
) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).expect("write artifact");
    ctx.artifacts.add(Artifact {
        kind,
        name: name.to_string(),
        path: path.clone(),
        target: None,
        crate_name: crate_name.to_string(),
        metadata: metadata
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<HashMap<_, _>>(),
        size: None,
    });
    path
}

fn package_name(crate_name: &str, version: &str, format: PackageFormat) -> String {
    format!("{crate_name}_{version}_amd64.{format}")
}

/// One crate's release as a leg sees it: the names it expects, what the
/// release holds, and the bodies the release serves.
#[derive(Default)]
struct Release {
    expected: Vec<String>,
    published: Vec<PublishedAsset>,
    bodies: Vec<(String, Vec<u8>)>,
}

impl Release {
    /// Register `local` as the crate's artifact and `published` as the
    /// release's asset of the same name.
    #[allow(clippy::too_many_arguments)]
    fn asset(
        &mut self,
        ctx: &mut Context,
        dir: &std::path::Path,
        addr: SocketAddr,
        kind: ArtifactKind,
        name: &str,
        crate_name: &str,
        local: &[u8],
        published: &[u8],
        metadata: &[(&str, &str)],
    ) -> std::path::PathBuf {
        let path = add(ctx, dir, kind, name, crate_name, local, metadata);
        self.expected.push(name.to_string());
        self.published.push(PublishedAsset {
            name: name.to_string(),
            size: published.len() as u64,
            digest: Some(format!("sha256:{}", sha256(published))),
            download_url: format!("http://{addr}/{name}"),
        });
        self.bodies.push((format!("/{name}"), published.to_vec()));
        path
    }
}

/// Run the content check for `crate_name` in its own scope.
fn contents(
    ctx: &mut Context,
    crate_name: &str,
    release: &Release,
    assets_published_by_this_run: bool,
) -> (Vec<String>, ContentSummary) {
    let crate_cfg = ctx
        .config
        .crate_universe()
        .into_iter()
        .find(|c| c.name == crate_name)
        .expect("crate")
        .clone();
    let release_cfg = crate_cfg.release.clone().expect("release block");
    let scope = anodizer_core::crate_scope::own_crate_scope_if_tagged(ctx, crate_name)
        .expect("crate scope");
    let log = scope.logger("verify-release");
    let mut issues = Vec::new();
    let summary = verify_published_contents(
        &scope,
        &log,
        &crate_cfg,
        &release_cfg,
        &release.expected,
        &release.published,
        assets_published_by_this_run,
        &mut issues,
    );
    (issues, summary)
}

fn crate_names(ctx: &Context) -> Vec<String> {
    ctx.config
        .crate_universe()
        .into_iter()
        .map(|c| c.name.clone())
        .collect()
}

#[test]
fn a_leg_that_uploads_no_package_passes_over_packages_the_uploading_leg_signed_again_in_every_config_mode()
 {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    for (shape, mode, config) in shapes() {
        let repo = two_family_repo();
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        let (listener, addr) = bind();
        let mut releases = Vec::new();
        let mut bodies = Vec::new();
        for crate_name in crate_names(&ctx) {
            let version = scope_mode_version(mode, &crate_name);
            let mut release = Release::default();
            for format in FORMATS {
                let name = package_name(&crate_name, version, format);
                let local = fixture("signed2", format);
                let published = fixture("signed", format);
                let path = release.asset(
                    &mut ctx,
                    dir.path(),
                    addr,
                    ArtifactKind::LinuxPackage,
                    &name,
                    &crate_name,
                    local,
                    published,
                    &[(FORMAT_META, &format.to_string())],
                );
                // Each file made from the package holds this leg's digest
                // locally and the uploading leg's on the release.
                release.asset(
                    &mut ctx,
                    dir.path(),
                    addr,
                    ArtifactKind::Checksum,
                    &format!("{name}.sha256"),
                    &crate_name,
                    format!("{}  {name}\n", sha256(local)).as_bytes(),
                    format!("{}  {name}\n", sha256(published)).as_bytes(),
                    &[("ChecksumOf", &path.to_string_lossy())],
                );
                release.asset(
                    &mut ctx,
                    dir.path(),
                    addr,
                    ArtifactKind::Signature,
                    &format!("{name}.sig"),
                    &crate_name,
                    b"signature over this leg's package",
                    b"signature over the uploading leg's package",
                    &[(SUBJECT_NAME_META, &name)],
                );
            }
            let statement = format!("{crate_name}.attestation.intoto.jsonl");
            release.asset(
                &mut ctx,
                dir.path(),
                addr,
                ArtifactKind::UploadableFile,
                &statement,
                &crate_name,
                b"{\"subject\":\"this leg's digests\"}",
                b"{\"subject\":\"the uploading leg's digests\"}",
                &[("attestation_statement", "true")],
            );
            release.asset(
                &mut ctx,
                dir.path(),
                addr,
                ArtifactKind::Signature,
                &format!("{statement}.sig"),
                &crate_name,
                b"signature over this leg's statement",
                b"signature over the uploading leg's statement",
                &[(SUBJECT_NAME_META, &statement)],
            );
            // A file no package is behind stays compared whole.
            release.asset(
                &mut ctx,
                dir.path(),
                addr,
                ArtifactKind::Archive,
                &format!("{crate_name}_{version}.tar.gz"),
                &crate_name,
                b"archive",
                b"archive",
                &[],
            );
            bodies.extend(release.bodies.clone());
            releases.push((crate_name, release));
        }
        serve(listener, bodies);

        for (crate_name, release) in &releases {
            let (issues, summary) = contents(&mut ctx, crate_name, release, false);
            assert!(issues.is_empty(), "{shape}, {crate_name}: {issues:?}");
            assert_eq!(summary.issue_count, 0, "{shape}, {crate_name}");
            assert_eq!(summary.signers_confirmed, 0, "{shape}, {crate_name}");

            // The leg that uploaded the release holds the bytes it uploaded,
            // so there every package and every file made from one is
            // compared whole.
            let (issues, _) = contents(&mut ctx, crate_name, release, true);
            for format in FORMATS {
                let name = package_name(crate_name, scope_mode_version(mode, crate_name), format);
                assert!(
                    issues
                        .iter()
                        .any(|i| i.contains(&format!("asset '{name}' of crate '{crate_name}'"))),
                    "{shape}, {name}: {issues:?}"
                );
            }
        }
    }
}

#[test]
fn a_package_whose_content_differs_apart_from_its_signature_is_reported_by_a_leg_that_uploads_none()
{
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let repo = two_family_repo();
    let dir = tempfile::tempdir().expect("tempdir");
    let config = scope_mode_config("single", |c| c.release = Some(ReleaseConfig::default()));
    let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
    let (listener, addr) = bind();
    let mut release = Release::default();
    let local = fixture("signed2", PackageFormat::Deb);
    // A byte of the control archive changed: the same package layout with
    // other content under the release key's signature.
    let mut published = fixture("signed", PackageFormat::Deb).to_vec();
    published[200] ^= 0xff;
    let path = release.asset(
        &mut ctx,
        dir.path(),
        addr,
        ArtifactKind::LinuxPackage,
        "app_1.0.0_amd64.deb",
        "app",
        local,
        &published,
        &[(FORMAT_META, "deb")],
    );
    release.asset(
        &mut ctx,
        dir.path(),
        addr,
        ArtifactKind::Checksum,
        "app_1.0.0_amd64.deb.sha256",
        "app",
        b"local digest\n",
        b"published digest\n",
        &[("ChecksumOf", &path.to_string_lossy())],
    );
    serve(listener, release.bodies.clone());

    let (issues, summary) = contents(&mut ctx, "app", &release, false);
    let unsigned = |bytes: &[u8]| {
        anodizer_core::package_signature::unsigned_sha256(PackageFormat::Deb, bytes).unwrap()
    };
    assert_eq!(
        issues[0],
        format!(
            "asset 'app_1.0.0_amd64.deb' of crate 'app' content mismatch apart from its \
             embedded signature: local sha256 {} vs published sha256 {} (each of the package \
             without its signature) — the uploaded package does not match the produced \
             artifact",
            unsigned(local),
            unsigned(&published)
        )
    );
    // Nothing made from a package that failed the comparison is exempt.
    assert!(
        issues
            .iter()
            .any(|i| i.contains("asset 'app_1.0.0_amd64.deb.sha256' of crate 'app'")),
        "{issues:?}"
    );
    assert_eq!(summary.issue_count, 2, "{issues:?}");
}

#[test]
fn a_package_that_cannot_be_downloaded_or_is_past_the_cap_is_not_passed_as_compared() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let repo = two_family_repo();
    let dir = tempfile::tempdir().expect("tempdir");
    let config = scope_mode_config("single", |c| c.release = Some(ReleaseConfig::default()));
    let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
    let (listener, addr) = bind();
    let mut release = Release::default();
    let path = release.asset(
        &mut ctx,
        dir.path(),
        addr,
        ArtifactKind::LinuxPackage,
        "app_1.0.0_amd64.deb",
        "app",
        fixture("signed2", PackageFormat::Deb),
        fixture("signed", PackageFormat::Deb),
        &[
            (FORMAT_META, "deb"),
            // A key this leg's copy does not name: the signer is read from
            // published bytes only, and this leg reads none of them.
            (EMBEDDED_SIGNATURE_KEY_META, RELEASE_KEY),
        ],
    );
    // The files made from the package are the uploading leg's: a split
    // checksum file and a detached signature, each over its package bytes.
    release.asset(
        &mut ctx,
        dir.path(),
        addr,
        ArtifactKind::Checksum,
        "app_1.0.0_amd64.deb.sha256",
        "app",
        b"this leg's digest\n",
        b"the uploading leg's digest\n",
        &[("ChecksumOf", &path.to_string_lossy())],
    );
    release.asset(
        &mut ctx,
        dir.path(),
        addr,
        ArtifactKind::Signature,
        "app_1.0.0_amd64.deb.sig",
        "app",
        b"signature over this leg's package",
        b"signature over the uploading leg's package",
        &[(SUBJECT_NAME_META, "app_1.0.0_amd64.deb")],
    );
    // No route: the release answers 404 for the package.
    serve(listener, Vec::new());

    // The package is the one finding: the files made from it are checked
    // for presence only.
    let (issues, summary) = contents(&mut ctx, "app", &release, false);
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(summary.signers_confirmed, 0);
    assert!(
        issues[0].starts_with(
            "could not download asset 'app_1.0.0_amd64.deb' of crate 'app' to compare it \
             without its embedded signature: "
        ),
        "{issues:?}"
    );

    release.published[0].size = 65 * 1024 * 1024;
    let (issues, summary) = contents(&mut ctx, "app", &release, false);
    assert!(issues.is_empty(), "{issues:?}");
    assert_eq!(summary.digest_unverified, 1);
    assert_eq!(summary.signers_confirmed, 0);

    // The leg that uploaded the release compares the same files whole.
    release.published[0].size = fixture("signed", PackageFormat::Deb).len() as u64;
    let (issues, _) = contents(&mut ctx, "app", &release, true);
    assert!(
        issues
            .iter()
            .any(|i| i.contains("asset 'app_1.0.0_amd64.deb.sha256' of crate 'app'")),
        "{issues:?}"
    );
}

#[test]
fn a_package_whose_content_does_not_match_is_not_counted_as_signed_by_the_release_key() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let repo = two_family_repo();
    let dir = tempfile::tempdir().expect("tempdir");
    let config = scope_mode_config("single", |c| c.release = Some(ReleaseConfig::default()));
    let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
    let (listener, addr) = bind();
    let mut release = Release::default();
    // Both packages name the release key; the rpm on the release holds
    // other bytes than the one this run signed.
    let deb = fixture("signed", PackageFormat::Deb);
    let rpm = fixture("signed", PackageFormat::Rpm);
    let mut other_rpm = rpm.to_vec();
    *other_rpm.last_mut().expect("bytes") ^= 0xff;
    for (name, format, local, published) in [
        ("app_1.0.0_amd64.deb", "deb", deb, deb),
        ("app_1.0.0_amd64.rpm", "rpm", rpm, other_rpm.as_slice()),
    ] {
        release.asset(
            &mut ctx,
            dir.path(),
            addr,
            ArtifactKind::LinuxPackage,
            name,
            "app",
            local,
            published,
            &[
                (FORMAT_META, format),
                (EMBEDDED_SIGNATURE_KEY_META, RELEASE_KEY),
            ],
        );
    }
    serve(listener, Vec::new());

    let (issues, summary) = contents(&mut ctx, "app", &release, true);
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert!(
        issues[0].starts_with("asset 'app_1.0.0_amd64.rpm' of crate 'app' digest mismatch: "),
        "{issues:?}"
    );
    assert_eq!(summary.signers_confirmed, 1, "the deb alone");

    // A digest no source can confirm leaves the package uncounted too.
    release.published[1].digest = None;
    release.published[1].size = 65 * 1024 * 1024;
    let (_, summary) = contents(&mut ctx, "app", &release, true);
    assert_eq!(summary.signers_confirmed, 1, "the deb alone");
}

#[test]
fn a_published_package_is_checked_against_the_key_the_release_signed_it_with_in_every_config_mode()
{
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    for (shape, mode, config) in shapes() {
        let repo = two_family_repo();
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        let (listener, addr) = bind();
        let mut releases = Vec::new();
        for crate_name in crate_names(&ctx) {
            let version = scope_mode_version(mode, &crate_name);
            let mut release = Release::default();
            for format in FORMATS {
                let bytes = fixture("signed", format);
                release.asset(
                    &mut ctx,
                    dir.path(),
                    addr,
                    ArtifactKind::LinuxPackage,
                    &package_name(&crate_name, version, format),
                    &crate_name,
                    bytes,
                    bytes,
                    &[
                        (FORMAT_META, &format.to_string()),
                        (EMBEDDED_SIGNATURE_KEY_META, key_of("signed", format)),
                    ],
                );
            }
            releases.push((crate_name, release));
        }
        serve(listener, Vec::new());

        for (crate_name, release) in &releases {
            let (issues, summary) = contents(&mut ctx, crate_name, release, true);
            assert!(issues.is_empty(), "{shape}, {crate_name}: {issues:?}");
            assert_eq!(summary.signers_confirmed, 3, "{shape}, {crate_name}");
        }

        // The record of every package now names a key the package was not
        // signed with.
        for artifact in ctx.artifacts.all_mut() {
            let format = PackageFormat::of_artifact(artifact).expect("a package");
            artifact.metadata.insert(
                EMBEDDED_SIGNATURE_KEY_META.to_string(),
                key_of("signed2", format).to_string(),
            );
        }
        for (crate_name, release) in &releases {
            let version = scope_mode_version(mode, crate_name);
            let (issues, summary) = contents(&mut ctx, crate_name, release, true);
            let want: Vec<String> = FORMATS
                .iter()
                .map(|&format| {
                    format!(
                        "asset '{}' of crate '{crate_name}' is signed by key {}; this release \
                         signed it with key {} — the published package does not carry the \
                         release key's signature",
                        package_name(crate_name, version, format),
                        key_of("signed", format),
                        key_of("signed2", format),
                    )
                })
                .collect();
            let mut sorted = want.clone();
            sorted.sort();
            let mut got = issues.clone();
            got.sort();
            assert_eq!(got, sorted, "{shape}, {crate_name}");
            assert_eq!(summary.signers_confirmed, 0, "{shape}, {crate_name}");
            assert_eq!(summary.issue_count, 3, "{shape}, {crate_name}");
        }

        // A package with no recorded key is not read for its signer.
        for artifact in ctx.artifacts.all_mut() {
            artifact.metadata.remove(EMBEDDED_SIGNATURE_KEY_META);
        }
        for (crate_name, release) in &releases {
            let (issues, summary) = contents(&mut ctx, crate_name, release, true);
            assert!(issues.is_empty(), "{shape}, {crate_name}: {issues:?}");
            assert_eq!(summary.signers_confirmed, 0, "{shape}, {crate_name}");
        }
    }
}

#[test]
fn a_published_package_carrying_no_signature_is_reported_against_the_recorded_key() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let repo = two_family_repo();
    let dir = tempfile::tempdir().expect("tempdir");
    let config = scope_mode_config("single", |c| c.release = Some(ReleaseConfig::default()));
    let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
    let (listener, addr) = bind();
    let mut release = Release::default();
    let bytes = fixture("unsigned", PackageFormat::Deb);
    release.asset(
        &mut ctx,
        dir.path(),
        addr,
        ArtifactKind::LinuxPackage,
        "app_1.0.0_amd64.deb",
        "app",
        bytes,
        bytes,
        &[
            (FORMAT_META, "deb"),
            (EMBEDDED_SIGNATURE_KEY_META, RELEASE_KEY),
        ],
    );
    serve(listener, Vec::new());

    let (issues, _) = contents(&mut ctx, "app", &release, true);
    assert_eq!(
        issues,
        [format!(
            "asset 'app_1.0.0_amd64.deb' of crate 'app' carries no embedded signature; this \
             release signed it with key {RELEASE_KEY} — the published package does not carry \
             the release key's signature"
        )]
    );
}

#[test]
fn the_signer_is_read_from_the_published_bytes_where_this_leg_holds_another_signature() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let repo = two_family_repo();
    let dir = tempfile::tempdir().expect("tempdir");
    let config = scope_mode_config("single", |c| c.release = Some(ReleaseConfig::default()));
    let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
    let (listener, addr) = bind();
    let mut release = Release::default();
    release.asset(
        &mut ctx,
        dir.path(),
        addr,
        ArtifactKind::LinuxPackage,
        "app_1.0.0_amd64.rpm",
        "app",
        fixture("signed2", PackageFormat::Rpm),
        fixture("signed", PackageFormat::Rpm),
        &[
            (FORMAT_META, "rpm"),
            (EMBEDDED_SIGNATURE_KEY_META, RELEASE_KEY),
        ],
    );
    serve(listener, release.bodies.clone());

    let (issues, summary) = contents(&mut ctx, "app", &release, false);
    assert!(issues.is_empty(), "{issues:?}");
    assert_eq!(summary.signers_confirmed, 1);
}

#[test]
fn the_signer_line_counts_the_packages_through_one_noun() {
    assert_eq!(
        embedded::signer_line("app", 1),
        "github: crate 'app' 1 package signed by the release key"
    );
    assert_eq!(
        embedded::signer_line("app", 3),
        "github: crate 'app' 3 packages signed by the release key"
    );
}

#[test]
fn a_source_rpm_and_a_termux_deb_are_read_as_the_format_their_signature_uses() {
    let artifact = |kind, format: Option<&str>, name: &str| Artifact {
        kind,
        name: name.to_string(),
        path: std::path::PathBuf::from(name),
        target: None,
        crate_name: "app".to_string(),
        metadata: format
            .map(|f| (FORMAT_META.to_string(), f.to_string()))
            .into_iter()
            .collect(),
        size: None,
    };
    let format = |kind, format, name| PackageFormat::of_artifact(&artifact(kind, format, name));
    assert_eq!(
        format(ArtifactKind::SourceRpm, None, "app-1.0.0-1.src.rpm"),
        Some(PackageFormat::Rpm)
    );
    assert_eq!(
        format(ArtifactKind::LinuxPackage, Some("termux.deb"), "app.deb"),
        Some(PackageFormat::Deb)
    );
    assert_eq!(
        format(ArtifactKind::LinuxPackage, Some("apk"), "app.apk"),
        Some(PackageFormat::Apk)
    );
    // The format is the one nfpm recorded; a file name alone names none.
    assert_eq!(format(ArtifactKind::LinuxPackage, None, "app.apk"), None);
    assert_eq!(
        format(
            ArtifactKind::LinuxPackage,
            Some("archlinux"),
            "app.pkg.tar.zst"
        ),
        None
    );
    assert_eq!(format(ArtifactKind::Archive, None, "app.deb"), None);
}

/// The gate a `--publishers cargo` leg runs before its first one-way-door
/// publisher, over a release whose packages the uploading leg signed again.
#[test]
fn the_gate_of_a_leg_that_uploads_no_package_passes_over_a_release_holding_packages_signed_again() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    for tampered in [false, true] {
        let (listener, addr) = bind();
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ctx = tests::asset_ctx(addr, vec![tests::published_crate("app", None)]);
        ctx.options.publisher_allowlist = vec!["cargo".to_string()];
        let mut listed = Vec::new();
        let mut routes = Vec::new();
        for (index, format) in FORMATS.into_iter().enumerate() {
            let name = package_name("app", "1.0.0", format);
            let mut published = fixture("signed", format).to_vec();
            if tampered && format == PackageFormat::Deb {
                published[200] ^= 0xff;
            }
            add(
                &mut ctx,
                dir.path(),
                ArtifactKind::LinuxPackage,
                &name,
                "app",
                fixture("signed2", format),
                &[(FORMAT_META, &format.to_string())],
            );
            listed.push((
                name,
                published.len() as u64,
                format!("sha256:{}", sha256(&published)),
            ));
            routes.push((format!("/asset/{index}"), published));
        }
        let assets: Vec<(&str, u64, Option<&str>)> = listed
            .iter()
            .map(|(name, size, digest)| (name.as_str(), *size, Some(digest.as_str())))
            .collect();
        routes.push((
            "/repos/me/repo/releases/tags/v1.0.0".to_string(),
            tests::release_json_with_multi_content_assets(addr, &assets).into_bytes(),
        ));
        serve(listener, routes);
        let capture = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(capture.clone());

        let passed = run_asset_gate(&mut ctx).expect("the gate runs");
        assert_eq!(passed, !tampered, "{:?}", capture.warn_messages());
        if tampered {
            assert!(
                capture.warn_messages().iter().any(|m| m.contains(
                    "asset 'app_1.0.0_amd64.deb' of crate 'app' content mismatch apart from \
                     its embedded signature"
                )),
                "{:?}",
                capture.warn_messages()
            );
        }
    }
}

/// The leg that uploaded the release prints how many of its packages name
/// the key it signed them with, after the asset line.
#[test]
fn the_leg_that_signed_the_packages_prints_how_many_name_the_release_key() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (listener, addr) = bind();
    let dir = tempfile::tempdir().expect("tempdir");
    let mut ctx = tests::asset_ctx(addr, vec![tests::published_crate("app", None)]);
    let mut listed = Vec::new();
    for format in FORMATS {
        let name = package_name("app", "1.0.0", format);
        let bytes = fixture("signed", format);
        add(
            &mut ctx,
            dir.path(),
            ArtifactKind::LinuxPackage,
            &name,
            "app",
            bytes,
            &[
                (FORMAT_META, &format.to_string()),
                (EMBEDDED_SIGNATURE_KEY_META, key_of("signed", format)),
            ],
        );
        listed.push((
            name,
            bytes.len() as u64,
            format!("sha256:{}", sha256(bytes)),
        ));
    }
    let assets: Vec<(&str, u64, Option<&str>)> = listed
        .iter()
        .map(|(name, size, digest)| (name.as_str(), *size, Some(digest.as_str())))
        .collect();
    serve(
        listener,
        vec![(
            "/repos/me/repo/releases/tags/v1.0.0".to_string(),
            tests::release_json_with_multi_content_assets(addr, &assets).into_bytes(),
        )],
    );
    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());

    assert!(run_asset_gate(&mut ctx).expect("the gate runs"));
    let statuses: Vec<String> = capture
        .all_messages()
        .into_iter()
        .filter(|(level, _)| *level == anodizer_core::log::LogLevel::Status)
        .map(|(_, message)| message)
        .collect();
    assert_eq!(
        statuses,
        [
            "github: crate 'app' 3/3 assets present, sizes+digests match",
            "github: crate 'app' 3 packages signed by the release key",
        ]
    );
}

/// The findings and the result line the verify-release page quotes for the
/// signature inside a package are the ones the check produces for the
/// page's own package.
#[test]
fn the_embedded_signature_lines_quoted_in_the_verify_release_docs_are_what_the_check_produces() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let page =
        anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/verify-release.md");
    // A finding is wrapped on the page: its first line starts `- asset` and
    // each further line is indented by two spaces.
    let mut quoted: Vec<String> = Vec::new();
    let mut open = false;
    for line in page.lines() {
        if let Some(first) = line.strip_prefix("- ") {
            quoted.push(first.to_string());
            open = true;
        } else if let (true, Some(more)) = (open, line.strip_prefix("  ")) {
            let last = quoted.last_mut().expect("an open finding");
            last.push(' ');
            last.push_str(more.trim_start());
        } else {
            open = false;
        }
    }
    quoted.retain(|finding| finding.starts_with("asset '") && finding.contains("signature"));

    const NAME: &str = "myapp_1.0.0_amd64.deb";
    let produced = |local: &[u8], published: &[u8], same_leg: bool, recorded: bool| {
        let (listener, addr) = bind();
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ctx = tests::asset_ctx(addr, vec![tests::published_crate("myapp", None)]);
        let mut release = Release::default();
        let mut metadata = vec![(FORMAT_META, "deb")];
        if recorded {
            metadata.push((EMBEDDED_SIGNATURE_KEY_META, RELEASE_KEY));
        }
        release.asset(
            &mut ctx,
            dir.path(),
            addr,
            ArtifactKind::LinuxPackage,
            NAME,
            "myapp",
            local,
            published,
            &metadata,
        );
        serve(listener, release.bodies.clone());
        contents(&mut ctx, "myapp", &release, same_leg).0
    };
    let other_key = fixture("signed2", PackageFormat::Deb);
    let unsigned = fixture("unsigned", PackageFormat::Deb);
    let mut tampered = fixture("signed", PackageFormat::Deb).to_vec();
    tampered[200] ^= 0xff;
    let findings: Vec<String> = [
        produced(other_key, other_key, true, true),
        produced(unsigned, unsigned, true, true),
        produced(other_key, &tampered, false, false),
    ]
    .concat();
    assert_eq!(quoted, findings, "the findings the page quotes");

    let line = format!("• {}", embedded::signer_line("myapp", 3));
    assert_eq!(
        page.lines().filter(|l| l.trim_start() == line).count(),
        1,
        "the page quotes {line:?} once"
    );

    // The asset line of a leg that uploads no package, over a release
    // holding a package past the download cap and its checksum file.
    let (listener, addr) = bind();
    let dir = tempfile::tempdir().expect("tempdir");
    let mut ctx = tests::asset_ctx(addr, vec![tests::published_crate("myapp", None)]);
    ctx.options.publisher_allowlist = vec!["cargo".to_string()];
    let path = add(
        &mut ctx,
        dir.path(),
        ArtifactKind::LinuxPackage,
        NAME,
        "myapp",
        other_key,
        &[(FORMAT_META, "deb")],
    );
    let checksum = format!("{NAME}.sha256");
    add(
        &mut ctx,
        dir.path(),
        ArtifactKind::Checksum,
        &checksum,
        "myapp",
        b"this leg's digest\n",
        &[("ChecksumOf", &path.to_string_lossy())],
    );
    let package_digest = format!("sha256:{}", sha256(b"the uploading leg's package"));
    let checksum_digest = format!("sha256:{}", sha256(b"the uploading leg's digest\n"));
    serve(
        listener,
        vec![(
            "/repos/me/repo/releases/tags/v1.0.0".to_string(),
            tests::release_json_with_multi_content_assets(
                addr,
                &[
                    (NAME, 65 * 1024 * 1024, Some(&package_digest)),
                    (&checksum, 27, Some(&checksum_digest)),
                ],
            )
            .into_bytes(),
        )],
    );
    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());
    assert!(run_asset_gate(&mut ctx).expect("the gate runs"));
    let statuses: Vec<String> = capture
        .all_messages()
        .into_iter()
        .filter(|(level, _)| *level == anodizer_core::log::LogLevel::Status)
        .map(|(_, message)| format!("• {message}"))
        .collect();
    assert_eq!(statuses.len(), 1, "{statuses:?}");
    assert_eq!(
        page.lines()
            .filter(|l| l.trim_start() == statuses[0])
            .count(),
        1,
        "the page quotes {:?} once",
        statuses[0]
    );
}
