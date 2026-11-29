//! Pure plan-builder for `anodizer bump`.
//!
//! Reads every workspace member, resolves each member's current version, computes the
//! next version from `BumpOpts`, and emits one `PlanRow` per crate. No IO,
//! no filesystem writes; `run()` handles both.

use anyhow::{Context, Result};
use semver::Version;
use serde::Serialize;
use std::path::{Path, PathBuf};

use super::BumpOpts;
use super::cargo_edit;
use super::inference;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BumpLevel {
    Major,
    Minor,
    Patch,
    Explicit,
    Release,
    /// A family's first tag: `initial_version`, or a manifest version ahead
    /// of it, as `tag` cuts it.
    Initial,
    /// A manifest version ahead of the previous tag, which `tag` cuts as it
    /// stands.
    Manifest,
    Skip,
}

impl BumpLevel {
    fn label(self) -> &'static str {
        match self {
            BumpLevel::Initial => "initial",
            BumpLevel::Manifest => "manifest",
            BumpLevel::Major => "major",
            BumpLevel::Minor => "minor",
            BumpLevel::Patch => "patch",
            BumpLevel::Explicit => "exact",
            BumpLevel::Release => "release",
            BumpLevel::Skip => "skip",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanRow {
    #[serde(rename = "crate")]
    pub crate_name: String,
    pub current: String,
    pub next: String,
    #[serde(serialize_with = "ser_level_label")]
    pub level: BumpLevel,
    pub reason: String,
    /// Paths of `Cargo.toml` files that will be edited for this crate.
    #[serde(skip)]
    pub edited_files: Vec<PathBuf>,
    /// Absolute path of the crate's manifest, under the workspace root (for
    /// git/diff reporting).
    #[serde(skip)]
    pub manifest: PathBuf,
    /// Whether this crate inherits `version.workspace = true`.
    #[serde(skip)]
    pub inherits_workspace_version: bool,
}

fn ser_level_label<S: serde::Serializer>(lv: &BumpLevel, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(lv.label())
}

/// Parsed (but not dispatched) representation of the positional argument.
#[derive(Debug, Clone)]
enum Positional {
    Infer,
    Level(BumpLevel),
    Explicit(Version),
    Release,
}

fn parse_positional(arg: &Option<String>) -> Result<Positional> {
    let Some(raw) = arg.as_deref() else {
        return Ok(Positional::Infer);
    };
    match raw {
        "patch" => Ok(Positional::Level(BumpLevel::Patch)),
        "minor" => Ok(Positional::Level(BumpLevel::Minor)),
        "major" => Ok(Positional::Level(BumpLevel::Major)),
        "release" => Ok(Positional::Release),
        other => {
            let v = Version::parse(other).with_context(|| {
                format!(
                    "unrecognized bump argument '{}': expected patch|minor|major|release or a semver version",
                    other
                )
            })
    .map_err(anodizer_core::error_class::deterministic)?;
            Ok(Positional::Explicit(v))
        }
    }
}

/// Read every workspace member and build the plan.
///
/// `anodizer_cfg` is the command's single shared `.anodizer.yaml` load
/// (`None` when the repo has no config). An inferred level is the bump
/// `anodizer tag` decides for the tagging unit that moves the crate
/// ([`UnitBumps`](crate::commands::tag::UnitBumps)), so the preview reads the
/// same tags, commit window and tag settings the tag run reads.
pub fn build_plan(
    workspace_root: &Path,
    opts: &BumpOpts,
    anodizer_cfg: Option<&anodizer_core::config::Config>,
    log: &anodizer_core::log::StageLogger,
) -> Result<Vec<PlanRow>> {
    let ws = cargo_edit::load_workspace(workspace_root)?
        .with_context(|| {
            format!(
                "no Cargo workspace at {}",
                anodizer_core::path_util::display_path(workspace_root)
            )
        })
        .map_err(anodizer_core::error_class::deterministic)?;
    let positional = parse_positional(&opts.level_or_version)?;

    // Filter set of crates to consider.
    let mut targets: Vec<&cargo_edit::MemberInfo> = Vec::new();
    if !opts.package.is_empty() {
        for name in &opts.package {
            let Some(m) = ws.members.iter().find(|m| &m.name == name) else {
                refuse!("crate '{}' not found in workspace", name);
            };
            targets.push(m);
        }
    } else if opts.workspace {
        for m in &ws.members {
            if m.publish_false || opts.exclude.iter().any(|e| e == &m.name) {
                continue;
            }
            targets.push(m);
        }
    } else {
        // Single-crate workspace? Default to the only publishable member.
        let pubs: Vec<&cargo_edit::MemberInfo> =
            ws.members.iter().filter(|m| !m.publish_false).collect();
        if pubs.len() == 1 {
            targets.push(pubs[0]);
        } else {
            refuse!("multi-crate workspace: specify `-p <name>` (repeatable) or `--workspace`");
        }
    }

    let default_config = anodizer_core::config::Config::default();
    let tag_config = anodizer_cfg.unwrap_or(&default_config);
    let units = match positional {
        Positional::Infer => Some(crate::commands::tag::UnitBumps::read(
            workspace_root,
            tag_config,
            opts.default_bump.as_deref(),
            opts.dry_run,
            log,
        )?),
        _ => None,
    };

    let mut rows: Vec<PlanRow> = Vec::new();
    for m in targets {
        let current_ver_str = resolve_member_version(m, &ws)?;
        let current = Version::parse(&current_ver_str)
            .with_context(|| {
                format!(
                    "crate '{}' has un-parseable version '{}'",
                    m.name, current_ver_str
                )
            })
            .map_err(anodizer_core::error_class::deterministic)?;

        let (level, next, reason) = match &positional {
            Positional::Explicit(v) => {
                let r = format!("explicit version {}", v);
                (
                    BumpLevel::Explicit,
                    with_pre(v.clone(), opts.pre.as_deref()),
                    r,
                )
            }
            Positional::Release => {
                let mut v = current.clone();
                v.pre = semver::Prerelease::EMPTY;
                let r = "strip prerelease".to_string();
                (BumpLevel::Release, v, r)
            }
            Positional::Level(lv) => {
                let next = apply_level(&current, *lv, opts.pre.as_deref());
                let r = format!("explicit {}", lv.label());
                (*lv, next, r)
            }
            Positional::Infer => {
                let units = units.as_ref().expect("read for an inferred level");
                let alone;
                let unit = match units.unit_of(&m.name, ws.members.len()) {
                    Some(unit) => unit,
                    None => {
                        alone = units.crate_alone(
                            workspace_root,
                            tag_config,
                            &m.name,
                            &inference::crate_dir_pathspec(workspace_root, m),
                            &current_ver_str,
                        )?;
                        &alone
                    }
                };
                let inferred = inference::infer_for_crate(unit);
                // The cut `tag` would make decides the row: a manifest ahead
                // of the previous tag is cut at its own version whatever the
                // window asks for.
                let planned = match unit.decision.as_ref() {
                    Some(decision) => crate::commands::tag::planned_version(
                        crate::commands::tag::PlanInputs {
                            cfg: &unit.cfg,
                            prev_tag: unit.prev_tag.as_deref(),
                            bump: decision.kind,
                            cargo_current_ver: unit.manifest.clone(),
                            version_override: None,
                        },
                        &anodizer_core::log::StageLogger::new(
                            "bump",
                            anodizer_core::log::Verbosity::Quiet,
                        ),
                    )?,
                    None => None,
                };
                let chosen = planned.as_ref().map(|p| p.chosen);
                match (chosen, inferred.level) {
                    (None, _) => (BumpLevel::Skip, current.clone(), inferred.reason),
                    (Some(crate::commands::tag::Chosen::Manifest), _) => {
                        let plan = planned.expect("a planned cut");
                        let next = Version::parse(&plan.new_version)
                            .with_context(|| {
                                format!(
                                    "crate '{}' carries an un-parseable version '{}'",
                                    m.name, plan.new_version
                                )
                            })
                            .map_err(anodizer_core::error_class::deterministic)?;
                        (
                            BumpLevel::Manifest,
                            with_pre(next, opts.pre.as_deref()),
                            format!(
                                "the Cargo.toml version {} is ahead of {}, so the tag is cut at it; {}",
                                plan.new_version, plan.old_tag, inferred.reason
                            ),
                        )
                    }
                    // With no tag in its family, `tag` cuts the first tag
                    // whatever level the window asks for.
                    _ if unit.prev_tag.is_none() => {
                        let (first, from_manifest) = crate::commands::tag::first_tag_version(
                            &unit.cfg,
                            unit.manifest.as_deref(),
                        );
                        let next = Version::parse(&first)
                            .with_context(|| {
                                format!(
                                    "crate '{}' would get un-parseable first tag version '{first}'",
                                    m.name
                                )
                            })
                            .map_err(anodizer_core::error_class::deterministic)?;
                        let source = if from_manifest {
                            "the Cargo.toml version, ahead of initial_version"
                        } else {
                            "initial_version"
                        };
                        (
                            BumpLevel::Initial,
                            with_pre(next, opts.pre.as_deref()),
                            format!(
                                "no tag yet, so the first tag is {first} ({source}); {}",
                                inferred.reason
                            ),
                        )
                    }
                    (Some(_), other) => {
                        let plan = planned.expect("a planned cut");
                        let next = Version::parse(&plan.new_version)
                            .with_context(|| {
                                format!(
                                    "crate '{}' would get un-parseable version '{}'",
                                    m.name, plan.new_version
                                )
                            })
                            .map_err(anodizer_core::error_class::deterministic)?;
                        (other, with_pre(next, opts.pre.as_deref()), inferred.reason)
                    }
                }
            }
        };

        let next_str = if level == BumpLevel::Skip {
            "—".to_string()
        } else {
            next.to_string()
        };

        rows.push(PlanRow {
            crate_name: m.name.clone(),
            current: current.to_string(),
            next: next_str,
            level,
            reason,
            edited_files: Vec::new(),
            manifest: m.manifest_path.clone(),
            inherits_workspace_version: m.inherits_workspace_version,
        });
    }

    // Populate edited_files with the manifest of each non-skip crate.
    // Propagation + workspace-inheritance handling is layered separately.
    for row in rows.iter_mut() {
        if row.level == BumpLevel::Skip {
            continue;
        }
        if row.inherits_workspace_version {
            // Root Cargo.toml is edited via [workspace.package].
            row.edited_files.push(ws.root.join("Cargo.toml"));
        } else {
            row.edited_files.push(row.manifest.clone());
        }
    }

    Ok(rows)
}

/// Find a crate's config across both top-level `crates:` and any
/// `workspaces[*].crates`. cfgd-style monorepos put their crates under
/// `workspaces:` rather than at the root.
pub(crate) fn find_crate_in_config<'a>(
    cfg: &'a anodizer_core::config::Config,
    name: &str,
) -> Option<&'a anodizer_core::config::CrateConfig> {
    cfg.find_crate(name)
}

