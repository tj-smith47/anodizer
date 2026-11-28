//! Conventional-Commit → semver-level inference for `anodizer bump`.
//!
//! The level is the bump `anodizer tag` decides for the tagging unit that
//! moves the crate ([`UnitBump`]): the same tags, commit window,
//! `branch_history`, major/minor/patch tokens, the none token's veto, the
//! conventional-commit types, `default_bump` and pre-1.0 demotion, so a
//! `bump --dry-run` preview matches what auto-tag would cut and gives the
//! same reason when the none token holds a release back.

use anyhow::Result;

use super::cargo_edit::MemberInfo;
use super::plan::BumpLevel;
use crate::commands::tag::{BumpDecision, BumpKind, BumpLayer, NoCut, UnitBump};

/// The bump level a crate's tagging unit asks for, and why.
pub(crate) struct InferenceResult {
    pub level: BumpLevel,
    pub reason: String,
}

/// The crate directory as a git pathspec relative to the workspace root; a
/// crate at the root is `.`, since git refuses an empty pathspec.
pub(crate) fn crate_dir_pathspec(workspace_root: &std::path::Path, m: &MemberInfo) -> String {
    let rel = m
        .crate_dir
        .strip_prefix(workspace_root)
        .unwrap_or(&m.crate_dir);
    if rel.as_os_str().is_empty() {
        ".".to_string()
    } else {
        rel.to_string_lossy().replace('\\', "/")
    }
}

/// The level and reason of the bump `unit` decided.
pub(crate) fn infer_for_crate(unit: &UnitBump) -> InferenceResult {
    let since = unit.prev_tag.as_deref();
    let scope = since.map(|t| format!(" since {t}")).unwrap_or_default();
    let Some(decision) = unit.decision.as_ref() else {
        return InferenceResult {
            level: BumpLevel::Skip,
            reason: match since {
                Some(tag) => format!("no commits since {tag}"),
                None => "no commits touching this crate".to_string(),
            },
        };
    };
    let level = level_of(decision.kind);
    let reason = match decision.layer {
        BumpLayer::Veto => NoCut::NoBump {
            decision,
            prev_tag: since,
            version_flag: Some("a level (anodizer bump patch)"),
        }
        .reason(&unit.cfg),
        BumpLayer::Token => format!("a {} token{scope}", decision.kind),
        BumpLayer::Default if level != BumpLevel::Skip => held(
            format!("default_bump is {}{scope}", unit.cfg.default_bump),
            decision,
        ),
        BumpLayer::Default | BumpLayer::Conventional => {
            held(conventional_reason(decision, &scope), decision)
        }
    };
    InferenceResult { level, reason }
}

fn level_of(kind: BumpKind) -> BumpLevel {
    match kind {
        BumpKind::Major => BumpLevel::Major,
        BumpKind::Minor => BumpLevel::Minor,
        BumpKind::Patch => BumpLevel::Patch,
        BumpKind::None => BumpLevel::Skip,
    }
}

/// `reason` with the pre-1.0 demotion named when it changed the bump.
fn held(reason: String, decision: &BumpDecision) -> String {
    if decision.undemoted == decision.kind {
        reason
    } else {
        format!("{reason}, held to {} before 1.0.0", decision.kind)
    }
}

fn conventional_reason(decision: &BumpDecision, scope: &str) -> String {
    let asking = decision.asked_by.len();
    let counted = |one: &str, many: &str| {
        format!(
            "{}{scope}",
            anodizer_core::text::count_noun(asking, one, many)
        )
    };
    match decision.undemoted {
        BumpKind::Major => counted("breaking change", "breaking changes"),
        BumpKind::Minor => counted("feat commit", "feat commits"),
        BumpKind::Patch => counted("fix/perf/revert commit", "fix/perf/revert commits"),
        BumpKind::None if decision.commits == 0 => format!("no commits{scope}"),
        BumpKind::None => format!(
            "{}{scope}",
            anodizer_core::text::count_noun(
                decision.commits,
                "non-bumping message",
                "non-bumping messages"
            )
        ),
    }
}

/// Find the latest tag of the family `<prefix><version>`: the first entry of
/// [`get_all_semver_tags_in`](anodizer_core::git::get_all_semver_tags_in),
/// the listing `anodizer tag` takes its base from, so `bump`, `changelog` and
/// `tag` start their ranges at the same tag (a release ranks above its rc,
/// and a nightly tag is never the base). Returns `None` if no such tag exists.
pub(crate) fn find_last_tag_for_prefix(
    workspace_root: &std::path::Path,
    prefix: &str,
) -> Result<Option<String>> {
    let tags = anodizer_core::git::get_all_semver_tags_in(workspace_root, prefix, None, None)?;
    Ok(tags.into_iter().next())
}
