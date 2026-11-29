//! Tag discovery: listing the repository's tags and picking the LATEST one.
//!
//! Every entry point here answers "which tags exist / which is newest" for a
//! family, applying [`super::family`]'s filters and either git's own
//! `--sort=-version:*` ordering or a Rust-side SemVer sort. The previous-tag
//! (range-start) question lives in [`super::previous`].

use crate::run::RecordedCommand as _;
use anyhow::Result;
use std::path::Path;

use crate::config::GitConfig;
use crate::git::semver::{SemVer, cmp_tag_versions};
use crate::template::TemplateVars;

use super::family::{
    IgnoreMatchTarget, TagFamilyScope, TagTemplateMatcher, is_nightly_tag, render_ignore_patterns,
    semver_pairs_filtered,
};
use super::{git_output_in, has_remote_in};

/// Find the latest tag matching a template pattern.
/// E.g., tag_template "cfgd-core-v{{ .Version }}" → matches tags like "cfgd-core-v1.2.3"
///
/// When `git_config` is provided:
/// - `ignore_tags`: tags matching any entry (glob patterns) are excluded.
///   When `template_vars` is also provided, each entry is rendered through the
///   template engine first.
/// - `ignore_tag_prefixes`: tags starting with any prefix are excluded.
///   Also template-rendered when `template_vars` is provided.
/// - `tag_sort` controls ordering:
///   - `"-version:refname"` (default): the highest SemVer picks the commit,
///     and among the family's tags on that commit git's own
///     `--sort=-version:refname` picks the tag, as GoReleaser's
///     `git tag --points-at <commit> --sort` does: with no
///     `prerelease_suffix`, `v1.2.0-rc.1` sorts above `v1.2.0` on one commit.
///   - `"-version:creatordate"`: git-delegated sort by tag creation date.
///   - `"semver"`: Rust-side strict SemVer 2.0.0 sort; bypasses git sort even
///     when `prerelease_suffix` is set.
///   - `"smartsemver"`: identical to `"semver"` for this function — pure SemVer
///     ordering with no prerelease filtering. The smartsemver prerelease filter
///     applies to
///     [`find_previous_tag_with_prefix_in`](crate::git::find_previous_tag_with_prefix_in)
///     only, where `current_tag` determines whether prereleases should be
///     skipped.
/// - `prerelease_suffix`: for the legacy `-version:*` modes, passed as
///   `-c versionsort.suffix=<suffix>` to git; setting it forces git-delegated
///   sort so the suffix takes effect.
pub fn find_latest_tag_matching_in(
    cwd: &Path,
    tag_template: &str,
    git_config: Option<&GitConfig>,
    template_vars: Option<&TemplateVars>,
) -> Result<Option<String>> {
    find_latest_tag_matching_with_prefix_in(cwd, tag_template, git_config, template_vars, None)
}

/// Like [`find_latest_tag_matching_in`], but with optional monorepo prefix filtering.
///
/// When `monorepo_prefix` is `Some`:
/// - Only tags starting with the prefix are considered.
/// - The prefix is stripped before SemVer parsing (so `subproject1/v1.2.3`
///   parses as `v1.2.3` for version comparison).
/// - The FULL tag (with prefix) is returned as the result.
pub fn find_latest_tag_matching_with_prefix_in(
    cwd: &Path,
    tag_template: &str,
    git_config: Option<&GitConfig>,
    template_vars: Option<&TemplateVars>,
    monorepo_prefix: Option<&str>,
) -> Result<Option<String>> {
    newest_family_tag_in(
        cwd,
        &FamilyTagQuery {
            tag_template,
            git_config,
            template_vars,
            monorepo_prefix,
            sibling_templates: &[],
            among: None,
        },
        None,
    )
}

/// [`find_latest_tag_matching_with_prefix_in`] among `among` only, when
/// given: the tag names a listed remote holds
/// ([`RemoteTags::names`]), so a tag withdrawn there for a re-cut, which
/// this clone still holds, is not the family's newest.
pub fn find_latest_tag_matching_among_in(
    cwd: &Path,
    tag_template: &str,
    git_config: Option<&GitConfig>,
    template_vars: Option<&TemplateVars>,
    monorepo_prefix: Option<&str>,
    among: Option<&std::collections::HashSet<String>>,
) -> Result<Option<String>> {
    newest_family_tag_in(
        cwd,
        &FamilyTagQuery {
            tag_template,
            git_config,
            template_vars,
            monorepo_prefix,
            sibling_templates: &[],
            among,
        },
        None,
    )
}

