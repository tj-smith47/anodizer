//! Turnkey completion / man-page generation for archive entries.
//!
//! Implements the three generation modes declared by
//! [`anodizer_core::config::CompletionsConfig`] /
//! [`anodizer_core::config::ManpagesConfig`] and stages the produced files in
//! a stable dist location so they feed BOTH the archive (via the existing
//! [`crate::file_specs::ResolvedExtraFile`] machinery) AND any nfpm package
//! whose `contents:` globs reach into the staging tree.
//!
//! Generation runs ONCE per crate (before the per-target archive loop):
//! completions/man pages do not vary by architecture, so the host-native
//! binary's output (mode A) — or the harvested / copied files (modes B/C) —
//! is reused for every archive across all targets.
//!
//! Staging layout (the single source of truth shared with nfpm):
//!
//! ```text
//! dist/.completions/<crate>/<file>     # e.g. dist/.completions/rg/rg.fish
//! dist/.manpages/<crate>/<file>        # e.g. dist/.manpages/rg/rg.1
//! ```
//!
//! nfpm `contents` can reference these directly:
//!
//! ```yaml
//! contents:
//!   - src: "dist/.completions/rg/*"
//!     dst: /usr/share/bash-completion/completions/
//! ```

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use anodizer_core::artifact::Artifact;
use anodizer_core::config::{CompletionsConfig, GenMode, ManpagesConfig, completion_filename};
use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;

use crate::file_specs::ResolvedExtraFile;
use crate::formats::resolve_glob_patterns;

/// Subdirectory of `dist` holding generated completion files, keyed by crate.
const COMPLETIONS_STAGING: &str = ".completions";
/// Subdirectory of `dist` holding generated man files, keyed by crate.
const MANPAGES_STAGING: &str = ".manpages";

/// Generate (or harvest, or copy) completion and man files for a single
/// crate's archive config, returning [`ResolvedExtraFile`] entries to bundle
/// into every archive produced for the crate.
///
/// `host_binary` is the host-native built binary used by mode A — `None` when
/// no host-native artifact exists in the build matrix (a pure cross build).
/// Mode A errors clearly in that case rather than silently skipping; modes B
/// and C do not need it.
///
/// The returned files are staged on disk under `dist/.completions/<crate>/`
/// and `dist/.manpages/<crate>/` so the same files can also feed nfpm
/// `contents:` globs (the single source-of-truth requirement).
pub(crate) fn generate_archive_aux_files(
    ctx: &mut Context,
    completions: Option<&CompletionsConfig>,
    manpages: Option<&ManpagesConfig>,
    dist: &Path,
    aux: &AuxInputs<'_>,
) -> Result<Vec<ResolvedExtraFile>> {
    let mut out: Vec<ResolvedExtraFile> = Vec::new();

    if let Some(cfg) = completions {
        let staging = dist.join(COMPLETIONS_STAGING).join(aux.crate_name);
        let files = gen_completions(ctx, cfg, &staging, aux)?;
        append_entries(&mut out, files, cfg.resolved_dst());
    }

    if let Some(cfg) = manpages {
        let staging = dist.join(MANPAGES_STAGING).join(aux.crate_name);
        let files = gen_manpages(ctx, cfg, &staging, aux)?;
        append_entries(&mut out, files, cfg.resolved_dst());
    }

    Ok(out)
}

/// The per-crate inputs every aux-file generator shares: which crate is being
/// generated for, where its sources live, the host-native binary mode A runs
/// (`None` on a pure cross build), and the run's dry-run flag and logger.
pub(crate) struct AuxInputs<'a> {
    pub crate_name: &'a str,
    pub crate_dir: &'a Path,
    pub host_binary: Option<&'a Artifact>,
    pub dry_run: bool,
    pub log: &'a StageLogger,
}

/// Where one generated aux file is written, and what to call it in diagnostics.
struct GenOutput<'a> {
    staging: &'a Path,
    file_name: &'a str,
    kind: &'a str,
}

/// Wrap each staged file as a `ResolvedExtraFile` whose archive destination is
/// `<dst>/<filename>`. The `dst` directory is normalised to always end in `/`
/// so [`resolve_file_specs`](crate::resolve_file_specs)-style joining places
/// the file inside it rather
/// than renaming.
fn append_entries(out: &mut Vec<ResolvedExtraFile>, files: Vec<PathBuf>, dst: &str) {
    let dst_dir = if dst.is_empty() || dst.ends_with('/') {
        dst.to_string()
    } else {
        format!("{dst}/")
    };
    for src in files {
        let file_name = src
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let archive_dst = format!("{dst_dir}{file_name}");
        out.push(ResolvedExtraFile {
            src,
            dst: Some(archive_dst),
            info: None,
            strip_parent: false,
            default: false,
        });
    }
}

