//! Cryptographic signing of built artifacts — the `signs:`, `binary_signs:`
//! and `docker_signs:` configuration blocks.
//!
//! Where the stage's work lives: `helpers` (artifact selection, signature
//! paths, argv/stdin resolution), `process` (the shared sign fan-out —
//! `process/sign_configs.rs` drives one config's jobs, `process/cosign.rs`
//! classifies and hardens cosign argv, `process/authenticode.rs` the Windows
//! signer), `docker_render` (every image's argv and env, rendered before any
//! signing starts), `verify` (post-sign verification modes) and
//! `verify_assets` (release-time re-verification), `keyload` (keyed
//! public-key derivation), `expected` (the signature assets a config
//! promises) and `tuf_cache` (the keyless cosign host lock).
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use anodizer_core::run::RecordedCommand as _;
use std::io::Write;
use std::process::Stdio;

use anyhow::{Context as _, Result, bail};

use anodizer_core::artifact::ArtifactKind;
use anodizer_core::context::Context;
use anodizer_core::stage::Stage;

mod asset_names;
mod docker_render;
mod expected;
mod helpers;
mod keyload;
mod process;
mod tuf_cache;
mod verify;
mod verify_assets;

pub use expected::expected_signature_assets;
pub use helpers::{
    VALID_SIGN_ARTIFACT_FILTERS, sign_filters_can_overlap, sign_outputs_are_one_file,
};
pub use keyload::{COSIGN_PUBLIC_KEY_TIMEOUT, CosignKeyLoad, verify_cosign_key_loads};
pub use verify_assets::{
    PublishedSignatureSource, SignatureCryptoOutcome, SignatureVerification,
    verify_signature_assets,
};

use docker_render::{RenderedImageSign, render_image_signs, set_image_template_vars};
use helpers::{default_sign_cmd, prepare_stdin_from, validate_sign_config_ids};
use process::{ArtifactFilter, process_sign_configs};

/// Publishers that consume the sign stage's detached signature / certificate
/// artifacts in publish-only mode.
///
/// `github-release` and `blob` upload them via `release_uploadable_kinds`;
/// `artifactory` and `uploads` upload them when an entry sets
/// `signature: true`. The sign loops self-skip only when EVERY one of these is
/// deselected (see [`signs_fully_deselected`]), so a selected signature
/// consumer can never be starved of the sidecars it was configured to publish.
/// `binary_signs:` output hangs off the same list: a binary signature is an
/// ordinary release asset, so the publishers that read it are the publishers
/// that read a `signs:` sidecar. This is the single source of truth shared by the
/// runtime ([`SignStage::run`]) and `anodizer preflight`; adding or removing
/// a consumer is a one-line edit here that both sites pick up.
pub fn signs_consumers() -> &'static [&'static str] {
    &["github-release", "blob", "artifactory", "uploads"]
}

/// True when no selected publisher consumes signature output, so both sign
/// loops have no downstream sink and can be skipped.
///
/// An empty `--publishers` allowlist deselects nothing, so this returns
/// `false` (the loop runs); it returns `true` only when EVERY built-in
/// publisher in [`signs_consumers`] is deselected AND no *selected* custom
/// publisher (`config.publishers`) opts into signature uploads
/// (`signature: true`). A custom publisher with `signature: true` is a fifth
/// kind of `signs:` consumer — one with a user-defined name that cannot live
/// in the static [`signs_consumers`] list — so targeting it
/// (`--publishers my-cdn`) must keep `signs:` alive even though every built-in
/// consumer is deselected. A nameless custom entry resolves to its index label
/// for the deselection check, matching `select_custom_publishers`.
pub fn signs_fully_deselected(ctx: &Context) -> bool {
    // The determinism harness skips every publisher by construction and
    // signs with ephemeral keys precisely to exercise this stage, so the
    // consumer gate must not turn the harness into a run that never signs.
    if ctx.in_determinism_harness() {
        return false;
    }
    let builtins_deselected = signs_consumers()
        .iter()
        .all(|p| ctx.publisher_deselected(p));
    if !builtins_deselected {
        return false;
    }
    let custom_signature_selected = ctx
        .config
        .publishers
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .enumerate()
        .any(|(i, p)| {
            p.signature == Some(true) && {
                let name = p.name.clone().unwrap_or_else(|| format!("publisher[{i}]"));
                !ctx.publisher_deselected(&name)
            }
        });
    !custom_signature_selected
}