/// Resolve a member's effective current version: its literal own
/// `[package].version`, or the inherited `[workspace.package].version` when the
/// member uses `version.workspace = true`.
pub(crate) fn resolve_member_version(
    m: &cargo_edit::MemberInfo,
    ws: &cargo_edit::WorkspaceInfo,
) -> Result<String> {
    cargo_edit::member_version(m, ws).with_context(|| {
        if m.inherits_workspace_version {
            "crate inherits version.workspace = true but root [workspace.package].version is unset"
                .to_string()
        } else {
            format!(
                "crate '{}' has no [package].version and does not inherit from workspace",
                m.name
            )
        }
    })
    .map_err(anodizer_core::error_class::deterministic)
}

fn apply_level(cur: &Version, level: BumpLevel, pre: Option<&str>) -> Version {
    let mut next = cur.clone();
    next.build = semver::BuildMetadata::EMPTY;
    next.pre = semver::Prerelease::EMPTY;
    match level {
        BumpLevel::Major => {
            next.major += 1;
            next.minor = 0;
            next.patch = 0;
        }
        BumpLevel::Minor => {
            next.minor += 1;
            next.patch = 0;
        }
        BumpLevel::Patch => {
            next.patch += 1;
        }
        BumpLevel::Explicit
        | BumpLevel::Release
        | BumpLevel::Initial
        | BumpLevel::Manifest
        | BumpLevel::Skip => {}
    }
    with_pre(next, pre)
}

