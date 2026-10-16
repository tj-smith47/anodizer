//! Per-crate template-variable scoping shared by the build stage's source
//! mutations and the snapshot emission validator.
//!
//! A multi-crate invocation (`release --all`, or several independent-version
//! tags at HEAD) must render each crate's `version_sync` / binstall
//! `pkg-url`/`overrides` / nix derivation against THAT crate's own version and
//! name. [`Context::populate_git_vars`] derives the
//! global `Version`/`Tag`/`RawVersion`/`ProjectName` from a single `GitInfo`
//! for the first crate, so without per-crate scoping every sibling inherits
//! the first crate's vars.
//!
//! This module centralizes the override derivation, tag resolution, and the
//! apply/restore RAII-style scope so both the real-release mutation path and
//! the snapshot validation path agree on exactly how a crate's vars are
//! resolved — they can never drift.

use std::collections::HashSet;

use anyhow::{Context as _, Result};

use crate::config::CrateConfig;
use crate::context::Context;

/// Template variables anodizer re-scopes per crate.
const PER_CRATE_SCOPED_VARS: &[&str] = &["Version", "RawVersion", "Tag", "ProjectName", "Name"];

/// Per-crate template-variable overrides derived the same way
/// [`Context::populate_git_vars`] derives the global ones, but scoped to a
/// single crate's tag and name.
///
/// `tag` is the crate's own git tag (monorepo prefix already stripped for the
/// base `Tag`/`Version` vars); `name` is the crate's package name, used for
/// `ProjectName`/`Name` so binstall `pkg-url` templates referencing
/// `{{ .ProjectName }}` resolve per crate.
///
/// Returns an error when the tag is not parseable as semver: a per-crate
/// emission MUST get its own version, and silently falling back to the first
/// crate's vars would stamp the wrong version/URL. `Version`/`RawVersion` are
/// derived from the shared [`crate::git::SemVer`] helpers so the build stage,
/// the validator, and `populate_git_vars` never drift.
pub fn crate_template_overrides(name: &str, tag: &str) -> Result<Vec<(&'static str, String)>> {
    let semver = crate::git::parse_semver_tag(tag).with_context(|| {
        format!("crate '{name}': release tag '{tag}' is not a parseable semver version")
    })?;
    Ok(vec![
        ("RawVersion", semver.raw_version_string()),
        ("Version", semver.version_string()),
        ("Tag", tag.to_string()),
        ("ProjectName", name.to_string()),
        ("Name", name.to_string()),
    ])
}

/// Resolve the tag a crate publishes under for the release currently scoped
/// on `ctx`, monorepo prefix stripped. Returns `None` when no tag matches;
/// callers treat that as a fail-loud error for an emission-enabled crate
/// (never a silent fall-back to the first crate's vars).
///
/// Resolution order:
///
/// 0. The tag the run already knows for the crate
///    ([`known_tag_for_crate`](crate::release_tag::known_tag_for_crate)): its
///    declared tag, or its family's tag at HEAD, as written.
/// 1. The crate's `tag_template` rendered against its planned version
///    ([`Context::planned_crate_versions`]) — a tag that does not exist yet,
///    on a tree whose release will create it.
/// 2. The crate's `tag_template` rendered against the context's CURRENT
///    version, when a tag by that name exists. This is the tag being
///    released, which is not always the newest one: re-publishing an older
///    tag (the `workflow_dispatch` recovery flow) scopes `ctx` to that older
///    version while newer tags exist in the repo.
/// 3. Otherwise the latest tag matching the template — the independent-version
///    case, where the crate's own version legitimately differs from the
///    context's.
///
/// Honors `--project-root` so tag discovery targets the release repo rather
/// than the process cwd.
pub fn resolve_crate_tag(ctx: &Context, crate_cfg: &CrateConfig) -> Option<String> {
    let monorepo_prefix = ctx.config.monorepo_tag_prefix();
    if let Some(known) = crate::release_tag::known_tag_for_crate(ctx, crate_cfg) {
        return Some(match monorepo_prefix {
            Some(prefix) => crate::git::strip_monorepo_prefix(&known, prefix).to_string(),
            None => known,
        });
    }
    if let Some(version) = ctx.planned_crate_versions.get(&crate_cfg.name) {
        let template = crate_cfg.tag_family_template();
        // The family template defines the tag, so it cannot read one.
        return ctx
            .render_template_for_version(&template, version, "")
            .ok()
            .filter(|rendered| rendered != &template);
    }
    let repo = ctx
        .options
        .project_root
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    if let Some(tag) = tag_for_current_version(ctx, crate_cfg, &repo, monorepo_prefix) {
        return Some(tag);
    }
    let tag = crate::git::find_latest_tag_matching_with_prefix_in(
        &repo,
        &crate_cfg.tag_family_template(),
        ctx.config.git.as_ref(),
        Some(ctx.template_vars()),
        monorepo_prefix,
    )
    .ok()
    .flatten()?;
    let stripped = match monorepo_prefix {
        Some(prefix) => crate::git::strip_monorepo_prefix(&tag, prefix).to_string(),
        None => tag,
    };
    Some(stripped)
}