/// Re-sign every combined `checksums.txt` after the release stage's
/// `anodizer_stage_checksum::refresh_combined_checksums` rewrote it.
///
/// The pipeline signs `checksums.txt` in the sign stage, but the
/// github-release publisher later rewrites it — to fold in artifacts produced
/// at publish time (e.g. docker `.digest` files) — immediately before upload.
/// Nothing re-signs after that rewrite, so the uploaded `checksums.txt.sig`
/// certifies the PRE-refresh bytes while the uploaded `checksums.txt` is the
/// POST-refresh bytes: `gpg --verify` / `cosign verify-blob` fails BAD, and the
/// verify-release crypto gate then blocks the one-way-door submitters
/// (winget/aur). This restores the invariant that the uploaded `checksums.txt`
/// bytes are exactly the bytes its `.sig` signs.
///
/// Re-runs the SAME per-config signing the sign stage would (via
/// `process_sign_configs` restricted to combined-checksum artifacts, reusing
/// the identical key-loading and signer invocation), overwriting each stale
/// `.sig`/`.pem` in place. In per-crate / lockstep layouts every crate's own
/// combined checksum is re-signed, because the match loop scans the whole
/// artifact registry.
///
/// No-ops (returns `Ok(())` without spawning a signer) when:
/// - `dry_run` is set,
/// - every `signs:` signature consumer is deselected (the sign stage produced
///   no signatures, so nothing is stale), or
/// - no `signs:` config selects checksums (`artifacts: checksum` / `all` /
///   `any`) — checksum signing was never configured.
pub fn resign_combined_checksums(ctx: &mut Context, dry_run: bool) -> Result<()> {
    if dry_run {
        return Ok(());
    }
    // Same consumer gate the sign stage applies: with no selected publisher
    // consuming signature sidecars, the sign stage signed nothing, so there is
    // no stale signature to refresh.
    if signs_fully_deselected(ctx) {
        return Ok(());
    }
    // Fast no-op when nothing signs checksums, so a checksum-free config never
    // pays for a "sign" logger, id validation, or a skip-record pass.
    let signs_checksums = ctx.config.signs.iter().any(|c| {
        matches!(
            c.resolved_artifacts(anodizer_core::config::SignConfig::DEFAULT_ARTIFACTS),
            "checksum" | "all" | "any"
        )
    });
    if !signs_checksums {
        return Ok(());
    }

    let log = ctx.logger("sign");
    validate_sign_config_ids(&ctx.config.signs, "sign", "signs")?;
    let sign_configs = ctx.config.signs.clone();
    process_sign_configs(
        &sign_configs,
        ctx,
        &log,
        ArtifactFilter::CombinedChecksumOnly,
        "sign",
    )?;
    // Signatures are overwritten in place, so the registry paths are unchanged;
    // refresh the template var anyway to match the sign stage's contract.
    ctx.refresh_artifacts_var();
    Ok(())
}

/// Sign stage: signs artifacts using GPG, cosign, or other signing tools.
///
/// Calls `ctx.refresh_artifacts_var()` after all signing completes, matching
/// the artifact registry is refreshed. This ensures newly-added signature
/// and certificate artifacts are visible to downstream stages.
pub struct SignStage;

/// Binary-only signing stage used by `anodizer build`. Selects the
/// `sign.BinaryPipe` — runs the `binary_signs` loop but skips the generic
/// `signs` loop, which at build-time would see only binaries anyway but
/// with the wrong semantics (a user with `signs: [{artifacts: all}]`
/// doesn't expect signing to happen during `anodizer build`).
pub struct BinarySignStage;

impl Stage for BinarySignStage {
    fn name(&self) -> &str {
        "binary-sign"
    }

    fn run(&self, ctx: &mut Context) -> Result<()> {
        let log = ctx.logger("binary-sign");
        // Validate binary_signs IDs — same check SignStage does.
        validate_sign_config_ids(&ctx.config.binary_signs, "binary-sign", "binary_signs")?;
        let binary_sign_configs = ctx.config.binary_signs.clone();
        // Attribute cosign's transient-failure backoff to the binary-sign
        // scope. Without an active scope a flaky Fulcio/Rekor endpoint's wait
        // ends up in the retry summary's "(unattributed)" bucket, so the operator
        // sees the total but not which stage stalled.
        let _retry_scope = anodizer_core::retry::RetryScope::enter(self.name());
        process_sign_configs(
            &binary_sign_configs,
            ctx,
            &log,
            ArtifactFilter::BinaryOnly,
            "binary-sign",
        )?;
        ctx.refresh_artifacts_var();
        Ok(())
    }
}

impl Stage for SignStage {
    fn name(&self) -> &str {
        "sign"
    }