/// The tag of the family `tag_template` that HEAD carries, picked from HEAD's
/// tags by the same rule [`find_latest_tag_matching_with_prefix_in`] picks the
/// family's newest by: `git.tag_sort` and `git.prerelease_suffix` decide the
/// order exactly as they do there, the way GoReleaser reads
/// `git tag --points-at HEAD --sort=<tag_sort>`, so the two readers never name
/// different tags of one commit. A tag of a narrower family in
/// `sibling_templates` is not this family's. `None` when HEAD carries no tag
/// of the family.
pub fn find_family_tag_at_head_in(
    cwd: &Path,
    tag_template: &str,
    git_config: Option<&GitConfig>,
    template_vars: Option<&TemplateVars>,
    monorepo_prefix: Option<&str>,
    sibling_templates: &[String],
) -> Result<Option<String>> {
    newest_family_tag_in(
        cwd,
        &FamilyTagQuery {
            tag_template,
            git_config,
            template_vars,
            monorepo_prefix,
            sibling_templates,
            among: None,
        },
        Some("HEAD"),
    )
}

/// What [`newest_family_tag_in`] reads a tag listing by.
struct FamilyTagQuery<'a> {
    tag_template: &'a str,
    git_config: Option<&'a GitConfig>,
    template_vars: Option<&'a TemplateVars>,
    monorepo_prefix: Option<&'a str>,
    sibling_templates: &'a [String],
    /// Only these tags count, when given: the names a listed remote holds.
    among: Option<&'a std::collections::HashSet<String>>,
}

/// The newest tag of a family among every tag, or among the tags of the
/// commit `points_at` names.
fn newest_family_tag_in(
    cwd: &Path,
    q: &FamilyTagQuery<'_>,
    points_at: Option<&str>,
) -> Result<Option<String>> {
    let FamilyTagQuery {
        tag_template,
        git_config,
        template_vars,
        monorepo_prefix,
        sibling_templates,
        among,
    } = *q;
    let matcher = TagTemplateMatcher::new(tag_template, monorepo_prefix)?;

    // Use the shared helper to render ignore_tags and ignore_tag_prefixes
    // through the template engine when vars are available.
    let (rendered_ignore_tags, rendered_ignore_prefixes) =
        render_ignore_patterns(git_config, template_vars);

    // Compile ignore_tags entries as glob patterns for consistent behavior
    // with `find_previous_tag` (which passes them to `git describe --exclude`
    // which interprets globs).
    let ignore_tag_globs: Vec<glob::Pattern> = rendered_ignore_tags
        .iter()
        .filter_map(|pat| glob::Pattern::new(pat).ok())
        .collect();

    let tag_sort = git_config
        .and_then(|gc| gc.tag_sort.as_deref())
        .unwrap_or("-version:refname");
    let prerelease_suffix = git_config.and_then(|gc| gc.prerelease_suffix.as_deref());
    let is_rust_semver_mode = matches!(tag_sort, "semver" | "smartsemver");

    // For semver/smartsemver, prerelease detection is handled Rust-side via
    // SemVer parsing only; prerelease_suffix has no effect on these modes.
    // The tags of one commit are ordered by git under every other sort,
    // the order GoReleaser's `git tag --points-at` reads.
    let use_git_sort = !is_rust_semver_mode
        && (points_at.is_some()
            || tag_sort == "-version:creatordate"
            || prerelease_suffix.is_some());

    let tags_output = if use_git_sort {
        let suffix_cfg;
        let mut args: Vec<&str> = Vec::new();
        if let Some(suffix) = prerelease_suffix {
            suffix_cfg = format!("versionsort.suffix={}", suffix);
            args.extend_from_slice(&["-c", &suffix_cfg]);
        }
        args.extend_from_slice(&["tag", "--sort", tag_sort]);
        if let Some(object) = points_at {
            args.extend_from_slice(&["--points-at", object]);
        }
        args.push("--list");
        git_output_in(cwd, &args)?
    } else if let Some(object) = points_at {
        git_output_in(cwd, &["tag", "--points-at", object, "--list"])?
    } else {
        git_output_in(cwd, &["tag", "--list"])?
    };

    if tags_output.is_empty() {
        return Ok(None);
    }

    // The template's matcher both admits a tag and reads its version, so a
    // text after the placeholder (`-linux`) is never ranked as a prerelease.
    // Ignores match the STRIPPED tag and empty ignore prefixes are not skipped,
    // preserving this site's historical behavior.
    let mut matching: Vec<(SemVer, String)> = semver_pairs_filtered(
        &tags_output,
        monorepo_prefix.map(|p| TagFamilyScope::Prefix(p.to_string())),
        &ignore_tag_globs,
        &rendered_ignore_prefixes,
        IgnoreMatchTarget::Stripped,
        false,
        Some(&matcher),
    );
    if let Some(names) = among {
        matching.retain(|(_, t)| names.contains(t));
    }
    if !sibling_templates.is_empty() {
        matching.retain(|(_, t)| {
            super::family::tag_in_family_excluding_siblings(
                t,
                tag_template,
                monorepo_prefix,
                sibling_templates,
            )
        });
    }

    if use_git_sort {
        // Git's order decides the newest, but git ranks `v1.2.3+b` (and,
        // by creation date, any later tag of equal precedence) above
        // `v1.2.3`; among the tags of the first one's precedence the shared
        // tie-break picks, so the base listing and this search agree.
        let Some(first) = matching.first().map(|(v, _)| v.clone()) else {
            return Ok(None);
        };
        Ok(matching
            .into_iter()
            .filter(|(v, _)| *v == first)
            .max_by(|a, b| cmp_tag_versions((&a.0, &a.1), (&b.0, &b.1)))
            .map(|(_, tag)| tag))
    } else {
        // Rust-side SemVer sort (ascending), pick the last (highest).
        matching.sort_by(|a, b| cmp_tag_versions((&a.0, &a.1), (&b.0, &b.1)));
        let Some((_, highest)) = matching.last() else {
            return Ok(None);
        };
        if is_rust_semver_mode {
            return Ok(Some(highest.clone()));
        }
        // Under the default sort the highest version names the commit, and
        // the family's tags on that commit are ordered by git, so the latest
        // tag and the tag at HEAD agree when both sit on HEAD. `^{}` peels to
        // whatever object the tag names: a tag on a blob or a tree lists
        // itself, where `^{commit}` would fail the whole search.
        let object = format!("refs/tags/{highest}^{{}}");
        Ok(newest_family_tag_in(cwd, q, Some(&object))?.or_else(|| Some(highest.clone())))
    }
}