/// Resolve which binary name to use in templates (`{{ .Binary }}`): the host
/// binary's [`Artifact::binary_name`], or the crate name when there is no
/// host binary at all — modes B/C never build one.
pub(crate) fn binary_name(host_binary: Option<&Artifact>, crate_name: &str) -> String {
    host_binary
        .and_then(Artifact::binary_name)
        .unwrap_or_else(|| crate_name.to_string())
}

fn gen_completions(
    ctx: &mut Context,
    cfg: &CompletionsConfig,
    staging: &Path,
    aux: &AuxInputs<'_>,
) -> Result<Vec<PathBuf>> {
    let bin = binary_name(aux.host_binary, aux.crate_name);
    match cfg.mode() {
        GenMode::None => Ok(Vec::new()),
        GenMode::Generate(cmd_tmpl) => {
            let host = aux
                .host_binary
                .ok_or_else(|| host_missing_error(aux.crate_name, "completions"))?;
            let mut files = Vec::new();
            for shell in cfg.resolved_shells() {
                let file_name = completion_filename(&bin, &shell);
                let path = run_generate(
                    ctx,
                    cmd_tmpl,
                    host,
                    &bin,
                    Some(&shell),
                    &GenOutput {
                        staging,
                        file_name: &file_name,
                        kind: "completions",
                    },
                    aux,
                )?;
                files.push(path);
            }
            Ok(files)
        }
        GenMode::FromBuildOut(glob_tmpl) => {
            harvest_from_build_out(ctx, glob_tmpl, &bin, staging, aux.log, "completions")
        }
        GenMode::Copy(glob_tmpl) => copy_committed(
            ctx,
            glob_tmpl,
            &bin,
            aux.crate_dir,
            staging,
            aux.log,
            "completions",
        ),
    }
}

fn gen_manpages(
    ctx: &mut Context,
    cfg: &ManpagesConfig,
    staging: &Path,
    aux: &AuxInputs<'_>,
) -> Result<Vec<PathBuf>> {
    let bin = binary_name(aux.host_binary, aux.crate_name);
    match cfg.mode() {
        GenMode::None => Ok(Vec::new()),
        GenMode::Generate(cmd_tmpl) => {
            let host = aux
                .host_binary
                .ok_or_else(|| host_missing_error(aux.crate_name, "manpages"))?;
            // Man pages are shell-agnostic: one file named `<binary>.1`.
            let file_name = format!("{bin}.1");
            let path = run_generate(
                ctx,
                cmd_tmpl,
                host,
                &bin,
                None,
                &GenOutput {
                    staging,
                    file_name: &file_name,
                    kind: "manpages",
                },
                aux,
            )?;
            Ok(vec![path])
        }
        GenMode::FromBuildOut(glob_tmpl) => {
            harvest_from_build_out(ctx, glob_tmpl, &bin, staging, aux.log, "manpages")
        }
        GenMode::Copy(glob_tmpl) => copy_committed(
            ctx,
            glob_tmpl,
            &bin,
            aux.crate_dir,
            staging,
            aux.log,
            "manpages",
        ),
    }
}

/// The clear error emitted when mode A is requested but no host-native
/// artifact exists in the build matrix (pure cross build).
fn host_missing_error(crate_name: &str, kind: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "archive {kind}.generate (mode A) for crate '{crate_name}' requires a host-native \
         binary to run, but no built artifact matches the host target. Either add the host \
         target to your build matrix, or switch to `from_build_out:` (harvest a build.rs \
         OUT_DIR) / `copy:` (copy committed files)."
    )
}

/// Unbind the transient template vars bound for a single mode-A generation
/// call (`Shell` and `ArtifactPath`) so they never outlive it. Setting them
/// to empty (rather than leaving the last shell / host-binary path bound)
/// keeps `{{ .Shell }}` / `{{ .ArtifactPath }}` rendering empty everywhere
/// outside generation.
///
/// `ArtifactPath` matters because generation runs BEFORE the per-target
/// archive loop, and the loop only re-binds `ArtifactPath` AFTER the archive
/// write — so without this clear the stale host-binary path would leak into
/// the archive `name_template`, `wrap_in_directory`, `files:` src/glob, and
/// `templated_files` renders for the rest of the crate. (`Binary` is re-set
/// per-target before those renders, so it is intentionally left bound here.)
///
/// Must run before any archive name is rendered for an entry that generates
/// completions or man pages, so a claimed name and the later render see the
/// same (cleared) `Shell` / `ArtifactPath`.
pub(crate) fn clear_generate_vars(ctx: &mut Context) {
    let tvars = ctx.template_vars_mut();
    tvars.set("Shell", "");
    tvars.set("ArtifactPath", "");
}

