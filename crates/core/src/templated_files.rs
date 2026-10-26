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
            "core/src/git/tree_guard.rs",
            "",
            "put_back_journal",
            "puts back only the checkout files a version writeback recorded before writing them, never a path under dist; a dry run writes and records none, so its put-back writes nothing",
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
            "cli/src/determinism_harness/preserve.rs",
            "",
            "write_preserved_dist_context",
            DETERMINISM,
        ),
        (
            "core/src/harness_signing.rs",
            "",
            "provision_gpg",
            DETERMINISM,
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

    /// Functions that write the path their caller names, each as (path
    /// suffix, impl owner, function, reason). A call of one is a write of the
    /// body that makes it, so each caller is held to the gate instead.
    const WRITE_PRIMITIVES: &[(&str, &str, &str, &str)] = &[
        (
            "core/src/git/tree_guard.rs",
            "",
            "write_recorded",
            "records the path in the writeback guard, then writes the path its caller names; each caller decides whether the run writes",
        ),
        (
            "core/src/fs_atomic.rs",
            "",
            "atomic_write",
            "writes the path its caller names; each caller decides whether the run writes",
        ),
        (
            "core/src/fs_atomic.rs",
            "",
            "atomic_write_str",
            "writes the path its caller names; each caller decides whether the run writes",
        ),
        (
            "core/src/util.rs",
            "",
            "copy_dir_tree",
            "copies into the directory its caller names; each caller decides whether the run writes",
        ),
        (
            "stage-archive/src/formats.rs",
            "",
            "write_tar_archive",
            ARCHIVE_PRIMITIVE,
        ),
        (
            "stage-archive/src/formats.rs",
            "",
            "write_zip_archive",
            ARCHIVE_PRIMITIVE,
        ),
        (
            "stage-archive/src/formats.rs",
            "",
            "create_tar_gz",
            ARCHIVE_PRIMITIVE,
        ),
        (
            "stage-archive/src/formats.rs",
            "",
            "create_tar_xz",
            ARCHIVE_PRIMITIVE,
        ),
        (
            "stage-archive/src/formats.rs",
            "",
            "create_tar_zst",
            ARCHIVE_PRIMITIVE,
        ),
        (
            "stage-archive/src/formats.rs",
            "",
            "create_tar",
            ARCHIVE_PRIMITIVE,
        ),
        (
            "stage-archive/src/formats.rs",
            "",
            "create_zip",
            ARCHIVE_PRIMITIVE,
        ),
    ];

    /// The reason for a body of `anodizer check determinism`.
    const DETERMINISM: &str = "`anodizer check determinism` builds in worktrees of its own and writes its report and preserved dist where the operator names; it has no dry run";

    /// The reason for an archive format primitive.
    const ARCHIVE_PRIMITIVE: &str = "an archive format writer: it writes the path its caller names, and the archive stage calls it only on a real run";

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
    /// runs only on a real run: it sits in the branch of an `if` that a dry
    /// run does not take (`if !ctx.is_dry_run() { … }`, the `else` of
    /// `if dry_run { … }`), or after an `if ctx.is_dry_run() { … }` in the
    /// same block whose branch leaves it (`return`, `bail!`, `continue`,
    /// `break`). A gate that only logs, a `continue` in a loop the code is
    /// not in, and a `dry_run` value never tested protect nothing.
    fn behind_dry_run_gate(text: &str, at: usize) -> bool {
        use crate::test_helpers::test_sources::cached_regex;
        let bytes = text.as_bytes();
        let gate = cached_regex(
            r"(!\s*)?(?:\b[A-Za-z_][A-Za-z0-9_]*\s*(?:\(\s*\))?\s*\.\s*)*(?:\bis_dry_run\s*\(\s*\)|\bdry_run\b)",
        );
        // The `}` closing the `{` at `open`.
        let close_of = |open: usize| {
            let mut depth = 0usize;
            for (i, &c) in bytes.iter().enumerate().skip(open) {
                match c {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            return i;
                        }
                    }
                    _ => {}
                }
            }
            bytes.len()
        };
        // The `{` of the innermost block holding `pos`.
        let open_of = |pos: usize| {
            let mut depth = 0usize;
            for i in (0..pos).rev() {
                match bytes[i] {
                    b'}' => depth += 1,
                    b'{' if depth == 0 => return Some(i),
                    b'{' => depth -= 1,
                    _ => {}
                }
            }
            None
        };
        // A name bound to the gate (`let write = !ctx.is_dry_run();`), with
        // whether it holds on a real run.
        let aliases: Vec<(String, bool)> = cached_regex(
            r"\blet\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*(?::\s*bool\s*)?=\s*([^;]*);",
        )
        .captures_iter(text)
        .filter_map(|c| {
            let value = gate
                .captures(&c[2])
                .filter(|g| g.get(0).unwrap().as_str() == c[2].trim())?;
            Some((c[1].to_string(), value.get(1).is_some()))
        })
        .collect();
        for m in cached_regex(r"\bif\b").find_iter(text) {
            // The condition runs to the first `{` outside brackets.
            let mut depth = 0usize;
            let Some(then_open) = (m.end()..bytes.len()).find(|&i| {
                match bytes[i] {
                    b'(' | b'[' => depth += 1,
                    b')' | b']' => depth = depth.saturating_sub(1),
                    b'{' if depth == 0 => return true,
                    _ => {}
                }
                false
            }) else {
                continue;
            };
            let cond = &text[m.end()..then_open];
            if cond.trim_start().starts_with("let ") {
                continue;
            }
            // Each term as whether it holds on a real run (`!dry_run`).
            let mut terms: Vec<bool> = gate
                .captures_iter(cond)
                .map(|c| c.get(1).is_some())
                .collect();
            for (name, real) in &aliases {
                terms.extend(
                    cached_regex(format!(r"(!\s*)?\b{name}\b"))
                        .captures_iter(cond)
                        .map(|c| c.get(1).is_some() != *real),
                );
            }
            if terms.is_empty() {
                continue;
            }
            let then_close = close_of(then_open);
            // The `else` arms after the first branch, `else if` included, as
            // the span from the first `else` to the end of the chain.
            let mut end = then_close;
            let mut else_open = None;
            while let Some(e) = cached_regex(r"^\s*else\b").find(&text[end + 1..]) {
                else_open.get_or_insert(end + 1 + e.end());
                let Some(open) = text[end + 1 + e.end()..].find('{') else {
                    break;
                };
                end = close_of(end + 1 + e.end() + open);
            }
            let inside = |open: usize, close: usize| open < at && at < close;
            // `if !dry … { here }`: no `||` lets a dry run in.
            if terms.iter().all(|&negated| negated) && !cond.contains("||") {
                if inside(then_open, then_close) {
                    return true;
                }
                continue;
            }
            if terms.iter().any(|&negated| negated) || cond.contains("&&") {
                continue;
            }
            // `if dry … { … } else { here }`, or a branch that leaves
            // before `here` in the block the `if` sits in.
            if else_open.is_some_and(|o| inside(o, end)) {
                return true;
            }
            // Only a leave at the branch's own top level always runs: one
            // inside a nested block (`if quiet { return; }`) may not.
            let leaves = cached_regex(r"\b(?:return|continue|break)\b|\bbail!")
                .find_iter(&text[then_open + 1..then_close])
                .any(|l| {
                    let before = &bytes[then_open + 1..then_open + 1 + l.start()];
                    let opened = before.iter().filter(|&&c| c == b'{').count();
                    let closed = before.iter().filter(|&&c| c == b'}').count();
                    opened == closed
                });
            let block = open_of(m.start());
            if leaves && at > end && block.is_none_or(|b| at < close_of(b)) {
                return true;
            }
        }
        // `match dry { true => …, false => { here } }`: the arm a real run
        // takes, a block or an expression up to the `,` that ends it.
        for m in cached_regex(r"\bmatch\b").find_iter(text) {
            let Some(open) = text[m.end()..].find('{').map(|i| m.end() + i) else {
                continue;
            };
            let Some(g) = gate.captures(&text[m.end()..open]) else {
                continue;
            };
            if g.get(0).unwrap().as_str() != text[m.end()..open].trim() {
                continue;
            }
            let real = if g.get(1).is_some() { "true" } else { "false" };
            let close = close_of(open);
            // With only the dry arm written, `_ =>` is the arm a real run
            // takes.
            let Some(arm) = cached_regex(format!(r"\b{real}\s*=>\s*"))
                .find(&text[open..close])
                .or_else(|| cached_regex(r"(?:^|[^A-Za-z0-9_])_\s*=>\s*").find(&text[open..close]))
                .map(|a| open + a.end())
            else {
                continue;
            };
            let arm_end = if bytes[arm] == b'{' {
                close_of(arm)
            } else {
                let mut depth = 0usize;
                (arm..close)
                    .find(|&i| {
                        match bytes[i] {
                            b'(' | b'[' | b'{' => depth += 1,
                            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                            b',' if depth == 0 => return true,
                            _ => {}
                        }
                        false
                    })
                    .unwrap_or(close)
            };
            if arm <= at && at < arm_end {
                return true;
            }
        }
        false
    }

    /// The bodies that write a file (`fs::write`, `File::create`,
    /// `File::create_new`, `create_dir`, `create_dir_all`, `fs::copy`,
    /// `fs::rename`, `fs::hard_link`, a `symlink`, a `DirBuilder`, an
    /// `OpenOptions` / `File::options` open for writing, chained or bound to a
    /// name first, or a call of a listed write primitive) where a dry run reaches the write: neither the body nor
    /// every body that calls it, at any depth, puts it behind a dry-run gate
    /// ([`behind_dry_run_gate`]). Each as (path, impl owner, function), with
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
        let write = cached_regex(
            r"\b(?:fs::write|File::create(?:_new)?|create_dir(?:_all)?|fs::copy|fs::rename|fs::hard_link|symlink(?:_file|_dir)?|DirBuilder::new)\s*\(|\b(?:OpenOptions::new|File::options)\s*\(\s*\)[^;]*?\.(?:write|append|create|create_new|truncate)\s*\(\s*true",
        );
        let call = cached_regex(r"\b([a-z_][a-z0-9_]*)\s*(?:::<[^>]*>)?\s*\(");
        let bound_open_options = cached_regex(
            r"\blet\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*(?::[^=]*)?=\s*(?:[A-Za-z_][A-Za-z0-9_]*::)*(?:OpenOptions::new|File::options)\s*\(\s*\)",
        );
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
                    writes: {
                        let mut at: Vec<usize> = write
                            .find_iter(&text[start..])
                            .map(|m| start + m.start())
                            .collect();
                        // An `OpenOptions` builder bound to a name and set
                        // for writing in a statement of its own
                        // (`o.write(true);`) opens for writing too.
                        for b in bound_open_options.captures_iter(&text[start..]) {
                            let name = &b[1];
                            at.extend(
                                cached_regex(format!(
                                    r"\b{name}\s*\.\s*(?:write|append|create|create_new|truncate)\s*\(\s*true"
                                ))
                                .find_iter(&text[start..])
                                .map(|m| start + m.start()),
                            );
                        }
                        at.sort_unstable();
                        at.dedup();
                        at
                    },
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
                    at.iter()
                        .all(|&at| behind_dry_run_gate(&bodies[c].text, at))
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
            if b.writes.iter().all(|&at| behind_dry_run_gate(&b.text, at))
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
        let (bare, stale) = ungated_writers(&sources, UNGATED_WRITERS, WRITE_PRIMITIVES);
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