/// Collect the tags of the family `<prefix><version>` from the output of the
/// given `git` arguments, read through the same [`TagTemplateMatcher`] and
/// sorted by the same [`cmp_tag_versions`] rule as the latest-tag search,
/// descending. When `git_config` is
/// provided, applies `ignore_tags` (glob match) and `ignore_tag_prefixes`
/// (starts_with) filters; both lists are template-rendered when
/// `template_vars` is provided.
fn collect_semver_tags_in(
    cwd: &Path,
    git_args: &[&str],
    prefix: &str,
    git_config: Option<&GitConfig>,
    template_vars: Option<&TemplateVars>,
) -> Result<Vec<String>> {
    let tags_output = git_output_in(cwd, git_args)?;
    if tags_output.is_empty() {
        return Ok(vec![]);
    }

    let (rendered_ignore_tags, rendered_ignore_prefixes) =
        render_ignore_patterns(git_config, template_vars);
    let ignore_tag_globs: Vec<glob::Pattern> = rendered_ignore_tags
        .iter()
        .filter_map(|pat| glob::Pattern::new(pat).ok())
        .collect();

    let matcher = TagTemplateMatcher::new(&super::family::prefix_tag_template(prefix), None)?;
    let mut matching: Vec<(SemVer, String)> = tags_output
        .lines()
        .filter(|t| !is_nightly_tag(t))
        .filter(|t| t.starts_with(prefix))
        .filter(|t| !ignore_tag_globs.iter().any(|g| g.matches(t)))
        .filter(|t| {
            !rendered_ignore_prefixes
                .iter()
                .any(|p| !p.is_empty() && t.starts_with(p))
        })
        .filter_map(|t| matcher.version(t).map(|v| (v, t.to_string())))
        .collect();
    matching.sort_by(|a, b| cmp_tag_versions((&b.0, &b.1), (&a.0, &a.1)));
    Ok(matching.into_iter().map(|(_, tag)| tag).collect())
}

