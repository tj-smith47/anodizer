//! Shared utility for processing `templated_extra_files` across stages.
//!
//! Unlike regular `extra_files` (which copy files as-is), `templated_extra_files`
//! reads file contents, renders them through the template engine, and writes the
//! rendered output.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};

use crate::config::TemplatedExtraFile;
use crate::context::Context;
use crate::template::TemplateVars;

/// Process templated_extra_files: read each src, render contents through
/// the template engine, write rendered output to `output_dir/dst`.
/// Returns list of `(output_path, dst_name)` pairs.
///
/// On a dry run every file is still read and rendered, so a broken template
/// fails the same way, and the returned paths are the ones a real run
/// writes, but nothing is written: a populated dist blocks the next real run.
pub fn process_templated_extra_files(
    specs: &[TemplatedExtraFile],
    ctx: &Context,
    output_dir: &Path,
    stage_name: &str,
) -> anyhow::Result<Vec<(PathBuf, String)>> {
    Ok(
        process_templated_extra_files_rendered(specs, ctx, output_dir, stage_name)?
            .into_iter()
            .map(|(path, dst, _)| (path, dst))
            .collect(),
    )
}

/// Like [`process_templated_extra_files`], with each file's rendered text
/// beside its path and `dst` name, so a caller can compare what two
/// renders of one path hold, a dry run (which writes nothing) included.
pub fn process_templated_extra_files_rendered(
    specs: &[TemplatedExtraFile],
    ctx: &Context,
    output_dir: &Path,
    stage_name: &str,
) -> anyhow::Result<Vec<(PathBuf, String, String)>> {
    render_templated_extra_files(
        specs,
        ctx.template_vars(),
        output_dir,
        stage_name,
        ctx.is_dry_run(),
    )
}

/// Like [`process_templated_extra_files`] but accepts raw [`TemplateVars`]
/// instead of a full [`Context`]. Used by the publisher stage which does not
/// have access to a Context.
pub fn process_templated_extra_files_with_vars(
    specs: &[TemplatedExtraFile],
    vars: &TemplateVars,
    output_dir: &Path,
    stage_name: &str,
) -> anyhow::Result<Vec<(PathBuf, String)>> {
    Ok(
        render_templated_extra_files(specs, vars, output_dir, stage_name, false)?
            .into_iter()
            .map(|(path, dst, _)| (path, dst))
            .collect(),
    )
}

