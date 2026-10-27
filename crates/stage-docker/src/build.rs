use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;

use anodizer_core::log::StageLogger;
use anodizer_core::run::run_capture_timeout;

use super::detect::is_retriable_build;

/// Wall-clock bound on a single `podman push <tag>` to a remote registry. A
/// stalled registry upload (wedged TLS handshake, half-open connection, a
/// registry that accepts the connection then never drains the layer) would
/// otherwise hang the release forever, exactly like the snapcraft-upload stall.
/// On expiry the whole push subtree is killed and the attempt retries within
/// the push budget. Matches the snapcraft upload bound (large remote upload).
const PODMAN_PUSH_TIMEOUT: Duration = Duration::from_secs(600);

/// Adds the limit's one-line message to a build attempt that ran past it.
fn name_a_build_timeout(
    e: anyhow::Error,
    limit: &anodizer_core::run::ToolLimit,
    what: &str,
) -> anyhow::Error {
    let timed_out = anodizer_core::retry::error_links(e.as_ref()).any(|link| {
        link.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
    });
    if timed_out {
        e.context(limit.timeout_message(what))
    } else {
        e
    }
}

/// The line a failure the retry loop does not retry carries: the attempt it
/// stopped on, so it never reads as a spent retry budget.
pub(crate) fn non_retriable_text(what: &str, attempt: u32, crate_name: &str, idx: usize) -> String {
    let attempts = anodizer_core::text::count_noun(attempt, "attempt", "attempts");
    format!("{what}: non-retriable failure after {attempts} for crate {crate_name} index {idx}")
}

/// The line a retriable failure carries once the loop gives up, naming the
/// attempts actually made: the deadline can end the loop before the
/// configured count.
pub(crate) fn exhausted_text(
    what: &str,
    attempts: u32,
    max_attempts: u32,
    crate_name: &str,
    idx: usize,
) -> String {
    let made = if attempts == max_attempts {
        anodizer_core::text::count_noun(attempts, "attempt", "attempts")
    } else {
        format!("{attempts} of {max_attempts} attempts")
    };
    format!("{what}: {made} failed for crate {crate_name} index {idx}")
}

// list_staging_dir_recursive — diagnostic file listing

/// Recursively list files in the staging directory for COPY/ADD failure
/// diagnostics.  Logs each entry as a warning so users can see exactly which
/// files are staged.
pub(crate) fn list_staging_dir_recursive(
    dir: &std::path::Path,
    root: &std::path::Path,
    log: &StageLogger,
) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    let mut items: Vec<_> = entries.filter_map(|e| e.ok()).collect();
    items.sort_by_key(|e| e.file_name());
    for entry in items {
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap_or(&path);
        if path.is_dir() {
            log.warn(&format!(
                "  {}/ (directory)",
                anodizer_core::path_util::display_path(rel)
            ));
            list_staging_dir_recursive(&path, root, log);
        } else {
            log.warn(&format!(
                "  {}",
                anodizer_core::path_util::display_path(rel)
            ));
        }
    }
}

// format_v2_created_images_log — structured log helper

/// Format the v2 created-images log line with `images` and `digest` as
/// **separate** fields. Older
/// versions embedded `image@digest` in a single field, which was hard to
/// parse from log aggregators. Now each field is independently
/// addressable.
pub(crate) fn format_v2_created_images_log(images: &[String], digest: &str) -> String {
    format!(
        "created images — images={} digest={}",
        images.join(","),
        digest
    )
}

/// The same result line for a build whose exporter reported no digest — a
/// cache-only build. The images still exist and are still the build's result.
pub(crate) fn format_created_images_log(images: &[String]) -> String {
    format!("created images — images={}", images.join(","))
}

