//! Conventional-Commit → semver-level inference for `anodizer bump`.
//!
//! The level is the one `anodizer tag` decides for the same window
//! ([`decide_crate_bump`](crate::commands::tag::decide_crate_bump)): the
//! major/minor/patch tokens, the none token's veto, the conventional-commit
//! types, `default_bump` and pre-major demotion, so a `bump --dry-run`
//! preview matches what auto-tag would cut and gives the same reason when
//! the none token holds a release back.
//!
//! Commit scope is the crate's directory, matched against the last tag
//! whose name starts with the crate's resolved tag prefix. If no such tag
//! exists, the scan starts at the beginning of the repo history for that crate.

use anyhow::Result;

use super::cargo_edit::MemberInfo;
use super::plan::BumpLevel;

/// What the commit range since a crate's last tag implies: the bump level it
/// asks for, and the tag and commits that answer was read from.
pub(crate) struct InferenceResult {
    pub level: BumpLevel,
    pub reason: String,
}

/// Infer the per-crate bump level from commits since the crate's last tag.
///
/// `tag_prefix` is the crate's resolved tag-family prefix
/// ([`anodizer_core::git::per_crate_tag_prefix`] — the `tag_template`
/// extraction with the `<crate-name>-v` fallback already applied).
pub fn infer_for_crate(
    workspace_root: &std::path::Path,
    m: &MemberInfo,
    tag_prefix: &str,
    config: Option<&anodizer_core::config::Config>,
) -> Result<InferenceResult> {
    let expand_squash_merges = config.is_some_and(|c| c.expand_squash_merges());
    let last_tag = find_last_tag_for_prefix(workspace_root, tag_prefix)?;

    let rel = m
        .crate_dir
        .strip_prefix(workspace_root)
        .unwrap_or(&m.crate_dir);
    // A crate rooted at the workspace root strips to "" — git rejects an
    // empty pathspec outright (rc 128), so scope to the whole tree instead.
    let rel_crate_dir = if rel.as_os_str().is_empty() {
        ".".to_string()
    } else {
        rel.to_string_lossy().to_string()
    };

    let range_from = last_tag.clone().unwrap_or_default();
    let messages = git_log_subjects(
        workspace_root,
        &range_from,
        &rel_crate_dir,
        expand_squash_merges,
    )?;

    if messages.is_empty() {
        let reason = if last_tag.is_some() {
            format!("no commits since {}", last_tag.unwrap_or_default())
        } else {
            "no commits touching this crate".to_string()
        };
        return Ok(InferenceResult {
            level: BumpLevel::Skip,
            reason,
        });
    }

    use crate::commands::tag::{BumpKind, BumpLayer};
    let bump = crate::commands::tag::decide_crate_bump(
        &messages,
        config,
        tag_prefix,
        last_tag.as_deref(),
        "a level (anodizer bump patch)",
    );
    let level = match bump.decision.kind {
        BumpKind::Major => BumpLevel::Major,
        BumpKind::Minor => BumpLevel::Minor,
        BumpKind::Patch => BumpLevel::Patch,
        BumpKind::None => BumpLevel::Skip,
    };
    let scope = last_tag
        .as_deref()
        .map(|t| format!(" since {t}"))
        .unwrap_or_default();
    let texts = anodizer_core::git::ReleaseMessage::texts(&messages);
    let reason = match (bump.veto_reason, bump.decision.layer) {
        (Some(reason), _) => reason,
        (None, BumpLayer::Token) => format!("a {} token{scope}", bump.decision.kind),
        (None, BumpLayer::Default) if level != BumpLevel::Skip => {
            format!("default_bump is {}{scope}", bump.default_bump)
        }
        (None, _) => {
            let (raw, counts) = classify(&texts);
            let reason = format_reason(raw, &counts, last_tag.as_deref());
            if raw == level {
                reason
            } else {
                format!("{reason}, held to {} before 1.0.0", bump.decision.kind)
            }
        }
    };
    Ok(InferenceResult { level, reason })
}