fn render_templated_extra_files(
    specs: &[TemplatedExtraFile],
    vars: &TemplateVars,
    output_dir: &Path,
    stage_name: &str,
    dry_run: bool,
) -> anyhow::Result<Vec<(PathBuf, String, String)>> {
    let render_fn = |tmpl: &str| -> anyhow::Result<String> { crate::template::render(tmpl, vars) };

    let mut results = Vec::new();
    for spec in specs {
        // Read source file
        let src_content = std::fs::read_to_string(&spec.src)
            .with_context(|| format!("{}: read templated file '{}'", stage_name, spec.src))?;
        // Render contents through template engine
        let rendered = render_fn(&src_content)
            .with_context(|| format!("{}: render templated file '{}'", stage_name, spec.src))?;
        // Determine destination name (render dst through template engine if set)
        let dst_name = if let Some(ref d) = spec.dst {
            render_fn(d)
                .with_context(|| format!("{}: render dst for '{}'", stage_name, spec.src))?
        } else {
            let name = Path::new(&spec.src)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            name.strip_suffix(".tpl").unwrap_or(&name).to_string()
        };

        // Reject path traversal: dst must be a relative path with no ".." components
        if dst_name.contains("..") || Path::new(&dst_name).is_absolute() {
            bail!(
                "{}: templated_extra_files dst '{}' must be a relative path within output directory (no '..' or absolute paths)",
                stage_name,
                dst_name
            );
        }

        let output_path = output_dir.join(&dst_name);
        if dry_run {
            if let Some(mode_str) = &spec.mode
                && crate::config::parse_octal_mode(mode_str).is_none()
            {
                bail!(
                    "{}: invalid mode '{}' for templated file '{}'",
                    stage_name,
                    mode_str,
                    spec.src
                );
            }
            results.push((output_path, dst_name, rendered));
            continue;
        }
        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&output_path, &rendered).with_context(|| {
            format!(
                "{}: write templated file '{}'",
                stage_name,
                crate::path_util::display_path(&output_path)
            )
        })?;

        // Apply file mode if specified (unix only)
        #[cfg(unix)]
        if let Some(mode_str) = &spec.mode {
            if let Some(mode_val) = crate::config::parse_octal_mode(mode_str) {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&output_path, std::fs::Permissions::from_mode(mode_val))
                    .with_context(|| {
                    format!(
                        "{}: set mode on '{}'",
                        stage_name,
                        crate::path_util::display_path(&output_path)
                    )
                })?;
            } else {
                bail!(
                    "{}: invalid mode '{}' for templated file '{}'",
                    stage_name,
                    mode_str,
                    spec.src
                );
            }
        }

        results.push((output_path, dst_name, rendered));
    }
    Ok(results)
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::TestContextBuilder;

    #[test]
    fn test_renders_template_variables() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("readme.tpl");
        std::fs::write(&src, "Project: {{ .ProjectName }}, Version: {{ .Version }}").unwrap();

        let ctx = TestContextBuilder::new()
            .project_name("myapp")
            .tag("v1.2.3")
            .build();

        let out_dir = tmp.path().join("output");
        let specs = vec![TemplatedExtraFile {
            src: src.to_string_lossy().to_string(),
            dst: Some("README.txt".to_string()),
            mode: None,
        }];

        let results = process_templated_extra_files(&specs, &ctx, &out_dir, "test").unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].1, "README.txt");

        let content = std::fs::read_to_string(&results[0].0).unwrap();
        assert_eq!(content, "Project: myapp, Version: 1.2.3");
    }

    #[test]
    fn a_dry_run_renders_every_file_and_writes_none() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("readme.tpl");
        std::fs::write(&src, "{{ .ProjectName }} {{ .Version }}").unwrap();
        let mut ctx = TestContextBuilder::new()
            .project_name("myapp")
            .tag("v1.2.3")
            .build();
        ctx.options.dry_run = true;
        let out_dir = tmp.path().join("dist");
        let specs = vec![TemplatedExtraFile {
            src: src.to_string_lossy().to_string(),
            dst: Some("sub/README.txt".to_string()),
            mode: None,
        }];
        let results = process_templated_extra_files(&specs, &ctx, &out_dir, "test").unwrap();
        assert_eq!(
            results,
            vec![(out_dir.join("sub/README.txt"), "sub/README.txt".to_string())]
        );
        assert!(
            !out_dir.exists(),
            "a dry run wrote into {}",
            out_dir.display()
        );

        std::fs::write(&src, "{{ .Nope }}").unwrap();
        let err = process_templated_extra_files(&specs, &ctx, &out_dir, "test").unwrap_err();
        assert!(
            format!("{err:#}").contains("render templated file"),
            "{err:#}"
        );
    }

    #[test]
    fn test_default_dst_strips_tpl_extension() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("LICENSE.tpl");
        std::fs::write(&src, "MIT License").unwrap();

        let ctx = TestContextBuilder::new().build();
        let out_dir = tmp.path().join("output");
        let specs = vec![TemplatedExtraFile {
            src: src.to_string_lossy().to_string(),
            dst: None,
            mode: None,
        }];

        let results = process_templated_extra_files(&specs, &ctx, &out_dir, "test").unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].1, "LICENSE");
    }

    #[test]
    fn test_default_dst_preserves_name_without_tpl() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("NOTICE.md");
        std::fs::write(&src, "Notice content").unwrap();

        let ctx = TestContextBuilder::new().build();
        let out_dir = tmp.path().join("output");
        let specs = vec![TemplatedExtraFile {
            src: src.to_string_lossy().to_string(),
            dst: None,
            mode: None,
        }];

        let results = process_templated_extra_files(&specs, &ctx, &out_dir, "test").unwrap();
        assert_eq!(results[0].1, "NOTICE.md");
    }

    #[test]
    fn test_custom_dst_name_used() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("template.txt");
        std::fs::write(&src, "content").unwrap();

        let ctx = TestContextBuilder::new().build();
        let out_dir = tmp.path().join("output");
        let specs = vec![TemplatedExtraFile {
            src: src.to_string_lossy().to_string(),
            dst: Some("custom-output.txt".to_string()),
            mode: None,
        }];

        let results = process_templated_extra_files(&specs, &ctx, &out_dir, "test").unwrap();
        assert_eq!(results[0].1, "custom-output.txt");
        assert!(results[0].0.ends_with("custom-output.txt"));
    }

    #[test]
    fn test_error_on_missing_src() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ctx = TestContextBuilder::new().build();
        let out_dir = tmp.path().join("output");
        let specs = vec![TemplatedExtraFile {
            src: "/nonexistent/path/file.tpl".to_string(),
            dst: None,
            mode: None,
        }];

        let result = process_templated_extra_files(&specs, &ctx, &out_dir, "release");
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("release"), "error should mention stage name");
        assert!(
            err.contains("nonexistent"),
            "error should mention the missing file"
        );
    }

    #[test]
    fn test_empty_specs_returns_empty() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ctx = TestContextBuilder::new().build();
        let out_dir = tmp.path().join("output");

        let results = process_templated_extra_files(&[], &ctx, &out_dir, "test").unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn test_path_traversal_rejected() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("evil.tpl");
        std::fs::write(&src, "malicious").unwrap();

        let ctx = TestContextBuilder::new().build();
        let out_dir = tmp.path().join("output");

        // Relative path with ".." should be rejected
        let specs = vec![TemplatedExtraFile {
            src: src.to_string_lossy().to_string(),
            dst: Some("../../etc/cron.d/evil".to_string()),
            mode: None,
        }];
        let result = process_templated_extra_files(&specs, &ctx, &out_dir, "test");
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains(".."), "error should mention '..'");
        assert!(
            err.contains("relative path"),
            "error should explain constraint"
        );
    }

    #[test]
    fn test_absolute_dst_rejected() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("evil.tpl");
        std::fs::write(&src, "malicious").unwrap();

        let ctx = TestContextBuilder::new().build();
        let out_dir = tmp.path().join("output");

        // Use a platform-appropriate absolute path
        let absolute_dst = if cfg!(windows) {
            "C:\\etc\\passwd".to_string()
        } else {
            "/etc/passwd".to_string()
        };

        let specs = vec![TemplatedExtraFile {
            src: src.to_string_lossy().to_string(),
            dst: Some(absolute_dst),
            mode: None,
        }];
        let result = process_templated_extra_files(&specs, &ctx, &out_dir, "test");
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("absolute"),
            "error should mention absolute paths"
        );
    }

    #[test]
    fn test_dst_rendered_through_template_engine() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("notes.tpl");
        std::fs::write(&src, "Release notes").unwrap();

        let ctx = TestContextBuilder::new().project_name("myapp").build();
        let out_dir = tmp.path().join("output");

        let specs = vec![TemplatedExtraFile {
            src: src.to_string_lossy().to_string(),
            dst: Some("{{ .ProjectName }}-NOTES.txt".to_string()),
            mode: None,
        }];

        let results = process_templated_extra_files(&specs, &ctx, &out_dir, "test").unwrap();
        assert_eq!(results[0].1, "myapp-NOTES.txt");
        assert!(results[0].0.ends_with("myapp-NOTES.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn test_mode_applied_to_output_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("script.tpl");
        std::fs::write(&src, "#!/bin/sh\necho hello").unwrap();

        let ctx = TestContextBuilder::new().build();
        let out_dir = tmp.path().join("output");

        let specs = vec![TemplatedExtraFile {
            src: src.to_string_lossy().to_string(),
            dst: Some("run.sh".to_string()),
            mode: Some("0755".to_string()),
        }];

        let results = process_templated_extra_files(&specs, &ctx, &out_dir, "test").unwrap();
        assert_eq!(results.len(), 1);

        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::metadata(&results[0].0).unwrap().permissions();
        assert_eq!(perms.mode() & 0o777, 0o755);
    }

    #[test]
    fn test_invalid_mode_errors() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("file.tpl");
        std::fs::write(&src, "content").unwrap();

        let ctx = TestContextBuilder::new().build();
        let out_dir = tmp.path().join("output");

        let specs = vec![TemplatedExtraFile {
            src: src.to_string_lossy().to_string(),
            dst: None,
            mode: Some("notamode".to_string()),
        }];

        // On unix, invalid mode should error. On non-unix, mode is ignored.
        let result = process_templated_extra_files(&specs, &ctx, &out_dir, "test");
        if cfg!(unix) {
            assert!(result.is_err());
            let err = result.unwrap_err().to_string();
            assert!(err.contains("invalid mode"));
        } else {
            assert!(result.is_ok());
        }
    }

    #[test]
    fn test_multiple_files_processed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src1 = tmp.path().join("a.tpl");
        let src2 = tmp.path().join("b.txt");
        std::fs::write(&src1, "File A: {{ .ProjectName }}").unwrap();
        std::fs::write(&src2, "File B: {{ .Version }}").unwrap();

        let ctx = TestContextBuilder::new()
            .project_name("multi")
            .tag("v2.0.0")
            .build();
        let out_dir = tmp.path().join("output");
        let specs = vec![
            TemplatedExtraFile {
                src: src1.to_string_lossy().to_string(),
                dst: None,
                mode: None,
            },
            TemplatedExtraFile {
                src: src2.to_string_lossy().to_string(),
                dst: Some("renamed.txt".to_string()),
                mode: None,
            },
        ];

        let results = process_templated_extra_files(&specs, &ctx, &out_dir, "test").unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].1, "a"); // .tpl stripped
        assert_eq!(results[1].1, "renamed.txt");

        let content1 = std::fs::read_to_string(&results[0].0).unwrap();
        assert_eq!(content1, "File A: multi");
        let content2 = std::fs::read_to_string(&results[1].0).unwrap();
        assert_eq!(content2, "File B: 2.0.0");
    }

    /// Production bodies that write a file outside any dry-run gate, each as
    /// (path suffix, impl owner (empty for a free function), function, reason).
    const UNGATED_WRITERS: &[(&str, &str, &str, &str)] = &[
        (
            "core/src/tool_detect/console.rs",
            "",
            "replace_record_file",
            "writes the console's code-page record under the user's local application data folder, never under dist, so a dry-run hook running a batch file on the console still puts the user's code page back",
        ),
        (
            "core/src/tool_detect/console.rs",
            "",
            "record_dir",
            "creates the folder of the console's code-page record under the user's local application data folder, never under dist, for the same reason",
        ),
        (
            "core/src/git/tree_guard.rs",
            "",
            "put_back_journal_gated",
            "puts back only the checkout files a version writeback recorded before writing them, never a path under dist; a dry run writes and records none, so its put-back writes nothing",
        ),
        (
            "core/src/git/tree_guard.rs",
            "",
            "keep_the_later_change",
            "rewrites only a checkout file the version writeback recorded, taking the run's own edit out of a change made after it; a dry run records no file, so it is never reached",
        ),
        (
            "core/src/git/tree_guard.rs",
            "",
            "merge_out_the_run",
            "writes the three sides of git merge-file into a temporary directory of its own, never under dist; reached only from a put-back, which a dry run never has",
        ),
        (
            "cli/src/commands/init.rs",
            "",
            "run",
            "`anodizer init` writes the config it was asked to create; it is no release run",
        ),
        (
            "cli/src/commands/helpers/output.rs",
            "",
            "write_effective_config",
            "writes `dist/config.yaml`, the run's own bookkeeping, on every run; the dist check admits it, so a dry run leaves only this file",
        ),
        (
            "cli/src/commands/changelog_sync.rs",
            "",
            "collect_refresh",
            "`anodizer changelog` writes a crate's CHANGELOG.md only when its caller passes `write`",
        ),
        (
            "cli/src/commands/build.rs",
            "",
            "run_inside_always_bracket",
            "`anodizer build --output` copies the built binary where the operator names; the build command has no dry run",
        ),
        (
            "cli/src/commands/check/determinism/mod.rs",
            "",
            "run",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/artifacts.rs",
            "",
            "copy_artifacts_to_dump",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/docker.rs",
            "Harness",
            "run_one_docker_config",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/run.rs",
            "Harness",
            "run",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/run.rs",
            "Harness",
            "build_isolated_env",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/run.rs",
            "Harness",
            "run_cargo_package",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/run.rs",
            "",
            "copy_toolchain_files",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/mod.rs",
            "",
            "stage_docker_context",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/preserve.rs",
            "",
            "preserve_dist_tree",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/preserve.rs",
            "",
            "preserve_raw_binaries",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/preserve.rs",
            "",
            "copy_dir_recursive",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/preserve/context.rs",
            "",
            "write_dist_context",
            "writes the context.json of a dist `check determinism` preserved (no dry run) or a `release --prepare` built; the prepare caller runs only when `!opts.dry_run`",
        ),
        (
            "core/src/harness_signing.rs",
            "",
            "provision_gpg",
            DETERMINISM,
        ),
        (
            "core/src/harness_signing.rs",
            "",
            "new_gnupg_home",
            "writes into a scratch directory of its own, outside the project and the dist, that is removed when the key is dropped; a dry run that reads a key leaves nothing behind",
        ),
        (
            "stage-nfpm/src/resign/gpg.rs",
            "GpgKey",
            "work_file",
            "writes into a scratch directory of its own, outside the project and the dist, that is removed when the key is dropped; a dry run that reads a key leaves nothing behind",
        ),
        (
            "stage-nfpm/src/resign/openssl.rs",
            "ApkKey",
            "work_file",
            "writes into a scratch directory of its own, outside the project and the dist, that is removed when the key is dropped; a dry run that reads a key leaves nothing behind",
        ),
        (
            "stage-publish/src/rollback.rs",
            "",
            "pass_for_crates",
            "`anodizer tag rollback` replays a recorded run; its dry run returns before the unwind reaches this pass",
        ),
        (
            "stage-publish/src/cargo/publisher.rs",
            "ManifestRestore",
            "drop",
            "`ManifestRestore` writes back the Cargo.toml bytes it read, restoring the tree it found",
        ),
        (
            "stage-publish/src/schema_validation/mod.rs",
            "",
            "run_external_validator",
            OWN_TEMP_DIR,
        ),
        (
            "stage-publish/src/run_summary.rs",
            "",
            "write_summary_json",
            "writes the path `summary_path` gives, which is none on a dry run unless the operator names one",
        ),
        (
            "stage-publish/src/aur/git_ops.rs",
            "",
            "aur_resolve_output_dir",
            "writes into the publisher's clone of the AUR repository, a temp dir of its own",
        ),
        (
            "stage-publish/src/aur/git_ops.rs",
            "",
            "aur_write_package_files",
            "writes into the publisher's clone of the AUR repository, a temp dir of its own",
        ),
        (
            "stage-publish/src/npm/staging.rs",
            "",
            "assemble_postinstall_tarball",
            OWN_TEMP_DIR,
        ),
        (
            "stage-publish/src/npm/staging.rs",
            "",
            "pack_tarball",
            OWN_TEMP_DIR,
        ),
        (
            "stage-publish/src/npm/staging.rs",
            "",
            "write_with_mode",
            OWN_TEMP_DIR,
        ),
        (
            "cli/src/commands/init.rs",
            "",
            "enroll_version_files",
            "`anodizer init --version-files` writes the config it was asked to change; it is no release run",
        ),
        (
            "cli/src/determinism_harness/drift.rs",
            "",
            "inject_drift_byte",
            DETERMINISM,
        ),
        (
            "core/src/util.rs",
            "",
            "set_file_mtime",
            "sets the times of a file that exists and creates none; a dry run made no file to open",
        ),
        (
            "stage-announce/src/sent_marker.rs",
            "AnnounceSentMarker",
            "flush",
            "a marker exists only on a live run: the announce stage builds it behind `(!ctx.is_dry_run()).then(…)`",
        ),
        (
            "stage-appimage/src/appdir.rs",
            "",
            "assemble_appdir",
            APPIMAGE_JOB,
        ),
        (
            "stage-appimage/src/appdir.rs",
            "",
            "copy_entry_into_appdir",
            APPIMAGE_JOB,
        ),
        (
            "stage-appimage/src/job.rs",
            "",
            "execute_appimage_job",
            APPIMAGE_JOB,
        ),
        (
            "stage-appimage/src/job.rs",
            "",
            "pin_zsync_mtime",
            APPIMAGE_JOB,
        ),
        (
            "stage-makeself/src/lib.rs",
            "",
            "execute_makeself_job",
            "runs a queued makeself job; the job builder returns at `if dry_run` before it queues one",
        ),
        (
            "stage-docker/src/build.rs",
            "",
            "execute_docker_build",
            "runs a queued docker build; `queue_v2_build_for_platforms` takes its `if dry_run` branch and queues none",
        ),
        (
            "stage-sign/src/process/mod.rs",
            "",
            "execute_sign_job",
            "runs a queued sign job; `process_sign_configs` and the authenticode stage `continue` at `ctx.is_dry_run()` before they queue one",
        ),
        (
            "stage-publish/src/util/clone.rs",
            "",
            "open_secure_key_file",
            "opens a private key file in the publisher's clone or in a temp dir of its own",
        ),
        (
            "stage-sign/src/tuf_cache.rs",
            "",
            "canonical_cache_dir",
            TUF_CACHE,
        ),
        (
            "stage-sign/src/tuf_cache.rs",
            "TufInitLock",
            "open_sentinel",
            TUF_CACHE,
        ),
    ];

    /// The reason for a body of `anodizer check determinism`.
    const DETERMINISM: &str = "`anodizer check determinism` builds in worktrees of its own and writes its report and preserved dist where the operator names; it has no dry run";

    /// The reason for a body of a queued AppImage job.
    const APPIMAGE_JOB: &str = "builds a queued AppImage job; the job builder `continue`s at `if dry_run` before it queues one";

    /// The reason for the keyless cosign host lock.
    const TUF_CACHE: &str = "creates cosign's TUF cache directory and its lock file under `~/.sigstore` or `TUF_ROOT`, outside dist";

    /// The reason for a body that writes into a temp dir it made.
    const OWN_TEMP_DIR: &str = "writes into a temp dir of its own";

    /// Each as (path, impl owner, function).
    type Bodies = Vec<(String, String, String)>;

    /// One source of the scan: its path under `crates/`, its production
    /// half, its function bodies and its `static` / `const` items.
    type ScanSource = (String, String, Vec<String>, Vec<String>);

    /// Whether the code at `at` in `text` (comments and literals emptied)
    /// does not write on a dry run: it sits behind a dry-run gate
    /// ([`behind_gate`] over [`DRY_RUN_GATE`]); or in the closure literal a
    /// writeback plan pass ([`PLAN_PASS_CALL`]) takes as its last argument,
    /// or the plain name it takes there ([`plan_pass_argument`]: any other
    /// shape is evaluated before the pass starts), which runs while
    /// `git::planning()` holds and which
    /// `every_writeback_plan_pass_writes_nothing` holds to recording each
    /// file and writing none; or in a local closure that the body names
    /// only at such places.
    ///
    /// [`behind_gate`]: crate::test_helpers::file_writes::behind_gate
    /// [`DRY_RUN_GATE`]: crate::test_helpers::file_writes::DRY_RUN_GATE
    /// [`PLAN_PASS_CALL`]: crate::test_helpers::file_writes::PLAN_PASS_CALL
    /// [`plan_pass_argument`]: crate::test_helpers::file_writes::plan_pass_argument
    fn dry_gated(text: &str, at: usize) -> bool {
        use crate::test_helpers::file_writes::{
            DRY_RUN_GATE, PLAN_PASS_CALL, behind_gate, call_spans, closure_references,
            last_argument, local_closures, plan_pass_argument,
        };
        fn gated(text: &str, at: usize, depth: usize) -> bool {
            if behind_gate(text, at, DRY_RUN_GATE)
                || call_spans(text, PLAN_PASS_CALL)
                    .into_iter()
                    .filter_map(|span| plan_pass_argument(text, last_argument(text, span)))
                    .any(|(from, to)| from <= at && at < to)
            {
                return true;
            }
            let Some((name, bound, open, close)) = local_closures(text)
                .into_iter()
                .filter(|&(_, _, open, close)| open <= at && at < close)
                .min_by_key(|&(_, _, open, close)| close - open)
            else {
                return false;
            };
            let named = closure_references(text, &name, bound, (open, close));
            depth < 8 && !named.is_empty() && named.iter().all(|&n| gated(text, n, depth + 1))
        }
        gated(text, at, 0)
    }

    /// The bodies that write a file (`fs::write`, `File::create`,
    /// `File::create_new`, `create_dir`, `create_dir_all`, `fs::copy`,
    /// `fs::rename`, `fs::hard_link`, a `symlink`, a `DirBuilder`, an
    /// `OpenOptions` / `File::options` open for writing, chained or bound to a
    /// name first, or a call of a listed write primitive) where a dry run reaches the write: neither the body nor
    /// every body that calls it, at any depth, puts it behind a dry-run gate
    /// ([`dry_gated`]). Each as (path, impl owner, function), with
    /// the listed entries that name no such body.
    fn ungated_writers(
        sources: &[ScanSource],
        allowed: &[(&str, &str, &str, &str)],
        primitives: &[(&str, &str, &str, &str)],
    ) -> (Bodies, Bodies) {
        use crate::test_helpers::test_sources::{
            body_impls, cached_regex, impl_blocks, without_comments_or_literals,
        };
        use std::collections::{BTreeMap, BTreeSet};
        let call = cached_regex(r"\b([a-z_][a-z0-9_]*)\s*(?:::<[^>]*>)?\s*\(");
        struct Body {
            path: String,
            owner: String,
            name: String,
            text: String,
            /// Where each file write sits.
            writes: Vec<usize>,
            /// Where each called name is called.
            calls: BTreeMap<String, Vec<usize>>,
            /// The crate's directory name.
            krate: String,
            /// The workspace crates the body's file names (`anodizer_x`).
            names_crates: BTreeSet<String>,
        }
        let mut bodies = Vec::new();
        for (path, whole, raw, items) in sources {
            // A function compiled only for tests writes nothing on a run.
            let test_only: BTreeSet<String> = cached_regex(
                r"#\[cfg\(test\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)",
            )
            .captures_iter(&without_comments_or_literals(whole))
            .map(|c| c[1].to_string())
            .collect();
            let krate = path.split('/').next().unwrap_or_default().to_string();
            let names_crates: BTreeSet<String> = cached_regex(r"\banodizer_([a-z0-9_]+)")
                .captures_iter(whole)
                .map(|c| c[1].replace('_', "-"))
                .collect();
            let impls = impl_blocks(whole);
            let owners = body_impls(whole, raw, &impls);
            let fns = raw
                .iter()
                .zip(owners)
                .map(|(r, b)| (r, b.map(|b| b.owner.clone())));
            let items = items.iter().map(|r| (r, None));
            for (raw, owner) in fns.chain(items) {
                let text = without_comments_or_literals(raw);
                let is_item = owner.is_none() && !cached_regex(r"\bfn\s").is_match(&text);
                let head = if is_item {
                    r"\b(?:static|const)\s+([A-Za-z_][A-Za-z0-9_]*)"
                } else {
                    r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)"
                };
                let Some(name) = cached_regex(head).captures(&text).map(|c| c[1].to_string())
                else {
                    continue;
                };
                if test_only.contains(&name) {
                    continue;
                }
                // An item's initializer is all code; a function's starts at
                // its body.
                let start = if is_item {
                    0
                } else {
                    text.find('{').unwrap_or(text.len())
                };
                let mut calls: BTreeMap<String, Vec<usize>> = BTreeMap::new();
                for c in call.captures_iter(&text[start..]) {
                    let at = start + c.get(1).map_or(0, |m| m.start());
                    if !text[..at].trim_end().ends_with("fn") {
                        calls.entry(c[1].to_string()).or_default().push(at);
                    }
                }
                bodies.push(Body {
                    path: path.clone(),
                    owner: owner.unwrap_or_default(),
                    name,
                    writes: crate::test_helpers::file_writes::file_write_offsets(&text, start),
                    text,
                    calls,
                    krate: krate.clone(),
                    names_crates: names_crates.clone(),
                });
            }
        }
        let is = |b: &Body, (suffix, owner, name, _): &(&str, &str, &str, &str)| {
            b.path.ends_with(suffix) && b.owner == *owner && b.name == *name
        };
        // A call reaches a function of its own crate, or of a crate its file
        // names.
        let reaches = |caller: &Body, callee: &Body| {
            caller.krate == callee.krate || caller.names_crates.contains(&callee.krate)
        };
        // A call of a write primitive is a write of the body that makes it.
        let primitive_bodies: Vec<usize> = (0..bodies.len())
            .filter(|&k| primitives.iter().any(|p| is(&bodies[k], p)))
            .collect();
        for k in 0..bodies.len() {
            let found: Vec<usize> = primitive_bodies
                .iter()
                .filter(|&&p| p != k && reaches(&bodies[k], &bodies[p]))
                .filter_map(|&p| bodies[k].calls.get(&bodies[p].name).cloned())
                .flatten()
                .collect();
            bodies[k].writes.extend(found);
        }
        // A body is gated when it has callers and each of them calls it
        // behind a gate of its own, or is gated itself; a cycle with no gate
        // is not.
        fn gated(k: usize, bodies: &[Body], seen: &mut BTreeSet<usize>) -> bool {
            if !seen.insert(k) {
                return false;
            }
            let callee = &bodies[k];
            let mut callers = bodies
                .iter()
                .enumerate()
                .filter(|(c, b)| {
                    *c != k && (b.krate == callee.krate || b.names_crates.contains(&callee.krate))
                })
                .filter_map(|(c, b)| b.calls.get(&callee.name).map(|at| (c, at)))
                .peekable();
            callers.peek().is_some()
                && callers.all(|(c, at)| {
                    at.iter().all(|&at| dry_gated(&bodies[c].text, at))
                        || gated(c, bodies, &mut seen.clone())
                })
        }
        let mut bare = Vec::new();
        let mut matched = BTreeSet::new();
        for (k, b) in bodies.iter().enumerate() {
            let listed: Vec<_> = allowed
                .iter()
                .chain(primitives)
                .filter(|e| is(b, e))
                .collect();
            if b.writes.is_empty() {
                continue;
            }
            // A primitive is listed for its callers, which are held instead.
            if primitive_bodies.contains(&k) {
                matched.extend(listed.iter().map(|e| (e.0, e.1, e.2)));
                continue;
            }
            if b.writes.iter().all(|&at| dry_gated(&b.text, at))
                || gated(k, &bodies, &mut Default::default())
            {
                continue;
            }
            if listed.is_empty() {
                bare.push((b.path.clone(), b.owner.clone(), b.name.clone()));
            } else {
                matched.extend(listed.iter().map(|e| (e.0, e.1, e.2)));
            }
        }
        let stale = allowed
            .iter()
            .chain(primitives)
            .filter(|e| !matched.contains(&(e.0, e.1, e.2)))
            .map(|e| (e.0.to_string(), e.1.to_string(), e.2.to_string()))
            .collect();
        (bare, stale)
    }

    /// Every production body that writes a file is reached on a dry run only
    /// through a dry-run gate, or is listed with its reason in
    /// [`UNGATED_WRITERS`]: a file a dry run leaves in dist makes the next
    /// real run refuse it.
    #[test]
    fn every_file_write_is_behind_a_dry_run_gate_or_names_its_reason() {
        // The test helpers and the docs generator are no part of a run.
        let sources: Vec<ScanSource> = crate::test_helpers::test_sources::production_corpus()
            .iter()
            .filter_map(|s| {
                let path = s.path.to_string_lossy().replace('\\', "/");
                let rel = path
                    .rfind("/crates/")
                    .map_or(path.clone(), |i| path[i + "/crates/".len()..].to_string());
                (!rel.contains("/src/test_helpers/") && !rel.starts_with("xtask/"))
                    .then(|| (rel, s.text.clone(), s.bodies.clone(), s.items.clone()))
            })
            .collect();
        let (bare, stale) = ungated_writers(
            &sources,
            UNGATED_WRITERS,
            crate::test_helpers::file_writes::WRITE_PRIMITIVES,
        );
        assert!(
            bare.is_empty(),
            "these bodies write a file a dry run reaches: no dry-run gate in them or in every \
             body that calls them puts the write in a branch a dry run does not take; gate \
             the write on ctx.is_dry_run(), or list the body with its reason:\n{}",
            bare.iter()
                .map(|(p, o, n)| format!("{p} {o}{}{n}", if o.is_empty() { "" } else { "::" }))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(
            stale.is_empty(),
            "these listed bodies write nothing or are gated; remove them: {stale:?}"
        );
    }

    /// The writeback plan pass: a write is accepted when it cannot run while
    /// `git::planning()` holds, and a call there runs only when it can.
    fn plan_scan(
        sources: &[(String, String, Vec<String>)],
    ) -> crate::test_helpers::file_writes::WritebackScan {
        use crate::test_helpers::file_writes::{
            PLAN_PASS_CALL, PLANNING_GATE, WritebackPass, behind_gate, writeback_scan,
        };
        writeback_scan(
            sources,
            &WritebackPass {
                root: PLAN_PASS_CALL,
                accepted: &|text, at| behind_gate(text, at, PLANNING_GATE),
                runs: &|text, at| !behind_gate(text, at, PLANNING_GATE),
            },
            &[],
        )
    }

    /// A dry run of `tag` and `bump --commit` runs the version writeback as
    /// a plan pass, which [`dry_gated`] reads as writing nothing: every
    /// file write the pass reaches goes through `git::write_recorded` /
    /// `write_recorded_with`, which record the file and write nothing while
    /// `git::planning()` holds, or runs only when it does not hold.
    #[test]
    fn every_writeback_plan_pass_writes_nothing() {
        let sources: Vec<(String, String, Vec<String>)> =
            crate::test_helpers::test_sources::production_corpus()
                .iter()
                .filter_map(|s| {
                    let path = crate::path_util::slash_display(&s.path);
                    let rel = path
                        .rfind("crates/")
                        .map_or(path.clone(), |i| path[i + "crates/".len()..].to_string());
                    (!rel.contains("/src/test_helpers/") && !rel.starts_with("xtask/"))
                        .then(|| (rel, s.text.clone(), s.bodies.clone()))
                })
                .collect();
        let scan = plan_scan(&sources);
        assert!(
            scan.unread_arguments.is_empty(),
            "a writeback plan pass takes a last argument that runs before the pass \
             starts; hand it a closure literal or the name of a local closure:\n{}",
            scan.unread_arguments.join("\n")
        );
        assert!(
            scan.bare.is_empty(),
            "a writeback plan pass reaches a file write that runs while git::planning() \
             holds, so a dry run writes it; write it through git::write_recorded or \
             git::write_recorded_with, or put it behind `if !git::planning()`:\n{}",
            scan.bare.join("\n")
        );
        // single crate, the repository-level bump, lockstep, per-crate, bump.
        assert!(scan.roots >= 5, "{} plan passes read", scan.roots);
        for expected in [
            "cli/src/commands/bump/cargo_edit.rs apply_plan",
            "cli/src/commands/changelog_sync.rs persist_update",
            "core/src/version_files.rs",
            "stage-build/src/version_sync.rs",
            "cli/src/commands/tag/mod.rs refresh_cargo_lock",
            "core/src/git/commits/repo_state.rs stage_and_commit_in",
        ] {
            assert!(
                scan.read.iter().any(|r| r.starts_with(expected)),
                "the plan scan never reached {expected}: {:#?}",
                scan.read
            );
        }
    }

    /// The plan-pass scan and the dry-run scan read a writeback closure both
    /// ways.
    #[test]
    fn a_plan_pass_closure_is_read_by_where_it_runs() {
        use crate::test_helpers::test_sources::{function_bodies, item_initializers};
        let run = |closure: &str, guard: &str| {
            format!(
                "pub fn run(root: &Path, dry_run: bool, log: &L) -> Result<()> {{\n    \
                 let write = |log: &L| -> Result<()> {{\n        {closure}\n        helper(root)?;\n        Ok(())\n    }};\n    \
                 refuse_writes_over_edits(root, dry_run, false, log, &write)?;\n    {guard}\n    Ok(())\n}}\n"
            )
        };
        let gated_guard =
            "if !dry_run {\n        guard_the_writeback(root, || write(log))?;\n    }";
        let helper_recorded =
            "fn helper(p: &Path) -> Result<()> {\n    git::write_recorded(p, b)?;\n    Ok(())\n}\n";
        let scans = |text: &str| {
            let whole = format!("{text}{helper_recorded}");
            let dry = ungated_writers(
                &[(
                    "cli/src/a.rs".to_string(),
                    whole.clone(),
                    function_bodies(&whole),
                    item_initializers(&whole),
                )],
                &[],
                &[],
            )
            .0;
            let plan = plan_scan(&[(
                "cli/src/a.rs".to_string(),
                whole.clone(),
                function_bodies(&whole),
            )]);
            (
                dry.into_iter().map(|b| b.2).collect::<Vec<_>>(),
                plan.bare,
                plan.roots,
            )
        };
        let run_bare = vec!["run".to_string()];
        let plan_bare = vec!["cli/src/a.rs run".to_string()];
        // A raw write in the closure: the real run is gated, so only the plan
        // pass finds it, and it does.
        let leak = run(
            "std::fs::create_dir_all(root.join(\"PLAN_LEAK\"))?;",
            gated_guard,
        );
        assert_eq!(scans(&leak), (vec![], plan_bare.clone(), 1));
        // A recorded write, and a raw one behind `!planning()`, are accepted.
        for closure in [
            "git::write_recorded(&root.join(\"x\"), b)?;",
            "if !git::planning() {\n            std::fs::create_dir_all(root.join(\"d\"))?;\n        }",
            "if git::planning() {\n            return Ok(());\n        }\n        std::fs::write(root.join(\"x\"), b)?;",
        ] {
            assert_eq!(
                scans(&run(closure, gated_guard)),
                (vec![], vec![], 1),
                "{closure}"
            );
        }
        // A callee whose raw write only a dry-run gate holds back writes
        // during the plan pass, which passes `dry_run` false.
        let dry_only = "fn helper(dry_run: bool, p: &Path) -> Result<()> {\n    if dry_run {\n        return Ok(());\n    }\n    std::fs::write(p, b)?;\n    Ok(())\n}\n";
        let text = run("", gated_guard).replace("helper(root)?;", "helper(false, root)?;");
        let whole = format!("{text}{dry_only}");
        let plan = plan_scan(&[(
            "cli/src/a.rs".to_string(),
            whole.clone(),
            function_bodies(&whole),
        )]);
        assert_eq!(plan.bare, ["cli/src/a.rs helper"]);
        // The real run outside a dry-run gate reaches the raw write on a dry
        // run, and the dry-run scan finds it.
        let ungated = run(
            "std::fs::create_dir_all(root.join(\"PLAN_LEAK\"))?;",
            "guard_the_writeback(root, || write(log))?;",
        );
        assert_eq!(scans(&ungated), (run_bare, plan_bare, 1));
        // Only the closure in the plan pass's last argument runs while
        // planning holds: a recorded write reached from an earlier argument
        // runs for real before the pass starts, and a method or another
        // module's function of the same name is no plan pass. The dry-run
        // scan reads `write_recorded` as the write primitive it is.
        let recorded_dry = |whole: &str| {
            let tg = "pub fn write_recorded(p: &Path, b: &[u8]) -> std::io::Result<()> {\n    std::fs::write(p, b)\n}\n";
            ungated_writers(
                &[
                    (
                        "cli/src/a.rs".to_string(),
                        whole.to_string(),
                        function_bodies(whole),
                        item_initializers(whole),
                    ),
                    (
                        "core/src/git/tree_guard.rs".to_string(),
                        tg.to_string(),
                        function_bodies(tg),
                        item_initializers(tg),
                    ),
                ],
                &[],
                crate::test_helpers::file_writes::WRITE_PRIMITIVES,
            )
            .0
            .into_iter()
            .map(|b| b.2)
            .collect::<Vec<_>>()
        };
        let rec = "anodizer_core::git::write_recorded(&root.join(\"LEAK\"), b)?;";
        let with_closure = |call: &str| {
            format!(
                "pub fn run(root: &Path, dry_run: bool, log: &L) -> Result<()> {{\n    let write = |log: &L| -> Result<()> {{\n        {rec}\n        Ok(())\n    }};\n    {call}?;\n    Ok(())\n}}\n"
            )
        };
        for call in [
            "refuse_writes_over_edits(root, dry_run, false, log, &write)",
            "super::refuse_writes_over_edits(root, dry_run, false, log, &write)",
            "crate::commands::tag::refuse_writes_over_edits(\n        root,\n        dry_run,\n        false,\n        log,\n        &write,\n    )",
            "git::TreeGuard::plan(root, || write(log)).0",
        ] {
            assert_eq!(
                recorded_dry(&with_closure(call)),
                Vec::<String>::new(),
                "{call}"
            );
        }
        for call in [
            // F4c: the closure called eagerly inside an earlier argument.
            "refuse_writes_over_edits(root, { write(log)?; dry_run }, false, log, &write)",
            // F5b: a method named like the plan pass.
            "runner.refuse_writes_over_edits(root, dry_run, false, log, &write)",
            // Another module's function of the same name.
            "other::refuse_writes_over_edits(root, dry_run, false, log, &write)",
            "other::TreeGuard::plan(root, || write(log)).0",
        ] {
            assert_eq!(recorded_dry(&with_closure(call)), ["run"], "{call}");
        }
        // F4b: an earlier argument that writes before the pass starts.
        let eager = "pub fn run(root: &Path, dry_run: bool, log: &L) -> Result<()> {\n    let write = |log: &L| -> Result<()> {\n        Ok(())\n    };\n    refuse_writes_over_edits(&prepare(root)?, dry_run, false, log, &write)?;\n    Ok(())\n}\nfn prepare(root: &Path) -> Result<PathBuf> {\n    anodizer_core::git::write_recorded(&root.join(\"EAGER\"), b)?;\n    Ok(root.to_path_buf())\n}\n";
        assert_eq!(recorded_dry(eager), ["prepare"]);
        // A closure the body never names runs nowhere.
        let unnamed = "pub fn run(root: &Path) {\n    let write = |log: &L| {\n        std::fs::write(root, b);\n    };\n}\n";
        assert_eq!(scans(unnamed).0, vec!["run".to_string()]);
        // A last argument that is neither a closure literal nor a plain name
        // is evaluated before the pass starts: a call returning the closure
        // and a block that runs the closure first both write on a dry run,
        // and the plan scan names the call it cannot read.
        let eager_call = "pub fn run(root: &Path, dry_run: bool, log: &L) -> Result<()> {\n    refuse_writes_over_edits(root, dry_run, false, log, make(root)?)?;\n    Ok(())\n}\nfn make(root: &Path) -> Result<impl Fn(&L) -> Result<()>> {\n    anodizer_core::git::write_recorded(&root.join(\"EAGER\"), b)?;\n    Ok(|_l: &L| Ok(()))\n}\n";
        assert_eq!(recorded_dry(eager_call), ["make"]);
        let eager_block = with_closure(
            "refuse_writes_over_edits(root, dry_run, false, log, { write(log)?; &write })",
        );
        assert_eq!(recorded_dry(&eager_block), ["run"]);
        for (text, unread) in [
            (eager_call.to_string(), true),
            (eager_block, true),
            (
                with_closure("refuse_writes_over_edits(root, dry_run, false, log, &write)"),
                false,
            ),
            (
                with_closure(
                    "refuse_writes_over_edits(root, dry_run, false, log, move |l: &L| write(l),)",
                ),
                false,
            ),
        ] {
            let plan = plan_scan(&[(
                "cli/src/a.rs".to_string(),
                text.clone(),
                function_bodies(&text),
            )]);
            assert_eq!(
                plan.unread_arguments,
                if unread {
                    vec!["cli/src/a.rs run".to_string()]
                } else {
                    vec![]
                },
                "{text}"
            );
        }
    }

    /// The write scan reads both ways.
    #[test]
    fn the_write_scan_tells_a_gated_write_from_a_bare_one() {
        use crate::test_helpers::test_sources::{function_bodies, item_initializers};
        let source = |path: &str, text: &str| {
            (
                path.to_string(),
                text.to_string(),
                function_bodies(text),
                item_initializers(text),
            )
        };
        type Entry<'a> = (&'a str, &'a str, &'a str, &'a str);
        let scan_with = |text: &str, allowed: &[Entry], primitives: &[Entry]| {
            ungated_writers(&[source("stage-x/src/lib.rs", text)], allowed, primitives)
        };
        let scan = |text: &str| scan_with(text, &[], &[]).0;
        let bare = |n: &str| {
            vec![(
                "stage-x/src/lib.rs".to_string(),
                String::new(),
                n.to_string(),
            )]
        };
        let none: Bodies = Vec::new();
        for write in [
            "std::fs::write(p, b)",
            "fs::write(p, b)",
            "tokio::fs::write(p, b).await",
            "File::create(p)",
            "std::fs::create_dir_all(p)",
            "fs::copy(a, b)",
            "fs::rename(a, b)",
            "std::fs::OpenOptions::new().create(true).write(true).open(p)",
            "File::options().append(true).open(p)",
            "std::fs::create_dir(p)",
            "File::create_new(p)",
            "std::os::unix::fs::symlink(a, p)",
            "fs::hard_link(a, p)",
            "DirBuilder::new().recursive(true).create(p)",
            "{ let mut o = OpenOptions::new(); o.write(true).create(true); o.open(p) }",
            "{ let mut o = tokio::fs::OpenOptions::new(); o.write(true); o.open(p).await }",
            "{ let mut o = OpenOptions::new().read(true).clone(); o.append(true); o.open(p) }",
            "{ let mut o = std::fs::File::options(); o.create(true); o.open(p) }",
            "tmp.persist(p)",
            "tmp.into_temp_path().persist_noclobber(p)",
        ] {
            let text = format!("pub fn w(p: &Path) {{\n    let _ = {write};\n}}\n");
            assert_eq!(scan(&text), bare("w"), "{write}");
            let gated = format!(
                "pub fn w(ctx: &Context, p: &Path) {{\n    if ctx.is_dry_run() {{ return; }}\n    let _ = {write};\n}}\n"
            );
            assert_eq!(scan(&gated), none, "{write}");
        }
        // An open for reading writes nothing.
        let read = "pub fn w(p: &Path) {\n    let _ = OpenOptions::new().read(true).open(p);\n}\n";
        assert_eq!(scan(read), none);
        let bound_read = "pub fn w(p: &Path) {\n    let o = tokio::fs::OpenOptions::new().read(true).clone();\n    let _ = o.open(p);\n}\n";
        assert_eq!(scan(bound_read), none);
        // A write before the gate is not behind it.
        let late = "pub fn w(ctx: &Context, p: &Path) {\n    let _ = fs::write(p, b);\n    if ctx.is_dry_run() { return; }\n}\n";
        assert_eq!(scan(late), bare("w"));
        let late_caller = "fn leaf(p: &Path) {\n    let _ = fs::write(p, b);\n}\n\
                           pub fn top(ctx: &Context, p: &Path) {\n    leaf(p);\n    if ctx.is_dry_run() { return; }\n}\n";
        assert_eq!(scan(late_caller), bare("leaf"));
        // A gate counts only where a dry run leaves before the write or
        // takes another branch: a `continue` in a loop the write is not in,
        // a gate that only logs, and a `dry_run` value never tested do not.
        let continue_in_loop = "pub fn w(ctx: &Context, p: &Path) {\n    for i in items {\n        if ctx.is_dry_run() {\n            continue;\n        }\n    }\n    let _ = std::fs::write(p, b);\n}\n";
        assert_eq!(scan(continue_in_loop), bare("w"));
        let continue_before = "pub fn w(ctx: &Context, p: &Path) {\n    for i in items {\n        if ctx.is_dry_run() {\n            continue;\n        }\n        let _ = std::fs::write(p, b);\n    }\n}\n";
        assert_eq!(scan(continue_before), none);
        let logs = "pub fn w(ctx: &Context, p: &Path, log: &Log) {\n    if ctx.is_dry_run() {\n        log.status(\"(dry-run) would write\");\n    }\n    let _ = std::fs::write(p, b);\n}\n";
        assert_eq!(scan(logs), bare("w"));
        let untested =
            "pub fn w(dry_run: bool, p: &Path) {\n    let _ = std::fs::write(p, b);\n}\n";
        assert_eq!(scan(untested), bare("w"));
        let either = "pub fn w(ctx: &Context, p: &Path) {\n    if ctx.is_dry_run() && quiet {\n        return;\n    }\n    let _ = fs::write(p, b);\n}\n";
        assert_eq!(scan(either), bare("w"));
        let or_negated = "pub fn w(ctx: &Context, p: &Path) {\n    if !ctx.is_dry_run() || force {\n        let _ = fs::write(p, b);\n    }\n}\n";
        assert_eq!(scan(or_negated), bare("w"));
        let else_branch = "pub fn w(dry_run: bool, p: &Path) {\n    if dry_run {\n        log();\n    } else {\n        let _ = fs::write(p, b);\n    }\n}\n";
        assert_eq!(scan(else_branch), none);
        let bails = "pub fn w(ctx: &Context, p: &Path) -> Result<()> {\n    if ctx.is_dry_run() {\n        bail!(\"no\");\n    }\n    fs::write(p, b)?;\n    Ok(())\n}\n";
        assert_eq!(scan(bails), none);
        // Only a leave at the gate branch's own top level counts: one in a
        // nested block may not run.
        let nested = "pub fn w(ctx: &Context, p: &Path) {\n    if ctx.is_dry_run() { if quiet { return; } }\n    let _ = fs::write(p, b);\n}\n";
        assert_eq!(scan(nested), bare("w"));
        let nested_after = "pub fn w(ctx: &Context, p: &Path) {\n    if ctx.is_dry_run() { if quiet { log(); } return; }\n    let _ = fs::write(p, b);\n}\n";
        assert_eq!(scan(nested_after), none);
        // A `match` on the gate: the arm a real run takes is gated, the
        // other is not.
        let matched = "pub fn w(ctx: &Context, p: &Path) {\n    match ctx.is_dry_run() {\n        true => {}\n        false => { let _ = fs::write(p, b); }\n    }\n}\n";
        assert_eq!(scan(matched), none);
        let matched_expr = "pub fn w(dry_run: bool, p: &Path) {\n    match dry_run {\n        false => fs::write(p, b).ok(),\n        true => None,\n    };\n}\n";
        assert_eq!(scan(matched_expr), none);
        let matched_dry = "pub fn w(ctx: &Context, p: &Path) {\n    match ctx.is_dry_run() {\n        true => { let _ = fs::write(p, b); }\n        false => {}\n    }\n}\n";
        assert_eq!(scan(matched_dry), bare("w"));
        let matched_negated = "pub fn w(ctx: &Context, p: &Path) {\n    match !ctx.is_dry_run() {\n        true => { let _ = fs::write(p, b); }\n        false => {}\n    }\n}\n";
        assert_eq!(scan(matched_negated), none);
        let matched_wildcard = "pub fn w(ctx: &Context, p: &Path) {\n    match ctx.is_dry_run() {\n        true => {}\n        _ => { let _ = fs::write(p, b); }\n    }\n}\n";
        assert_eq!(scan(matched_wildcard), none);
        let wildcard_dry = "pub fn w(ctx: &Context, p: &Path) {\n    match ctx.is_dry_run() {\n        false => {}\n        _ => { let _ = fs::write(p, b); }\n    }\n}\n";
        assert_eq!(scan(wildcard_dry), bare("w"));
        // A caller in another crate reaches the function only when its file
        // names the function's crate.
        let x = "fn leaf(p: &Path) {\n    let _ = fs::write(p, b);\n}\n";
        let y = "pub fn top(ctx: &Context, p: &Path) {\n    if ctx.is_dry_run() { return; }\n    leaf(p);\n}\n";
        let two = |y: &str| {
            ungated_writers(
                &[
                    source("stage-x/src/lib.rs", x),
                    source("stage-y/src/lib.rs", y),
                ],
                &[],
                &[],
            )
            .0
        };
        assert_eq!(two(y), bare("leaf"));
        assert_eq!(two(&format!("use anodizer_stage_x::leaf;\n{y}")), none);
        // A write in a literal or a comment is none.
        let literal = "pub fn w() {\n    // fs::write(p, b)\n    let _ = \"fs::write(p, b)\";\n}\n";
        assert_eq!(scan(literal), none);
        // A write every caller of which is gated, at any depth, is gated; a
        // second ungated caller, a second call outside the gate or a cycle
        // with no gate is not.
        let reached = "fn leaf(p: &Path) {\n    let _ = fs::write(p, b);\n}\n\
                       fn mid(p: &Path) {\n    leaf(p);\n}\n\
                       pub fn top(ctx: &Context, p: &Path) {\n    if !ctx.is_dry_run() {\n        mid(p);\n    }\n}\n";
        assert_eq!(scan(reached), none);
        let twice = format!("{reached}pub fn other(p: &Path) {{\n    mid(p);\n}}\n");
        assert_eq!(scan(&twice), bare("leaf"));
        let again = reached.replace(
            "        mid(p);\n    }\n",
            "        mid(p);\n    }\n    mid(p);\n",
        );
        assert_eq!(scan(&again), bare("leaf"));
        let cycle = "fn a(p: &Path) {\n    let _ = fs::write(p, b);\n    b(p);\n}\nfn b(p: &Path) {\n    a(p);\n}\n";
        assert_eq!(scan(cycle), bare("a"));
        // A caller compiled only for tests is none.
        let test_caller =
            format!("{reached}#[cfg(test)]\nfn helper(p: &Path) {{\n    mid(p);\n}}\n");
        assert_eq!(scan(&test_caller), none);
        // A gate passed down as a value counts where it is tested.
        let passed =
            "fn w(dry_run: bool, p: &Path) {\n    if !dry_run { let _ = fs::write(p, b); }\n}\n";
        assert_eq!(scan(passed), none);
        // A `static` initializer is read like a body.
        let item = "static PROBE: LazyLock<()> = LazyLock::new(|| {\n    let _ = std::fs::write(\"dist/x\", b\"x\");\n});\n";
        assert_eq!(scan(item), bare("PROBE"));
        // A listed body is not reported, and is stale once gated; an entry
        // names the impl owner, so a namesake elsewhere is still read.
        let listed = [("stage-x/src/lib.rs", "", "w", "why")];
        let text = "pub fn w(p: &Path) {\n    let _ = fs::write(p, b);\n}\n";
        assert_eq!(scan_with(text, &listed, &[]), (none.clone(), none.clone()));
        let gated = "pub fn w(ctx: &Context, p: &Path) {\n    if ctx.is_dry_run() { return; }\n    let _ = fs::write(p, b);\n}\n";
        assert_eq!(
            scan_with(gated, &listed, &[]).1,
            vec![(
                "stage-x/src/lib.rs".to_string(),
                String::new(),
                "w".to_string()
            )]
        );
        let method =
            "impl Guard {\n    fn drop(&mut self) {\n        let _ = fs::write(p, b);\n    }\n}\n";
        let guard = [("stage-x/src/lib.rs", "Guard", "drop", "why")];
        assert_eq!(scan_with(method, &guard, &[]).0, none);
        let other = method.replace("impl Guard", "impl Other");
        assert_eq!(
            scan_with(&other, &guard, &[]),
            (
                vec![(
                    "stage-x/src/lib.rs".to_string(),
                    "Other".to_string(),
                    "drop".to_string()
                )],
                vec![(
                    "stage-x/src/lib.rs".to_string(),
                    "Guard".to_string(),
                    "drop".to_string()
                )],
            )
        );
        // A write primitive's callers are writers: an ungated call is
        // reported by the caller's name, a gated one is not.
        let primitive = [("stage-x/src/lib.rs", "", "atomic_write", "why")];
        let prim = "pub fn atomic_write(p: &Path) {\n    let _ = fs::write(p, b);\n}\n";
        let ungated_call = format!(
            "{prim}pub fn report(ctx: &Context) {{\n    atomic_write_str(&ctx.config.dist.join(\"x\"));\n    atomic_write(&ctx.config.dist.join(\"x\"));\n}}\n"
        );
        assert_eq!(
            scan_with(&ungated_call, &[], &primitive),
            (bare("report"), none.clone())
        );
        let gated_call = format!(
            "{prim}pub fn report(ctx: &Context) {{\n    if ctx.is_dry_run() {{ return; }}\n    atomic_write(&ctx.config.dist.join(\"x\"));\n}}\n"
        );
        assert_eq!(
            scan_with(&gated_call, &[], &primitive),
            (none.clone(), none.clone())
        );
        // A primitive that no longer writes is stale.
        let stale_prim = "pub fn atomic_write(p: &Path) {}\n";
        assert_eq!(
            scan_with(stale_prim, &[], &primitive).1,
            vec![(
                "stage-x/src/lib.rs".to_string(),
                String::new(),
                "atomic_write".to_string()
            )]
        );
    }
}