/// The registry digest a buildx build reported in its `--metadata-file`.
///
/// `containerimage.digest` is the digest the registry stores for what was
/// built: the image manifest for a single-platform build, the image index for
/// a multi-platform one. It is not `containerimage.config.digest`, the image
/// config blob's digest that the `--iidfile` carries, which a registry never
/// serves a tag at.
///
/// Which exporter reports it, measured on buildx v0.36.1 — the three
/// metadata files are kept verbatim under this crate's `tests/data/` and read
/// back by `buildx_metadata_files_report_a_digest_for_an_exported_image_only`:
///
/// - `--push` writes `containerimage.digest`, `containerimage.descriptor` and
///   `image.name`. Its digest equalled the `Docker-Content-Digest` the
///   registry answered for the pushed tag.
/// - `--load` writes the same three plus `containerimage.config.digest`,
///   naming the image manifest the local daemon stored.
/// - A build with neither (cache only) writes `buildx.build.ref` and the
///   provenance block and nothing else.
///
/// So an exported image always reports the key, whether it went to a registry
/// or to the local daemon, and a cache-only build reports no digest at all.
/// `None` is the answer for anything else the file holds.
pub(crate) fn metadata_file_digest(raw: &str) -> Option<String> {
    let doc: serde_json::Value = serde_json::from_str(raw).ok()?;
    let digest = doc.get("containerimage.digest")?.as_str()?.trim();
    (!digest.is_empty()).then(|| digest.to_string())
}

// DockerBuildJob — prepared data for a single docker build

/// All the information needed to execute a single docker build command.
///
/// The preparation phase (staging files, rendering templates, building the
/// command) is done sequentially because it needs `&mut Context`.  The
/// execution phase (running docker) can then run in parallel.
pub(crate) struct DockerBuildJob {
    /// Pre-built docker command arguments (binary + flags + context dir).
    pub(crate) cmd_args: Vec<String>,
    /// Human-readable backend label for log messages ("buildx", "docker", "podman").
    pub(crate) backend_label: String,
    /// Crate name (for error context).
    pub(crate) crate_name: String,
    /// Docker config index (for error context).
    pub(crate) idx: usize,
    /// Retry parameters.
    pub(crate) max_attempts: u32,
    pub(crate) base_delay: Duration,
    pub(crate) max_delay: Option<Duration>,
    /// Rendered image tags — used for digest capture and artifact registration.
    pub(crate) rendered_tags: Vec<String>,
    /// Docker platforms for this job. Used by the artifact-metadata
    /// `Platforms` key (JSON-array encoded), populated from the resolved
    /// platform set.
    pub(crate) platforms_list: Vec<String>,
    /// Staging directory path.
    pub(crate) staging_dir: PathBuf,
    /// Optional docker config id.
    pub(crate) id: Option<String>,
    /// Optional use_backend string.
    pub(crate) use_backend: Option<String>,
    /// True when the build uses the podman backend. `podman build` cannot
    /// bake `--push` into the build, so publication is performed by an
    /// explicit `podman push <tag>` after a successful build (gated on
    /// [`Self::push`]).
    pub(crate) is_podman: bool,
    /// Whether the built tags should be pushed to their registries. For
    /// buildx this is already baked into the build via `--push`; for podman
    /// it drives the explicit post-build `podman push` loop. False for
    /// snapshot and dry-run builds (which never publish).
    pub(crate) push: bool,
    /// Dist directory (for writing digest files).
    pub(crate) dist: PathBuf,
    /// Whether digest artifact creation is skipped.
    pub(crate) skip_digest: bool,
    /// Digest file name template (rendered). None = use default tag-based naming.
    pub(crate) digest_name_template: Option<String>,
    /// Context environment variables to inject into docker commands.
    /// These come from .env files and config `env:` sections. Ordered map
    /// so iteration order is stable across runs (required by the
    /// determinism harness: any env-iteration leak into command argv or
    /// log lines would otherwise drift).
    pub(crate) env_vars: BTreeMap<String, String>,
    /// Wall-clock retry budget (`Context::retry_budget`, `retry.max_elapsed`).
    /// The deadline is anchored when [`execute_docker_build`] starts the
    /// build, not when the job is planned: a job waiting for a parallel slot
    /// behind slower builds still gets its whole budget. It bounds the
    /// `buildx build` / `podman build` ladder and the podman push after it.
    pub(crate) retry_budget: std::time::Duration,
    /// The time one build attempt may take (`dockers_v2[i].timeout`). A
    /// buildx `build --push` fuses image assembly with the registry upload in
    /// one process, so a stalled push or a base-image fetch that never drains
    /// would otherwise hold the runner until its job limit.
    pub(crate) limit: anodizer_core::run::ToolLimit,
}