/// Get every tag of the family `<prefix><version>` (the tags `anodizer tag`
/// creates), sorted descending by version as
/// [`cmp_tag_versions`] orders them: a prerelease sorts after the release of
/// the same major.minor.patch, and of `v1.2.3` and `v1.2.3+b` the tag without
/// build metadata comes first, the tag the latest-tag search picks. A tag that
/// only starts with the prefix (`vendor-v1.0.0` under `v`) is not listed.
///
/// When `git_config` is provided, applies `ignore_tags` (glob match) and
/// `ignore_tag_prefixes` (starts_with) filters. When `template_vars` is
/// provided, both lists are template-rendered first.
pub fn get_all_semver_tags_in(
    cwd: &Path,
    prefix: &str,
    git_config: Option<&GitConfig>,
    template_vars: Option<&TemplateVars>,
) -> Result<Vec<String>> {
    collect_semver_tags_in(cwd, &["tag", "--list"], prefix, git_config, template_vars)
}

/// Get every tag of the family `<prefix><version>` reachable from HEAD,
/// sorted descending by version as [`cmp_tag_versions`] orders them: a
/// prerelease sorts after the release of the same major.minor.patch, and of
/// `v1.2.3` and `v1.2.3+b` the tag without build metadata comes first. A tag
/// that only starts with the prefix (`vendor-v1.0.0` under `v`) is not
/// listed.
///
/// Applies the same `ignore_tags` / `ignore_tag_prefixes` filters as
/// [`get_all_semver_tags_in`].
pub fn get_branch_semver_tags_in(
    cwd: &Path,
    prefix: &str,
    git_config: Option<&GitConfig>,
    template_vars: Option<&TemplateVars>,
) -> Result<Vec<String>> {
    collect_semver_tags_in(
        cwd,
        &["tag", "--merged", "HEAD", "--list"],
        prefix,
        git_config,
        template_vars,
    )
}

/// List tag names on `remote` via a single `git ls-remote --tags` call.
///
/// Annotated tags appear twice in `ls-remote` output — once as the tag object
/// (`refs/tags/<name>`) and once peeled to the commit (`refs/tags/<name>^{}`);
/// the peeled suffix is stripped and names are deduplicated, so each tag is
/// returned exactly once regardless of whether it is lightweight or annotated.
///
/// Errors (unreachable remote, auth failure, …) propagate so callers can
/// decide whether to fall back to the local tag list.
pub fn list_remote_tag_names_in(cwd: &Path, remote: &str) -> Result<Vec<String>> {
    let output = git_output_in(cwd, &["ls-remote", "--tags", remote])?;
    let mut seen = std::collections::HashSet::new();
    let mut names = Vec::new();
    for line in output.lines() {
        // Each line is `<sha>\trefs/tags/<name>[^{}]`.
        let Some(refname) = line.split('\t').nth(1) else {
            continue;
        };
        let Some(tag) = refname.strip_prefix("refs/tags/") else {
            continue;
        };
        let tag = tag.strip_suffix("^{}").unwrap_or(tag);
        if seen.insert(tag.to_string()) {
            names.push(tag.to_string());
        }
    }
    Ok(names)
}