    fn run(&self, ctx: &mut Context) -> Result<()> {
        let log = ctx.logger("sign");

        // Validate sign config IDs (uniqueness + reserved-label collision).
        validate_sign_config_ids(&ctx.config.signs, "sign", "signs")?;
        validate_sign_config_ids(&ctx.config.binary_signs, "binary-sign", "binary_signs")?;

        // Attribute cosign's transient-failure backoff to the sign scope.
        // Without an active scope a flaky Fulcio/Rekor endpoint's wait ends up in
        // the retry summary's "(unattributed)" bucket, so the operator sees the
        // total but not which stage stalled.
        let _retry_scope = anodizer_core::retry::RetryScope::enter(self.name());

        //
        // Consumer-selection gate. `sign` is a PREP stage with no publisher role, so
        // it has no `--publishers` identity of its own. Both slices produce
        // detached signatures and certificates that upload as release assets,
        // and the publishers that read them are `signs_consumers()`. When
        // EVERY one of those is deselected (e.g. `--publishers npm`), no
        // selected publisher will ever read the output, so producing it would
        // demand cosign/GPG material a publisher-scoped runner does not carry
        // for no downstream effect. The consumer set is the single source of
        // truth in `signs_consumers()`, so the runtime gate and the preflight
        // gate can never diverge. An EMPTY allowlist deselects nothing, so the
        // main release job still signs.
        if signs_fully_deselected(ctx) {
            if !ctx.config.signs.is_empty() || !ctx.config.binary_signs.is_empty() {
                log.status(&format!(
                    "skipped signs — every consumer ({}) is deselected",
                    signs_consumers().join(" / "),
                ));
            }
            ctx.refresh_artifacts_var();
            return Ok(());
        }

        let sign_configs = ctx.config.signs.clone();
        process_sign_configs(&sign_configs, ctx, &log, ArtifactFilter::FromConfig, "sign")?;

        //
        // A binary that is not on disk — the publish-only case, where the
        // preserved dist carries the release assets but not the raw cargo
        // output — drops out inside `process_sign_configs`, which records the
        // config's skip and hands the signer nothing.
        let binary_sign_configs = ctx.config.binary_signs.clone();
        process_sign_configs(
            &binary_sign_configs,
            ctx,
            &log,
            ArtifactFilter::BinaryOnly,
            "binary-sign",
        )?;

        // Refresh the artifacts template variable so newly-added signatures
        // and certificates are visible to downstream stages (matching
        // refresh the artifact registry).
        ctx.refresh_artifacts_var();
        Ok(())
    }
}

/// Pipeline stage for signing Docker images via `docker_signs` config.
/// Must run after `DockerStage` so Docker image artifacts are present.
pub struct DockerSignStage;

impl Stage for DockerSignStage {
    fn name(&self) -> &str {
        "docker-sign"
    }