/// The crate's `tag_template` rendered against the context's current version,
/// returned only when such a tag actually exists in `repo`.
///
/// A template that renders to a literal (no `Version` placeholder) is
/// rejected: it would match on every release and tie the crate to one tag.
fn tag_for_current_version(
    ctx: &Context,
    crate_cfg: &CrateConfig,
    repo: &std::path::Path,
    monorepo_prefix: Option<&str>,
) -> Option<String> {
    let template = crate_cfg.tag_family_template();
    let rendered = ctx.render_template(&template).ok()?;
    if rendered == template {
        return None;
    }
    let candidate = match monorepo_prefix {
        Some(prefix) => format!("{prefix}{rendered}"),
        None => rendered.clone(),
    };
    let exists = crate::git::list_tags_with_prefix(repo, &candidate)
        .ok()?
        .iter()
        .any(|t| t == &candidate);
    exists.then_some(rendered)
}

/// Diagnostic for a crate whose `tag_template` matched no tag. The message
/// distinguishes a repo with ZERO tags (a state anodizer's own rollback / a
/// fresh or shallow clone manufactures — the template could never match, so
/// remedies matter more than the template) from a repo whose tags simply
/// don't match the template (where the template value and a sample of the
/// nearest existing tags are what the operator needs).
///
/// `selected_for` names the feature that demanded a per-crate version
/// ("version-sync/binstall", "a per-crate emission", …) so each call site
/// keeps its context while the diagnosis wording stays in one place.
pub fn no_matching_tag_error(ctx: &Context, crate_cfg: &CrateConfig, selected_for: &str) -> String {
    let repo = ctx
        .options
        .project_root
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let existing = crate::git::list_tags_with_prefix(&repo, "").unwrap_or_default();
    if existing.is_empty() {
        format!(
            "crate '{}' is selected for {selected_for} but has no release tag matching its \
             tag_template '{}': the repository has no git tags at all (likely a fresh clone \
             with no tags fetched, a shallow checkout, or tags deleted by a rollback/re-cut); \
             run `git fetch --tags`, create a release tag, or use --snapshot (local build) \
             or --nightly (synthesized version) which need no tag",
            crate_cfg.name,
            crate_cfg.tag_family_template()
        )
    } else {
        let sample = existing
            .iter()
            .take(5)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "crate '{}' is selected for {selected_for} but has no release tag matching its \
             tag_template '{}'; cannot derive its version (nearest existing tags: {sample})",
            crate_cfg.name,
            crate_cfg.tag_family_template()
        )
    }
}