fn with_pre(mut v: Version, pre: Option<&str>) -> Version {
    if let Some(ident) = pre {
        v.pre = semver::Prerelease::new(ident).unwrap_or(semver::Prerelease::EMPTY);
    }
    v
}

/// Render the plan as a plain-text table on stdout.
pub fn render_text_table(rows: &[PlanRow]) {
    // Column widths, minimums match the plan spec.
    let mut w_name = "Crate".len();
    let mut w_cur = "Current".len();
    let mut w_next = "Next".len();
    let mut w_level = "Level".len();
    for r in rows {
        w_name = w_name.max(r.crate_name.len());
        w_cur = w_cur.max(r.current.len());
        w_next = w_next.max(r.next.len());
        w_level = w_level.max(r.level.label().len());
    }
    println!(
        "{:<w_name$}  {:<w_cur$}  →  {:<w_next$}  {:<w_level$}  Reason",
        "Crate",
        "Current",
        "Next",
        "Level",
        w_name = w_name,
        w_cur = w_cur,
        w_next = w_next,
        w_level = w_level,
    );
    for r in rows {
        println!(
            "{:<w_name$}  {:<w_cur$}  →  {:<w_next$}  {:<w_level$}  {}",
            r.crate_name,
            r.current,
            r.next,
            r.level.label(),
            r.reason,
            w_name = w_name,
            w_cur = w_cur,
            w_next = w_next,
            w_level = w_level,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_positional_levels() {
        assert!(matches!(
            parse_positional(&None).unwrap(),
            Positional::Infer
        ));
        assert!(matches!(
            parse_positional(&Some("patch".to_string())).unwrap(),
            Positional::Level(BumpLevel::Patch)
        ));
        assert!(matches!(
            parse_positional(&Some("minor".to_string())).unwrap(),
            Positional::Level(BumpLevel::Minor)
        ));
        assert!(matches!(
            parse_positional(&Some("major".to_string())).unwrap(),
            Positional::Level(BumpLevel::Major)
        ));
        assert!(matches!(
            parse_positional(&Some("release".to_string())).unwrap(),
            Positional::Release
        ));
        match parse_positional(&Some("1.2.3".to_string())).unwrap() {
            Positional::Explicit(v) => {
                assert_eq!(v.major, 1);
                assert_eq!(v.minor, 2);
                assert_eq!(v.patch, 3);
            }
            _ => panic!("expected Explicit"),
        }
    }

    #[test]
    fn apply_level_semver_math() {
        let v = Version::parse("1.2.3").unwrap();
        assert_eq!(apply_level(&v, BumpLevel::Patch, None).to_string(), "1.2.4");
        assert_eq!(apply_level(&v, BumpLevel::Minor, None).to_string(), "1.3.0");
        assert_eq!(apply_level(&v, BumpLevel::Major, None).to_string(), "2.0.0");
    }

    #[test]
    fn apply_level_clears_prerelease_on_bump() {
        let v = Version::parse("1.2.3-rc.1").unwrap();
        assert_eq!(apply_level(&v, BumpLevel::Patch, None).to_string(), "1.2.4");
    }

    #[test]
    fn apply_level_with_pre_appends() {
        let v = Version::parse("1.2.3").unwrap();
        assert_eq!(
            apply_level(&v, BumpLevel::Minor, Some("rc.1")).to_string(),
            "1.3.0-rc.1"
        );
    }
}