/// Result of executing a single docker build job.
pub(crate) struct DockerBuildResult {
    /// Digests captured after a successful push, keyed by tag. Ordered
    /// map so per-tag digest files are written in stable order (see
    /// `env_vars` note above).
    pub(crate) tag_digests: BTreeMap<String, String>,
    /// Paths to digest files written to the dist directory.
    pub(crate) digest_files: Vec<PathBuf>,
}

/// Execute a single docker build job with retry logic.
///
/// This is a free function (not a method) so it can be called from
/// `std::thread::scope` spawned threads without borrowing `self`.
pub(crate) fn execute_docker_build(
    job: &DockerBuildJob,
    log: &StageLogger,
) -> Result<DockerBuildResult> {
    let job_log = log.with_job_env(job.env_vars.clone());
    log.verbose(&job_log.redact(&format!("running {}", job.cmd_args.join(" "))));

    use anodizer_core::retry::{RetryLog, RetryPolicy, retry_sync_deadline};
    use std::ops::ControlFlow;
    let policy = RetryPolicy {
        max_attempts: job.max_attempts,
        base_delay: job.base_delay,
        max_delay: job
            .max_delay
            .unwrap_or(anodizer_core::config::RetryConfig::DEFAULT_MAX_DELAY),
    };
    let deadline = std::time::Instant::now().checked_add(job.retry_budget);
    let retry_desc = format!("docker {}", job.backend_label);
    let mut last_attempt = 1;
    let mut stopped_early = false;
    retry_sync_deadline(
        RetryLog::new(&retry_desc, log),
        &policy,
        deadline,
        |attempt| {
            last_attempt = attempt;
            let mut cmd =
                anodizer_core::tool_detect::command_for_env(&job.cmd_args[0], job.env_vars.iter());
            cmd.args(&job.cmd_args[1..])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            for (key, value) in &job.env_vars {
                cmd.env(key, value);
            }
            let log = &log.with_child_env(&cmd);
            let mut output = match run_capture_timeout(
                &mut cmd,
                log,
                &format!("docker {}", job.backend_label),
                job.limit.limit(),
            ) {
                Ok(o) => o,
                Err(e) => {
                    // Context, not a replacement: the io TimedOut below it is
                    // what marks the attempt retriable.
                    let what =
                        job_log.redact(&format!("building {}", job.rendered_tags.join(", ")));
                    let e = name_a_build_timeout(e, &job.limit, &what);
                    let e = e.context(format!(
                        "docker: execute {} for crate {} index {} (attempt {}/{})",
                        job.backend_label, job.crate_name, job.idx, attempt, job.max_attempts
                    ));
                    // A deadline kill (build/push stalled past the whole-build
                    // ceiling) is wrapped Retriable → retry within the build budget;
                    // a spawn failure (binary missing) is fatal → break without
                    // burning retries.
                    if anodizer_core::retry::is_retriable(e.as_ref()) {
                        return Err(ControlFlow::Continue(e));
                    }
                    stopped_early = true;
                    return Err(ControlFlow::Break(e.context(non_retriable_text(
                        "docker",
                        attempt,
                        &job.crate_name,
                        job.idx,
                    ))));
                }
            };

            // Redact secrets from stdout/stderr before any output or logging.
            let env_pairs: Vec<(String, String)> = job
                .env_vars
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .chain(std::env::vars())
                .collect();

            if !output.stdout.is_empty() {
                let redacted = anodizer_core::redact::string(
                    &String::from_utf8_lossy(&output.stdout),
                    &env_pairs,
                );
                output.stdout = redacted.into_bytes();
            }
            if !output.stderr.is_empty() {
                let redacted = anodizer_core::redact::string(
                    &String::from_utf8_lossy(&output.stderr),
                    &env_pairs,
                );
                output.stderr = redacted.into_bytes();
            }

            // The captured per-layer buildx progress (≈hundreds of lines, plus the
            // ephemeral `/tmp/.tmpXXXX` staging-context path) is a firehose that
            // drowns the default register; the concise "created images" summary
            // below is the default-verbosity signal. `run_capture_timeout` already
            // teed the raw stream live (redacted) to stderr under `-v`; on the
            // failure path `check_output` re-emits the redacted output regardless of
            // verbosity, so a build error still shows its context.
            let stderr_text = String::from_utf8_lossy(&output.stderr).to_string();

            match log.check_output(output, &format!("docker {}", job.backend_label)) {
                Ok(_) => {
                    if attempt > 1 {
                        log.status(&format!(
                            "docker {} succeeded on attempt {}/{}",
                            job.backend_label, attempt, job.max_attempts
                        ));
                    }
                    Ok(())
                }
                Err(e) => {
                    let err_msg = format!("{:#}", e);
                    let is_retriable = is_retriable_build(&err_msg);
                    if !is_retriable {
                        if stderr_text.contains("COPY") || stderr_text.contains("ADD") {
                            log.warn(
                                "the Dockerfile COPY/ADD failed — check that the \
                             files referenced in your Dockerfile exist in the \
                             staging directory; the available files may not match \
                             what the Dockerfile expects",
                            );
                            log.warn("files in the staging directory:");
                            list_staging_dir_recursive(&job.staging_dir, &job.staging_dir, log);
                        }
                        if stderr_text.contains("could not read certificates")
                            || stderr_text.contains("server gave HTTP response to HTTPS client")
                        {
                            log.warn(
                                "this may be a Docker context issue — \
                             try running: docker context use default",
                            );
                        }
                        log.warn(&format!(
                            "docker {} failed with non-retriable error, not retrying",
                            job.backend_label
                        ));
                        stopped_early = true;
                        Err(ControlFlow::Break(e.context(non_retriable_text(
                            "docker",
                            attempt,
                            &job.crate_name,
                            job.idx,
                        ))))
                    } else {
                        Err(ControlFlow::Continue(e))
                    }
                }
            }
        },
    )
    .map_err(|e| {
        if stopped_early {
            e
        } else {
            e.context(exhausted_text(
                "docker",
                last_attempt,
                job.max_attempts,
                &job.crate_name,
                job.idx,
            ))
        }
    })?;

    // buildx bakes `--push` into the build invocation, so for the buildx
    // backend publication already happened above and there is no separate
    // push step. `podman build` cannot bake `--push`, so for the podman
    // backend the image now lives only in local storage — publish it here by
    // pushing each rendered tag explicitly. This runs only on a real publish
    // (`job.push`); snapshot and dry-run builds leave `push` false and never
    // publish. Per-arch tags are pushed before any `docker_manifests`
    // `manifest push` runs because the entire build phase (including this
    // loop) completes before the manifest stage executes.
    let mut tag_digests = BTreeMap::new();
    if job.is_podman && job.push {
        tag_digests = push_podman_tags(job, deadline, log)?;
    }

    // The buildx metadata file is absent when the build produced no image
    // export: a cache-only build (neither `--push` nor `--load`) writes
    // `buildx.build.ref` and its provenance and nothing else, so it degrades
    // to no digest rather than to a digest that names different content. Both
    // exporters anodizer uses DO report one — `--push` and `--load` alike
    // write `containerimage.digest`, the manifest digest for a single-platform
    // build and the index digest for a multi-platform one.
    let metadata_file = job.staging_dir.join("meta.json");
    if let Ok(metadata) = fs::read_to_string(&metadata_file)
        && let Some(digest) = metadata_file_digest(&metadata)
    {
        for tag in &job.rendered_tags {
            tag_digests.insert(tag.clone(), digest.clone());
        }
    }

    // One default-visible result line per build, whether or not a digest was
    // recorded: a cache-only build creates images the operator has to be told
    // about too.
    // The first digest actually recorded, not the first tag's: podman reads
    // one file per tag, so the first tag can be the one whose digestfile came
    // back empty while its siblings did not.
    let digest = job
        .rendered_tags
        .iter()
        .find_map(|tag| tag_digests.get(tag))
        .cloned();
    match &digest {
        Some(digest) => {
            log.status(&job_log.redact(&format_v2_created_images_log(&job.rendered_tags, digest)));
        }
        None => {
            log.status(&job_log.redact(&format_created_images_log(&job.rendered_tags)));
        }
    }

    // Write per-tag digest files.
    let mut digest_files = Vec::new();
    if !job.skip_digest {
        for tag in &job.rendered_tags {
            let Some(digest) = tag_digests.get(tag) else {
                continue;
            };
            let safe_name = tag.replace(['/', ':'], "_");
            let digest_file = job.dist.join(format!("{}.digest", safe_name));
            if let Err(e) = fs::write(&digest_file, digest) {
                log.warn(&job_log.redact(&format!(
                    "failed to write digest file {}: {}",
                    anodizer_core::path_util::display_path(&digest_file),
                    e
                )));
            } else {
                log.status(&job_log.redact(&format!(
                    "saved digest to {}",
                    anodizer_core::path_util::display_path(&digest_file)
                )));
                digest_files.push(digest_file);
            }
        }
    }

    Ok(DockerBuildResult {
        tag_digests,
        digest_files,
    })
}

