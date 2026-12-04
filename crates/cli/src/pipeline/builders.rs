//! Pipeline-construction functions for each entry point: full release,
//! split (build-only), publish, publish-only, announce-only, and merge.
//!
//! Each `build_*_pipeline` assembles a [`super::Pipeline`] by pushing the
//! stages for that command in dependency order. The ordering invariants
//! (blob before publish so a required-blob failure gates the one-way doors,
//! sign before release in publish-only, announce/verify terminal) are
//! asserted by the tests at the foot of this module.

use super::Pipeline;

/// Push the publish-side tail shared verbatim by every publishing pipeline
/// (full release, merge, publish-only): the contiguous run from the
/// `before_publish:` gate through the terminal post-publish verification.
///
/// Centralizing it means the publish-side ordering — the one-way-door guard
/// after release, docker before publish, blob before publish (so a required
/// blob failure gates the doors), announce then verify-release terminal —
/// exists in ONE place and cannot drift between the
/// from-scratch and rehydrated-dist builders. The integrity prefix
/// (sign/checksum/attest order, emission-validate presence) is NOT shared: it
/// legitimately differs between builders and each pushes its own.
fn push_publish_tail(p: &mut Pipeline) {
    use anodizer_stage_announce::AnnounceStage;
    use anodizer_stage_blob::BlobStage;
    use anodizer_stage_docker::DockerStage;
    use anodizer_stage_prepublish_guard::PrePublishGuardStage;
    use anodizer_stage_publish::PublishStage;
    use anodizer_stage_release::ReleaseStage;
    use anodizer_stage_sign::DockerSignStage;
    use anodizer_stage_snapcraft::SnapcraftPublishStage;
    use anodizer_stage_verify_release::VerifyReleaseStage;

    // BeforePublishStage runs user-defined `before_publish:` hooks here so a
    // non-zero hook can abort the release before any publisher writes to a
    // registry — last gate for smoke-tests / scanners against the staged dist.
    p.add(Box::new(anodizer_core::hooks::BeforePublishStage));
    // PrePublishGuardStage runs BEFORE ReleaseStage: an abort must leave no
    // release behind, neither draft nor live. It derives `ReleaseURL` and the
    // artifact download URLs from the repo block and the tag itself, which is
    // what ReleaseStage derives them from too, so it needs nothing the release
    // creates. Placed after the `before_publish:` hooks and before every
    // irreversible publisher (chocolatey/winget moderation, AUR push) and
    // announcer.
    p.add(Box::new(PrePublishGuardStage));
    p.add(Box::new(ReleaseStage));
    // Docker build+sign run between the GitHub release and PublishStage: the
    // mcp publisher (inside PublishStage) validates that the OCI image its
    // manifest references already exists in the registry, so the image must be
    // built and pushed first. DockerSignStage follows so the image exists.
    p.add(Box::new(DockerStage::new()));
    p.add(Box::new(DockerSignStage));
    // BlobStage runs BEFORE PublishStage (and SnapcraftPublishStage) so a
    // required-blob upload failure is already recorded in `ctx.publish_report`
    // when the Submitter loop consults `submitter_gate_closed()`, gating the
    // one-way-door publishers (cargo / chocolatey / winget / snapcraft) via the
    // same `any_failed(Assets, required_only=true)` check. A blob failure could
    // otherwise NEVER reach the doors: ordered after PublishStage it only gated
    // stages that ran later still (snapcraft), while cargo/choco/winget had
    // already fired irreversibly. Blob needs only the built dist (present from
    // the build pipeline), so running it ahead of the doors is safe.
    p.add(Box::new(BlobStage));
    p.add(Box::new(PublishStage));
    p.add(Box::new(SnapcraftPublishStage));
    p.add(Box::new(AnnounceStage));
    // VerifyReleaseStage runs LAST — after the release exists and every
    // publisher has run — because it needs the published release to verify
    // against. A no-op unless `verify_release.enabled`; on a detected defect it
    // reports + exits non-zero but never undoes the (already-live) release.
    p.add(Box::new(VerifyReleaseStage));
}

/// Push the artifact-producing run shared verbatim by the two from-scratch
/// builders (full release, merge): platform installers → changelog →
/// packaging → integrity (checksum → attest → sign) → snapshot emission
/// validation.
///
/// Centralizing it keeps the from-scratch stage order — installers before
/// Notarize, Checksum before Attest so subject digests reuse the computed
/// sha256, Attest before Sign so the emit-mode in-toto statement gets signed,
/// EmissionValidate after Checksum so archive cross-checks see every asset —
/// in ONE place, so the release and merge pipelines cannot drift.
/// Publish-only does NOT reuse this run: it consumes a preserved dist and has
/// its own divergent integrity prefix (see [`build_publish_only_pipeline`]).
fn push_artifact_stages(p: &mut Pipeline) {
    use anodizer_stage_appbundle::AppBundleStage;
    use anodizer_stage_appimage::AppImageStage;
    use anodizer_stage_archive::ArchiveStage;
    use anodizer_stage_attest::AttestStage;
    use anodizer_stage_changelog::ChangelogStage;
    use anodizer_stage_checksum::ChecksumStage;
    use anodizer_stage_dmg::DmgStage;
    use anodizer_stage_flatpak::FlatpakStage;
    use anodizer_stage_install_script::InstallScriptStage;
    use anodizer_stage_makeself::MakeselfStage;
    use anodizer_stage_msi::MsiStage;
    use anodizer_stage_nfpm::NfpmStage;
    use anodizer_stage_notarize::NotarizeStage;
    use anodizer_stage_nsis::NsisStage;
    use anodizer_stage_pkg::PkgStage;
    use anodizer_stage_publish::EmissionValidateStage;
    use anodizer_stage_sbom::SbomStage;
    use anodizer_stage_sign::SignStage;
    use anodizer_stage_snapcraft::SnapcraftStage;
    use anodizer_stage_source::SourceStage;
    use anodizer_stage_srpm::SrpmStage;
    use anodizer_stage_templatefiles::TemplateFilesStage;

    // AppBundle → DMG → PKG must run before Notarize (macOS signing).
    // MSI and NSIS are Windows equivalents at the same pipeline phase.
    p.add(Box::new(AppBundleStage));
    p.add(Box::new(DmgStage));
    p.add(Box::new(MsiStage));
    p.add(Box::new(PkgStage));
    p.add(Box::new(NsisStage));
    p.add(Box::new(NotarizeStage));

    p.add(Box::new(ChangelogStage));

    // Packaging
    p.add(Box::new(ArchiveStage));
    p.add(Box::new(SourceStage));
    p.add(Box::new(NfpmStage));
    p.add(Box::new(SrpmStage));
    p.add(Box::new(MakeselfStage));
    p.add(Box::new(AppImageStage));
    p.add(Box::new(SnapcraftStage));
    p.add(Box::new(FlatpakStage));
    // Derives its per-platform case tables from configured release intent
    // (not from produced artifacts), so it needs no binary and no ArchiveStage
    // output. Placed before the integrity tail so the emitted install.sh is
    // checksummed and signed like any other release asset.
    p.add(Box::new(InstallScriptStage));
    p.add(Box::new(SbomStage));
    p.add(Box::new(TemplateFilesStage));

    // Integrity
    p.add(Box::new(ChecksumStage));
    // AttestStage runs after Checksum (so subject digests reuse the computed
    // sha256) and before Sign: in `emit` mode it registers the in-toto
    // statement as an UploadableFile, which the following SignStage then signs
    // and ReleaseStage uploads — no new signing path.
    p.add(Box::new(AttestStage));
    p.add(Box::new(SignStage));

    // EmissionValidateStage validates the binstall/nix/version-sync emissions
    // against the produced asset set in EVERY mode (snapshot, dry-run,
    // nightly, real release) — a millisecond in-memory cross-check, so real
    // releases get the same 404-class protection a snapshot does.
    // Runs after ChecksumStage so the archive cross-checks see every asset.
    // Not part of the shared publish tail: only the from-scratch builders
    // re-validate emissions; publish-only consumes the preserved dist as-is.
    p.add(Box::new(EmissionValidateStage));
}

/// Build the full release pipeline with all stages in order
pub fn build_release_pipeline() -> Pipeline {
    use anodizer_stage_build::BuildStage;
    use anodizer_stage_upx::UpxStage;

    // Canonical stage order.
    // Anodizer-specific stages (appbundle, dmg, msi, pkg, nsis, templatefiles,
    // release, snapcraft-publish, blob) are interleaved at logical positions.
    let mut p = Pipeline::new();
    p.expect_binaries();

    // The crate `before` lane runs at the head of every pipeline whose run
    // also runs the root `before:` lane: after the version and tag are
    // anchored, before the build.
    p.add(Box::new(anodizer_core::hooks::BeforeCrateStage));

    // Build
    p.add(Box::new(BuildStage));
    p.add(Box::new(UpxStage));

    // Artifacts + integrity (shared with merge)
    push_artifact_stages(&mut p);

    // Publish
    push_publish_tail(&mut p);
    p
}