    fn run(&self, ctx: &mut Context) -> Result<()> {
        let log = ctx.logger("docker-sign");

        // Operator-selection gate. DockerSignStage runs `cosign sign` and
        // PUSHES signatures to the OCI registry (an external, irreversible
        // publish) but runs as a pipeline stage OUTSIDE the trait-based
        // dispatch chokepoint, so the uniform `--skip` / `--publishers` filter
        // does not reach it. Consult `publisher_deselected("docker-sign")` so
        // an operator who ran `--publishers cargo` (or `--skip=docker-sign`)
        // does NOT push signatures. Like its other skip paths, docker-sign
        // records no `publish_report` row — but the skip is never silent.
        if ctx.publisher_deselected("docker-sign") {
            ctx.report_deselected(&log, "docker-sign");
            return Ok(());
        }

        // Attribute cosign's transient-failure backoff to the docker-sign
        // scope. Without an active scope a flaky registry or Rekor endpoint's
        // wait ends up in the retry summary's "(unattributed)" bucket, so the
        // operator sees the total but not which stage stalled.
        let _retry_scope = anodizer_core::retry::RetryScope::enter(self.name());

        if let Some(docker_signs) = ctx.config.docker_signs.clone() {
            // Validate docker_signs IDs are unique.
            {
                let mut seen_docker = std::collections::HashSet::new();
                for cfg in &docker_signs {
                    let id = cfg.resolved_id();
                    if !seen_docker.insert(id.to_string()) {
                        anyhow::bail!("found 2 docker_signs with the ID '{}'", id);
                    }
                    crate::helpers::refuse_positional_id(
                        cfg.id.as_deref(),
                        "docker-sign",
                        "docker_signs",
                    )?;
                }
            }

            for (sign_index, docker_sign_cfg) in docker_signs.iter().enumerate() {
                let sign_id = &crate::helpers::entry_label(
                    "docker-sign",
                    sign_index,
                    docker_sign_cfg.id.as_deref(),
                );

                // Evaluate the `if` conditional template for docker signs.
                // Hard-fail on render error: silent skip would ship unsigned
                // images.
                let proceed = crate::helpers::if_gate_admits_config(
                    ctx,
                    docker_sign_cfg.if_condition.as_deref(),
                    &format!("docker-sign '{sign_id}'"),
                )?;
                if !proceed {
                    let reason = "`if` condition evaluated falsy".to_string();
                    log.verbose(&format!(
                        "skipped docker-sign config '{}' — {}",
                        sign_id, reason
                    ));
                    ctx.remember_skip("docker-sign", sign_id, &reason);
                    continue;
                }

                let cmd = docker_sign_cfg.resolved_cmd().to_string();
                // The config's template argv. Every decision about the
                // signer — the harness skip, the verification mode, the
                // host TUF lock — is taken on the RENDERED per-image argv
                // below, and none on these template strings: a `--key` can
                // arrive through a template.
                let args = docker_sign_cfg.resolved_args();

                let docker_filter = docker_sign_cfg.resolved_artifacts();

                if docker_filter == "none" {
                    log.verbose(&format!(
                        "skipped docker-sign config '{}' — `artifacts: none`",
                        sign_id
                    ));
                    ctx.remember_skip("docker-sign", sign_id, "artifacts: none");
                    continue;
                }

                // Collect docker artifacts based on the filter mode.
                // DockerImageV2 is included in all filter modes:
                // "images" → DockerImage + DockerImageV2
                // "manifests" → DockerManifest + DockerImageV2
                // "all" → DockerImage + DockerManifest + DockerImageV2
                // "" (default) → DockerImageV2 only
                // "none" → nothing (handled above)
                let docker_artifacts: Vec<_> = match docker_filter {
                    "images" => {
                        let mut arts = ctx.artifacts.by_kind(ArtifactKind::DockerImage);
                        arts.extend(ctx.artifacts.by_kind(ArtifactKind::DockerImageV2));
                        arts
                    }
                    "" => ctx.artifacts.by_kind(ArtifactKind::DockerImageV2),
                    "manifests" => {
                        let mut arts = ctx.artifacts.by_kind(ArtifactKind::DockerManifest);
                        arts.extend(ctx.artifacts.by_kind(ArtifactKind::DockerImageV2));
                        arts
                    }
                    "all" => {
                        let mut arts = ctx.artifacts.by_kind(ArtifactKind::DockerImage);
                        arts.extend(ctx.artifacts.by_kind(ArtifactKind::DockerManifest));
                        arts.extend(ctx.artifacts.by_kind(ArtifactKind::DockerImageV2));
                        arts
                    }
                    other => bail!(
                        "docker_signs[{}]: unknown artifacts filter {:?} (expected one of: {})",
                        sign_index,
                        other,
                        anodizer_core::config::DockerSignConfig::artifact_filters_phrase()
                    ),
                };

                let pre_ids = docker_artifacts.len();
                let mut image_paths: Vec<docker_render::ImageEntry> = Vec::new();
                let mut gated_crates: Vec<String> = Vec::new();
                let mut gated_images = 0usize;
                for a in docker_artifacts {
                    if !crate::helpers::sign_ids_match(&a.metadata, docker_sign_cfg.ids.as_ref()) {
                        continue;
                    }
                    if !crate::helpers::if_gate_admits_crate(
                        ctx,
                        docker_sign_cfg.if_condition.as_deref(),
                        &a.crate_name,
                    )? {
                        gated_images += 1;
                        if !gated_crates.contains(&a.crate_name) {
                            gated_crates.push(a.crate_name.clone());
                        }
                        continue;
                    }
                    image_paths.push((a.path.clone(), a.metadata.clone(), a.crate_name.clone()));
                }
                for crate_name in &gated_crates {
                    log.verbose(&format!(
                        "skipped docker-sign config '{sign_id}' for crate '{crate_name}' — `if` condition evaluated falsy"
                    ));
                }

                if anodizer_core::artifact::ids_filter_eliminated_all(
                    docker_sign_cfg.ids.as_deref(),
                    pre_ids,
                    image_paths.len() + gated_images,
                ) {
                    log.warn(&format!(
                        "filter{} on docker-sign config '{}' matched no docker \
                         artifacts — this config will sign NOTHING",
                        anodizer_core::target::ids_clause(docker_sign_cfg.ids.as_deref()),
                        sign_id
                    ));
                }

                // Every image's argv and env, rendered before anything is
                // spawned; `None` is the harness skip for keyless cosign.
                let Some(per_image) = render_image_signs(
                    ctx,
                    &log,
                    docker_sign_cfg,
                    sign_id,
                    &cmd,
                    &args,
                    &image_paths,
                )?
                else {
                    let reason = crate::process::KEYLESS_COSIGN_HARNESS_SKIP.to_string();
                    log.verbose(&format!(
                        "skipped docker-sign config '{}' — {}",
                        sign_id, reason
                    ));
                    ctx.remember_skip("docker-sign", sign_id, &reason);
                    continue;
                };

                // Resolve post-sign verification once per config, from the
                // argv the first image will actually spawn: the flags that
                // classify a signer (`--key`, `--tlog-upload`) render
                // identically for every image of one config, and a `--key`
                // supplied through a template is visible only in the
                // rendered form. With no image nothing is spawned, and the
                // config-level render — the same one the harness skip is
                // classified from — stands in, so one config is never
                // classified two ways. Docker
                // signatures are registry-attached, so verification is
                // `cosign verify` against the registry the sign just pushed
                // to — the network path is already proven reachable at that
                // point. Keyed configs derive the public key once here, the
                // same way the detached path does, under the first image's
                // rendered env so `env://VAR` refs resolve the same way.
                let config_level_args: Vec<String>;
                let classified_args: &[String] = match per_image.first() {
                    Some(image) => &image.argv,
                    None => {
                        config_level_args =
                            crate::process::render_args_without_artifact(&args, ctx);
                        &config_level_args
                    }
                };
                let docker_verify_mode = crate::verify::resolve_config_verify_mode(
                    docker_sign_cfg.verify.as_ref(),
                    &cmd,
                    classified_args,
                    docker_sign_cfg.certificate.is_some(),
                    ctx.env_source(),
                );
                match &docker_verify_mode {
                    crate::verify::ConfigVerifyMode::Disabled => log.verbose(&format!(
                        "docker-sign config '{}': signature verification disabled by \
                         `verify.enabled: false`",
                        sign_id
                    )),
                    crate::verify::ConfigVerifyMode::Skip(reason) => log.verbose(&format!(
                        "docker-sign config '{}': skipping signature verification — {}",
                        sign_id, reason
                    )),
                    _ => {}
                }
                let docker_pubkey_file: Option<tempfile::NamedTempFile> =
                    match (&docker_verify_mode, per_image.first()) {
                        (
                            crate::verify::ConfigVerifyMode::CosignKeyed { key_ref, .. },
                            Some(image),
                        ) if !ctx.is_dry_run() => {
                            let tmp = tempfile::Builder::new()
                                .prefix("anodizer-verify-")
                                .suffix(".pub")
                                .tempfile()
                                .context(
                                    "docker-sign verify: create temp file for derived public key",
                                )?;
                            crate::verify::derive_cosign_public_key(
                                &cmd,
                                key_ref,
                                Some(&image.env),
                                tmp.path(),
                            )?;
                            Some(tmp)
                        }
                        _ => None,
                    };
                let docker_pubkey_path: Option<String> = docker_pubkey_file
                    .as_ref()
                    .map(|f| f.path().to_string_lossy().into_owned());

                // This loop is serial, but another anodizer process on the
                // same host is not: cosign invocations that talk to Rekor
                // (keyless, or keyed without `--tlog-upload=false`) collide
                // on the host's sigstore TUF trust store and the loser exits
                // with `creating cached local store: resource temporarily
                // unavailable`. Every store the images resolve to is locked
                // across the whole loop, so the post-sign verify is covered
                // too and a per-image `TUF_ROOT` leaves none of them racing.
                // Decided per image on the argv that image spawns — one
                // contending image makes the config contend.
                let _tuf_locks = (!ctx.is_dry_run()
                    && per_image
                        .iter()
                        .any(|image| crate::process::contends_tuf_store(&cmd, &image.argv)))
                .then(|| {
                    let envs: Vec<&[(String, String)]> =
                        per_image.iter().map(|image| image.env.as_slice()).collect();
                    crate::tuf_cache::keyless_cosign_host_locks(&envs, ctx.env_source(), &log)
                });

                for ((image_path, metadata, crate_name), image) in
                    image_paths.iter().zip(&per_image)
                {
                    let mut scope =
                        anodizer_core::crate_scope::own_crate_scope_if_tagged(ctx, crate_name)?;
                    let ctx: &mut Context = &mut scope;
                    let RenderedImageSign {
                        signed_ref,
                        argv: fully_resolved,
                        env: docker_rendered_env,
                    } = image;
                    let image_str = image_path.to_string_lossy();

                    // Re-seeded per image for the `output:` template below:
                    // the pre-pass left the LAST image's values in the
                    // template context.
                    set_image_template_vars(ctx, metadata);

                    let job_log = log.with_job_env(docker_rendered_env.iter().cloned());
                    if ctx.is_dry_run() {
                        log.status(&job_log.redact(&format!(
                            "(dry-run) would run: {} {}",
                            cmd,
                            fully_resolved.join(" ")
                        )));
                        continue;
                    }

                    log.verbose(&job_log.redact(&format!("{} {}", sign_id, signed_ref)));

                    // Prepare stdin piping for docker signs. Render `stdin`
                    // through the template engine (mirroring the args path
                    // above) so `{{ Env.GPG_PASSPHRASE }}` reaches the signer
                    // as its value; `stdin_file` is a path read raw.
                    let rendered_stdin = ctx.render_secret_opt(
                        &format!("docker_signs[{sign_index}].stdin"),
                        docker_sign_cfg.stdin.as_deref(),
                    )?;
                    let (stdin_cfg, stdin_data) = prepare_stdin_from(
                        rendered_stdin.as_deref(),
                        docker_sign_cfg.stdin_file.as_deref(),
                        "docker-sign",
                    )?;

                    let mut command = anodizer_core::tool_detect::command_for_env(
                        &cmd,
                        docker_rendered_env.iter().map(|(k, v)| (k, v)),
                    );
                    command
                        .args(fully_resolved)
                        .stdin(stdin_cfg)
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped());

                    // The env this image's TUF store was locked from, so the
                    // child cannot reach a store the lock set does not cover.
                    for (k, v) in docker_rendered_env {
                        command.env(k, v);
                    }

                    let log = &log.with_child_env(&command);
                    let output = if anodizer_core::run::ToolLimit::bounds_a_terminal_prompt() {
                        let limit = anodizer_core::run::ToolLimit::new(
                            cmd.clone(),
                            format!("docker_signs[{sign_index}].timeout"),
                            docker_sign_cfg.timeout.as_ref(),
                            anodizer_core::config::DockerSignConfig::DEFAULT_TIMEOUT,
                        );
                        // Capped so the signer's streams print only through
                        // `output:` below, after the scrub.
                        let quiet = log.capped_at(anodizer_core::log::Verbosity::Normal);
                        let what = log.redact(&format!("signing docker image {image_str}"));
                        match &stdin_data {
                            Some(data) => {
                                limit.capture_with_stdin(&mut command, data, &quiet, &what)?
                            }
                            None => limit.capture(&mut command, &quiet, &what)?,
                        }
                    } else {
                        docker_sign_at_the_terminal(
                            &mut command,
                            stdin_data,
                            &cmd,
                            &image_str,
                            log,
                        )?
                    };

                    // Redact secrets from stdout/stderr before any output or logging.
                    // Use the already-rendered env pairs (rendered values are what
                    // actually appear in command output, so redact those).
                    let docker_env_pairs: Vec<(String, String)> = docker_rendered_env
                        .iter()
                        .cloned()
                        .chain(std::env::vars())
                        .collect();

                    let stdout_raw = String::from_utf8_lossy(&output.stdout).to_string();
                    let stderr_raw = String::from_utf8_lossy(&output.stderr).to_string();

                    let stdout_str = anodizer_core::redact::string(&stdout_raw, &docker_env_pairs);
                    let stderr_str = anodizer_core::redact::string(&stderr_raw, &docker_env_pairs);

                    // Raw subprocess stdio is verbose-only detail (the cosign
                    // tlog lines, sigstore banner): per
                    // .claude/rules/log-status-vs-verbose.md it never belongs at
                    // default. An explicit `output:` template that evaluates true
                    // opts the tee back in; the default is silent (the
                    // `signed image <ref>` RESULT below is the default signal,
                    // and a non-zero exit still errors via `check_output`).
                    let show_output = match docker_sign_cfg.output.as_ref() {
                        Some(s) => s
                            .try_evaluates_to_true(|tmpl| ctx.render_template(tmpl))
                            .with_context(|| "docker_sign: render output template")?,
                        None => false,
                    };
                    if show_output {
                        if !stdout_str.is_empty() {
                            log.verbose(&format!("[docker-sign stdout] {}", stdout_str.trim()));
                        }
                        if !stderr_str.is_empty() {
                            log.verbose(&format!("[docker-sign stderr] {}", stderr_str.trim()));
                        }
                    }

                    // Redact output bytes before passing to check_output so error
                    // messages from failed docker signing commands don't leak secrets.
                    let mut redacted_output = output;
                    redacted_output.stdout = stdout_str.into_bytes();
                    redacted_output.stderr = stderr_str.into_bytes();

                    // Now check exit status (bails on non-zero).
                    log.check_output(redacted_output, &cmd)?;

                    log.status(&log.redact(&format!("signed image {signed_ref}"))); // status-ok: per-image sign result

                    // Re-verify the signature just attached to the registry.
                    // A bad signature is a deterministic failure and
                    // fast-fails inside `retry_transient`; the ladder only
                    // absorbs the transient registry/tlog network class.
                    if let Some(vargs) = crate::verify::build_docker_verify_args(
                        &docker_verify_mode,
                        signed_ref,
                        docker_pubkey_path.as_deref(),
                    ) {
                        let vjob = crate::verify::VerifyJob {
                            cmd: cmd.clone(),
                            args: vargs,
                            env: (!docker_rendered_env.is_empty())
                                .then(|| docker_rendered_env.clone()),
                            what: signed_ref.clone(),
                        };
                        crate::process::retry_transient(
                            &crate::process::COSIGN_TRANSIENT_RETRY,
                            log,
                            &format!("verification of {signed_ref}"),
                            &mut || crate::verify::execute_verify_job(&vjob, log),
                        )?;
                        log.status(&log.redact(&format!("verified image signature {signed_ref}"))); // status-ok: per-image verification result
                    }
                    ctx.artifacts.mark_image_signed(image_path);
                }
            }

            // Clear docker-specific template vars so they don't leak to
            // downstream stages that may inspect the template context.
            ctx.template_vars_mut().set("Digest", "");
            ctx.template_vars_mut().set("digest", "");
            ctx.template_vars_mut().set("ArtifactID", "");
            ctx.template_vars_mut().set("artifactID", "");
        }