#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct LevelCounts {
    major: usize,
    minor: usize,
    patch: usize,
    other: usize,
}

pub(crate) fn classify(messages: &[String]) -> (BumpLevel, LevelCounts) {
    use anodizer_core::git::ConventionalLevel;
    let mut counts = LevelCounts::default();
    for msg in messages {
        match anodizer_core::git::classify_commit(msg) {
            Some(ConventionalLevel::Major) => counts.major += 1,
            Some(ConventionalLevel::Minor) => counts.minor += 1,
            Some(ConventionalLevel::Patch) => counts.patch += 1,
            None => counts.other += 1,
        }
    }
    let level = if counts.major > 0 {
        BumpLevel::Major
    } else if counts.minor > 0 {
        BumpLevel::Minor
    } else if counts.patch > 0 {
        BumpLevel::Patch
    } else {
        BumpLevel::Skip
    };
    (level, counts)
}

fn format_reason(level: BumpLevel, c: &LevelCounts, last_tag: Option<&str>) -> String {
    let total = c.major + c.minor + c.patch + c.other;
    let scope = last_tag
        .map(|t| format!(" since {}", t))
        .unwrap_or_default();
    match level {
        BumpLevel::Major => {
            if c.major == 1 {
                format!("1 breaking change{}", scope)
            } else {
                format!("{} breaking changes{}", c.major, scope)
            }
        }
        BumpLevel::Minor => {
            if c.minor == 1 {
                format!("1 feat commit{}", scope)
            } else {
                format!("{} feat commits{}", c.minor, scope)
            }
        }
        BumpLevel::Patch => {
            let label = if c.patch == 1 {
                "fix/perf/revert commit"
            } else {
                "fix/perf/revert commits"
            };
            format!("{} {}{}", c.patch, label, scope)
        }
        BumpLevel::Skip => {
            if total == 0 {
                format!("no commits{}", scope)
            } else {
                format!(
                    "{}{}",
                    anodizer_core::text::count_noun(
                        total,
                        "non-bumping message",
                        "non-bumping messages"
                    ),
                    scope
                )
            }
        }
        _ => String::new(),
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

/// `git log` subject+body for commits in `<from>..HEAD` touching `rel_path`.
/// `from` may be empty — then the range becomes `HEAD` (all history for that path).
fn git_log_subjects(
    workspace_root: &std::path::Path,
    from: &str,
    rel_path: &str,
    expand_squash_merges: bool,
) -> Result<Vec<anodizer_core::git::ReleaseMessage>> {
    let range = if from.is_empty() {
        "HEAD".to_string()
    } else {
        format!("{}..HEAD", from)
    };
    anodizer_core::git::log_subjects_for_range(
        workspace_root,
        &range,
        rel_path,
        expand_squash_merges,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_takes_highest_severity() {
        let msgs: Vec<String> = vec!["chore: x".into(), "fix: y".into(), "feat: z".into()];
        let (lvl, _) = classify(&msgs);
        assert_eq!(lvl, BumpLevel::Minor);

        let msgs: Vec<String> = vec!["fix: a".into(), "feat!: b".into(), "feat: c".into()];
        let (lvl, _) = classify(&msgs);
        assert_eq!(lvl, BumpLevel::Major);
    }

    #[test]
    fn aggregate_of_non_release_worthy_commits_is_skip() {
        let msgs: Vec<String> = vec!["chore: deps".into(), "random subject".into()];
        let (lvl, counts) = classify(&msgs);
        assert_eq!(lvl, BumpLevel::Skip);
        assert_eq!(counts.other, 2);
    }

    #[test]
    fn aggregate_counts_revert_as_patch() {
        let msgs: Vec<String> = vec!["revert: undo broken feature".into()];
        let (lvl, counts) = classify(&msgs);
        assert_eq!(lvl, BumpLevel::Patch);
        assert_eq!(counts.patch, 1);
    }
}