/// Build a pipeline that only runs the build stage (for --split mode).
pub fn build_split_pipeline() -> Pipeline {
    use anodizer_stage_build::BuildStage;
    use anodizer_stage_upx::UpxStage;

    // A split shard runs the root `before:` lane, so it runs the crate one.
    let mut p = Pipeline::new();
    p.add(Box::new(anodizer_core::hooks::BeforeCrateStage));
    p.add(Box::new(BuildStage));
    p.add(Box::new(UpxStage));
    p
}

/// Build a publish-only pipeline: release, blob, publish, snapcraft-publish stages.
///
/// **Note**: this is the pipeline consumed by the LEGACY `anodizer
/// publish` subcommand, which assumes the input dist was produced by
/// a full `anodizer release` whose own SignStage already fired. Adding
/// a head SignStage here would silently introduce a new credential
/// requirement to the existing path. The
/// `anodizer release --publish-only` path uses
/// [`build_publish_only_pipeline`] instead, which DOES prepend
/// SignStage for the determinism-preserved-dist re-sign pass.
///
/// It holds no `package-sign` stage either, so every caller runs
/// `commands::helpers::refuse_packages_awaiting_package_sign` first, which
/// stops a preserved dist whose packages still await that stage.
pub fn build_publish_pipeline() -> Pipeline {
    use anodizer_stage_blob::BlobStage;
    use anodizer_stage_checksum::ChecksumStage;
    use anodizer_stage_prepublish_guard::PrePublishGuardStage;
    use anodizer_stage_publish::PublishStage;
    use anodizer_stage_release::ReleaseStage;
    use anodizer_stage_snapcraft::SnapcraftPublishStage;

    let mut p = Pipeline::new();
    // artifacts.json strips content-hash keys (sha256) for determinism, so a
    // from-disk publish must rehydrate them from the .sha256 sidecars before any
    // sha256-consuming publisher's schema-validate runs in PrePublishGuardStage.
    p.add(Box::new(ChecksumStage));
    p.add(Box::new(anodizer_core::hooks::BeforePublishStage));
    // Guard the (legacy) publish path too, and on the same side of
    // ReleaseStage: a broken publisher-manifest or announce template must abort
    // before the release is created and before any irreversible publisher
    // fires.
    p.add(Box::new(PrePublishGuardStage));
    p.add(Box::new(ReleaseStage));
    // BlobStage before PublishStage so a required-blob upload failure is
    // recorded in `ctx.publish_report` before the Submitter loop runs, gating
    // the one-way-door publishers (cargo / chocolatey / winget) AND the later
    // snapcraft submitter via `submitter_gate_closed()`. Ordered after publish,
    // a blob failure could never gate the doors that already fired.
    p.add(Box::new(BlobStage));
    p.add(Box::new(PublishStage));
    p.add(Box::new(SnapcraftPublishStage));
    p
}

/// Build the pipeline for `anodizer release --publish-only`: the integrity
/// prefix `changelog, package-sign, checksum, attest, sign`, then the
/// publish tail every publishing pipeline shares ([`push_publish_tail`]).
///
/// A preserved dist holds the bytes the determinism check compared. What it
/// cannot hold is anything made with the release keys: the harness signs
/// with keys of its own, or skips signing. The prefix puts the release
/// keys' work on those bytes, each step reading what the one before wrote:
///
/// | Stage | Does |
/// |---|---|
/// | `changelog` | fetches the release notes the release stage puts in the release body; first, so a failed fetch stops the run before any signing |
/// | `package-sign` | replaces the signature inside each deb, rpm, apk and source rpm with one made by the release key, or takes it out under `--skip=sign` |
/// | `checksum` | hashes the packages as they now are, writes the checksum files and gives every artifact the `sha256` the publishers' manifests need |
/// | `attest` | writes the subjects manifest and the emit-mode statement from those digests |
/// | `sign` | signs the artifacts, the final checksum files and the final statement |
///
/// `package-sign` is no `--skip` word: the pipeline drops a stage named in
/// `--skip` before it runs, and this one has to run under `--skip=sign` to
/// take the build's signature out of each package.
///
/// The sign stage is safe to run again over a dist an earlier publish run
/// signed: it removes a signature it is about to write, and the entry point
/// drops the signature and certificate artifacts the dist arrived with
/// (`commands/release/publish_only::strip_ephemeral_signatures`), so no
/// signature is signed.
///
/// No artifact-producing stage runs here: the packagers ran in the build
/// that the dist was preserved from.
pub(crate) fn build_publish_only_pipeline() -> Pipeline {
    use anodizer_stage_attest::AttestStage;
    use anodizer_stage_changelog::ChangelogStage;
    use anodizer_stage_checksum::ChecksumStage;
    use anodizer_stage_nfpm::PackageSignStage;
    use anodizer_stage_sign::SignStage;

    let mut p = Pipeline::new();
    p.add(Box::new(ChangelogStage));
    p.add(Box::new(PackageSignStage));
    p.add(Box::new(ChecksumStage));
    p.add(Box::new(AttestStage));
    p.add(Box::new(SignStage));
    push_publish_tail(&mut p);
    p
}

/// Build an announce-only pipeline.
pub fn build_announce_pipeline() -> Pipeline {
    use anodizer_stage_announce::AnnounceStage;

    let mut p = Pipeline::new();
    p.add(Box::new(AnnounceStage));
    p
}