        // Refresh the artifacts template variable so newly-added signatures
        // and certificates are visible to downstream stages (matching
        // refresh the artifact registry).
        ctx.refresh_artifacts_var();

        Ok(())
    }
}

/// Run a docker signer with no time limit while anodizer holds the terminal
/// foreground, so a passphrase prompt reads the terminal (a bounded child runs
/// in a process group of its own, where a terminal read stops it).
fn docker_sign_at_the_terminal(
    command: &mut std::process::Command,
    stdin_data: Option<Vec<u8>>,
    cmd: &str,
    image_str: &str,
    log: &anodizer_core::log::StageLogger,
) -> Result<std::process::Output> {
    let mut child = command.recorded_spawn().with_context(|| {
        log.redact(&format!(
            "sign: failed to spawn '{}' for docker image {}",
            cmd, image_str
        ))
    })?;

    if let Some(data) = stdin_data {
        if let Some(mut child_stdin) = child.take_stdin() {
            let written = child_stdin.write_all(&data);
            drop(child_stdin);
            if let Err(e) = written {
                // A signer that stopped reading may still be running.
                let _ = child.end();
                return Err(e).with_context(|| {
                    log.redact(&format!(
                        "sign: failed to write stdin for docker image {}",
                        image_str
                    ))
                });
            }
        } else {
            log.warn(&log.redact(&format!(
                "stdin data provided but child process stdin unavailable for docker image {}",
                image_str
            )));
        }
    }

    child.wait_with_output().with_context(|| {
        log.redact(&format!(
            "sign: failed to wait for '{}' for docker image {}",
            cmd, image_str
        ))
    })
}