/// `git -C <workspace_root> tag --list --sort=-v:refname '<prefix>*'` —
/// return the list of refs whose name starts with `prefix`, ordered by
/// reverse semver. Returns `Ok(Vec::new())` when git fails (no repo,
/// no tags) so callers can treat absence as a non-error.
pub fn list_tags_with_prefix(
    workspace_root: &std::path::Path,
    prefix: &str,
) -> Result<Vec<String>> {
    let out = crate::git::git_command()
        .arg("-C")
        .arg(workspace_root)
        .args(["tag", "--list", "--sort=-v:refname"])
        .arg(format!("{prefix}*"))
        .recorded_output()?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

/// What a repository's remote holds of its tags, read once by each command
/// that reads a tag family's newest tag.
#[derive(Debug, Clone)]
pub enum RemoteTags {
    /// The repository has no remote of that name: this clone's tags are all
    /// there is.
    NoRemote,
    /// The remote's tag names.
    Listed(std::collections::HashSet<String>),
    /// The remote could not be listed (offline, no access); the error text.
    Unreadable { remote: String, error: String },
}

impl RemoteTags {
    /// List the tags of `remote` in the repository at `cwd`.
    pub fn read(cwd: &Path, remote: &str) -> Self {
        if !has_remote_in(cwd, remote) {
            return Self::NoRemote;
        }
        match list_remote_tag_names_in(cwd, remote) {
            Ok(names) => Self::Listed(names.into_iter().collect()),
            Err(e) => Self::Unreadable {
                remote: remote.to_string(),
                error: format!("{e:#}"),
            },
        }
    }

    /// The remote's tag names, when it was listed.
    pub fn names(&self) -> Option<&std::collections::HashSet<String>> {
        match self {
            Self::Listed(names) => Some(names),
            _ => None,
        }
    }

    /// The one warning a command prints when the remote could not be
    /// listed; `None` when it was listed or there is no remote.
    pub fn unreadable_warning(&self) -> Option<String> {
        match self {
            Self::Unreadable { remote, error } => Some(format!(
                "could not list tags on remote '{remote}' ({error}); tags are read from \
                 this clone alone, so a tag only the remote holds is not counted and a \
                 tag deleted on the remote still is"
            )),
            _ => None,
        }
    }

    /// Print [`Self::unreadable_warning`] for a release run: a warning on a
    /// run that publishes, a verbose line on a snapshot, a dry run or a
    /// nightly (`rehearsal`), whose output must not change because the
    /// machine is offline.
    pub fn report_unreadable(&self, log: &crate::log::StageLogger, rehearsal: bool) {
        if let Some(warning) = self.unreadable_warning() {
            if rehearsal {
                log.verbose(&warning);
            } else {
                log.warn(&warning);
            }
        }
    }
}

/// One tag of a family, with its version and where it is held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FamilyTag {
    pub tag: String,
    pub version: SemVer,
    /// This clone holds the tag.
    pub fetched: bool,
    /// The remote holds the tag; `None` when the remote was not listed.
    pub pushed: Option<bool>,
}

impl FamilyTag {
    /// Whether the tag counts toward its family's newest tag: the remote
    /// holds it, or the remote was not listed. Beside a listed remote the
    /// remote's names decide, as they decide the tag a bump starts from: a
    /// tag only this clone holds was withdrawn there for a re-cut, or never
    /// pushed.
    pub fn counts(&self) -> bool {
        self.pushed != Some(false)
    }
}

/// Every tag of the family `tag_template` creates in the repository at
/// `cwd`: this clone's tags and, when `remote` was listed, the remote's,
/// read by [`family_tag_versions_among`].
pub fn family_tag_versions_in(
    cwd: &Path,
    remote: &RemoteTags,
    tag_template: &str,
    monorepo_prefix: Option<&str>,
    sibling_templates: &[String],
) -> Result<Vec<FamilyTag>> {
    let listing = git_output_in(cwd, &["tag", "--list"])?;
    family_tag_versions_among(
        listing.lines().map(str::trim),
        remote.names(),
        tag_template,
        monorepo_prefix,
        sibling_templates,
    )
}

/// The one reader of a tag family's tags: the local names and the remote's
/// taken together, each tag once, read by the membership test
/// [`family_tag_version`](super::family::family_tag_version) applies (the tags
/// of any narrower family in `sibling_templates`, nightly tags and tags whose
/// version text is not a version are left out). A tag only the remote holds
/// is listed with `fetched: false`, and one only this clone holds with
/// `pushed: Some(false)`; [`FamilyTag::counts`] says which of them a
/// family's newest tag is read from.
pub fn family_tag_versions_among<'a>(
    local: impl IntoIterator<Item = &'a str>,
    remote: Option<&'a std::collections::HashSet<String>>,
    tag_template: &str,
    monorepo_prefix: Option<&str>,
    sibling_templates: &[String],
) -> Result<Vec<FamilyTag>> {
    let matcher = TagTemplateMatcher::new(tag_template, monorepo_prefix)?;
    let local: std::collections::BTreeSet<&str> =
        local.into_iter().filter(|t| !t.is_empty()).collect();
    let mut names: std::collections::BTreeSet<&str> = local.clone();
    names.extend(remote.into_iter().flatten().map(String::as_str));
    Ok(names
        .into_iter()
        .filter(|t| !is_nightly_tag(t))
        .filter_map(|t| {
            super::family::family_tag_version_by(
                &matcher,
                t,
                tag_template,
                monorepo_prefix,
                sibling_templates,
            )
            .map(|version| FamilyTag {
                tag: t.to_string(),
                version,
                fetched: local.contains(t),
                pushed: remote.map(|r| r.contains(t)),
            })
        })
        .collect())
}
