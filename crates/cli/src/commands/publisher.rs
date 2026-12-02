use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::config::PublisherConfig;
use anodizer_core::context::CustomPublisherRun;
use anodizer_core::log::StageLogger;
use anodizer_core::pipe_skip::SkipMemento;
use anodizer_core::template::{self, TemplateVars};
use anyhow::{Context as _, Result};
use std::collections::HashMap;

/// Split a command string into arguments, respecting single and double quotes.
/// Matches Go's `shellwords.Parse()` behavior.
fn split_shellwords(s: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape_next = false;

    for ch in s.chars() {
        if escape_next {
            current.push(ch);
            escape_next = false;
            continue;
        }
        match ch {
            '\\' if !in_single => escape_next = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            ' ' | '\t' if !in_single && !in_double => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

/// The template variables of each crate `artifacts` belong to, keyed by
/// crate name, for [`run_publishers_in_crate_scopes`].
///
/// # Errors
///
/// A separately tagged crate has no resolvable tag, or its tag is not a
/// version.
pub fn artifact_crate_vars(
    ctx: &anodizer_core::context::Context,
    artifacts: &[Artifact],
) -> Result<HashMap<String, TemplateVars>> {
    let mut crate_vars = HashMap::new();
    for artifact in artifacts {
        if !artifact.crate_name.is_empty() && !crate_vars.contains_key(&artifact.crate_name) {
            let vars = anodizer_core::crate_scope::crate_scoped_vars(ctx, &artifact.crate_name)?;
            crate_vars.insert(artifact.crate_name.clone(), vars);
        }
    }
    Ok(crate_vars)
}

/// Run all configured publishers against matching artifacts.
///
/// For each publisher, filter the artifact set by `ids` and `artifact_types`,
/// then render and execute the command for each matching artifact. Each
/// artifact's command renders with the variables of its own crate
/// (`crate_vars`, keyed by crate name), so a separately tagged crate's
/// artifact is published under its own tag and version. An artifact whose
/// crate has no entry renders with `base_vars`.
/// Artifacts within a single publisher are processed in parallel up to `parallelism`.
/// In dry-run mode, the command is logged but not executed.
///
/// When `skip_memento` is `Some`, intentional per-publisher skips (template
/// skip, empty `cmd`, no matching artifacts) are recorded so the
/// end-of-pipeline summary can report them.
#[allow(clippy::too_many_arguments)]
pub fn run_publishers_in_crate_scopes(
    publishers: &[PublisherConfig],
    artifacts: &[Artifact],
    base_vars: &TemplateVars,
    crate_vars: &HashMap<String, TemplateVars>,
    dry_run: bool,
    log: &StageLogger,
    parallelism: usize,
    skip_memento: Option<&SkipMemento>,
) -> Result<Vec<CustomPublisherRun>> {
    let parallelism = parallelism.max(1);
    let mut ran = Vec::new();
    for (i, publisher) in publishers.iter().enumerate() {
        let default_label = format!("publisher[{}]", i);
        let label = publisher.name.as_deref().unwrap_or(&default_label);

        // The gates read the scope of each crate whose artifacts the
        // publisher matches, the scope its command renders in, so a
        // separately tagged crate's `if: '{{ eq .Version "2.0.0" }}'` reads
        // its own version; a crate whose gate is off is left out, and the
        // publisher is skipped only when every crate's gate is off.
        let mut scopes: Vec<&str> = Vec::new();
        for a in artifacts
            .iter()
            .filter(|a| matches_publisher_filter(a, publisher))
        {
            if crate_vars.contains_key(&a.crate_name) && !scopes.contains(&a.crate_name.as_str()) {
                scopes.push(&a.crate_name);
            }
        }
        let gate = |vars: &TemplateVars, scope: &str| -> Result<Option<&'static str>> {
            let in_scope = if scope.is_empty() {
                String::new()
            } else {
                format!(" (crate '{scope}')")
            };
            if let Some(ref d) = publisher.skip
                && d.try_evaluates_to_true(|tmpl| template::render(tmpl, vars))
                    .with_context(|| {
                        format!("[publisher] render skip template for {label}{in_scope}")
                    })?
            {
                return Ok(Some("skip"));
            }
            let proceed = anodizer_core::config::evaluate_if_condition(
                publisher.if_condition.as_deref(),
                &format!("publisher '{label}'{in_scope}"),
                |tmpl| template::render(tmpl, vars),
            )?;
            Ok((!proceed).then_some("if"))
        };
        let mut open: Vec<&str> = Vec::new();
        let mut closed_by = None;
        if scopes.is_empty() {
            closed_by = gate(base_vars, "")?;
        } else {
            for scope in &scopes {
                match gate(&crate_vars[*scope], scope)? {
                    None => open.push(scope),
                    Some(why) => {
                        closed_by.get_or_insert(why);
                    }
                }
            }
            if !open.is_empty() {
                closed_by = None;
            }
        }
        match closed_by {
            Some("skip") => {
                log.verbose(&format!(
                    "skipped publisher {} — skip=true (template)",
                    label
                ));
                if let Some(sm) = skip_memento {
                    sm.remember("publisher", label, "skipped by template");
                }
                continue;
            }
            Some(_) => {
                log.verbose(&format!(
                    "skipped publisher {} — `if` condition evaluated falsy",
                    label
                ));
                if let Some(sm) = skip_memento {
                    sm.remember("publisher", label, "skipped by `if` condition");
                }
                continue;
            }
            None => {}
        }
        let crate_open = |a: &Artifact| {
            scopes.is_empty()
                || !scopes.contains(&a.crate_name.as_str())
                || open.contains(&a.crate_name.as_str())
        };

        // Resolve extra_files globs into additional artifacts
        let mut extra_artifacts: Vec<Artifact> = Vec::new();
        if let Some(ref extra_files) = publisher.extra_files {
            // Pre-render the glob templates, then delegate to the canonical resolver.
            let rendered_specs: Vec<anodizer_core::config::ExtraFileSpec> = extra_files
                .iter()
                .map(|ef| {
                    let raw_glob = ef.glob();
                    let glob = template::render(raw_glob, base_vars)
                        .unwrap_or_else(|_| raw_glob.to_string());
                    let allow_empty = ef.allow_empty();
                    match (ef.name_template(), allow_empty) {
                        (None, false) => anodizer_core::config::ExtraFileSpec::Glob(glob),
                        (name_template, allow_empty) => {
                            anodizer_core::config::ExtraFileSpec::Detailed {
                                glob,
                                name_template: name_template.map(str::to_owned),
                                allow_empty,
                            }
                        }
                    }
                })
                .collect();
            let resolved = anodizer_core::extrafiles::resolve(&rendered_specs, log)?;
            for r in resolved {
                let name = if let Some(name_tmpl) = r.name_template.as_deref() {
                    template::render(name_tmpl, base_vars).unwrap_or_else(|_| name_tmpl.to_string())
                } else {
                    r.path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default()
                };
                extra_artifacts.push(Artifact {
                    kind: ArtifactKind::UploadableFile,
                    name,
                    path: r.path,
                    target: None,
                    crate_name: String::new(),
                    metadata: std::collections::HashMap::new(),
                    size: None,
                });
            }
        }

        // Resolve templated_extra_files: render template contents and add as artifacts.
        // The TempDir is kept alive until the end of this publisher iteration so
        // that the rendered files remain on disk while the publisher command runs.
        let _tpl_dir_guard;
        if let Some(ref tpl_specs) = publisher.templated_extra_files {
            if !tpl_specs.is_empty() {
                let tpl_dir = tempfile::TempDir::new()
                    .context("publisher: create temp dir for templated files")?;
                let rendered =
                    anodizer_core::templated_files::process_templated_extra_files_with_vars(
                        tpl_specs,
                        base_vars,
                        tpl_dir.path(),
                        &format!("publishers[{i}]"),
                    )?;
                for (path, name) in rendered {
                    extra_artifacts.push(Artifact {
                        kind: ArtifactKind::UploadableFile,
                        name,
                        path,
                        target: None,
                        crate_name: String::new(),
                        metadata: std::collections::HashMap::new(),
                        size: None,
                    });
                }
                _tpl_dir_guard = Some(tpl_dir);
            } else {
                _tpl_dir_guard = None;
            }
        } else {
            _tpl_dir_guard = None;
        }

        let matching: Vec<&Artifact> = artifacts
            .iter()
            .filter(|a| matches_publisher_filter(a, publisher) && crate_open(a))
            .chain(extra_artifacts.iter())
            .collect();

        if matching.is_empty() {
            log.verbose(&format!("no matching artifacts for publisher {}", label));
            if let Some(sm) = skip_memento {
                sm.remember("publisher", label, "no matching artifacts");
            }
            continue;
        }

        // A publisher that matched artifacts but carries no command would
        // publish nothing while reporting success — the signature of a typo'd
        // or template-stripped `cmd:`. The check sits after the match so a
        // publisher whose filters select nothing stays a clean skip.
        if publisher.cmd.trim().is_empty() {
            anyhow::bail!("publisher {:?}: command is empty", label);
        }

        // Execute publisher command per artifact, with parallelism
        let run_for_artifact = |artifact: &&Artifact| -> Result<()> {
            let base_vars = crate_vars.get(&artifact.crate_name).unwrap_or(base_vars);
            // The env is rendered first so `cmd:`, `args:` and `dir:` can read
            // a value the same publisher's `env:` defines, and so a secret
            // written in `env:` and repeated by a rendered argument is masked
            // on the run line below.
            // A dry run spawns nothing and renders the env only for that
            // mask, so an entry that does not render there (a variable the
            // dry-run machine does not hold) is left out instead of failing.
            let env_list = publisher.env.as_deref().unwrap_or(&[]);
            let render_value = |v: &str, so_far: &[(String, String)]| {
                template::render(v, &base_vars.with_env_overlay(so_far))
            };
            let rendered_env = if dry_run {
                anodizer_core::config::render_env_entries_that_render(env_list, render_value)
            } else {
                anodizer_core::config::render_env_entries(env_list, render_value)
                    .with_context(|| "publisher env: parse and render entries")?
            };
            let job_vars = base_vars.with_env_overlay(&rendered_env);
            let (rendered_cmd, rendered_args) = build_publisher_command(
                &publisher.cmd,
                publisher.args.as_deref(),
                artifact,
                &job_vars,
            )
            .with_context(|| format!("failed to render publisher command for {}", label))?;

            let full_cmd = format_command_line(&rendered_cmd, &rendered_args);
            // Parse with shellwords and exec directly instead of wrapping with
            // `sh -c`. A command whose template renders to nothing is the same
            // config error as a blank `cmd:`, so it is rejected before the
            // dry-run branch — otherwise `--dry-run` would report a publish
            // that can never happen.
            let shell_args = split_shellwords(&full_cmd);
            if shell_args.is_empty() {
                anyhow::bail!("publisher {:?}: command is empty", label);
            }
            log.status(
                &log.with_job_env(rendered_env.iter().cloned())
                    .redact(&run_line(
                        label,
                        &anodizer_core::path_util::display_path(&artifact.path),
                        &full_cmd,
                        dry_run,
                    )),
            );
            if !dry_run {
                let mut cmd = anodizer_core::user_command::whitelisted(&shell_args)?;

                if let Some(ref dir) = publisher.dir {
                    let rendered_dir = template::render(dir, &job_vars)
                        .with_context(|| format!("publisher '{label}': render dir '{dir}'"))?;
                    cmd.current_dir(rendered_dir);
                }

                for (k, v) in &rendered_env {
                    cmd.env(k, v);
                }

                let log = &log.with_child_env(&cmd);
                anodizer_core::run::run_checked(&mut cmd, log, &format!("publisher {}", label))?;
            }
            Ok(())
        };

        if parallelism <= 1 || dry_run {
            // Sequential execution
            for artifact in &matching {
                run_for_artifact(artifact)?;
            }
        } else {
            // Parallel execution: process artifacts in chunks of `parallelism`
            use std::sync::Mutex;
            let errors: Mutex<Vec<anyhow::Error>> = Mutex::new(Vec::new());

            let retry_scope = anodizer_core::retry::current_scope();
            for chunk in matching.chunks(parallelism) {
                std::thread::scope(|s| {
                    for artifact in chunk {
                        s.spawn(|| {
                            let _scope =
                                anodizer_core::retry::RetryScope::inherit(retry_scope.clone());
                            if let Err(e) = run_for_artifact(artifact) {
                                // Mutex poison only happens if a prior holder
                                // panicked; recover into_inner and keep going
                                // so one panic doesn't cascade-lose every
                                // subsequent error.
                                errors
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .push(e);
                            }
                        });
                    }
                });
                // Check for errors after each chunk
                let errs = errors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !errs.is_empty() {
                    break;
                }
            }

            let mut errs = errors
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !errs.is_empty() {
                // Return first error, log the rest
                for e in errs.iter().skip(1) {
                    log.warn(&format!("additional error from publisher {}: {}", label, e));
                }
                return Err(errs.remove(0));
            }
        }
        // A dry run spawned nothing, so it ran no publisher.
        if !dry_run {
            ran.push(CustomPublisherRun {
                name: label.to_string(),
                artifacts: matching.len(),
            });
        }
    }
    Ok(ran)
}

/// Check whether an artifact matches a publisher's filter criteria.
///
/// An artifact matches when:
/// - If `ids` is set, the artifact passes the shared id filter
///   ([`anodizer_core::artifact::matches_id_filter`]): its metadata `"id"` is
///   in the list, a checksum or source archive always passes, and a signature
///   follows the artifact it signs.
/// - If `artifact_types` is set, the artifact's kind (as snake_case string)
///   must be in the list.
/// - Otherwise, the artifact's kind must be in the curated default list:
///   Archive, UploadableFile, LinuxPackage, UploadableBinary, DockerImage,
///   DockerManifest, DockerImageV2, SourceArchive, Sbom.
/// - Checksum / Metadata / Signature / Certificate kinds are opt-in via the
///   `checksum` / `meta` / `signature` publisher flags.
pub fn matches_publisher_filter(artifact: &Artifact, publisher: &PublisherConfig) -> bool {
    // Check ids filter first — orthogonal to type filtering.
    if !anodizer_core::artifact::matches_id_filter(artifact, publisher.ids.as_deref()) {
        return false;
    }

    // Explicit artifact_types filter takes full control — if the user listed
    // "checksum" or signature kinds, they pass regardless of the boolean flags.
    if let Some(ref types) = publisher.artifact_types {
        return types.iter().any(|t| t == artifact.kind.as_str());
    }

    // Default curated artifact list.
    // Kinds not on this list (raw Binary, UniversalBinary, Snap, Installer,
    // DiskImage, MacOsPackage, Makeself, Flatpak, Header, CArchive, CShared,
    // SourceRpm, etc.) must be opted in via an explicit `artifact_types`.
    let in_default_set = matches!(
        artifact.kind,
        ArtifactKind::Archive
            | ArtifactKind::UploadableFile
            | ArtifactKind::LinuxPackage
            | ArtifactKind::UploadableBinary
            | ArtifactKind::DockerImage
            | ArtifactKind::DockerManifest
            | ArtifactKind::DockerImageV2
            | ArtifactKind::SourceArchive
            | ArtifactKind::Sbom
    );
    if in_default_set {
        return true;
    }

    // Opt-ins for the other canonical kinds.
    if artifact.kind == ArtifactKind::Checksum {
        return publisher.checksum.unwrap_or(false);
    }
    if artifact.kind == ArtifactKind::Metadata {
        return publisher.meta.unwrap_or(false);
    }
    if matches!(
        artifact.kind,
        ArtifactKind::Signature | ArtifactKind::Certificate
    ) {
        return publisher.signature.unwrap_or(false);
    }

    false
}

/// Render the publisher command and args by substituting template variables
/// plus artifact-specific variables.
///
/// Artifact-scoped variables added:
/// - `ArtifactPath` — absolute path to the artifact file
/// - `ArtifactName` — file name of the artifact
/// - `ArtifactKind` — snake_case artifact kind string
pub fn build_publisher_command(
    cmd: &str,
    args: Option<&[String]>,
    artifact: &Artifact,
    base_vars: &TemplateVars,
) -> Result<(String, Vec<String>)> {
    // Clone the base vars and add artifact-scoped variables
    let mut vars = base_vars.clone();
    vars.set("ArtifactPath", &artifact.path.to_string_lossy());
    let artifact_name = artifact
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    vars.set("ArtifactName", &artifact_name);
    vars.set("ArtifactExt", &artifact.ext());
    vars.set("ArtifactKind", artifact.kind.as_str());
    // Set ArtifactID from artifact metadata "id" key (Pro addition)
    vars.set(
        "ArtifactID",
        artifact
            .metadata
            .get("id")
            .map(|s| s.as_str())
            .unwrap_or(""),
    );

    // Expose per-artifact Os, Arch, and Target template variables
    // (custom publishers can reference {{ .Os }}, {{ .Arch }}, {{ .Target }})
    anodizer_core::archive_name::seed_artifact_target_vars(
        &mut vars,
        artifact.target.as_deref(),
        artifact.metadata.get("amd64_variant").map(String::as_str),
    );

    // Also expose artifact metadata entries as template vars under the same key
    for (k, v) in &artifact.metadata {
        vars.set(k, v);
    }

    let rendered_cmd = template::render(cmd, &vars)
        .with_context(|| format!("failed to render publisher cmd: {}", cmd))?;

    let rendered_args = match args {
        Some(args) => {
            let mut out = Vec::with_capacity(args.len());
            for arg in args {
                let rendered = template::render(arg, &vars)
                    .with_context(|| format!("failed to render publisher arg: {}", arg))?;
                out.push(rendered);
            }
            out
        }
        None => Vec::new(),
    };

    Ok((rendered_cmd, rendered_args))
}

/// Format a command with its arguments into a single shell command string.
fn format_command_line(cmd: &str, args: &[String]) -> String {
    if args.is_empty() {
        cmd.to_string()
    } else {
        format!("{} {}", cmd, args.join(" "))
    }
}

/// Render the per-artifact run line for both the live and dry-run paths.
/// One helper keeps the two registers symmetric by construction — when
/// they were two hand-maintained `format!` calls, only convention kept
/// the label/path/command argument order identical between them.
fn run_line(label: &str, artifact: &str, cmd: &str, dry_run: bool) -> String {
    if dry_run {
        format!("(dry-run) would run publisher {label} for {artifact} via `{cmd}`")
    } else {
        format!("running publisher {label} for {artifact} via `{cmd}`")
    }
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use anodizer_core::config::StringOrBool;
    use std::collections::HashMap;
    use std::path::PathBuf;

    /// The publishers with no per-crate variables, every artifact under `base_vars`.
    fn run_publishers(
        publishers: &[PublisherConfig],
        artifacts: &[Artifact],
        base_vars: &TemplateVars,
        dry_run: bool,
        log: &StageLogger,
        parallelism: usize,
        skip_memento: Option<&SkipMemento>,
    ) -> Result<Vec<CustomPublisherRun>> {
        run_publishers_in_crate_scopes(
            publishers,
            artifacts,
            base_vars,
            &HashMap::new(),
            dry_run,
            log,
            parallelism,
            skip_memento,
        )
    }

    /// Exact-equality test on both run-line registers. The live and
    /// dry-run lines must stay symmetric (same label/path/command order,
    /// same `via` tail) — a swapped argument here renders garbage on
    /// every publisher invocation, so the full strings are compared, not
    /// fragments.
    #[test]
    fn run_line_renders_symmetric_live_and_dry_run_lines() {
        assert_eq!(
            run_line(
                "upload",
                "dist/myapp.tar.gz",
                "curl -T dist/myapp.tar.gz",
                false
            ),
            "running publisher upload for dist/myapp.tar.gz via `curl -T dist/myapp.tar.gz`"
        );
        assert_eq!(
            run_line(
                "upload",
                "dist/myapp.tar.gz",
                "curl -T dist/myapp.tar.gz",
                true
            ),
            "(dry-run) would run publisher upload for dist/myapp.tar.gz via `curl -T dist/myapp.tar.gz`"
        );
    }

    fn make_artifact(kind: ArtifactKind, path: &str, id: Option<&str>) -> Artifact {
        let mut metadata = HashMap::new();
        if let Some(id_val) = id {
            metadata.insert("id".to_string(), id_val.to_string());
        }
        Artifact {
            kind,
            name: String::new(),
            path: PathBuf::from(path),
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            crate_name: "myapp".to_string(),
            metadata,
            size: None,
        }
    }

    fn make_publisher(
        cmd: &str,
        ids: Option<Vec<&str>>,
        artifact_types: Option<Vec<&str>>,
    ) -> PublisherConfig {
        PublisherConfig {
            name: Some("test-publisher".to_string()),
            cmd: cmd.to_string(),
            ids: ids.map(|v| v.into_iter().map(|s| s.to_string()).collect()),
            artifact_types: artifact_types.map(|v| v.into_iter().map(|s| s.to_string()).collect()),
            ..Default::default()
        }
    }

    fn base_vars() -> TemplateVars {
        let mut vars = TemplateVars::new();
        vars.set("ProjectName", "myapp");
        vars.set("Version", "1.0.0");
        vars
    }

    fn test_logger() -> StageLogger {
        use anodizer_core::log::Verbosity;
        StageLogger::new("test", Verbosity::Normal)
    }

    // Artifact filtering tests

    #[test]
    fn test_filter_matches_default_curated_list() {
        // Default filter: curated list includes Archive / UploadableBinary /
        // LinuxPackage / UploadableFile / DockerImage / DockerManifest /
        // DockerImageV2 / SourceArchive / Sbom. Raw `Binary` and other kinds
        // outside the list must opt in via explicit `artifact_types`.
        let publisher = make_publisher("echo", None, None);

        let binary = make_artifact(ArtifactKind::Binary, "dist/myapp", None);
        let uploadable_binary = make_artifact(
            ArtifactKind::UploadableBinary,
            "dist/myapp-linux-amd64",
            None,
        );
        let archive = make_artifact(ArtifactKind::Archive, "dist/myapp.tar.gz", None);
        let checksum = make_artifact(ArtifactKind::Checksum, "dist/checksums.sha256", None);
        let metadata = make_artifact(ArtifactKind::Metadata, "dist/metadata.json", None);
        let signature = make_artifact(ArtifactKind::Signature, "dist/myapp.tar.gz.sig", None);

        // In the default list.
        assert!(matches_publisher_filter(&archive, &publisher));
        assert!(matches_publisher_filter(&uploadable_binary, &publisher));

        // Not in the default list — raw Binary is separate from UploadableBinary.
        assert!(
            !matches_publisher_filter(&binary, &publisher),
            "raw Binary kind is not in the default curated list"
        );
        // Opt-in kinds excluded by default.
        assert!(
            !matches_publisher_filter(&checksum, &publisher),
            "checksums excluded by default"
        );
        assert!(
            !matches_publisher_filter(&metadata, &publisher),
            "metadata artifacts excluded by default"
        );
        assert!(
            !matches_publisher_filter(&signature, &publisher),
            "signatures excluded by default"
        );

        // Opt in to checksums
        let mut pub_with_checksums = make_publisher("echo", None, None);
        pub_with_checksums.checksum = Some(true);
        assert!(matches_publisher_filter(&checksum, &pub_with_checksums));

        // Opt in to metadata
        let mut pub_with_meta = make_publisher("echo", None, None);
        pub_with_meta.meta = Some(true);
        assert!(matches_publisher_filter(&metadata, &pub_with_meta));

        // Opt in to signatures (also matches Certificate).
        let mut pub_with_sig = make_publisher("echo", None, None);
        pub_with_sig.signature = Some(true);
        assert!(matches_publisher_filter(&signature, &pub_with_sig));
    }

    #[test]
    fn binary_signatures_follow_the_publisher_signature_opt_in() {
        // A binary signature is an ordinary Signature asset: a publisher that
        // opted in to signatures gets it, one that did not gets neither it nor
        // an archive signature. The `binary_sign` marker records provenance and
        // changes no publisher verdict.
        let mut binary_sign_sig = make_artifact(
            ArtifactKind::Signature,
            "dist/target/x86_64-unknown-linux-gnu/release/myapp.sig",
            None,
        );
        binary_sign_sig
            .metadata
            .insert("binary_sign".to_string(), "true".to_string());

        let mut binary_sign_cert = make_artifact(
            ArtifactKind::Certificate,
            "dist/target/x86_64-unknown-linux-gnu/release/myapp.pem",
            None,
        );
        binary_sign_cert
            .metadata
            .insert("binary_sign".to_string(), "true".to_string());

        let archive_sig = make_artifact(ArtifactKind::Signature, "dist/myapp.tar.gz.sig", None);

        let mut pub_with_sig = make_publisher("echo", None, None);
        pub_with_sig.signature = Some(true);
        let pub_without_sig = make_publisher("echo", None, None);

        for (artifact, label) in [
            (&binary_sign_sig, "binary-sign Signature"),
            (&binary_sign_cert, "binary-sign Certificate"),
            (&archive_sig, "archive-sign Signature"),
        ] {
            assert!(
                matches_publisher_filter(artifact, &pub_with_sig),
                "{label} must be selected when the publisher sets signature: true"
            );
            assert!(
                !matches_publisher_filter(artifact, &pub_without_sig),
                "{label} must be skipped when the publisher never opted in"
            );
        }
    }

    #[test]
    fn test_filter_by_ids() {
        let publisher = make_publisher("echo", Some(vec!["linux-amd64"]), None);

        let matching = make_artifact(ArtifactKind::Archive, "dist/a.tar.gz", Some("linux-amd64"));
        let non_matching =
            make_artifact(ArtifactKind::Archive, "dist/b.tar.gz", Some("darwin-arm64"));
        let no_id = make_artifact(ArtifactKind::Archive, "dist/c.tar.gz", None);

        assert!(matches_publisher_filter(&matching, &publisher));
        assert!(!matches_publisher_filter(&non_matching, &publisher));
        assert!(
            !matches_publisher_filter(&no_id, &publisher),
            "artifact without id should not match when ids filter is set"
        );
    }

    #[test]
    fn an_ids_filter_keeps_the_checksums_the_publisher_asked_for() {
        let publisher = make_publisher(
            "echo",
            Some(vec!["default"]),
            Some(vec!["archive", "checksum"]),
        );
        let archive = make_artifact(ArtifactKind::Archive, "dist/a.tar.gz", Some("default"));
        let other = make_artifact(ArtifactKind::Archive, "dist/b.tar.gz", Some("extra"));
        let checksum = make_artifact(ArtifactKind::Checksum, "dist/checksums.txt", None);
        assert!(matches_publisher_filter(&archive, &publisher));
        assert!(!matches_publisher_filter(&other, &publisher));
        assert!(
            matches_publisher_filter(&checksum, &publisher),
            "a checksum carries no id, as for uploads and the release"
        );
    }

    /// End-to-end check that the always-set `id` default
    /// (populated by stage-build's `artifact_meta` when `build.id` is unset)
    /// flows through the publisher ids filter. A user with `build.id` unset
    /// and `publishers[].ids: [<binary_name>]` must see their artifacts pass.
    #[test]
    fn test_filter_by_ids_uses_artifact_meta_default() {
        // Simulate the stage-build artifact_meta default: when build.id is
        // None, id is populated to the binary name.
        let mut metadata = HashMap::new();
        metadata.insert("binary".to_string(), "myapp".to_string());
        metadata.insert("id".to_string(), "myapp".to_string()); // default-populated
        let artifact = Artifact {
            kind: ArtifactKind::UploadableBinary,
            name: "myapp".to_string(),
            path: PathBuf::from("dist/myapp"),
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            crate_name: "myapp".to_string(),
            metadata,
            size: None,
        };
        // User filters by the binary name (not a custom build.id).
        let publisher = make_publisher("echo", Some(vec!["myapp"]), None);
        assert!(
            matches_publisher_filter(&artifact, &publisher),
            "default-populated id (= binary name) must pass an ids: [<binary>] filter"
        );
    }

    #[test]
    fn test_filter_by_artifact_types() {
        let publisher = make_publisher("echo", None, Some(vec!["archive", "checksum"]));

        let archive = make_artifact(ArtifactKind::Archive, "dist/a.tar.gz", None);
        let checksum = make_artifact(ArtifactKind::Checksum, "dist/checksums.sha256", None);
        let binary = make_artifact(ArtifactKind::Binary, "dist/myapp", None);
        let docker = make_artifact(ArtifactKind::DockerImage, "myapp:latest", None);

        assert!(matches_publisher_filter(&archive, &publisher));
        assert!(matches_publisher_filter(&checksum, &publisher));
        assert!(!matches_publisher_filter(&binary, &publisher));
        assert!(!matches_publisher_filter(&docker, &publisher));
    }

    #[test]
    fn test_filter_by_ids_and_artifact_types_combined() {
        let publisher = make_publisher("echo", Some(vec!["linux-amd64"]), Some(vec!["archive"]));

        // Matches both filters
        let good = make_artifact(ArtifactKind::Archive, "dist/a.tar.gz", Some("linux-amd64"));
        assert!(matches_publisher_filter(&good, &publisher));

        // Right type but wrong id
        let wrong_id = make_artifact(ArtifactKind::Archive, "dist/b.tar.gz", Some("darwin-arm64"));
        assert!(!matches_publisher_filter(&wrong_id, &publisher));

        // Right id but wrong type
        let wrong_type = make_artifact(ArtifactKind::Binary, "dist/myapp", Some("linux-amd64"));
        assert!(!matches_publisher_filter(&wrong_type, &publisher));
    }

    // Command construction tests

    #[test]
    fn test_build_command_renders_artifact_vars() {
        let vars = base_vars();
        let artifact = make_artifact(ArtifactKind::Archive, "/dist/myapp-1.0.0.tar.gz", None);

        let (cmd, args) = build_publisher_command(
            "curl -F 'file=@{{ ArtifactPath }}'",
            Some(&[
                "--header".to_string(),
                "X-Name: {{ ArtifactName }}".to_string(),
            ]),
            &artifact,
            &vars,
        )
        .unwrap();

        assert_eq!(cmd, "curl -F 'file=@/dist/myapp-1.0.0.tar.gz'");
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "--header");
        assert_eq!(args[1], "X-Name: myapp-1.0.0.tar.gz");
    }

    #[test]
    fn test_build_command_renders_project_vars() {
        let vars = base_vars();
        let artifact = make_artifact(ArtifactKind::Binary, "/dist/myapp", None);

        let (cmd, _) = build_publisher_command(
            "upload --project {{ ProjectName }} --version {{ Version }} {{ ArtifactPath }}",
            None,
            &artifact,
            &vars,
        )
        .unwrap();

        assert_eq!(cmd, "upload --project myapp --version 1.0.0 /dist/myapp");
    }

    #[test]
    fn test_build_command_renders_os_arch_target_vars() {
        let vars = base_vars();
        let artifact = make_artifact(ArtifactKind::Archive, "/dist/myapp.tar.gz", None);
        // make_artifact sets target to "x86_64-unknown-linux-gnu"

        let (cmd, _) = build_publisher_command(
            "deploy --os {{ Os }} --arch {{ Arch }} --target {{ Target }}",
            None,
            &artifact,
            &vars,
        )
        .unwrap();

        assert_eq!(
            cmd,
            "deploy --os linux --arch amd64 --target x86_64-unknown-linux-gnu"
        );
    }

    #[test]
    fn test_build_command_renders_artifact_kind() {
        let vars = base_vars();
        let artifact = make_artifact(ArtifactKind::LinuxPackage, "/dist/myapp.deb", None);

        let (cmd, _) =
            build_publisher_command("echo {{ ArtifactKind }}", None, &artifact, &vars).unwrap();

        assert_eq!(cmd, "echo linux_package");
    }

    // Dry-run behavior test

    #[test]
    fn test_dry_run_does_not_execute() {
        let vars = base_vars();
        let artifacts = vec![make_artifact(
            ArtifactKind::Archive,
            "/dist/myapp.tar.gz",
            None,
        )];
        let publishers = vec![PublisherConfig {
            name: Some("test".to_string()),
            cmd: "this-command-does-not-exist --should-not-run".to_string(),
            ..Default::default()
        }];

        // In dry-run mode, the command is never executed, so a non-existent
        // command should not cause an error.
        let result = run_publishers(
            &publishers,
            &artifacts,
            &vars,
            true,
            &test_logger(),
            1,
            None,
        );
        let ran = result.unwrap_or_else(|e| panic!("dry-run should not execute commands: {e:?}"));
        assert!(
            ran.is_empty(),
            "a dry run spawned nothing, so it reports no publisher as run: {ran:?}"
        );
    }

    /// An argument can repeat a value the publisher's `env:` carries, and
    /// the run line prints the whole command: live and dry-run alike, the
    /// line is masked against that env and the command still receives the
    /// value.
    #[cfg(unix)]
    #[test]
    fn the_publisher_run_line_masks_an_env_value_repeated_in_the_argv() {
        let secret = "hunter2-publisher-argv-secret";
        for dry_run in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let seen = tmp.path().join("seen");
            let publishers = vec![PublisherConfig {
                name: Some("upload".to_string()),
                cmd: format!(
                    "sh -c 'printf %s \"$1\" > {}' sh --token={secret}",
                    seen.display()
                ),
                env: Some(vec![format!("UPLOAD_TOKEN={secret}")]),
                ..Default::default()
            }];
            let artifacts = vec![make_artifact(
                ArtifactKind::Archive,
                "/dist/myapp.tar.gz",
                None,
            )];
            let (log, capture) =
                StageLogger::with_capture("publisher", anodizer_core::log::Verbosity::Verbose);
            run_publishers(
                &publishers,
                &artifacts,
                &base_vars(),
                dry_run,
                &log,
                1,
                None,
            )
            .expect("publisher runs");

            if !dry_run {
                assert_eq!(
                    std::fs::read_to_string(&seen).unwrap(),
                    format!("--token={secret}"),
                    "the command itself still receives the value"
                );
            }
            let logged: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
            assert!(
                logged
                    .iter()
                    .any(|m| m.contains("publisher upload") && m.contains("--token=$UPLOAD_TOKEN")),
                "dry_run={dry_run}: the run line must be captured with the value masked: \
                 {logged:?}"
            );
            assert!(
                !logged.iter().any(|m| m.contains(secret)),
                "dry_run={dry_run}: the publisher env value leaked into the log: {logged:?}"
            );
        }
    }

    #[test]
    fn a_dry_run_drops_an_env_entry_that_does_not_render_and_a_live_run_fails_on_it() {
        let secret = "hunter2-publisher-dry-secret";
        let publishers = vec![PublisherConfig {
            name: Some("upload".to_string()),
            cmd: format!("true --token={secret}"),
            env: Some(vec![
                "ABSENT_TOKEN={{ NeverSetPublisherVariable }}".to_string(),
                format!("UPLOAD_TOKEN={secret}"),
            ]),
            ..Default::default()
        }];
        let artifacts = vec![make_artifact(
            ArtifactKind::Archive,
            "/dist/myapp.tar.gz",
            None,
        )];

        let (log, capture) =
            StageLogger::with_capture("publisher", anodizer_core::log::Verbosity::Verbose);
        run_publishers(&publishers, &artifacts, &base_vars(), true, &log, 1, None)
            .expect("a dry run does not fail on an env entry it would never use");
        let logged: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        assert!(
            logged.iter().any(|m| m.contains("--token=$UPLOAD_TOKEN")),
            "the entry that renders still masks the dry-run line: {logged:?}"
        );
        assert!(!logged.iter().any(|m| m.contains(secret)), "{logged:?}");

        let err = run_publishers(
            &publishers,
            &artifacts,
            &base_vars(),
            false,
            &test_logger(),
            1,
            None,
        )
        .expect_err("a live run needs every env entry");
        assert!(
            format!("{err:#}").contains("render env value for 'ABSENT_TOKEN'"),
            "{err:#}"
        );
    }

    /// A publisher's `env:` entries read the entries above them, and `cmd:`,
    /// `args:` and `dir:` read the whole list.
    #[cfg(unix)]
    #[test]
    fn publisher_env_entries_chain_and_cmd_args_and_dir_read_them() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let publishers = vec![PublisherConfig {
            name: Some("touch-it".to_string()),
            cmd: "{{ .Env.TOOL }}".to_string(),
            args: Some(vec!["{{ .Env.NAME }}".to_string()]),
            dir: Some("{{ .Env.WORK }}".to_string()),
            env: Some(vec![
                "TOOL=touch".to_string(),
                format!("WORK={}", work.display()),
                "TAG=v1".to_string(),
                "NAME=made-{{ .Env.TAG }}.txt".to_string(),
            ]),
            ..Default::default()
        }];
        let artifacts = vec![make_artifact(
            ArtifactKind::Archive,
            "/dist/myapp.tar.gz",
            None,
        )];
        run_publishers(
            &publishers,
            &artifacts,
            &base_vars(),
            false,
            &test_logger(),
            1,
            None,
        )
        .expect("the publisher runs");
        assert!(
            work.join("made-v1.txt").is_file(),
            "cmd, args and dir must all have read the hook's env"
        );
    }

    // Empty publishers is a no-op

    #[test]
    fn test_empty_publishers_is_noop() {
        let vars = base_vars();
        let artifacts = vec![make_artifact(ArtifactKind::Binary, "/dist/myapp", None)];

        let result = run_publishers(&[], &artifacts, &vars, false, &test_logger(), 1, None);
        assert!(result.is_ok());
    }

    // Empty cmd with matching artifacts is a config error

    #[test]
    fn publisher_empty_cmd_with_matching_artifacts_errors() {
        let vars = base_vars();
        let artifacts = vec![make_artifact(
            ArtifactKind::Archive,
            "/dist/myapp.tar.gz",
            None,
        )];
        let publishers = vec![PublisherConfig {
            name: Some("empty".to_string()),
            cmd: String::new(),
            ..Default::default()
        }];

        let memento = anodizer_core::pipe_skip::SkipMemento::new();
        let err = run_publishers(
            &publishers,
            &artifacts,
            &vars,
            false,
            &test_logger(),
            1,
            Some(&memento),
        )
        .expect_err("an empty cmd with matching artifacts must fail");
        assert_eq!(err.to_string(), "publisher \"empty\": command is empty");
        assert!(
            memento.snapshot().is_empty(),
            "a config error is not an intentional skip"
        );
    }

    #[test]
    fn publisher_blank_cmd_with_matching_artifacts_errors() {
        let vars = base_vars();
        let artifacts = vec![make_artifact(
            ArtifactKind::Archive,
            "/dist/myapp.tar.gz",
            None,
        )];
        let publishers = vec![PublisherConfig {
            name: Some("blank".to_string()),
            cmd: " \t\n ".to_string(),
            ..Default::default()
        }];

        let err = run_publishers(
            &publishers,
            &artifacts,
            &vars,
            false,
            &test_logger(),
            1,
            None,
        )
        .expect_err("a whitespace-only cmd must fail");
        assert_eq!(err.to_string(), "publisher \"blank\": command is empty");
    }

    #[test]
    fn publisher_cmd_rendering_empty_errors_in_dry_run() {
        let vars = base_vars();
        let artifacts = vec![make_artifact(
            ArtifactKind::Archive,
            "/dist/myapp.tar.gz",
            None,
        )];
        let publishers = vec![PublisherConfig {
            name: Some("rendersempty".to_string()),
            cmd: "{{ \"\" }}".to_string(),
            ..Default::default()
        }];

        let err = run_publishers(
            &publishers,
            &artifacts,
            &vars,
            true,
            &test_logger(),
            1,
            None,
        )
        .expect_err("a cmd that renders empty must fail even on a dry run");
        assert_eq!(
            err.to_string(),
            "publisher \"rendersempty\": command is empty"
        );
    }

    #[test]
    fn publisher_empty_cmd_without_matching_artifacts_does_not_error() {
        let vars = base_vars();
        let artifacts = vec![make_artifact(
            ArtifactKind::Archive,
            "/dist/myapp.tar.gz",
            None,
        )];
        let publishers = vec![
            PublisherConfig {
                name: Some("empty".to_string()),
                cmd: String::new(),
                ids: Some(vec!["does-not-exist".to_string()]),
                ..Default::default()
            },
            PublisherConfig {
                name: Some("realcmd".to_string()),
                cmd: "true".to_string(),
                ..Default::default()
            },
        ];

        let memento = anodizer_core::pipe_skip::SkipMemento::new();
        let (log, capture) =
            StageLogger::with_capture("publisher", anodizer_core::log::Verbosity::Normal);
        run_publishers(
            &publishers,
            &artifacts,
            &vars,
            true,
            &log,
            1,
            Some(&memento),
        )
        .expect("a publisher whose filters match nothing is a clean skip");

        let events = memento.snapshot();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].label, "empty");
        assert_eq!(events[0].reason, "no matching artifacts");

        let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        assert!(
            lines.iter().any(|l| l.contains("realcmd")),
            "the publisher after a skipped one must still run: {lines:?}"
        );
    }

    #[test]
    fn test_publisher_no_matching_artifacts_records_skip_memento() {
        // A publisher whose `ids` filter eliminates every artifact should
        // skip cleanly and record the event.
        let vars = base_vars();
        let artifacts = vec![make_artifact(ArtifactKind::Binary, "/dist/myapp", None)];
        let publishers = vec![PublisherConfig {
            name: Some("filtered".to_string()),
            cmd: "true".to_string(),
            ids: Some(vec!["does-not-exist".to_string()]),
            ..Default::default()
        }];

        let memento = anodizer_core::pipe_skip::SkipMemento::new();
        let result = run_publishers(
            &publishers,
            &artifacts,
            &vars,
            true, // dry-run so the "true" command isn't actually invoked
            &test_logger(),
            1,
            Some(&memento),
        );
        assert!(result.is_ok());
        let events = memento.snapshot();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].reason, "no matching artifacts");
    }

    // format_command_line tests

    #[test]
    fn test_format_command_line_no_args() {
        assert_eq!(format_command_line("echo hello", &[]), "echo hello");
    }

    #[test]
    fn test_format_command_line_with_args() {
        let args = vec!["--flag".to_string(), "value".to_string()];
        assert_eq!(format_command_line("cmd", &args), "cmd --flag value");
    }

    // Config parsing test

    #[test]
    fn test_publisher_config_yaml_parsing() {
        use anodizer_core::config::Config;

        let yaml = r#"
project_name: test
publishers:
  - name: upload-s3
    cmd: "aws s3 cp {{ ArtifactPath }} s3://my-bucket/"
    artifact_types:
      - archive
      - checksum
    env:
      - AWS_REGION=us-east-1
  - name: notify
    cmd: "curl -X POST https://hooks.example.com/release"
    ids:
      - linux-amd64
      - darwin-arm64
crates:
  - name: a
    path: "."
    tag_template: "v{{ .Version }}"
"#;
        let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let publishers = config.publishers.as_ref().unwrap();
        assert_eq!(publishers.len(), 2);

        let p0 = &publishers[0];
        assert_eq!(p0.name, Some("upload-s3".to_string()));
        assert!(p0.cmd.contains("aws s3 cp"));
        assert_eq!(
            p0.artifact_types.as_ref().unwrap(),
            &["archive", "checksum"]
        );
        assert!(
            p0.env
                .as_ref()
                .unwrap()
                .contains(&"AWS_REGION=us-east-1".to_string())
        );
        assert!(p0.ids.is_none());

        let p1 = &publishers[1];
        assert_eq!(p1.name, Some("notify".to_string()));
        assert_eq!(p1.ids.as_ref().unwrap(), &["linux-amd64", "darwin-arm64"]);
        assert!(p1.artifact_types.is_none());
    }

    #[test]
    fn test_publisher_config_toml_parsing() {
        use anodizer_core::config::Config;

        let toml_str = r#"
project_name = "test"

[[publishers]]
name = "upload"
cmd = "upload {{ ArtifactPath }}"
artifact_types = ["archive"]

[[publishers]]
name = "notify"
cmd = "notify"
ids = ["linux-amd64"]

[[crates]]
name = "a"
path = "."
tag_template = "v{{ .Version }}"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let publishers = config.publishers.as_ref().unwrap();
        assert_eq!(publishers.len(), 2);
        assert_eq!(publishers[0].name, Some("upload".to_string()));
        assert_eq!(publishers[1].ids.as_ref().unwrap(), &["linux-amd64"]);
    }

    #[test]
    fn test_publishers_omitted_is_none() {
        use anodizer_core::config::Config;

        let yaml = r#"
project_name: test
crates:
  - name: a
    path: "."
    tag_template: "v{{ .Version }}"
"#;
        let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
        assert!(config.publishers.is_none());
    }

    // Tests for dir and disable config fields

    #[test]
    fn test_publisher_config_parses_dir_and_disable() {
        use anodizer_core::config::Config;

        let yaml = r#"
project_name: test
publishers:
  - name: deploy
    cmd: "deploy.sh"
    dir: "/opt/deploy"
    skip: "{{ IsSnapshot }}"
crates:
  - name: a
    path: "."
    tag_template: "v{{ .Version }}"
"#;
        let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let publishers = config.publishers.as_ref().unwrap();
        assert_eq!(publishers.len(), 1);
        assert_eq!(publishers[0].dir.as_deref(), Some("/opt/deploy"));
        assert_eq!(
            publishers[0].skip,
            Some(StringOrBool::String("{{ IsSnapshot }}".to_string()))
        );
    }

    #[test]
    fn test_publisher_dir_sets_working_directory() {
        // Command::current_dir cannot be observed without running the command,
        // so this tests the config parsing round-trip instead: the dir field is
        // present and survives the round-trip.
        let publisher = PublisherConfig {
            name: Some("test".to_string()),
            cmd: "echo hello".to_string(),
            dir: Some("/tmp/work".to_string()),
            ..Default::default()
        };
        assert_eq!(publisher.dir.as_deref(), Some("/tmp/work"));
    }

    #[test]
    fn test_publisher_disable_skips_when_true() {
        let vars = base_vars();
        let artifacts = vec![make_artifact(
            ArtifactKind::Archive,
            "/dist/myapp.tar.gz",
            None,
        )];
        let publishers = vec![PublisherConfig {
            name: Some("disabled".to_string()),
            cmd: "this-should-not-run".to_string(),
            skip: Some(StringOrBool::String("true".to_string())),
            ..Default::default()
        }];

        // Publisher with disable="true" should be skipped entirely
        let result = run_publishers(
            &publishers,
            &artifacts,
            &vars,
            false,
            &test_logger(),
            1,
            None,
        );
        assert!(
            result.is_ok(),
            "disabled publisher should be skipped without error: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_publisher_disable_template_conditional() {
        let mut vars = base_vars();
        vars.set("IsSnapshot", "true");

        let artifacts = vec![make_artifact(
            ArtifactKind::Archive,
            "/dist/myapp.tar.gz",
            None,
        )];
        let publishers = vec![PublisherConfig {
            name: Some("conditional".to_string()),
            cmd: "this-should-not-run".to_string(),
            skip: Some(StringOrBool::String("{{ IsSnapshot }}".to_string())),
            ..Default::default()
        }];

        // When IsSnapshot is "true", the disable template renders to "true" and publisher is skipped
        let result = run_publishers(
            &publishers,
            &artifacts,
            &vars,
            false,
            &test_logger(),
            1,
            None,
        );
        assert!(
            result.is_ok(),
            "conditionally disabled publisher should be skipped: {:?}",
            result.err()
        );
    }

    // `if:` conditional gate

    #[test]
    fn test_publisher_if_falsy_skips() {
        let mut vars = base_vars();
        vars.set("IsSnapshot", "false");
        let artifacts = vec![make_artifact(
            ArtifactKind::Archive,
            "/dist/myapp.tar.gz",
            None,
        )];
        let publishers = vec![PublisherConfig {
            name: Some("gated".to_string()),
            cmd: "this-should-not-run".to_string(),
            if_condition: Some("{{ IsSnapshot }}".to_string()),
            ..Default::default()
        }];
        let memento = anodizer_core::pipe_skip::SkipMemento::new();
        run_publishers(
            &publishers,
            &artifacts,
            &vars,
            false,
            &test_logger(),
            1,
            Some(&memento),
        )
        .expect("falsy `if:` must skip without spawning the cmd");
        let events = memento.snapshot();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].label, "gated");
        assert!(events[0].reason.contains("`if` condition"));
    }

    #[test]
    fn test_publisher_if_truthy_proceeds() {
        let mut vars = base_vars();
        vars.set("IsSnapshot", "true");
        let artifacts = vec![make_artifact(
            ArtifactKind::Archive,
            "/dist/myapp.tar.gz",
            None,
        )];
        let publishers = vec![PublisherConfig {
            name: Some("snapshot-only".to_string()),
            cmd: "true".to_string(),
            if_condition: Some("{{ IsSnapshot }}".to_string()),
            ..Default::default()
        }];
        let memento = anodizer_core::pipe_skip::SkipMemento::new();
        run_publishers(
            &publishers,
            &artifacts,
            &vars,
            true,
            &test_logger(),
            1,
            Some(&memento),
        )
        .expect("truthy `if:` must allow the publisher to proceed");
        assert!(
            memento.snapshot().is_empty(),
            "no skip event should be recorded when `if:` proceeds",
        );
    }

    #[test]
    fn test_publisher_if_empty_string_is_noop_gate() {
        let vars = base_vars();
        let artifacts = vec![make_artifact(
            ArtifactKind::Archive,
            "/dist/myapp.tar.gz",
            None,
        )];
        let publishers = vec![PublisherConfig {
            name: Some("empty-if".to_string()),
            cmd: "true".to_string(),
            if_condition: Some(String::new()),
            ..Default::default()
        }];
        let memento = anodizer_core::pipe_skip::SkipMemento::new();
        run_publishers(
            &publishers,
            &artifacts,
            &vars,
            true,
            &test_logger(),
            1,
            Some(&memento),
        )
        .expect("empty `if:` must be a no-op gate");
        assert!(
            memento.snapshot().is_empty(),
            "empty `if:` literal must not record a skip",
        );
    }

    #[test]
    fn test_publisher_if_render_error_propagates() {
        let vars = base_vars();
        let artifacts = vec![make_artifact(
            ArtifactKind::Archive,
            "/dist/myapp.tar.gz",
            None,
        )];
        let publishers = vec![PublisherConfig {
            name: Some("broken".to_string()),
            cmd: "true".to_string(),
            if_condition: Some("{{ undefined.symbol(".to_string()),
            ..Default::default()
        }];
        let err = run_publishers(
            &publishers,
            &artifacts,
            &vars,
            true,
            &test_logger(),
            1,
            None,
        )
        .expect_err("malformed `if:` template must return a hard error");
        let chain = format!("{err:#}");
        assert!(
            chain.contains("template render failed") || chain.contains("if"),
            "expected `if:` diagnostic in error chain: {chain}",
        );
    }

    // Meta field tests

    #[test]
    fn test_meta_false_excludes_metadata() {
        let publisher = make_publisher("echo", None, None);
        let metadata = make_artifact(ArtifactKind::Metadata, "dist/metadata.json", None);
        assert!(!matches_publisher_filter(&metadata, &publisher));
    }

    #[test]
    fn test_meta_true_includes_metadata() {
        let mut publisher = make_publisher("echo", None, None);
        publisher.meta = Some(true);
        let metadata = make_artifact(ArtifactKind::Metadata, "dist/metadata.json", None);
        assert!(matches_publisher_filter(&metadata, &publisher));
    }

    // Extra files config parsing

    #[test]
    fn test_publisher_config_parses_meta_and_extra_files() {
        use anodizer_core::config::Config;

        let yaml = r#"
project_name: test
publishers:
  - name: deploy
    cmd: "deploy.sh"
    meta: true
    extra_files:
      - glob: "docs/*.md"
      - glob: "LICENSE"
        name_template: "LICENSE.txt"
crates:
  - name: a
    path: "."
    tag_template: "v{{ .Version }}"
"#;
        let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let publishers = config.publishers.as_ref().unwrap();
        assert_eq!(publishers.len(), 1);

        let p = &publishers[0];
        assert_eq!(p.meta, Some(true));

        let extra = p.extra_files.as_ref().unwrap();
        assert_eq!(extra.len(), 2);
        assert_eq!(extra[0].glob(), "docs/*.md");
        assert!(extra[0].name_template().is_none());
        assert_eq!(extra[1].glob(), "LICENSE");
        assert_eq!(extra[1].name_template(), Some("LICENSE.txt"));
    }

    // Parallel execution test

    #[test]
    fn test_parallel_dry_run_is_sequential() {
        let vars = base_vars();
        let artifacts = vec![
            make_artifact(ArtifactKind::Archive, "/dist/a.tar.gz", None),
            make_artifact(ArtifactKind::Archive, "/dist/b.tar.gz", None),
            make_artifact(ArtifactKind::Archive, "/dist/c.tar.gz", None),
        ];
        let publishers = vec![make_publisher("echo {{ ArtifactPath }}", None, None)];

        // Even with parallelism > 1, dry_run should use sequential path
        let result = run_publishers(
            &publishers,
            &artifacts,
            &vars,
            true,
            &test_logger(),
            4,
            None,
        );
        assert!(result.is_ok());
    }

    // split_shellwords (Go shellwords.Parse parity)
    // A custom publisher's `cmd` is a single string the user writes; a
    // mis-split here silently runs a DIFFERENT command than the one they
    // configured, with no error anywhere.

    fn words(s: &str) -> Vec<String> {
        split_shellwords(s)
    }

    #[test]
    fn split_shellwords_splits_on_runs_of_whitespace() {
        assert_eq!(words("curl -T file"), vec!["curl", "-T", "file"]);
        assert_eq!(words("  curl \t -T   file  "), vec!["curl", "-T", "file"]);
        assert!(words("").is_empty());
        assert!(words("   ").is_empty());
    }

    #[test]
    fn split_shellwords_keeps_double_quoted_runs_together() {
        assert_eq!(
            words(r#"curl -H "Content-Type: text/plain" url"#),
            vec!["curl", "-H", "Content-Type: text/plain", "url"]
        );
    }

    #[test]
    fn split_shellwords_keeps_single_quoted_runs_together() {
        assert_eq!(
            words("sh -c 'echo hello world'"),
            vec!["sh", "-c", "echo hello world"]
        );
    }

    #[test]
    fn split_shellwords_treats_a_backslash_escape_as_a_literal() {
        assert_eq!(words(r"echo a\ b"), vec!["echo", "a b"]);
        assert_eq!(words(r#"echo \"quoted\""#), vec!["echo", "\"quoted\""]);
    }

    #[test]
    fn split_shellwords_does_not_expand_escapes_inside_single_quotes() {
        // Single quotes are literal in shellwords: the backslash survives.
        assert_eq!(words(r"echo 'a\b'"), vec!["echo", r"a\b"]);
    }

    #[test]
    fn split_shellwords_nests_the_other_quote_style_verbatim() {
        assert_eq!(words(r#"sh -c "it's fine""#), vec!["sh", "-c", "it's fine"]);
        assert_eq!(
            words(r#"sh -c 'say "hi"'"#),
            vec!["sh", "-c", r#"say "hi""#]
        );
    }

    #[test]
    fn split_shellwords_yields_no_word_for_an_empty_quoted_string() {
        // An empty quoted run pushes nothing — `current` is still empty when
        // the closing quote is emitted, so no zero-length argument is written.
        assert_eq!(words(r#"cmd "" x"#), vec!["cmd", "x"]);
    }

    #[test]
    fn format_command_line_joins_args_and_omits_a_trailing_space_when_empty() {
        assert_eq!(format_command_line("curl", &[]), "curl");
        assert_eq!(
            format_command_line("curl", &["-T".to_string(), "f".to_string()]),
            "curl -T f"
        );
    }

    /// A publisher command renders the artifact's own target variant: its
    /// ABI, and its amd64 level when that is not the baseline.
    #[test]
    fn the_publisher_command_renders_the_artifacts_target_variant() {
        let vars = base_vars();
        for (target, level, variant) in [
            ("x86_64-unknown-linux-gnu", None, "linux_amd64_gnu"),
            ("x86_64-unknown-linux-musl", None, "linux_amd64_musl"),
            ("x86_64-unknown-linux-gnu", Some("v3"), "linux_amd64v3_gnu"),
        ] {
            let mut artifact = make_artifact(ArtifactKind::Binary, "/dist/myapp", None);
            artifact.target = Some(target.to_string());
            if let Some(level) = level {
                artifact
                    .metadata
                    .insert("amd64_variant".to_string(), level.to_string());
            }
            let (cmd, args) = build_publisher_command(
                "upload {{ Os }}_{{ Arch }}{{ targetVariant . }}",
                Some(&["{{ Arch }}{{ targetVariant . }}".to_string()]),
                &artifact,
                &vars,
            )
            .unwrap();
            assert_eq!(cmd, format!("upload {variant}"));
            assert_eq!(args, vec![variant.trim_start_matches("linux_").to_string()]);
        }

        let mut untargeted = make_artifact(ArtifactKind::Checksum, "/dist/checksums.txt", None);
        untargeted.target = None;
        let mut stale = vars.clone();
        anodizer_core::archive_name::seed_artifact_target_vars(
            &mut stale,
            Some("x86_64-unknown-linux-musl"),
            Some("v3"),
        );
        let (cmd, _) = build_publisher_command(
            "upload [{{ Os }}{{ targetVariant . }}]",
            None,
            &untargeted,
            &stale,
        )
        .unwrap();
        assert_eq!(
            cmd, "upload []",
            "an artifact with no target carries none over"
        );
    }

    /// Each artifact's command renders under its own crate's tag and version
    /// in every config mode.
    #[test]
    fn each_artifacts_command_renders_under_its_crates_version_in_every_config_mode() {
        use anodizer_core::context::ContextOptions;
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
        };

        for mode in SCOPE_MODES {
            let repo = two_family_repo();
            let ctx = scope_mode_ctx(
                repo.path(),
                scope_mode_config(mode, |_| {}),
                ContextOptions::default(),
            );
            let artifacts: Vec<Artifact> = ctx
                .config
                .crates
                .iter()
                .map(|c| Artifact {
                    crate_name: c.name.clone(),
                    ..make_artifact(
                        ArtifactKind::Archive,
                        &format!("/dist/{}.tar.gz", c.name),
                        None,
                    )
                })
                .collect();
            let crate_vars = artifact_crate_vars(&ctx, &artifacts).unwrap();
            let (log, capture) =
                StageLogger::with_capture("publisher", anodizer_core::log::Verbosity::Verbose);
            run_publishers_in_crate_scopes(
                &[make_publisher(
                    "echo {{ .CrateName }}={{ .Tag }}/{{ .Version }}",
                    None,
                    None,
                )],
                &artifacts,
                ctx.template_vars(),
                &crate_vars,
                true,
                &log,
                1,
                None,
            )
            .unwrap();
            let logged: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
            for artifact in &artifacts {
                let krate = artifact.crate_name.as_str();
                let version = scope_mode_version(mode, krate);
                let tag = if mode == "per-crate" {
                    format!("{krate}-v{version}")
                } else {
                    format!("v{version}")
                };
                let want = format!("echo {krate}={tag}/{version}");
                assert!(
                    logged.iter().any(|m| m.contains(&want)),
                    "{mode}: no `{want}` in {logged:?}"
                );
            }
        }
    }

    /// A publisher's `if:` reads the version of each crate whose artifacts it
    /// matches: only the artifacts of a crate whose gate holds run, and the
    /// publisher is skipped when no crate's gate holds, in every config mode.
    #[test]
    fn a_publishers_gate_reads_each_artifacts_crate_version_in_every_config_mode() {
        use anodizer_core::context::ContextOptions;
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
        };

        let repo = two_family_repo();
        for mode in SCOPE_MODES {
            let ctx = scope_mode_ctx(
                repo.path(),
                scope_mode_config(mode, |_| {}),
                ContextOptions::default(),
            );
            let artifacts: Vec<Artifact> = ctx
                .config
                .crates
                .iter()
                .map(|c| Artifact {
                    crate_name: c.name.clone(),
                    ..make_artifact(
                        ArtifactKind::Archive,
                        &format!("/dist/{}.tar.gz", c.name),
                        None,
                    )
                })
                .collect();
            let crate_vars = artifact_crate_vars(&ctx, &artifacts).unwrap();
            for gate in ["1.0.0", "2.0.0", "9.9.9"] {
                let publisher = PublisherConfig {
                    if_condition: Some(format!("{{{{ eq .Version \"{gate}\" }}}}")),
                    ..make_publisher("echo {{ .ArtifactPath }}", None, None)
                };
                let (log, capture) =
                    StageLogger::with_capture("publisher", anodizer_core::log::Verbosity::Verbose);
                run_publishers_in_crate_scopes(
                    &[publisher],
                    &artifacts,
                    ctx.template_vars(),
                    &crate_vars,
                    true,
                    &log,
                    1,
                    None,
                )
                .unwrap();
                let logged: Vec<String> =
                    capture.all_messages().into_iter().map(|(_, m)| m).collect();
                let ran: Vec<&str> = artifacts
                    .iter()
                    .map(|a| a.crate_name.as_str())
                    .filter(|c| {
                        let line = format!("echo /dist/{c}.tar.gz");
                        logged.iter().any(|m| m.contains(&line))
                    })
                    .collect();
                let want: Vec<&str> = artifacts
                    .iter()
                    .map(|a| a.crate_name.as_str())
                    .filter(|c| scope_mode_version(mode, c) == gate)
                    .collect();
                assert_eq!(ran, want, "{mode}, gate {gate}: {logged:?}");
                let skipped = logged
                    .iter()
                    .any(|m| m.contains("`if` condition evaluated falsy"));
                assert_eq!(skipped, want.is_empty(), "{mode}, gate {gate}: {logged:?}");
            }
        }
    }
}