/// Publish a podman-backend build by pushing every rendered tag.
///
/// `podman build` cannot bake `--push` into the build the way `docker buildx
/// build --push` does, so publication happens here. Single-platform builds
/// push the lone image (`podman push <tag>`); multi-platform builds named a
/// local manifest list with `--manifest <tag>` and publish it with `podman
/// manifest push --all <tag>` (see
/// [`crate::command::build_podman_push_commands`]). Each push uses the same
/// retry policy as the build so a transient registry error is retried rather
/// than failing the release. A push failure is a hard error: a release that
/// builds an image but never publishes it has shipped nothing, so the error is
/// propagated with context, never swallowed.
///
/// Returns the digest the registry stored per pushed tag, read back from the
/// `--digestfile` each push wrote. An unreadable or empty file leaves that tag
/// without a digest rather than failing a push that succeeded.
fn push_podman_tags(
    job: &DockerBuildJob,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> Result<BTreeMap<String, String>> {
    use anodizer_core::retry::{RetryLog, RetryPolicy, retry_sync_deadline};
    use std::ops::ControlFlow;

    let multi_platform = job.platforms_list.len() > 1;
    let push_cmds = crate::command::build_podman_push_commands(
        &job.rendered_tags,
        multi_platform,
        &job.staging_dir,
    );
    let policy = RetryPolicy {
        max_attempts: job.max_attempts,
        base_delay: job.base_delay,
        max_delay: job
            .max_delay
            .unwrap_or(anodizer_core::config::RetryConfig::DEFAULT_MAX_DELAY),
    };

    let mut tag_digests = BTreeMap::new();
    for (tag, push_args) in job.rendered_tags.iter().zip(&push_cmds) {
        let job_log = log.with_job_env(job.env_vars.clone());
        log.verbose(&job_log.redact(&format!("running {}", push_args.join(" "))));
        let mut last_attempt = 1;
        let mut stopped_early = false;
        retry_sync_deadline(
            RetryLog::new("podman push", log),
            &policy,
            deadline,
            |attempt| {
                last_attempt = attempt;
                let mut cmd =
                    anodizer_core::tool_detect::command_for_env(&push_args[0], job.env_vars.iter());
                cmd.args(&push_args[1..]);
                for (key, value) in &job.env_vars {
                    cmd.env(key, value);
                }
                let log = &log.with_child_env(&cmd);
                let mut output =
                    match run_capture_timeout(&mut cmd, log, "podman push", PODMAN_PUSH_TIMEOUT) {
                        Ok(o) => o,
                        Err(e) => {
                            let e = e.context(format!(
                                "podman push: execute for crate {} index {} (attempt {}/{})",
                                job.crate_name, job.idx, attempt, job.max_attempts
                            ));
                            // A deadline kill (push stalled on the registry) is wrapped
                            // Retriable → retry within budget. A spawn failure (binary
                            // missing) is not transient → break without burning retries.
                            if anodizer_core::retry::is_retriable(e.as_ref()) {
                                return Err(ControlFlow::Continue(e));
                            }
                            stopped_early = true;
                            return Err(ControlFlow::Break(e.context(non_retriable_text(
                                "podman push",
                                attempt,
                                &job.crate_name,
                                job.idx,
                            ))));
                        }
                    };

                // Redact secrets from stdout/stderr before any output or logging,
                // mirroring the build path's redaction (registry auth tokens can
                // appear in podman push diagnostics).
                let env_pairs: Vec<(String, String)> = job
                    .env_vars
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .chain(std::env::vars())
                    .collect();
                if !output.stdout.is_empty() {
                    let redacted = anodizer_core::redact::string(
                        &String::from_utf8_lossy(&output.stdout),
                        &env_pairs,
                    );
                    output.stdout = redacted.into_bytes();
                }
                if !output.stderr.is_empty() {
                    let redacted = anodizer_core::redact::string(
                        &String::from_utf8_lossy(&output.stderr),
                        &env_pairs,
                    );
                    output.stderr = redacted.into_bytes();
                }
                {
                    use std::io::Write;
                    std::io::stdout().write_all(&output.stdout).ok();
                    std::io::stderr().write_all(&output.stderr).ok();
                }

                match log.check_output(output, "podman push") {
                    Ok(_) => Ok(()),
                    Err(e) => {
                        let err_msg = format!("{:#}", e);
                        if is_retriable_build(&err_msg) {
                            Err(ControlFlow::Continue(e))
                        } else {
                            stopped_early = true;
                            Err(ControlFlow::Break(e.context(non_retriable_text(
                                "podman push",
                                attempt,
                                &job.crate_name,
                                job.idx,
                            ))))
                        }
                    }
                }
            },
        )
        .map_err(|e| {
            let image = job_log.redact(push_args.last().map(String::as_str).unwrap_or(""));
            if stopped_early {
                e.context(format!("podman push {image}"))
            } else {
                e.context(format!(
                    "{} ({image})",
                    exhausted_text(
                        "podman push",
                        last_attempt,
                        job.max_attempts,
                        &job.crate_name,
                        job.idx,
                    )
                ))
            }
        })?;
        log.status(&job_log.redact(&format!(
            "pushed image {}",
            push_args.last().map(String::as_str).unwrap_or("")
        )));
        let digest_file = crate::command::podman_push_digest_file(&job.staging_dir, tag);
        match fs::read_to_string(&digest_file) {
            Ok(digest) if !digest.trim().is_empty() => {
                tag_digests.insert(tag.clone(), digest.trim().to_string());
            }
            _ => log.verbose(&job_log.redact(&format!(
                "podman wrote no digest for {tag} at {}",
                anodizer_core::path_util::display_path(&digest_file)
            ))),
        }
    }

    Ok(tag_digests)
}