/// Mode A: render the `generate:` command (binding `{{ .Shell }}` /
/// `{{ .Binary }}` / `{{ .ArtifactPath }}`), run it once through the host's
/// shell ([`anodizer_core::tool_detect::shell_command`]), and capture stdout
/// into `staging/<file_name>`.
fn run_generate(
    ctx: &mut Context,
    cmd_tmpl: &str,
    host: &Artifact,
    bin: &str,
    shell: Option<&str>,
    out: &GenOutput<'_>,
    aux: &AuxInputs<'_>,
) -> Result<PathBuf> {
    let GenOutput {
        staging,
        file_name,
        kind,
    } = *out;
    let (dry_run, log) = (aux.dry_run, aux.log);
    let out_path = staging.join(file_name);

    // Bind the mode-A template variables, then render the command. `Shell` and
    // `ArtifactPath` are bound only for the duration of THIS render and
    // cleared immediately after (see `clear_generate_vars`) so neither
    // outlives the call: a leftover `Shell` would bleed into the man-page
    // `generate:` command (shell=None), and a leftover `ArtifactPath` (the
    // host-binary path) would bleed into every subsequent archive-name /
    // wrap_in_directory / files / templated_files render for the crate.
    let tvars = ctx.template_vars_mut();
    tvars.set("ArtifactPath", &host.path.to_string_lossy());
    tvars.set("Binary", bin);
    if let Some(s) = shell {
        tvars.set("Shell", s);
    }
    let cmd = ctx
        .render_template(cmd_tmpl)
        .with_context(|| format!("{kind}: render generate command '{cmd_tmpl}'"));
    // Clear the transient vars before any early return so they cannot leak
    // even when rendering or the command itself fails.
    clear_generate_vars(ctx);
    let cmd = cmd?;

    if dry_run {
        log.status(&format!(
            "(dry-run) would generate {kind} via `{cmd}` → {}",
            anodizer_core::path_util::display_path(&out_path)
        ));
        return Ok(out_path);
    }
    std::fs::create_dir_all(staging).with_context(|| {
        format!(
            "{kind}: create staging dir {}",
            anodizer_core::path_util::display_path(staging)
        )
    })?;

    let mut command = anodizer_core::tool_detect::shell_command(&cmd, None)
        .with_context(|| format!("{kind}: write the generate command's script for cmd.exe"))?;
    let shell = command.shell();
    log.verbose(&format!(
        "running {kind} generate command through {shell}: {cmd}"
    ));
    let output = command
        .recorded_output()
        .with_context(|| format!("{kind}: spawn generate command `{cmd}` through {shell}"))?;
    if !output.status.success() {
        bail!(
            "{kind}: generate command `{cmd}` failed through {shell} ({}): {}",
            anodizer_core::text::exit_text(output.status.code()),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    std::fs::write(&out_path, &output.stdout).with_context(|| {
        format!(
            "{kind}: write generated file {}",
            anodizer_core::path_util::display_path(&out_path)
        )
    })?;
    log.status(&format!(
        "generated {kind} {}",
        anodizer_core::path_util::display_path(&out_path)
    ));
    Ok(out_path)
}

/// Mode B: render the per-target glob (binding `{{ .Binary }}`), expand it,
/// and copy every matched file into `staging` (flattened to its basename).
fn harvest_from_build_out(
    ctx: &mut Context,
    glob_tmpl: &str,
    bin: &str,
    staging: &Path,
    log: &StageLogger,
    kind: &str,
) -> Result<Vec<PathBuf>> {
    ctx.template_vars_mut().set("Binary", bin);
    let glob = ctx
        .render_template(glob_tmpl)
        .with_context(|| format!("{kind}: render from_build_out glob '{glob_tmpl}'"))?;
    let matched = glob_with_braces(&glob)
        .with_context(|| format!("{kind}: expand from_build_out glob '{glob}'"))?;
    stage_files(&matched, staging, ctx.options.dry_run, log, kind, &glob)
}

/// Expand any `{a,b,c}` brace alternations in `pattern` into concrete glob
/// patterns, then run each through [`resolve_glob_patterns`]. The `glob` crate
/// does not understand brace alternation, but the canonical clap_complete
/// build-out pattern (`**/out/<bin>.{bash,fish,zsh}`) relies on it, so it is
/// pre-expanded here. Nested/multiple groups are handled by recursing on the
/// remaining alternations. Patterns with no braces pass straight through.
fn glob_with_braces(pattern: &str) -> Result<Vec<PathBuf>> {
    let mut results = Vec::new();
    for expanded in expand_braces(pattern) {
        results.extend(resolve_glob_patterns(std::slice::from_ref(&expanded))?);
    }
    Ok(results)
}

/// Recursively expand the first `{a,b,...}` group in `pattern` into one string
/// per alternative, leaving non-brace text intact. Returns `[pattern]` when no
/// (well-formed) brace group is present.
fn expand_braces(pattern: &str) -> Vec<String> {
    let Some(open) = pattern.find('{') else {
        return vec![pattern.to_string()];
    };
    let Some(rel_close) = pattern[open..].find('}') else {
        return vec![pattern.to_string()];
    };
    let close = open + rel_close;
    let prefix = &pattern[..open];
    let body = &pattern[open + 1..close];
    let suffix = &pattern[close + 1..];
    let mut out = Vec::new();
    for alt in body.split(',') {
        // Recurse so additional groups in the suffix are expanded too.
        for tail in expand_braces(suffix) {
            out.push(format!("{prefix}{alt}{tail}"));
        }
    }
    out
}

/// Mode C: render the copy glob (binding `{{ .Binary }}`), expand it relative
/// to the crate dir when not absolute, and copy matches into `staging`.
fn copy_committed(
    ctx: &mut Context,
    glob_tmpl: &str,
    bin: &str,
    crate_dir: &Path,
    staging: &Path,
    log: &StageLogger,
    kind: &str,
) -> Result<Vec<PathBuf>> {
    ctx.template_vars_mut().set("Binary", bin);
    let rendered = ctx
        .render_template(glob_tmpl)
        .with_context(|| format!("{kind}: render copy glob '{glob_tmpl}'"))?;
    // Resolve relative globs against the crate root (mirrors how
    // resolve_default_extra_files anchors LICENSE/README globs).
    let glob = if Path::new(&rendered).is_absolute() {
        rendered
    } else {
        crate_dir.join(&rendered).to_string_lossy().to_string()
    };
    let matched =
        glob_with_braces(&glob).with_context(|| format!("{kind}: expand copy glob '{glob}'"))?;
    stage_files(&matched, staging, ctx.options.dry_run, log, kind, &glob)
}

/// Copy each matched file into `staging` under its basename, returning the
/// staged paths. Warns (does not error) when the glob matched nothing, so a
/// build that conditionally emits completions does not hard-fail snapshots.
fn stage_files(
    matched: &[PathBuf],
    staging: &Path,
    dry_run: bool,
    log: &StageLogger,
    kind: &str,
    glob: &str,
) -> Result<Vec<PathBuf>> {
    if matched.is_empty() {
        log.warn(&format!(
            "glob '{glob}' matched no files — no {kind} bundled"
        ));
        return Ok(Vec::new());
    }
    if dry_run {
        // The paths a real run stages, with nothing copied: a populated dist
        // blocks the next real run.
        return Ok(matched
            .iter()
            .map(|src| {
                staging.join(
                    src.file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "unknown".to_string()),
                )
            })
            .collect());
    }
    std::fs::create_dir_all(staging).with_context(|| {
        format!(
            "{kind}: create staging dir {}",
            anodizer_core::path_util::display_path(staging)
        )
    })?;
    let mut staged = Vec::with_capacity(matched.len());
    for src in matched {
        let file_name = src
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let dest = staging.join(&file_name);
        std::fs::copy(src, &dest).with_context(|| {
            format!(
                "{kind}: copy {} → {}",
                anodizer_core::path_util::display_path(src),
                anodizer_core::path_util::display_path(&dest)
            )
        })?;
        staged.push(dest);
    }
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use super::expand_braces;

    #[test]
    fn expands_single_group() {
        let got = expand_braces("**/out/rg.{bash,fish,zsh}");
        assert_eq!(
            got,
            vec![
                "**/out/rg.bash".to_string(),
                "**/out/rg.fish".to_string(),
                "**/out/rg.zsh".to_string(),
            ]
        );
    }

    #[test]
    fn no_braces_passthrough() {
        assert_eq!(
            expand_braces("contrib/completion/*"),
            vec!["contrib/completion/*".to_string()]
        );
    }

    #[test]
    fn unclosed_brace_passthrough() {
        assert_eq!(expand_braces("a{b,c"), vec!["a{b,c".to_string()]);
    }

    #[test]
    fn two_groups_cartesian() {
        let got = expand_braces("{a,b}/{1,2}");
        assert_eq!(
            got,
            vec![
                "a/1".to_string(),
                "a/2".to_string(),
                "b/1".to_string(),
                "b/2".to_string(),
            ]
        );
    }
}
