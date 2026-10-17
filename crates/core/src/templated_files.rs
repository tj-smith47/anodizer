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
    render_templated_extra_files(specs, vars, output_dir, stage_name, false)
}

fn render_templated_extra_files(
    specs: &[TemplatedExtraFile],
    vars: &TemplateVars,
    output_dir: &Path,
    stage_name: &str,
    dry_run: bool,
) -> anyhow::Result<Vec<(PathBuf, String)>> {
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
            results.push((output_path, dst_name));
            continue;
        }
        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&output_path, &rendered).with_context(|| {
            format!(
                "{}: write templated file '{}'",
                stage_name,
                output_path.display()
            )
        })?;

        // Apply file mode if specified (unix only)
        #[cfg(unix)]
        if let Some(mode_str) = &spec.mode {
            if let Some(mode_val) = crate::config::parse_octal_mode(mode_str) {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&output_path, std::fs::Permissions::from_mode(mode_val))
                    .with_context(|| {
                    format!("{}: set mode on '{}'", stage_name, output_path.display())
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

        results.push((output_path, dst_name));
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
    /// (path suffix, function, reason).
    const UNGATED_WRITERS: &[(&str, &str, &str)] = &[
        (
            "cli/src/commands/init.rs",
            "run",
            "`anodizer init` writes the config it was asked to create; it is no release run",
        ),
        (
            "cli/src/commands/helpers/output.rs",
            "write_effective_config",
            "writes `dist/config.yaml`, the run's own bookkeeping, on every run; the dist check admits it, so a dry run leaves only this file",
        ),
        (
            "cli/src/commands/changelog_sync.rs",
            "collect_refresh",
            "`anodizer changelog` writes a crate's CHANGELOG.md only when its caller passes `write`",
        ),
        (
            "cli/src/commands/build.rs",
            "run_inside_always_bracket",
            "`anodizer build --output` copies the built binary where the operator names; the build command has no dry run",
        ),
        (
            "cli/src/commands/check/determinism/mod.rs",
            "run",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/artifacts.rs",
            "copy_artifacts_to_dump",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/docker.rs",
            "run_one_docker_config",
            DETERMINISM,
        ),
        ("cli/src/determinism_harness/run.rs", "run", DETERMINISM),
        (
            "cli/src/determinism_harness/run.rs",
            "build_isolated_env",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/run.rs",
            "run_cargo_package",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/mod.rs",
            "stage_docker_context",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/preserve.rs",
            "preserve_dist_tree",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/preserve.rs",
            "preserve_raw_binaries",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/preserve.rs",
            "copy_dir_recursive",
            DETERMINISM,
        ),
        (
            "cli/src/determinism_harness/preserve.rs",
            "write_preserved_dist_context",
            DETERMINISM,
        ),
        ("core/src/harness_signing.rs", "provision_gpg", DETERMINISM),
        (
            "core/src/fs_atomic.rs",
            "atomic_write",
            "writes the path its caller names; each caller that writes into dist (the run report, the run summary) decides first whether the run writes",
        ),
        (
            "stage-archive/src/formats.rs",
            "write_into",
            ARCHIVE_PRIMITIVE,
        ),
        (
            "stage-archive/src/formats.rs",
            "write_tar_archive",
            ARCHIVE_PRIMITIVE,
        ),
        (
            "stage-archive/src/formats.rs",
            "write_zip_archive",
            ARCHIVE_PRIMITIVE,
        ),
        (
            "stage-publish/src/rollback.rs",
            "pass_for_crates",
            "`anodizer tag rollback` replays a recorded run; its dry run returns before the unwind reaches this pass",
        ),
        (
            "stage-publish/src/cargo/publisher.rs",
            "drop",
            "`ManifestRestore` writes back the Cargo.toml bytes it read, restoring the tree it found",
        ),
        (
            "stage-publish/src/schema_validation/mod.rs",
            "run_external_validator",
            OWN_TEMP_DIR,
        ),
        (
            "stage-publish/src/run_summary.rs",
            "write_summary_json",
            "writes the path `summary_path` gives, which is none on a dry run unless the operator names one",
        ),
        (
            "stage-publish/src/aur/git_ops.rs",
            "aur_resolve_output_dir",
            "writes into the publisher's clone of the AUR repository, a temp dir of its own",
        ),
        (
            "stage-publish/src/aur/git_ops.rs",
            "aur_write_package_files",
            "writes into the publisher's clone of the AUR repository, a temp dir of its own",
        ),
        (
            "stage-publish/src/npm/staging.rs",
            "assemble_postinstall_tarball",
            OWN_TEMP_DIR,
        ),
        (
            "stage-publish/src/npm/staging.rs",
            "pack_tarball",
            OWN_TEMP_DIR,
        ),
        (
            "stage-publish/src/npm/staging.rs",
            "write_with_mode",
            OWN_TEMP_DIR,
        ),
    ];

    /// The reason for a body of `anodizer check determinism`.
    const DETERMINISM: &str = "`anodizer check determinism` builds in worktrees of its own and writes its report and preserved dist where the operator names; it has no dry run";

    /// The reason for an archive format primitive.
    const ARCHIVE_PRIMITIVE: &str = "an archive format primitive that writes the path its caller names; the archive stage calls it only on a real run";

    /// The reason for a body that writes into a temp dir it made.
    const OWN_TEMP_DIR: &str = "writes into a temp dir of its own";

    /// Each as (path, function).
    type Bodies = Vec<(String, String)>;

    /// The bodies that call a file-writing function (`fs::write`,
    /// `File::create`, `create_dir_all`, `fs::copy`, `fs::rename`) with no
    /// dry-run gate (`is_dry_run()` or a `dry_run` value) in the body or in
    /// every body that calls it, at any depth, each as (path, function), and
    /// the listed entries that name no such body.
    fn ungated_writers(
        sources: &[(String, String, Vec<String>)],
        allowed: &[(&str, &str, &str)],
    ) -> (Bodies, Bodies) {
        use crate::test_helpers::test_sources::{cached_regex, without_comments_or_literals};
        let write =
            cached_regex(r"\b(?:fs::write|File::create|create_dir_all|fs::copy|fs::rename)\s*\(");
        let gate = cached_regex(r"\bis_dry_run\s*\(\s*\)|\bdry_run\b");
        let call = cached_regex(r"\b([a-z_][a-z0-9_]*)\s*(?:::<[^>]*>)?\s*\(");
        struct Body {
            path: String,
            name: String,
            /// Where the first dry-run gate sits (a parameter included).
            gate_at: Option<usize>,
            /// Where each file write sits.
            writes: Vec<usize>,
            /// Where each called name is first called.
            calls: std::collections::BTreeMap<String, usize>,
            /// The crate's directory name.
            krate: String,
            /// The workspace crates the body's file names (`anodizer_x`).
            names_crates: std::collections::BTreeSet<String>,
        }
        let mut bodies = Vec::new();
        for (path, whole, raw) in sources {
            // A function compiled only for tests writes nothing on a run.
            let test_only: std::collections::BTreeSet<String> = cached_regex(
                r"#\[cfg\(test\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)",
            )
            .captures_iter(&without_comments_or_literals(whole))
            .map(|c| c[1].to_string())
            .collect();
            let krate = path.split('/').next().unwrap_or_default().to_string();
            let names_crates: std::collections::BTreeSet<String> =
                cached_regex(r"\banodizer_([a-z0-9_]+)")
                    .captures_iter(whole)
                    .map(|c| c[1].replace('_', "-"))
                    .collect();
            for raw in raw {
                let text = without_comments_or_literals(raw);
                let Some(name) = cached_regex(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)")
                    .captures(&text)
                    .map(|c| c[1].to_string())
                else {
                    continue;
                };
                if test_only.contains(&name) {
                    continue;
                }
                let start = text.find('{').unwrap_or(text.len());
                let inner = &text[start..];
                let mut calls = std::collections::BTreeMap::new();
                for c in call.captures_iter(inner) {
                    calls
                        .entry(c[1].to_string())
                        .or_insert(start + c.get(1).map_or(0, |m| m.start()));
                }
                bodies.push(Body {
                    path: path.clone(),
                    name,
                    gate_at: gate.find(&text).map(|m| m.start()),
                    writes: write.find_iter(inner).map(|m| start + m.start()).collect(),
                    calls,
                    krate: krate.clone(),
                    names_crates: names_crates.clone(),
                });
            }
        }
        let before_gate = |b: &Body, at: usize| b.gate_at.is_none_or(|g| g > at);
        // A body is gated when it has callers and each of them calls it after
        // a gate of its own, or is gated itself; a cycle with no gate is not.
        fn gated(k: usize, bodies: &[Body], seen: &mut std::collections::BTreeSet<usize>) -> bool {
            if !seen.insert(k) {
                return false;
            }
            // A call reaches a function of its own crate, or of a crate its
            // file names.
            let callee = &bodies[k];
            let mut callers = bodies
                .iter()
                .enumerate()
                .filter(|(c, b)| {
                    *c != k && (b.krate == callee.krate || b.names_crates.contains(&callee.krate))
                })
                .filter_map(|(c, b)| b.calls.get(&callee.name).map(|&at| (c, at)))
                .peekable();
            callers.peek().is_some()
                && callers.all(|(c, at)| {
                    bodies[c].gate_at.is_some_and(|g| g < at) || gated(c, bodies, &mut seen.clone())
                })
        }
        let listed = |b: &Body| {
            allowed
                .iter()
                .any(|(suffix, name, _)| b.path.ends_with(suffix) && b.name == *name)
        };
        let mut bare = Vec::new();
        let mut matched = std::collections::BTreeSet::new();
        for (k, b) in bodies.iter().enumerate() {
            if !b.writes.iter().any(|&at| before_gate(b, at))
                || gated(k, &bodies, &mut Default::default())
            {
                continue;
            }
            if listed(b) {
                for (suffix, name, _) in allowed {
                    if b.path.ends_with(suffix) && b.name == *name {
                        matched.insert((suffix.to_string(), name.to_string()));
                    }
                }
            } else {
                bare.push((b.path.clone(), b.name.clone()));
            }
        }
        let stale = allowed
            .iter()
            .map(|(suffix, name, _)| (suffix.to_string(), name.to_string()))
            .filter(|e| !matched.contains(e))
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
        let sources: Vec<(String, String, Vec<String>)> =
            crate::test_helpers::test_sources::production_corpus()
                .iter()
                .filter_map(|s| {
                    let path = s.path.to_string_lossy().replace('\\', "/");
                    let rel = path
                        .rfind("/crates/")
                        .map_or(path.clone(), |i| path[i + "/crates/".len()..].to_string());
                    (!rel.contains("/src/test_helpers/") && !rel.starts_with("xtask/"))
                        .then(|| (rel, s.text.clone(), s.bodies.clone()))
                })
                .collect();
        let (bare, stale) = ungated_writers(&sources, UNGATED_WRITERS);
        assert!(
            bare.is_empty(),
            "these bodies write a file with no dry-run gate in them or in every body \
             that calls them; gate the write on ctx.is_dry_run(), or list the body with \
             its reason:\n{}",
            bare.iter()
                .map(|(p, n)| format!("{p} {n}"))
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
        let scan = |text: &str, allowed: &[(&str, &str, &str)]| {
            let bodies = crate::test_helpers::test_sources::function_bodies(text);
            ungated_writers(
                &[("stage-x/src/lib.rs".to_string(), text.to_string(), bodies)],
                allowed,
            )
        };
        let bare = |n: &str| vec![("stage-x/src/lib.rs".to_string(), n.to_string())];
        let none: Vec<(String, String)> = Vec::new();
        for write in [
            "std::fs::write(p, b)",
            "fs::write(p, b)",
            "File::create(p)",
            "std::fs::create_dir_all(p)",
            "fs::copy(a, b)",
            "fs::rename(a, b)",
        ] {
            let text = format!("pub fn w(p: &Path) {{\n    let _ = {write};\n}}\n");
            assert_eq!(scan(&text, &[]).0, bare("w"), "{write}");
            let gated = format!(
                "pub fn w(ctx: &Context, p: &Path) {{\n    if ctx.is_dry_run() {{ return; }}\n    let _ = {write};\n}}\n"
            );
            assert_eq!(scan(&gated, &[]).0, none, "{write}");
        }
        // A write before the gate is not behind it.
        let late = "pub fn w(ctx: &Context, p: &Path) {\n    let _ = fs::write(p, b);\n    if ctx.is_dry_run() { return; }\n}\n";
        assert_eq!(scan(late, &[]).0, bare("w"));
        let late_caller = "fn leaf(p: &Path) {\n    let _ = fs::write(p, b);\n}\n\
                           pub fn top(ctx: &Context, p: &Path) {\n    leaf(p);\n    if ctx.is_dry_run() { return; }\n}\n";
        assert_eq!(scan(late_caller, &[]).0, bare("leaf"));
        // A caller in another crate reaches the function only when its file
        // names the function's crate.
        let x = "fn leaf(p: &Path) {\n    let _ = fs::write(p, b);\n}\n";
        let y = "pub fn top(ctx: &Context, p: &Path) {\n    if ctx.is_dry_run() { return; }\n    leaf(p);\n}\n";
        let two = |y: &str| {
            use crate::test_helpers::test_sources::function_bodies;
            ungated_writers(
                &[
                    (
                        "stage-x/src/lib.rs".to_string(),
                        x.to_string(),
                        function_bodies(x),
                    ),
                    (
                        "stage-y/src/lib.rs".to_string(),
                        y.to_string(),
                        function_bodies(y),
                    ),
                ],
                &[],
            )
            .0
        };
        assert_eq!(two(y), bare("leaf"));
        assert_eq!(two(&format!("use anodizer_stage_x::leaf;\n{y}")), none);
        // A write in a literal or a comment is none.
        let literal = "pub fn w() {\n    // fs::write(p, b)\n    let _ = \"fs::write(p, b)\";\n}\n";
        assert_eq!(scan(literal, &[]).0, none);
        // A write every caller of which is gated, at any depth, is gated; a
        // second ungated caller or a cycle with no gate is not.
        let reached = "fn leaf(p: &Path) {\n    let _ = fs::write(p, b);\n}\n\
                       fn mid(p: &Path) {\n    leaf(p);\n}\n\
                       pub fn top(ctx: &Context, p: &Path) {\n    if !ctx.is_dry_run() {\n        mid(p);\n    }\n}\n";
        assert_eq!(scan(reached, &[]).0, none);
        let twice = format!("{reached}pub fn other(p: &Path) {{\n    mid(p);\n}}\n");
        assert_eq!(scan(&twice, &[]).0, bare("leaf"));
        let cycle = "fn a(p: &Path) {\n    let _ = fs::write(p, b);\n    b(p);\n}\nfn b(p: &Path) {\n    a(p);\n}\n";
        assert_eq!(scan(cycle, &[]).0, bare("a"));
        // A caller compiled only for tests is none.
        let test_caller =
            format!("{reached}#[cfg(test)]\nfn helper(p: &Path) {{\n    mid(p);\n}}\n");
        assert_eq!(scan(&test_caller, &[]).0, none);
        // A gate passed down as a value counts.
        let passed =
            "fn w(dry_run: bool, p: &Path) {\n    if !dry_run { let _ = fs::write(p, b); }\n}\n";
        assert_eq!(scan(passed, &[]).0, none);
        // A listed body is not reported, and is stale once gated.
        let listed = [("stage-x/src/lib.rs", "w", "why")];
        let text = "pub fn w(p: &Path) {\n    let _ = fs::write(p, b);\n}\n";
        assert_eq!(scan(text, &listed), (none.clone(), none.clone()));
        let gated = "pub fn w(ctx: &Context, p: &Path) {\n    if ctx.is_dry_run() { return; }\n    let _ = fs::write(p, b);\n}\n";
        assert_eq!(
            scan(gated, &listed).1,
            vec![("stage-x/src/lib.rs".to_string(), "w".to_string())]
        );
    }
}