/// Apply `(key, value)` overrides to `ctx`'s template vars, returning the
/// prior values (`None` when the key was absent) so the scope can be restored
/// by [`restore_var_overrides`].
pub fn apply_var_overrides(
    ctx: &mut Context,
    overrides: &[(&'static str, String)],
) -> Vec<(&'static str, Option<String>)> {
    let mut saved: Vec<(&'static str, Option<String>)> = Vec::new();
    let mut seen: HashSet<&'static str> = HashSet::new();
    for key in PER_CRATE_SCOPED_VARS {
        if seen.insert(*key) {
            saved.push((*key, ctx.template_vars().get(key).cloned()));
        }
    }
    for (key, value) in overrides {
        ctx.template_vars_mut().set(key, value);
    }
    saved
}

/// Restore template vars to the values captured by [`apply_var_overrides`].
pub fn restore_var_overrides(ctx: &mut Context, saved: Vec<(&'static str, Option<String>)>) {
    for (key, prior) in saved {
        match prior {
            Some(value) => ctx.template_vars_mut().set(key, &value),
            None => {
                ctx.template_vars_mut().unset(key);
            }
        }
    }
}

/// Re-scope `ctx`'s template vars to `crate_cfg` for the duration of `body`,
/// then restore them — even if `body` errors. The tag is resolved via
/// `resolve_tag` (production passes [`resolve_crate_tag`]; tests inject a
/// fixed-tag closure).
///
/// Fails loud when the crate has no resolvable tag or an unparseable one: a
/// per-crate emission stamped with the wrong version ships a broken,
/// hard-to-spot artifact, so the error is reported for this crate; falling
/// back to the first crate's vars would hide it.
pub fn with_crate_scope<T>(
    ctx: &mut Context,
    crate_cfg: &CrateConfig,
    resolve_tag: &dyn Fn(&Context, &CrateConfig) -> Option<String>,
    body: impl FnOnce(&mut Context) -> Result<T>,
) -> Result<T> {
    let tag = resolve_tag(ctx, crate_cfg)
        .with_context(|| no_matching_tag_error(ctx, crate_cfg, "a per-crate emission"))?;
    let overrides = crate_template_overrides(&crate_cfg.name, &tag)?;
    let saved = apply_var_overrides(ctx, &overrides);
    let result = body(ctx);
    restore_var_overrides(ctx, saved);
    result
}

/// Whether the run's crates tag their own versions: more than one crate in
/// the universe, under more than one tag family. A single crate and a
/// lockstep workspace share one version and one tag, so their per-artifact
/// templates render in the root scope.
pub fn crates_tagged_separately(ctx: &Context) -> bool {
    let universe = ctx.config.crate_universe();
    let mut families: Vec<String> = universe.iter().map(|c| c.tag_family_template()).collect();
    families.sort();
    families.dedup();
    universe.len() > 1 && families.len() > 1
}

/// `ctx`'s template variables with `crate_name`'s own `Version`,
/// `RawVersion`, `Tag`, `ProjectName` and `Name` in place, for a template
/// rendered per artifact from a `&Context`: a copy of the root variables
/// when the crates do not tag separately
/// ([`crates_tagged_separately`]) or the artifact belongs to no configured
/// crate.
///
/// # Errors
///
/// The crate has no resolvable tag ([`resolve_crate_tag`]) or its tag is
/// not a version; rendering under the first crate's tag would put the
/// artifact under another crate's release.
pub fn crate_scoped_vars(ctx: &Context, crate_name: &str) -> Result<crate::template::TemplateVars> {
    let mut vars = ctx.template_vars().clone();
    if !crates_tagged_separately(ctx) {
        return Ok(vars);
    }
    let Some(crate_cfg) = ctx.config.find_crate(crate_name) else {
        return Ok(vars);
    };
    let Some(tag) = own_scope_tag(ctx, crate_cfg)? else {
        return Ok(vars);
    };
    for (key, value) in crate_template_overrides(&crate_cfg.name, &tag)? {
        vars.set(key, &value);
    }
    Ok(vars)
}

/// Run `body` with `crate_name`'s own tag scope on `ctx` when the crates
/// tag separately ([`crates_tagged_separately`]) and the crate is
/// configured, else in the scope `ctx` already has; the scope is restored
/// whether `body` succeeds or fails.
///
/// # Errors
///
/// The crate has no resolvable tag, its tag is not a version, or `body`
/// fails.
pub fn with_own_crate_scope<T>(
    ctx: &mut Context,
    crate_name: &str,
    body: impl FnOnce(&mut Context) -> Result<T>,
) -> Result<T> {
    if !crates_tagged_separately(ctx) {
        return body(ctx);
    }
    let Some(crate_cfg) = ctx.config.find_crate(crate_name).cloned() else {
        return body(ctx);
    };
    let Some(tag) = own_scope_tag(ctx, &crate_cfg)? else {
        return body(ctx);
    };
    with_crate_scope(
        ctx,
        &crate_cfg,
        &|_: &Context, _: &CrateConfig| Some(tag.clone()),
        body,
    )
}

/// The tag a crate's own scope is built from, or `None` for the root scope.
/// A snapshot or nightly run synthesizes one version for every crate, so
/// the root scope is that version; a dry run sends nothing, and the release
/// stage already reports a crate with no tag, so it renders in the root
/// scope too. A real run with no tag for the crate is an error.
fn own_scope_tag(ctx: &Context, crate_cfg: &CrateConfig) -> Result<Option<String>> {
    if ctx.is_snapshot() || ctx.is_nightly() {
        return Ok(None);
    }
    match resolve_crate_tag(ctx, crate_cfg) {
        Some(tag) => Ok(Some(tag)),
        None if ctx.is_dry_run() => Ok(None),
        None => anyhow::bail!(
            "{}",
            no_matching_tag_error(ctx, crate_cfg, "a per-crate destination")
        ),
    }
}

/// Run `body` once per crate that owns an artifact, in that crate's own tag
/// scope ([`with_own_crate_scope`]), handing it the crate's name so it
/// publishes only that crate's artifacts, when the crates tag separately
/// ([`crates_tagged_separately`]); otherwise run it once in the root scope
/// with no crate filter. A repository-level publisher (`cloudsmiths:`,
/// `gemfury:`) renders its entry fields and reads `Version` inside `body`,
/// so each crate's packages are named, checked and pruned under its own
/// version. The crates are visited in the order their first artifact was
/// registered; with no artifact at all `body` runs once in the root scope,
/// so an entry's own checks still run.
///
/// # Errors
///
/// A crate owning an artifact has no resolvable tag, or `body` fails; the
/// crates after it are not visited.
pub fn for_each_artifact_crate(
    ctx: &mut Context,
    mut body: impl FnMut(&mut Context, Option<&str>) -> Result<()>,
) -> Result<()> {
    let mut names: Vec<String> = Vec::new();
    for artifact in ctx.artifacts.all() {
        if !names.contains(&artifact.crate_name) {
            names.push(artifact.crate_name.clone());
        }
    }
    if names.is_empty() || !crates_tagged_separately(ctx) {
        return body(ctx, None);
    }
    for name in &names {
        with_own_crate_scope(ctx, name, |ctx| body(ctx, Some(name)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::ContextOptions;
    use std::process::Command;

    fn ctx_at(root: &std::path::Path) -> Context {
        let options = ContextOptions {
            project_root: Some(root.to_path_buf()),
            ..Default::default()
        };
        Context::new(crate::config::Config::default(), options)
    }

    fn crate_cfg() -> CrateConfig {
        CrateConfig {
            name: "orphan".to_string(),
            path: ".".to_string(),
            tag_template: Some("orphan-v{{ .Version }}".to_string()),
            ..Default::default()
        }
    }

    fn git(root: &std::path::Path, args: &[&str]) {
        let out = crate::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.arg("-C")
                    .arg(root)
                    .args(args)
                    .env("GIT_TERMINAL_PROMPT", "0");
                cmd
            },
            "git",
        );
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// On an untagged HEAD the release will create the crate's next tag, so
    /// a planned version resolves that tag before any tag exists for it, and
    /// the latest existing tag is left alone.
    #[test]
    fn a_planned_version_resolves_a_tag_that_does_not_exist_yet() {
        let tmp = tempfile::tempdir().unwrap();
        git(tmp.path(), &["init", "-q"]);
        git(
            tmp.path(),
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        git(tmp.path(), &["tag", "orphan-v0.1.0"]);
        let mut ctx = ctx_at(tmp.path());
        assert_eq!(
            resolve_crate_tag(&ctx, &crate_cfg()).as_deref(),
            Some("orphan-v0.1.0")
        );
        ctx.planned_crate_versions
            .insert("orphan".to_string(), "0.2.0".to_string());
        assert_eq!(
            resolve_crate_tag(&ctx, &crate_cfg()).as_deref(),
            Some("orphan-v0.2.0")
        );
    }

    /// A crate with no tag renders in the root scope in a snapshot, a nightly
    /// and a dry run, and stops a real run, in every helper that builds the
    /// crate's own scope.
    #[test]
    fn a_crate_with_no_tag_takes_the_root_scope_only_where_nothing_is_sent() {
        let tmp = tempfile::tempdir().unwrap();
        git(tmp.path(), &["init", "-q"]);
        let config = crate::config::Config {
            crates: vec![
                CrateConfig {
                    name: "alpha".to_string(),
                    path: ".".to_string(),
                    tag_template: Some("alpha-v{{ .Version }}".to_string()),
                    ..Default::default()
                },
                CrateConfig {
                    name: "beta".to_string(),
                    path: ".".to_string(),
                    tag_template: Some("beta-v{{ .Version }}".to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mode_ctx = |snapshot: bool, nightly: bool, dry_run: bool| {
            let options = ContextOptions {
                project_root: Some(tmp.path().to_path_buf()),
                snapshot,
                nightly,
                dry_run,
                ..Default::default()
            };
            let mut ctx = Context::new(config.clone(), options);
            ctx.template_vars_mut().set("Version", "9.9.9");
            ctx
        };
        for (label, snapshot, nightly, dry_run) in [
            ("snapshot", true, false, false),
            ("nightly", false, true, false),
            ("dry run", false, false, true),
        ] {
            let mut ctx = mode_ctx(snapshot, nightly, dry_run);
            let vars = crate_scoped_vars(&ctx, "alpha").expect(label);
            assert_eq!(
                vars.get("Version").map(String::as_str),
                Some("9.9.9"),
                "{label}"
            );
            let seen = with_own_crate_scope(&mut ctx, "alpha", |ctx| {
                Ok(ctx.template_vars().get("Version").cloned())
            })
            .expect(label);
            assert_eq!(seen.as_deref(), Some("9.9.9"), "{label}");
        }
        let mut real = mode_ctx(false, false, false);
        let err = crate_scoped_vars(&real, "alpha").err().expect("real run");
        assert!(format!("{err:#}").contains("crate 'alpha'"), "{err:#}");
        let err = with_own_crate_scope(&mut real, "alpha", |_| Ok(())).expect_err("real run");
        assert!(format!("{err:#}").contains("crate 'alpha'"), "{err:#}");
    }

    /// A repo with zero tags (rollback debris, fresh/shallow clone) must be
    /// diagnosed as such, with remedies, rather than as a template mismatch.
    #[test]
    fn no_matching_tag_error_names_tagless_repo_and_remedies() {
        let tmp = tempfile::tempdir().unwrap();
        git(tmp.path(), &["init", "-q"]);
        let msg = no_matching_tag_error(&ctx_at(tmp.path()), &crate_cfg(), "version-sync/binstall");
        assert!(
            msg.contains("no release tag matching its tag_template")
                && msg.contains("no git tags at all")
                && msg.contains("git fetch --tags")
                && msg.contains("--snapshot")
                && msg.contains("orphan-v{{ .Version }}"),
            "got: {msg}"
        );
    }

    /// When tags exist but none match the template, the message must show the
    /// template and a sample of the existing tags so the mismatch is visible.
    #[test]
    fn no_matching_tag_error_samples_existing_tags() {
        let tmp = tempfile::tempdir().unwrap();
        git(tmp.path(), &["init", "-q"]);
        git(
            tmp.path(),
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                "x",
            ],
        );
        git(tmp.path(), &["tag", "widget-v1.2.3"]);
        git(tmp.path(), &["tag", "widget-v1.2.4"]);
        let msg = no_matching_tag_error(&ctx_at(tmp.path()), &crate_cfg(), "a per-crate emission");
        assert!(
            msg.contains("cannot derive its version")
                && msg.contains("orphan-v{{ .Version }}")
                && msg.contains("nearest existing tags:")
                && msg.contains("widget-v1.2.4"),
            "got: {msg}"
        );
    }
}