/// Build a pipeline for --merge mode: all post-build stages.
pub fn build_merge_pipeline() -> Pipeline {
    // Merge pipeline: same order as build_release_pipeline minus Build/UPX
    // (the merged dists already carry the built binaries). A merge runs the
    // root `before:` lane, so it runs the crate one; the after lanes run once
    // the run's publishers are through (`release::finish_release`).
    let mut p = Pipeline::new();
    p.expect_binaries();
    p.add(Box::new(anodizer_core::hooks::BeforeCrateStage));
    push_artifact_stages(&mut p);
    push_publish_tail(&mut p);
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// A hook command that appends `text` and a line ending to `file`,
    /// under whichever shell runs hooks on this host.
    fn append_hook(text: &str, file: &std::path::Path) -> String {
        anodizer_core::test_helpers::shell_script::HookShell::on_this_host().append_line(text, file)
    }

    /// `Pipeline::run` ends with a default summary write to
    /// `<dist>/run-<id>/summary.json`; with the default relative
    /// `./dist` and the crate root as test cwd that would end up in the
    /// working tree. Point `dist` at a tempdir; the returned guard
    /// keeps it alive across the run.
    fn isolate_dist(ctx: &mut anodizer_core::context::Context) -> TempDir {
        let tmp = TempDir::new().expect("tempdir");
        ctx.config.dist = tmp.path().to_path_buf();
        tmp
    }

    // Stage-order invariants
    //
    // BlobStage must run BEFORE SnapcraftPublishStage in every pipeline
    // variant so a required-blob failure can short-circuit the
    // (irreversible) snapcraft upload via the same
    // `any_failed(Assets, required_only=true)` gate that already
    // protects every other Submitter publisher.

    fn assert_blob_before_snapcraft(names: &[&str], pipeline: &str) {
        let blob_idx = names
            .iter()
            .position(|n| *n == "blob")
            .unwrap_or_else(|| panic!("{pipeline}: missing blob stage; got {names:?}"));
        let snap_idx = names
            .iter()
            .position(|n| *n == "snapcraft-publish")
            .unwrap_or_else(|| panic!("{pipeline}: missing snapcraft-publish; got {names:?}"));
        assert!(
            blob_idx < snap_idx,
            "{pipeline}: blob (idx {blob_idx}) must precede snapcraft-publish (idx {snap_idx}); got {names:?}"
        );
    }

    #[test]
    fn release_pipeline_runs_blob_before_snapcraft_publish() {
        let p = build_release_pipeline();
        let names = p.stage_names();
        assert_blob_before_snapcraft(&names, "build_release_pipeline");
    }

    fn assert_blob_before_publish(names: &[&str], pipeline: &str) {
        let blob_idx = names
            .iter()
            .position(|n| *n == "blob")
            .unwrap_or_else(|| panic!("{pipeline}: missing blob stage; got {names:?}"));
        let publish_idx = names
            .iter()
            .position(|n| *n == "publish")
            .unwrap_or_else(|| panic!("{pipeline}: missing publish stage; got {names:?}"));
        assert!(
            blob_idx < publish_idx,
            "{pipeline}: blob (idx {blob_idx}) must precede publish (idx {publish_idx}) so a \
             required-blob upload failure is recorded before the Submitter loop and gates the \
             one-way doors (cargo/chocolatey/winget); got {names:?}"
        );
    }

    /// Release-critical: the blob upload must run BEFORE PublishStage in every
    /// publishing pipeline. Ordered after publish, a required-blob failure can
    /// only gate stages that run later still — never the one-way-door publishers
    /// that already fired — which burned three production releases. This test
    /// goes red if BlobStage is reordered back after PublishStage in any of the
    /// four publishing builders.
    #[test]
    fn blob_precedes_publish_in_every_publishing_pipeline() {
        type NamedBuilder = (fn() -> Pipeline, &'static str);
        let builders: [NamedBuilder; 4] = [
            (build_release_pipeline, "build_release_pipeline"),
            (build_publish_pipeline, "build_publish_pipeline"),
            (build_publish_only_pipeline, "build_publish_only_pipeline"),
            (build_merge_pipeline, "build_merge_pipeline"),
        ];
        for (build, name) in builders {
            let p = build();
            assert_blob_before_publish(&p.stage_names(), name);
        }
    }

    /// The publish-side tail must be byte-identical across all three builders.
    #[test]
    fn publish_tail_is_identical_across_builders() {
        fn publish_tail<'a>(names: &[&'a str]) -> Vec<&'a str> {
            let start = names
                .iter()
                .position(|n| *n == "before-publish")
                .expect("pipeline must include before-publish stage");
            let end = names
                .iter()
                .position(|n| *n == "verify-release")
                .expect("pipeline must include verify-release stage");
            assert!(
                start < end,
                "before-publish must precede verify-release; got {names:?}"
            );
            names[start..=end].to_vec()
        }

        let release = build_release_pipeline();
        let release_names = release.stage_names();
        let publish_only = build_publish_only_pipeline();
        let publish_only_names = publish_only.stage_names();
        let merge = build_merge_pipeline();
        let merge_names = merge.stage_names();

        let release_tail = publish_tail(&release_names);
        assert_eq!(
            release_tail,
            publish_tail(&publish_only_names),
            "release vs publish-only publish tail drifted: {release_names:?} vs {publish_only_names:?}"
        );
        assert_eq!(
            release_tail,
            publish_tail(&merge_names),
            "release vs merge publish tail drifted: {release_names:?} vs {merge_names:?}"
        );
    }

    /// The merge pipeline is exactly the release pipeline minus the
    /// build stages (build, upx), which ran on the split shards.
    /// Both delegate the artifact run to `push_artifact_stages` and the
    /// publish side to `push_publish_tail`; this tests the whole-sequence
    /// relationship so a stage added to one builder but not the other fails.
    #[test]
    fn merge_pipeline_is_release_pipeline_minus_build_stages() {
        const RELEASE_ONLY: &[&str] = &["build", "upx"];
        let release = build_release_pipeline();
        let release_names: Vec<&str> = release
            .stage_names()
            .into_iter()
            .filter(|n| !RELEASE_ONLY.contains(n))
            .collect();
        let merge = build_merge_pipeline();
        let merge_names = merge.stage_names();
        assert_eq!(
            release_names, merge_names,
            "merge pipeline drifted from release pipeline (minus {RELEASE_ONLY:?})"
        );
    }

    // EmissionValidateStage presence
    //
    // Both from-scratch builders re-validate the binstall / nix / version-sync
    // emissions against the produced asset set, so a 404-class `pkg_url` fails
    // the run instead of a consumer's `cargo binstall`. The release-vs-merge
    // and release-vs-publish sequence comparisons cannot catch its removal:
    // the stage lives in `push_artifact_stages`, so deleting it drops it from
    // BOTH sides of every comparison at once and they keep passing. Presence and
    // placement therefore need their own assertion.

    #[test]
    fn from_scratch_pipelines_run_emission_validate_after_checksum_before_publish() {
        for (pipeline, names) in [
            (
                "build_release_pipeline",
                build_release_pipeline().stage_names(),
            ),
            ("build_merge_pipeline", build_merge_pipeline().stage_names()),
        ] {
            let emission = idx(&names, "emission-validate", pipeline);
            let checksum = idx(&names, "checksum", pipeline);
            let publish = idx(&names, "publish", pipeline);
            assert!(
                checksum < emission,
                "{pipeline}: checksum (idx {checksum}) must precede emission-validate \
                 (idx {emission}) so the cross-checks see every asset; got {names:?}"
            );
            assert!(
                emission < publish,
                "{pipeline}: emission-validate (idx {emission}) must precede publish \
                 (idx {publish}) so a broken emission aborts before anything ships; \
                 got {names:?}"
            );
        }
    }

    // PrePublishGuardStage ordering
    //
    // The guard must sit BEFORE ReleaseStage, so an abort leaves no release
    // behind — neither draft nor live — and before every irreversible publisher
    // (PublishStage, SnapcraftPublishStage) and DockerStage. It must still
    // follow the `before_publish:` hooks and ChecksumStage, whose rehydrated
    // sha256 the sha256-consuming publishers' schema-validate needs. The
    // announce dry-render's `{{ ReleaseURL }}` comes from the guard's own
    // derivation (`derive_release_urls`), not from the release.

    fn idx(names: &[&str], stage: &str, pipeline: &str) -> usize {
        names
            .iter()
            .position(|n| *n == stage)
            .unwrap_or_else(|| panic!("{pipeline}: missing {stage} stage; got {names:?}"))
    }

    fn assert_guard_before_release_and_publishers(names: &[&str], pipeline: &str) {
        let release = idx(names, "release", pipeline);
        let guard = idx(names, "prepublish-guard", pipeline);
        let publish = idx(names, "publish", pipeline);
        assert!(
            guard < release,
            "{pipeline}: prepublish-guard ({guard}) must precede release ({release}) so an \
             abort leaves no release behind; {names:?}"
        );
        let before_publish = idx(names, "before-publish", pipeline);
        assert!(
            before_publish < guard,
            "{pipeline}: before_publish hooks ({before_publish}) must precede prepublish-guard \
             ({guard}); {names:?}"
        );
        assert!(
            guard < publish,
            "{pipeline}: prepublish-guard ({guard}) must precede publish ({publish}); {names:?}"
        );
        // Docker and snapcraft-publish are present only in some pipelines; when
        // present they must follow the guard (docker pushes an image; snapcraft
        // uploads to the store — both fire publishers/registries).
        if let Some(docker) = names.iter().position(|n| *n == "docker") {
            assert!(
                guard < docker,
                "{pipeline}: prepublish-guard ({guard}) must precede docker ({docker}); {names:?}"
            );
        }
        if let Some(snap) = names.iter().position(|n| *n == "snapcraft-publish") {
            assert!(
                guard < snap,
                "{pipeline}: prepublish-guard ({guard}) must precede snapcraft-publish ({snap}); {names:?}"
            );
        }
    }

    #[test]
    fn release_pipeline_runs_guard_before_release_and_publishers() {
        let p = build_release_pipeline();
        let names = p.stage_names();
        assert_guard_before_release_and_publishers(&names, "build_release_pipeline");
    }

    #[test]
    fn merge_pipeline_runs_guard_before_release_and_publishers() {
        let p = build_merge_pipeline();
        let names = p.stage_names();
        assert_guard_before_release_and_publishers(&names, "build_merge_pipeline");
    }

    #[test]
    fn publish_pipeline_runs_guard_before_release_and_publishers() {
        let p = build_publish_pipeline();
        let names = p.stage_names();
        assert_guard_before_release_and_publishers(&names, "build_publish_pipeline");
    }

    #[test]
    fn publish_only_pipeline_runs_guard_before_release_and_publishers() {
        let p = build_publish_only_pipeline();
        let names = p.stage_names();
        assert_guard_before_release_and_publishers(&names, "build_publish_only_pipeline");
    }

    /// Stage order: ChecksumStage → PrePublishGuardStage.
    /// `build_publish_pipeline` loads a serialized dist whose
    /// artifacts.json had `sha256` stripped for determinism;
    /// ChecksumStage must re-run to rehydrate the per-artifact
    /// `sha256` from the `.sha256` sidecars before the guard's
    /// schema-validate (which sha256-consuming publishers —
    /// aur/krew/homebrew/scoop/nix/npm — require) runs.
    #[test]
    fn publish_pipeline_runs_checksum_before_guard() {
        let p = build_publish_pipeline();
        let names = p.stage_names();
        let checksum_idx = idx(&names, "checksum", "build_publish_pipeline");
        let guard_idx = idx(&names, "prepublish-guard", "build_publish_pipeline");
        assert!(
            checksum_idx < guard_idx,
            "checksum (idx {checksum_idx}) must precede prepublish-guard (idx {guard_idx}) so publishers see sha256 metadata; got {names:?}"
        );
    }

    #[test]
    fn publish_pipeline_runs_blob_before_snapcraft_publish() {
        let p = build_publish_pipeline();
        let names = p.stage_names();
        assert_blob_before_snapcraft(&names, "build_publish_pipeline");
    }

    #[test]
    fn merge_pipeline_runs_blob_before_snapcraft_publish() {
        let p = build_merge_pipeline();
        let names = p.stage_names();
        assert_blob_before_snapcraft(&names, "build_merge_pipeline");
    }

    #[test]
    fn publish_only_pipeline_runs_blob_before_snapcraft_publish() {
        // The `--publish-only` pipeline must honor the same
        // blob-before-snapcraft-publish ordering as every other
        // variant so a required-blob failure can short-circuit the
        // (irreversible) snapcraft upload via the
        // `any_failed(Assets, required_only=true)` gate.
        let p = build_publish_only_pipeline();
        let names = p.stage_names();
        assert_blob_before_snapcraft(&names, "build_publish_only_pipeline");
    }

    #[test]
    fn publish_only_pipeline_runs_sign_before_release() {
        // The release keys' signatures must exist before the release
        // stage uploads the archives they sign.
        let p = build_publish_only_pipeline();
        let names = p.stage_names();
        let sign_idx = names
            .iter()
            .position(|n| *n == "sign")
            .expect("publish-only pipeline must include sign stage");
        let release_idx = names
            .iter()
            .position(|n| *n == "release")
            .expect("publish-only pipeline must include release stage");
        assert!(
            sign_idx < release_idx,
            "sign (idx {sign_idx}) must precede release (idx {release_idx}); got {names:?}"
        );
    }

    #[test]
    fn publish_only_pipeline_runs_docker_after_release_before_publish() {
        // Docker build+sign must sit between the GitHub release and the
        // publish stage: the mcp publisher (inside PublishStage) validates
        // that the OCI image its manifest references already exists, so the
        // image must be built and pushed before publish runs.
        let p = build_publish_only_pipeline();
        let names = p.stage_names();
        let release_idx = names
            .iter()
            .position(|n| *n == "release")
            .expect("publish-only pipeline must include release stage");
        let docker_idx = names
            .iter()
            .position(|n| *n == "docker")
            .expect("publish-only pipeline must include docker stage");
        let docker_sign_idx = names
            .iter()
            .position(|n| *n == "docker-sign")
            .expect("publish-only pipeline must include docker-sign stage");
        let publish_idx = names
            .iter()
            .position(|n| *n == "publish")
            .expect("publish-only pipeline must include publish stage");
        assert!(
            release_idx < docker_idx,
            "docker (idx {docker_idx}) must follow release (idx {release_idx}); got {names:?}"
        );
        assert!(
            docker_idx < docker_sign_idx,
            "docker-sign (idx {docker_sign_idx}) must follow docker (idx {docker_idx}); got {names:?}"
        );
        assert!(
            docker_sign_idx < publish_idx,
            "docker-sign (idx {docker_sign_idx}) must precede publish (idx {publish_idx}); got {names:?}"
        );
    }

    #[test]
    fn publish_only_pipeline_runs_changelog_before_release() {
        // ReleaseStage::build_release_json reads ctx.stage_outputs.changelogs;
        // without ChangelogStage ahead of it the GitHub release body would
        // be empty even though the project configures `changelog.use:
        // github-native`. ChangelogStage at the head also costs no signing
        // work if its GitHub API call fails.
        let p = build_publish_only_pipeline();
        let names = p.stage_names();
        let changelog_idx = names
            .iter()
            .position(|n| *n == "changelog")
            .expect("publish-only pipeline must include changelog stage");
        let release_idx = names
            .iter()
            .position(|n| *n == "release")
            .expect("publish-only pipeline must include release stage");
        assert!(
            changelog_idx < release_idx,
            "changelog (idx {changelog_idx}) must precede release (idx {release_idx}); got {names:?}"
        );
    }

    /// The publish-only integrity prefix, in order: the packages take the
    /// release key's signature before anything hashes them, and the sign
    /// stage signs the checksum files and the statement written from those
    /// hashes.
    #[test]
    fn publish_only_pipeline_signs_packages_then_hashes_then_attests_then_signs() {
        let pipeline = build_publish_only_pipeline();
        let names = pipeline.stage_names();
        assert_eq!(
            names[..6],
            [
                "changelog",
                "package-sign",
                "checksum",
                "attest",
                "sign",
                "before-publish"
            ],
            "{names:?}"
        );
        let publish_idx = idx(&names, "publish", "build_publish_only_pipeline");
        assert!(
            idx(&names, "checksum", "build_publish_only_pipeline") < publish_idx,
            "checksum precedes publish so publishers see sha256 metadata; got {names:?}"
        );
    }

    /// A pipeline that uploads a dist another run built either signs its
    /// packages again (`package-sign`) or is run only behind
    /// `refuse_packages_awaiting_package_sign`, which stops a preserved dist
    /// whose packages a publish-only run has not signed. The release
    /// pipeline packs its own packages with the runner's keys and the
    /// announce pipeline uploads nothing.
    #[test]
    fn every_pipeline_that_uploads_an_existing_dist_signs_its_packages_or_is_refused_first() {
        use anodizer_core::test_helpers::test_sources::{production_corpus, without_comments};

        type NamedBuilder = (fn() -> Pipeline, &'static str);
        let builders: [NamedBuilder; 6] = [
            (build_release_pipeline, "build_release_pipeline"),
            (build_split_pipeline, "build_split_pipeline"),
            (build_publish_pipeline, "build_publish_pipeline"),
            (build_publish_only_pipeline, "build_publish_only_pipeline"),
            (build_announce_pipeline, "build_announce_pipeline"),
            (build_merge_pipeline, "build_merge_pipeline"),
        ];
        let mut signing = Vec::new();
        let mut refused_first = Vec::new();
        for (build, name) in builders {
            let pipeline = build();
            let stages = pipeline.stage_names();
            if !stages.contains(&"publish") || stages.contains(&"build") {
                continue;
            }
            if stages.contains(&"package-sign") {
                signing.push(name);
            } else {
                refused_first.push(name);
            }
        }
        assert_eq!(signing, ["build_publish_only_pipeline"]);
        assert_eq!(
            refused_first,
            ["build_publish_pipeline", "build_merge_pipeline"]
        );

        let builder_count = production_corpus()
            .iter()
            .filter(|source| source.path.ends_with("cli/src/pipeline/builders.rs"))
            .flat_map(|source| &source.bodies)
            .filter(|body| {
                let header = body.lines().next().unwrap_or_default();
                header.contains("fn build_") && header.contains("-> Pipeline")
            })
            .count();
        assert_eq!(
            builder_count,
            builders.len(),
            "a new pipeline builder is added to this test's list"
        );

        let refusal = "refuse_packages_awaiting_package_sign(";
        let mut callers: Vec<String> = Vec::new();
        for source in production_corpus() {
            let file = source.path.to_string_lossy().replace('\\', "/");
            let tail = file.rsplit("crates/").next().unwrap_or(&file).to_string();
            if tail.ends_with("cli/src/pipeline/builders.rs") {
                continue;
            }
            for body in &source.bodies {
                let header = body.lines().next().unwrap_or_default();
                let rest = without_comments(&body[header.len()..]);
                let builds: usize = refused_first
                    .iter()
                    .map(|name| rest.matches(&format!("{name}(")).count())
                    .sum();
                if builds == 0 {
                    continue;
                }
                let after = &header[header.find("fn ").map(|i| i + 3).unwrap_or(0)..];
                let function = after
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .next()
                    .unwrap_or_default();
                assert_eq!(
                    rest.matches(refusal).count(),
                    builds,
                    "{tail}::{function} runs a pipeline that uploads an existing dist without \
                     package-sign, so each run of it comes after {refusal}…)"
                );
                callers.push(format!("{tail}::{function} x{builds}"));
            }
        }
        callers.sort();
        assert_eq!(
            callers,
            [
                "cli/src/commands/continue_cmd.rs::run x1",
                "cli/src/commands/publish_cmd.rs::run x2",
                "cli/src/commands/release/split.rs::run_merge x1",
            ],
            "the bodies that upload an existing dist without package-sign"
        );
    }

    /// `package-sign` is no `--skip` word, so `--skip=sign` cannot drop the
    /// stage that takes the build's signature out of each package.
    #[test]
    fn package_sign_is_no_skip_word() {
        assert!(!anodizer_core::context::VALID_RELEASE_SKIPS.contains(&"package-sign"));
    }

    /// Assert the terminal-stage invariant shared by every publishing
    /// pipeline (release / merge / publish-only): AnnounceStage follows the
    /// publisher chain so it only fires on a passing release and the
    /// `required_publishers` gate sees the final publish report, and it is the
    /// last stage of the *publish phase* — immediately before the
    /// `verify-release` post-publish report. `verify-release` runs AFTER
    /// announce (it needs the live release to verify against).
    ///
    /// `verify-release` is the terminal stage of every publishing pipeline:
    /// the after lanes run outside the pipeline, once the run's custom
    /// publishers and required-failure gate are through.
    fn assert_announce_then_verify_release_terminal(names: &[&str], label: &str) {
        let announce_idx = names
            .iter()
            .position(|n| *n == "announce")
            .unwrap_or_else(|| panic!("{label} must include announce stage"));
        let publish_idx = names
            .iter()
            .position(|n| *n == "publish")
            .unwrap_or_else(|| panic!("{label} must include publish stage"));
        let verify_release_idx = names
            .iter()
            .position(|n| *n == "verify-release")
            .unwrap_or_else(|| panic!("{label} must include verify-release stage"));
        assert!(
            announce_idx > publish_idx,
            "{label}: announce (idx {announce_idx}) must follow publish (idx {publish_idx}); got {names:?}"
        );
        let expected_last = names.len() - 1;
        assert_eq!(
            verify_release_idx, expected_last,
            "{label}: verify-release must be the terminal stage; got {names:?}"
        );
        assert_eq!(
            announce_idx,
            verify_release_idx - 1,
            "{label}: announce must be the final publish-phase stage, immediately before the terminal verify-release report; got {names:?}"
        );
    }

    #[test]
    fn publish_only_pipeline_runs_announce_after_publish() {
        let p = build_publish_only_pipeline();
        let names = p.stage_names();
        assert_announce_then_verify_release_terminal(&names, "build_publish_only_pipeline");
    }

    #[test]
    fn release_pipeline_runs_announce_after_publish() {
        let p = build_release_pipeline();
        let names = p.stage_names();
        assert_announce_then_verify_release_terminal(&names, "build_release_pipeline");
    }

    #[test]
    fn merge_pipeline_runs_announce_after_publish() {
        let p = build_merge_pipeline();
        let names = p.stage_names();
        assert_announce_then_verify_release_terminal(&names, "build_merge_pipeline");
    }

    // before_publish: hooks

    /// Register a single sentinel archive artifact on the context. The
    /// before-publish stage runs once per matching artifact, so any test
    /// that asserts the hook executed (rather than asserting it didn't
    /// because of a filter / `if:` gate / dry-run) must seed at least
    /// one artifact for the per-artifact iteration to fire against.
    fn add_sentinel_archive(ctx: &mut anodizer_core::context::Context) {
        use anodizer_core::artifact::{Artifact, ArtifactKind};
        use std::collections::HashMap;
        use std::path::PathBuf;
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            path: PathBuf::from("dist/myapp_linux_amd64.tar.gz"),
            name: "myapp_linux_amd64.tar.gz".to_string(),
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            crate_name: "myapp".to_string(),
            metadata: HashMap::new(),
            size: None,
        });
    }

    /// `release` pipeline: BeforePublishStage runs AFTER sign/checksum (the
    /// integrity stages) and BEFORE release/publish (the publish phase),
    /// so a non-zero hook can abort the release before any publisher writes
    /// to a registry.
    #[test]
    fn before_publish_runs_after_sbom_before_publish_dispatch() {
        let p = build_release_pipeline();
        let names = p.stage_names();
        let sbom_idx = names
            .iter()
            .position(|n| *n == "sbom")
            .expect("release pipeline must include sbom stage");
        let sign_idx = names
            .iter()
            .position(|n| *n == "sign")
            .expect("release pipeline must include sign stage");
        let checksum_idx = names
            .iter()
            .position(|n| *n == "checksum")
            .expect("release pipeline must include checksum stage");
        let before_publish_idx = names
            .iter()
            .position(|n| *n == "before-publish")
            .expect("release pipeline must include before-publish stage");
        let release_idx = names
            .iter()
            .position(|n| *n == "release")
            .expect("release pipeline must include release stage");
        let publish_idx = names
            .iter()
            .position(|n| *n == "publish")
            .expect("release pipeline must include publish stage");

        assert!(
            sbom_idx < before_publish_idx,
            "before-publish ({before_publish_idx}) must follow sbom ({sbom_idx}); got {names:?}"
        );
        assert!(
            sign_idx < before_publish_idx,
            "before-publish ({before_publish_idx}) must follow sign ({sign_idx}); got {names:?}"
        );
        assert!(
            checksum_idx < before_publish_idx,
            "before-publish ({before_publish_idx}) must follow checksum ({checksum_idx}); got {names:?}"
        );
        assert!(
            before_publish_idx < release_idx,
            "before-publish ({before_publish_idx}) must precede release ({release_idx}); got {names:?}"
        );
        assert!(
            before_publish_idx < publish_idx,
            "before-publish ({before_publish_idx}) must precede publish ({publish_idx}); got {names:?}"
        );
    }

    /// A hook exiting non-zero must come back as Err from the pipeline so the
    /// PublishStage never gets to dispatch. Verified by building a pipeline
    /// of `[BeforePublishStage, RecordingStage]` and asserting that
    /// RecordingStage never ran.
    #[test]
    fn before_publish_hook_failure_aborts_release_before_publish_dispatch() {
        use anodizer_core::config::{HookEntry, HooksConfig, StructuredHook};
        use anodizer_core::context::ContextOptions;
        use anodizer_core::hooks::BeforePublishStage;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct RecordingStage(Arc<AtomicBool>);
        impl anodizer_core::stage::Stage for RecordingStage {
            fn name(&self) -> &str {
                "publish"
            }
            fn run(&self, _ctx: &mut anodizer_core::context::Context) -> anyhow::Result<()> {
                self.0.store(true, Ordering::SeqCst);
                Ok(())
            }
        }

        let publish_ran = Arc::new(AtomicBool::new(false));

        let mut p = Pipeline::new();
        p.add(Box::new(BeforePublishStage));
        p.add(Box::new(RecordingStage(publish_ran.clone())));

        let mut config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        config.before_publish = Some(HooksConfig {
            from_post: false,
            hooks: Some(vec![HookEntry::Structured(StructuredHook {
                cmd: "exit 1".to_string(),
                ..Default::default()
            })]),
            post: None,
        });
        let mut ctx = anodizer_core::context::Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");
        add_sentinel_archive(&mut ctx);

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        let result = p.run(&mut ctx, &log);

        assert!(
            result.is_err(),
            "non-zero before_publish hook must abort the pipeline; got Ok",
        );
        assert!(
            !publish_ran.load(Ordering::SeqCst),
            "publish stage must NOT run after a failed before_publish hook",
        );
    }

    /// `--skip=before-publish` short-circuits the stage (the pipeline's
    /// generic skip handling fires before stage.run is invoked) AND lets
    /// every subsequent stage continue.
    #[test]
    fn before_publish_skip_via_cli_flag_logs_and_continues() {
        use anodizer_core::config::{HookEntry, HooksConfig, StructuredHook};
        use anodizer_core::context::ContextOptions;
        use anodizer_core::hooks::BeforePublishStage;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct SentinelStage(Arc<AtomicBool>);
        impl anodizer_core::stage::Stage for SentinelStage {
            fn name(&self) -> &str {
                "publish"
            }
            fn run(&self, _ctx: &mut anodizer_core::context::Context) -> anyhow::Result<()> {
                self.0.store(true, Ordering::SeqCst);
                Ok(())
            }
        }

        let publish_ran = Arc::new(AtomicBool::new(false));

        let mut p = Pipeline::new();
        p.add(Box::new(BeforePublishStage));
        p.add(Box::new(SentinelStage(publish_ran.clone())));

        let mut config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        // Configure a hook that would FAIL — `--skip` must prevent it from
        // running so subsequent stages still execute.
        config.before_publish = Some(HooksConfig {
            from_post: false,
            hooks: Some(vec![HookEntry::Structured(StructuredHook {
                cmd: "exit 1".to_string(),
                ..Default::default()
            })]),
            post: None,
        });

        let opts = ContextOptions {
            skip_stages: vec!["before-publish".to_string()],
            ..ContextOptions::default()
        };
        let mut ctx = anodizer_core::context::Context::new(config, opts);
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        p.run(&mut ctx, &log)
            .expect("pipeline must succeed when before-publish is skipped");

        assert!(
            publish_ran.load(Ordering::SeqCst),
            "publish stage must run when before-publish is operator-skipped",
        );
    }

    /// Dry-run shape: the hook runner logs `(dry-run) would run before-publish hook ...`
    /// instead of spawning the subprocess. Verified by asking the stage to
    /// run with a `exit 1` hook under dry-run; if the subprocess actually
    /// fired the pipeline would Err.
    #[test]
    fn before_publish_skip_via_cli_flag_via_dry_run() {
        use anodizer_core::config::{HookEntry, HooksConfig, StructuredHook};
        use anodizer_core::context::ContextOptions;
        use anodizer_core::hooks::BeforePublishStage;

        let mut p = Pipeline::new();
        p.add(Box::new(BeforePublishStage));

        let mut config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        config.before_publish = Some(HooksConfig {
            from_post: false,
            hooks: Some(vec![HookEntry::Structured(StructuredHook {
                cmd: "exit 1".to_string(),
                ..Default::default()
            })]),
            post: None,
        });

        let opts = ContextOptions {
            dry_run: true,
            ..ContextOptions::default()
        };
        let mut ctx = anodizer_core::context::Context::new(config, opts);
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");
        add_sentinel_archive(&mut ctx);

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        p.run(&mut ctx, &log)
            .expect("dry-run before_publish hook must NOT execute the subprocess");
    }

    /// `if: "{{ IsSnapshot }}"` skips when not a snapshot. Mirrors the shared
    /// `evaluate_if_condition` behavior exercised by build / archive / sign
    /// hooks, and tests the same contract for before-publish.
    #[test]
    fn before_publish_hook_if_condition_skip_when_falsy() {
        use anodizer_core::config::{HookEntry, HooksConfig, StructuredHook};
        use anodizer_core::context::ContextOptions;
        use anodizer_core::hooks::BeforePublishStage;

        let mut p = Pipeline::new();
        p.add(Box::new(BeforePublishStage));

        let mut config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        config.before_publish = Some(HooksConfig {
            from_post: false,
            hooks: Some(vec![HookEntry::Structured(StructuredHook {
                cmd: "exit 1".to_string(),
                if_condition: Some("{{ IsSnapshot }}".to_string()),
                ..Default::default()
            })]),
            post: None,
        });
        let mut ctx = anodizer_core::context::Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");
        ctx.template_vars_mut().set("IsSnapshot", "false");
        add_sentinel_archive(&mut ctx);

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        p.run(&mut ctx, &log)
            .expect("falsy `if:` must skip the hook so the exit-1 cmd never spawns");
    }

    /// `output: true` streams stdout to the StageLogger so operators see
    /// hook progress in real time. Verified by capturing tracing output.
    #[test]
    fn before_publish_hook_output_true_streams_logs() {
        use anodizer_core::config::{HookEntry, HooksConfig, StructuredHook};
        use anodizer_core::context::ContextOptions;
        use anodizer_core::hooks::BeforePublishStage;

        let mut p = Pipeline::new();
        p.add(Box::new(BeforePublishStage));

        let mut config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        config.before_publish = Some(HooksConfig {
            from_post: false,
            hooks: Some(vec![HookEntry::Structured(StructuredHook {
                cmd: "echo hello-from-before-publish".to_string(),
                output: Some(true),
                ..Default::default()
            })]),
            post: None,
        });
        let mut ctx = anodizer_core::context::Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");
        add_sentinel_archive(&mut ctx);

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        // The subprocess returns 0 and prints to stdout — the run must succeed.
        // `output: true` plumbing is identical to the shared `run_hooks` path
        // already exercised by `crates/core/src/hooks.rs::tests`; this test
        // holds the call site, and the capture itself is tested there.
        p.run(&mut ctx, &log)
            .expect("echo hook must succeed under before-publish");
    }

    /// Per-hook `env:` propagates to the subprocess. Verified by running a
    /// hook whose cmd asserts `$FOO == bar` — exits non-zero if the env var
    /// is not visible.
    #[test]
    fn before_publish_hook_env_propagates() {
        use anodizer_core::config::{HookEntry, HooksConfig, StructuredHook};
        use anodizer_core::context::ContextOptions;
        use anodizer_core::hooks::BeforePublishStage;

        let mut p = Pipeline::new();
        p.add(Box::new(BeforePublishStage));

        let mut config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("env.log");
        let shell = anodizer_core::test_helpers::shell_script::HookShell::on_this_host();
        config.before_publish = Some(HooksConfig {
            from_post: false,
            hooks: Some(vec![HookEntry::Structured(StructuredHook {
                cmd: append_hook(&format!("FOO={}", shell.var("FOO")), &log_path),
                env: Some(vec!["FOO=bar".to_string()]),
                ..Default::default()
            })]),
            post: None,
        });
        let mut ctx = anodizer_core::context::Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");
        add_sentinel_archive(&mut ctx);

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        p.run(&mut ctx, &log)
            .expect("per-hook env must reach the subprocess");
        let contents = fs::read_to_string(&log_path).expect("log file exists");
        assert_eq!(contents.lines().next(), Some("FOO=bar"), "got {contents:?}");
    }

    /// Shorthand form `before_publish: { hooks: ["echo foo"] }` parses as a
    /// `HookEntry::Simple` (same shape as top-level `before:` / `after:`).
    #[test]
    fn before_publish_string_form_parses() {
        use anodizer_core::config::{Config, HookEntry};

        let yaml = r#"
project_name: myapp
crates:
  - name: myapp
    path: ""
before_publish:
  hooks:
    - "echo foo"
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).expect("parse yaml");
        let hooks = cfg
            .before_publish
            .as_ref()
            .expect("before_publish set")
            .hooks
            .as_ref()
            .expect("hooks set");
        assert_eq!(hooks.len(), 1);
        match &hooks[0] {
            HookEntry::Simple(s) => assert_eq!(s, "echo foo"),
            HookEntry::Structured(h) => panic!("expected Simple, got Structured({:?})", h),
        }
    }

    // before_publish per-artifact iteration

    /// Register N archives, one hook with `artifacts: archive`, and verify
    /// the rendered cmd carried each artifact's `ArtifactPath` exactly once.
    /// The hook writes one line per invocation into a tempfile so the test
    /// can count by reading the file back.
    #[test]
    fn before_publish_runs_per_matching_artifact() {
        use anodizer_core::artifact::{Artifact, ArtifactKind};
        use anodizer_core::config::{
            BeforePublishArtifactFilter, HookEntry, HooksConfig, StructuredHook,
        };
        use anodizer_core::context::ContextOptions;
        use anodizer_core::hooks::BeforePublishStage;
        use std::collections::HashMap;
        use std::path::PathBuf;

        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("hook-invocations.log");

        let mut p = Pipeline::new();
        p.add(Box::new(BeforePublishStage));

        let mut config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        config.before_publish = Some(HooksConfig {
            from_post: false,
            hooks: Some(vec![HookEntry::Structured(StructuredHook {
                cmd: append_hook("{{ ArtifactPath }}", &log_path),
                artifacts: Some(BeforePublishArtifactFilter::Archive),
                ..Default::default()
            })]),
            post: None,
        });
        let mut ctx = anodizer_core::context::Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");

        for i in 0..3 {
            ctx.artifacts.add(Artifact {
                kind: ArtifactKind::Archive,
                path: PathBuf::from(format!("dist/myapp_{i}.tar.gz")),
                name: format!("myapp_{i}.tar.gz"),
                target: Some("x86_64-unknown-linux-gnu".to_string()),
                crate_name: "myapp".to_string(),
                metadata: HashMap::new(),
                size: None,
            });
        }

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        p.run(&mut ctx, &log)
            .expect("per-artifact iteration must succeed");

        let contents = fs::read_to_string(&log_path).expect("log file exists");
        let lines: Vec<&str> = contents.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 3, "hook should run 3 times, got: {lines:?}");
        for i in 0..3 {
            let expected = format!("dist/myapp_{i}.tar.gz");
            assert!(
                lines.iter().any(|l| l == &expected),
                "missing iteration for {expected}; got {lines:?}"
            );
        }
    }

    /// `ids: [a]` restricts iteration to artifacts whose `metadata["id"] == "a"`.
    /// Register two archives with ids `a` and `b`; only `a` should fire.
    #[test]
    fn before_publish_ids_filter_narrows_to_subset() {
        use anodizer_core::artifact::{Artifact, ArtifactKind};
        use anodizer_core::config::{HookEntry, HooksConfig, StructuredHook};
        use anodizer_core::context::ContextOptions;
        use anodizer_core::hooks::BeforePublishStage;
        use std::collections::HashMap;
        use std::path::PathBuf;

        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("ids-filter.log");

        let mut p = Pipeline::new();
        p.add(Box::new(BeforePublishStage));

        let mut config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        config.before_publish = Some(HooksConfig {
            from_post: false,
            hooks: Some(vec![HookEntry::Structured(StructuredHook {
                cmd: append_hook("{{ ArtifactID }}", &log_path),
                ids: Some(vec!["a".to_string()]),
                ..Default::default()
            })]),
            post: None,
        });
        let mut ctx = anodizer_core::context::Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");

        for id in &["a", "b"] {
            let mut meta = HashMap::new();
            meta.insert("id".to_string(), (*id).to_string());
            ctx.artifacts.add(Artifact {
                kind: ArtifactKind::Archive,
                path: PathBuf::from(format!("dist/myapp-{id}.tar.gz")),
                name: format!("myapp-{id}.tar.gz"),
                target: Some("x86_64-unknown-linux-gnu".to_string()),
                crate_name: "myapp".to_string(),
                metadata: meta,
                size: None,
            });
        }

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        p.run(&mut ctx, &log).expect("ids filter must not error");

        let contents = fs::read_to_string(&log_path).expect("log file exists");
        let lines: Vec<&str> = contents.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines, vec!["a"], "only id=a should match; got {lines:?}");
    }

    /// `artifacts: archive` excludes a binary artifact: register one binary
    /// and one archive, then verify only the archive triggered the hook.
    #[test]
    fn before_publish_artifacts_filter_excludes_non_matching_kinds() {
        use anodizer_core::artifact::{Artifact, ArtifactKind};
        use anodizer_core::config::{
            BeforePublishArtifactFilter, HookEntry, HooksConfig, StructuredHook,
        };
        use anodizer_core::context::ContextOptions;
        use anodizer_core::hooks::BeforePublishStage;
        use std::collections::HashMap;
        use std::path::PathBuf;

        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("kind-filter.log");

        let mut p = Pipeline::new();
        p.add(Box::new(BeforePublishStage));

        let mut config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        config.before_publish = Some(HooksConfig {
            from_post: false,
            hooks: Some(vec![HookEntry::Structured(StructuredHook {
                cmd: append_hook("{{ ArtifactKind }}={{ ArtifactName }}", &log_path),
                artifacts: Some(BeforePublishArtifactFilter::Archive),
                ..Default::default()
            })]),
            post: None,
        });
        let mut ctx = anodizer_core::context::Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");

        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            path: PathBuf::from("dist/myapp"),
            name: "myapp".to_string(),
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            crate_name: "myapp".to_string(),
            metadata: HashMap::new(),
            size: None,
        });
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            path: PathBuf::from("dist/myapp.tar.gz"),
            name: "myapp.tar.gz".to_string(),
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            crate_name: "myapp".to_string(),
            metadata: HashMap::new(),
            size: None,
        });

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        p.run(&mut ctx, &log)
            .expect("archive filter must not error");

        let contents = fs::read_to_string(&log_path).expect("log file exists");
        let lines: Vec<&str> = contents.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(
            lines,
            vec!["archive=myapp.tar.gz"],
            "archive filter must skip binary; got {lines:?}"
        );
    }

    /// Per-artifact template variables (`ArtifactPath`, `ArtifactName`,
    /// `ArtifactExt`, `Os`, `Arch`) all render correctly for each
    /// iteration.
    #[test]
    fn before_publish_template_artifact_vars_bound() {
        use anodizer_core::artifact::{Artifact, ArtifactKind};
        use anodizer_core::config::{HookEntry, HooksConfig, StructuredHook};
        use anodizer_core::context::ContextOptions;
        use anodizer_core::hooks::BeforePublishStage;
        use std::collections::HashMap;
        use std::path::PathBuf;

        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("vars.log");

        let mut p = Pipeline::new();
        p.add(Box::new(BeforePublishStage));

        let mut config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        // Each `{{ Var }}` renders to a token; the cmd writes them
        // space-separated onto one line. The pipe character is
        // deliberately avoided (it has shell meaning under both shells).
        config.before_publish = Some(HooksConfig {
            from_post: false,
            hooks: Some(vec![HookEntry::Structured(StructuredHook {
                cmd: append_hook(
                    "{{ ArtifactPath }} {{ ArtifactName }} {{ ArtifactExt }} {{ Os }} {{ Arch }}",
                    &log_path,
                ),
                ..Default::default()
            })]),
            post: None,
        });
        let mut ctx = anodizer_core::context::Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");

        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            path: PathBuf::from("dist/myapp_linux_amd64.tar.gz"),
            name: "myapp_linux_amd64.tar.gz".to_string(),
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            crate_name: "myapp".to_string(),
            metadata: HashMap::new(),
            size: None,
        });

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        p.run(&mut ctx, &log)
            .expect("template-vars hook must succeed");

        let contents = fs::read_to_string(&log_path).expect("log file exists");
        let line = contents.lines().next().expect("at least one line").trim();
        assert_eq!(
            line, "dist/myapp_linux_amd64.tar.gz myapp_linux_amd64.tar.gz .tar.gz linux amd64",
            "all per-artifact template vars must bind; got {line:?}"
        );
    }

    /// A hook command that exits non-zero on the second artifact aborts the
    /// pipeline so the publish stage never dispatches. The cmd appends one
    /// line per invocation and exits 1 on the second artifact.
    #[test]
    fn before_publish_failure_on_any_artifact_aborts_release() {
        use anodizer_core::artifact::{Artifact, ArtifactKind};
        use anodizer_core::config::{HookEntry, HooksConfig, StructuredHook};
        use anodizer_core::context::ContextOptions;
        use anodizer_core::hooks::BeforePublishStage;
        use std::collections::HashMap;
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct RecordingStage(Arc<AtomicBool>);
        impl anodizer_core::stage::Stage for RecordingStage {
            fn name(&self) -> &str {
                "publish"
            }
            fn run(&self, _ctx: &mut anodizer_core::context::Context) -> anyhow::Result<()> {
                self.0.store(true, Ordering::SeqCst);
                Ok(())
            }
        }

        let publish_ran = Arc::new(AtomicBool::new(false));
        let tmp = TempDir::new().unwrap();
        let counter_path = tmp.path().join("counter");

        let mut p = Pipeline::new();
        p.add(Box::new(BeforePublishStage));
        p.add(Box::new(RecordingStage(publish_ran.clone())));

        let mut config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        let shell = anodizer_core::test_helpers::shell_script::HookShell::on_this_host();
        let cmd = format!(
            "{}\n{{{{ if eq .ArtifactName \"myapp_1.tar.gz\" }}}}{}{{{{ end }}}}",
            shell.append_line("{{ ArtifactName }}", &counter_path),
            shell.fail(""),
        );
        config.before_publish = Some(HooksConfig {
            from_post: false,
            hooks: Some(vec![HookEntry::Structured(StructuredHook {
                cmd,
                ..Default::default()
            })]),
            post: None,
        });
        let mut ctx = anodizer_core::context::Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");

        for i in 0..3 {
            ctx.artifacts.add(Artifact {
                kind: ArtifactKind::Archive,
                path: PathBuf::from(format!("dist/myapp_{i}.tar.gz")),
                name: format!("myapp_{i}.tar.gz"),
                target: Some("x86_64-unknown-linux-gnu".to_string()),
                crate_name: "myapp".to_string(),
                metadata: HashMap::new(),
                size: None,
            });
        }

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        let result = p.run(&mut ctx, &log);
        assert!(
            result.is_err(),
            "hook failure on any artifact must abort the pipeline",
        );
        assert!(
            !publish_ran.load(Ordering::SeqCst),
            "publish stage must NOT run after a mid-iteration hook failure",
        );
        let count = fs::read_to_string(&counter_path)
            .map(|s| s.lines().count())
            .unwrap_or(0);
        assert_eq!(
            count, 2,
            "hook should have run exactly twice before aborting; got {count}",
        );
    }

    /// Omitting `artifacts:` is equivalent to `all`: the hook fires against
    /// every registered artifact regardless of kind.
    #[test]
    fn before_publish_artifacts_all_default_matches_everything() {
        use anodizer_core::artifact::{Artifact, ArtifactKind};
        use anodizer_core::config::{HookEntry, HooksConfig, StructuredHook};
        use anodizer_core::context::ContextOptions;
        use anodizer_core::hooks::BeforePublishStage;
        use std::collections::HashMap;
        use std::path::PathBuf;

        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("default-all.log");

        let mut p = Pipeline::new();
        p.add(Box::new(BeforePublishStage));

        let mut config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        config.before_publish = Some(HooksConfig {
            from_post: false,
            hooks: Some(vec![HookEntry::Structured(StructuredHook {
                cmd: append_hook("{{ ArtifactKind }}", &log_path),
                ..Default::default()
            })]),
            post: None,
        });
        let mut ctx = anodizer_core::context::Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");

        let kinds = [
            ArtifactKind::Binary,
            ArtifactKind::Archive,
            ArtifactKind::Checksum,
            ArtifactKind::Sbom,
        ];
        for (i, kind) in kinds.iter().enumerate() {
            ctx.artifacts.add(Artifact {
                kind: *kind,
                path: PathBuf::from(format!("dist/a{i}")),
                name: format!("a{i}"),
                target: None,
                crate_name: "myapp".to_string(),
                metadata: HashMap::new(),
                size: None,
            });
        }

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        p.run(&mut ctx, &log)
            .expect("default-all filter must fire for every artifact");

        let contents = fs::read_to_string(&log_path).expect("log file exists");
        let mut lines: Vec<&str> = contents.lines().filter(|l| !l.is_empty()).collect();
        lines.sort();
        assert_eq!(
            lines,
            vec!["archive", "binary", "checksum", "sbom"],
            "default (artifacts: all) must match every kind; got {lines:?}"
        );
    }

    // Pipeline-level emit_summary contract.
    //
    // Pipeline::run must ALWAYS invoke `emit_summary` (regardless of
    // whether `AnnounceStage::run` was reached). The unit tests in
    // `stage-announce` test the stage-side contract; this test checks the
    // pipeline-side contract — specifically that `--skip=announce`
    // doesn't drop `--summary-json`.

    /// A `Stage` that always returns `Err`. Tests the "emit_summary
    /// fires even on inner-fn Err" half of `Pipeline::run`'s contract.
    /// Kept private to the test module.
    struct AlwaysFailStage;
    impl anodizer_core::stage::Stage for AlwaysFailStage {
        fn name(&self) -> &str {
            "always-fail"
        }
        fn run(&self, _ctx: &mut anodizer_core::context::Context) -> anyhow::Result<()> {
            anyhow::bail!("synthetic stage failure for the I-3 test")
        }
    }

    #[test]
    fn pipeline_emits_summary_even_when_inner_stage_returns_err() {
        // The inner-fn scope-guard shape in `Pipeline::run` must
        // invoke `emit_summary` on Err too, not just on Ok. Without
        // this test, only the doc line stated the contract; this
        // puts a bisectable pass/fail signal on the Err path.
        use anodizer_core::context::ContextOptions;

        let tmp = TempDir::new().expect("tempdir");
        let summary_path = tmp.path().join("summary.json");

        let mut p = Pipeline::new();
        p.add(Box::new(AlwaysFailStage));

        let opts = ContextOptions {
            summary_json_path: Some(summary_path.clone()),
            ..ContextOptions::default()
        };
        let config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        let mut ctx = anodizer_core::context::Context::new(config, opts);
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");
        ctx.publish_report = Some(anodizer_core::publish_report::PublishReport::default());

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        let result = p.run(&mut ctx, &log);

        assert!(
            result.is_err(),
            "pipeline must propagate the stage's Err verbatim",
        );
        assert!(
            summary_path.exists(),
            "summary.json must be written even when the inner pipeline body returns Err",
        );
    }

    #[test]
    fn pipeline_writes_default_summary_with_publish_state_on_post_publish_failure() {
        // The 2026-06-11 v0.8.0 incident: `release --publish-only` ran
        // every publisher to success, then the verify-release stage
        // failed — and NO summary.json reached disk because nothing
        // passed `--summary-json`. CI then had no machine-readable
        // publish state and rolled back a fully-published release.
        // Without an explicit path, a failing pipeline
        // still writes `<dist>/run-<id>/summary.json` carrying the
        // per-publisher outcomes and the top-level publish counts.
        use anodizer_core::context::ContextOptions;
        use anodizer_core::publish_report::{
            PublishReport, PublisherGroup, PublisherOutcome, PublisherResult,
        };

        struct FailingVerifyStage;
        impl anodizer_core::stage::Stage for FailingVerifyStage {
            fn name(&self) -> &str {
                "verify-release"
            }
            fn run(&self, ctx: &mut anodizer_core::context::Context) -> anyhow::Result<()> {
                // Mirror the real stage: stamp the verdict BEFORE bailing so
                // the pipeline-end summary records it.
                ctx.verify_release = Some(anodizer_core::VerifyReleaseSummary {
                    issues: vec!["install smoke-test failed for crate 'myapp'".to_string()],
                    warnings: Vec::new(),
                });
                anyhow::bail!("post-publish verification found issues")
            }
        }

        let mut p = Pipeline::new();
        p.add(Box::new(FailingVerifyStage));

        let config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        let mut ctx = anodizer_core::context::Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");
        let mut report = PublishReport::default();
        report.results.push(PublisherResult {
            name: "cargo".to_string(),
            group: PublisherGroup::Submitter,
            required: true,
            outcome: PublisherOutcome::Succeeded,
            evidence: None,
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        });
        ctx.publish_report = Some(report);

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        let result = p.run(&mut ctx, &log);
        assert!(result.is_err(), "verify-release failure must propagate");

        // No git info in the fixture → derive_run_id falls back to "local".
        let summary_path = ctx.config.dist.join("run-local").join("summary.json");
        assert!(
            summary_path.exists(),
            "default <dist>/run-<id>/summary.json must be written on stage failure"
        );
        let parsed: anodizer_stage_publish::run_summary::RunSummary =
            serde_json::from_str(&fs::read_to_string(&summary_path).expect("read summary"))
                .expect("parse summary");
        assert_eq!(parsed.publishers_succeeded, 1);
        assert_eq!(parsed.publishers_failed, 0);
        assert_eq!(parsed.results.len(), 1);
        assert_eq!(parsed.results[0].status, "succeeded");
        assert!(
            parsed.irreversibly_published,
            "a Submitter (cargo) that published must mark the version burned"
        );
        // The publish succeeded, but verify-release failed: the summary must
        // record the defect on its own axis (not a false all-passing).
        let vr = parsed
            .verify_release
            .expect("a failing verify-release stage must record its verdict");
        assert!(!vr.passed, "verify-release defect => passed == false");
        assert_eq!(vr.issue_count, 1);
    }

    #[test]
    fn pipeline_writes_default_summary_on_release_stage_failure_before_publish() {
        // The 2026-06-11 v0.9.0 incident: the RELEASE stage failed on an
        // asset upload AFTER the GitHub release was created, the publish
        // stage never ran (publish_report = None), and no summary.json
        // reached disk — CI's "Upload run summary" step found nothing
        // and recovery had no machine-readable state. Any
        // real (non-snapshot) pipeline failure after tag resolution
        // writes the default summary, carrying the tag, an EMPTY
        // publisher table, and irreversibly_published: false.
        use anodizer_core::context::ContextOptions;

        struct FailingReleaseStage;
        impl anodizer_core::stage::Stage for FailingReleaseStage {
            fn name(&self) -> &str {
                "release"
            }
            fn run(&self, _ctx: &mut anodizer_core::context::Context) -> anyhow::Result<()> {
                anyhow::bail!("release: upload artifact 'x.tar.zst.sha256' to release 'v9.9.9'")
            }
        }

        let mut p = Pipeline::new();
        p.add(Box::new(FailingReleaseStage));

        let config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        let mut ctx = anodizer_core::context::Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");
        // The release stage failed before publish: NO publish_report.
        assert!(ctx.publish_report.is_none());

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        let result = p.run(&mut ctx, &log);
        assert!(result.is_err(), "release-stage failure must propagate");

        // No git info in the fixture → derive_run_id falls back to "local".
        let summary_path = ctx.config.dist.join("run-local").join("summary.json");
        assert!(
            summary_path.exists(),
            "default summary.json must be written on a pre-publish stage failure"
        );
        let parsed: anodizer_stage_publish::run_summary::RunSummary =
            serde_json::from_str(&fs::read_to_string(&summary_path).expect("read summary"))
                .expect("parse summary");
        assert_eq!(parsed.tag, "v9.9.9-test", "summary must carry the tag");
        assert!(
            parsed.results.is_empty(),
            "publish never ran -> empty publisher table"
        );
        assert_eq!(parsed.publishers_succeeded, 0);
        assert_eq!(parsed.publishers_failed, 0);
        assert!(
            !parsed.irreversibly_published,
            "nothing published -> recovery may roll back safely"
        );
    }

    #[test]
    fn pipeline_emits_summary_when_announce_is_skipped_via_skip_flag() {
        use anodizer_core::context::ContextOptions;
        use anodizer_stage_announce::AnnounceStage;

        let tmp = TempDir::new().expect("tempdir");
        let summary_path = tmp.path().join("summary.json");

        // Build a pipeline whose only stage is AnnounceStage and skip
        // it via `--skip=announce`. The summary still reaches disk
        // because Pipeline::run owns emit_summary and invokes it after
        // the stage loop, regardless of whether the stage ran.
        let mut p = Pipeline::new();
        p.add(Box::new(AnnounceStage));

        let opts = ContextOptions {
            summary_json_path: Some(summary_path.clone()),
            skip_stages: vec!["announce".to_string()],
            ..ContextOptions::default()
        };
        let config = anodizer_core::config::Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        let mut ctx = anodizer_core::context::Context::new(config, opts);
        ctx.template_vars_mut().set("Tag", "v9.9.9-test");
        ctx.publish_report = Some(anodizer_core::publish_report::PublishReport::default());

        let _dist_guard = isolate_dist(&mut ctx);
        let log = ctx.logger("pipeline-test");
        p.run(&mut ctx, &log).expect("pipeline run");

        // The stage was skipped — but the summary must STILL be written.
        // Regression: an earlier shape put emit_summary inside
        // AnnounceStage::run, where a skipped stage never reached it.
        // Pipeline must own emit_summary so operator-skip can't suppress
        // the summary side-effect.
        assert!(
            summary_path.exists(),
            "summary.json must be written even when announce is operator-skipped",
        );
    }

    // The crate `before` stage sits at the head of every pipeline whose run
    // also runs the root `before:` lane and builds or packages (release,
    // split, merge). No pipeline carries an `after` stage: the after lanes
    // run once the run's custom publishers and required-failure gate are
    // through (`release::finish_release`, the publish-only and announce-only
    // runs).

    #[test]
    fn release_pipeline_has_the_crate_before_lane_at_its_head() {
        let p = build_release_pipeline();
        let names = p.stage_names();
        let before = idx(&names, "before", "build_release_pipeline");
        let build = idx(&names, "build", "build_release_pipeline");
        assert_eq!(before, 0, "before must be the head stage; got {names:?}");
        assert!(before < build, "before must precede build; got {names:?}");
    }

    #[test]
    fn split_and_merge_pipelines_carry_the_crate_before_lane_and_no_after_lane() {
        let split_p = build_split_pipeline();
        let split = split_p.stage_names();
        assert_eq!(
            split,
            vec!["before", "build", "upx"],
            "a split shard runs the crate before lane, then builds"
        );
        let merge_p = build_merge_pipeline();
        let merge = merge_p.stage_names();
        assert_eq!(merge.first().copied(), Some("before"), "got {merge:?}");
        assert_eq!(
            merge.iter().filter(|n| **n == "before").count(),
            1,
            "merge carries the crate before lane once; got {merge:?}"
        );
        assert!(
            !merge.contains(&"after"),
            "the after lanes run outside the pipeline, after the required-failure gate; got {merge:?}"
        );
        let release_p = build_release_pipeline();
        let release = release_p.stage_names();
        assert!(
            !release.contains(&"after"),
            "the after lanes run outside the pipeline, after the required-failure gate; got {release:?}"
        );
    }

    #[test]
    fn publish_only_and_publish_pipelines_omit_the_crate_lane_stages() {
        // A publish-only run builds nothing, so it runs no `before` lane, and
        // no pipeline carries the after lanes.
        for (name, names) in [
            (
                "build_publish_only_pipeline",
                build_publish_only_pipeline().stage_names(),
            ),
            (
                "build_publish_pipeline",
                build_publish_pipeline().stage_names(),
            ),
        ] {
            assert!(
                !names.contains(&"before") && !names.contains(&"after"),
                "{name} must not contain before/after crate stages; got {names:?}"
            );
        }
    }
}