#[cfg(test)]
mod tests;

/// Requirements shared by one active sign-config entry: the signing command
/// itself plus every env var its templated args/env/stdin reference. cosign
/// `env://VAR` key refs are declared as loadable cosign key material; for any
/// other command only presence of the referenced vars can be required.
fn entry_env_requirements(
    cmd: &str,
    strings: impl Iterator<Item = String>,
    out: &mut Vec<anodizer_core::EnvRequirement>,
) {
    use anodizer_core::env_preflight::{env_scheme_refs, template_env_refs};
    out.push(anodizer_core::EnvRequirement::Tool {
        name: cmd.to_string(),
    });
    let is_cosign = crate::process::is_cosign_cmd(cmd);
    for s in strings {
        let refs = template_env_refs(&s);
        if !refs.is_empty() {
            out.push(anodizer_core::EnvRequirement::EnvAllOf { vars: refs });
        }
        for var in env_scheme_refs(&s) {
            if is_cosign {
                out.push(anodizer_core::EnvRequirement::KeyEnv {
                    kind: anodizer_core::KeyKind::Cosign,
                    var,
                });
            } else {
                out.push(anodizer_core::EnvRequirement::EnvAllOf { vars: vec![var] });
            }
        }
    }
}

/// Requirements for a `signs:` / `binary_signs:` slice given its
/// `artifacts` fallback (`"none"` for `signs`, `"binary"` for
/// `binary_signs`) — entries whose resolved filter is `"none"` are inert
/// and declare nothing.
fn sign_slice_requirements(
    configs: &[anodizer_core::config::SignConfig],
    fallback_artifacts: &str,
) -> Vec<anodizer_core::EnvRequirement> {
    let mut out = Vec::new();
    for cfg in configs {
        // An `authenticode:` config has its own derived signer + cert lifecycle
        // and never invokes the cosign/gpg cmd, so its requirements are derived
        // separately. Preflight must match RUNTIME exactly:
        //
        // - When NOT required, the runtime skips gracefully if no cert resolves
        //   (`process_authenticode_config`), so the config may legitimately run
        //   nothing — declare NOTHING, including the tool (requiring an absent
        //   osslsigncode/signtool would falsely fail a permitted skip).
        // - When required, the runtime hard-fails on a missing cert AND a
        //   missing tool, so both become preflight requirements. But the cert
        //   env var is only the cert source when `cert_file` is unset; a
        //   literal/templated `cert_file` supplies the cert directly, so
        //   requiring the env var then would be a false positive.
        // - The password is OPTIONAL at runtime even when required (a
        //   passwordless .p12 is valid), so preflight does not require it.
        if let Some(authenticode) = &cfg.authenticode {
            if authenticode.is_required() {
                out.push(anodizer_core::EnvRequirement::Tool {
                    name: authenticode.resolved_tool().to_string(),
                });
                if authenticode.cert_file.is_none() {
                    out.push(anodizer_core::EnvRequirement::EnvAllOf {
                        vars: vec![authenticode.resolved_cert_env().to_string()],
                    });
                }
            }
            continue;
        }
        if cfg.resolved_artifacts(fallback_artifacts) == "none" {
            continue;
        }
        let cmd = cfg.cmd.clone().unwrap_or_else(default_sign_cmd);
        let strings = cfg
            .args
            .iter()
            .flatten()
            .chain(cfg.env.iter().flatten())
            .chain(cfg.stdin.iter())
            .chain(cfg.certificate.iter())
            .cloned();
        entry_env_requirements(&cmd, strings, &mut out);
    }
    out
}

/// Environment requirements for the sign stage (`signs:` entries).
pub fn sign_env_requirements(
    ctx: &anodizer_core::context::Context,
) -> Vec<anodizer_core::EnvRequirement> {
    sign_slice_requirements(
        &ctx.config.signs,
        anodizer_core::config::SignConfig::DEFAULT_ARTIFACTS,
    )
}

/// Environment requirements for the binary-sign stage (`binary_signs:`).
pub fn binary_sign_env_requirements(
    ctx: &anodizer_core::context::Context,
) -> Vec<anodizer_core::EnvRequirement> {
    sign_slice_requirements(
        &ctx.config.binary_signs,
        anodizer_core::config::SignConfig::DEFAULT_ARTIFACTS_BINARY,
    )
}

/// Environment requirements for the docker-sign stage (`docker_signs:`):
/// active only when some crate builds docker images, since the stage no-ops
/// without `DockerImageV2` artifacts.
pub fn docker_sign_env_requirements(
    ctx: &anodizer_core::context::Context,
) -> Vec<anodizer_core::EnvRequirement> {
    let any_images = ctx
        .config
        .crate_universe()
        .into_iter()
        .flat_map(|c| c.dockers_v2.iter().flatten())
        .any(|d| {
            // A templated `skip` of a workspace whose crates tag separately
            // is read in each crate's scope at run time, so the requirement
            // counts it as active rather than read it under the root's version.
            !d.skip.as_ref().is_some_and(|v| {
                !(v.is_template() && anodizer_core::crate_scope::crates_tagged_separately(ctx))
                    && v.try_evaluates_to_true(|tmpl| ctx.render_template(tmpl))
                        .unwrap_or(false)
            })
        });
    if !any_images {
        return Vec::new();
    }
    let mut out = Vec::new();
    for cfg in ctx.config.docker_signs.iter().flatten() {
        if cfg.resolved_artifacts() == "none" {
            continue;
        }
        let strings = cfg
            .resolved_args()
            .into_iter()
            .chain(cfg.env.iter().flatten().cloned())
            .chain(cfg.stdin.clone());
        entry_env_requirements(cfg.resolved_cmd(), strings, &mut out);
    }
    out
}
