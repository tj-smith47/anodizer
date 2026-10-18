//! Tag naming and family scoping.
//!
//! The vocabulary every other submodule filters with: the version-placeholder
//! forms a `tag_template` may use, the `ignore_tags` / `ignore_tag_prefixes` /
//! nightly exclusions, and [`TagFamilyScope`] — the release track a template
//! creates, which scopes both the git-side (`--match=<glob>`) and Rust-side
//! (list + parse) tag searches so a multi-track workspace never answers a
//! `core-v` question with a `v` tag.

use crate::config::GitConfig;
use crate::git::semver::{SemVer, parse_semver_tag};
use crate::template::TemplateVars;

/// Render ignore patterns (both `ignore_tags` and `ignore_tag_prefixes`) through
/// the template engine when `template_vars` is provided.
///
/// Returns two vecs: `(rendered_ignore_tags, rendered_ignore_tag_prefixes)`.
/// When `vars` is `None`, patterns are returned as-is (unrendered).
pub fn render_ignore_patterns(
    git_config: Option<&GitConfig>,
    vars: Option<&TemplateVars>,
) -> (Vec<String>, Vec<String>) {
    let rendered_tags: Vec<String> = git_config
        .and_then(|gc| gc.ignore_tags.as_ref())
        .map(|v| {
            v.iter()
                .map(|s| {
                    if let Some(tv) = vars {
                        crate::template::render(s, tv).unwrap_or_else(|_| s.clone())
                    } else {
                        s.clone()
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let rendered_prefixes: Vec<String> = git_config
        .and_then(|gc| gc.ignore_tag_prefixes.as_ref())
        .map(|v| {
            v.iter()
                .map(|s| {
                    if let Some(tv) = vars {
                        crate::template::render(s, tv).unwrap_or_else(|_| s.clone())
                    } else {
                        s.clone()
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    (rendered_tags, rendered_prefixes)
}

/// Whether `tag` carries anodizer's own nightly marker: the literal tag
/// `nightly` (the default `nightly.tag_name`), or a `nightly` token delimited
/// by `-` / `.` / `+` inside the version portion — the shape every supported
/// `nightly.version_template` produces (default
/// `…-{{ ShortCommit }}-nightly`, nushell-style `…-nightly.{{ NightlyBuild }}+…`).
///
/// Nightly tags are an implementation detail of the nightly pipeline, never a
/// user release signal, so stable-release code paths (crate selection from
/// tags-at-HEAD, latest-tag / previous-tag resolution) exclude them
/// UNCONDITIONALLY — a stranded tag from a failed nightly run must not poison
/// the next stable release regardless of `git.ignore_tags` config. A leading
/// `nightly` with no preceding delimiter (e.g. a crate genuinely named
/// `nightly-tools`, tag `nightly-tools-v1.0.0`) is NOT matched.
pub fn is_nightly_tag(tag: &str) -> bool {
    if tag == "nightly" {
        return true;
    }
    // Only the VERSION portion may carry the nightly marker: a crate honestly
    // named `app-nightly` must keep its stable `app-nightly-v1.0.0` tags. The
    // version portion starts at the last `v<digit>` (per-crate tags are
    // `<prefix>v<version>`); a tag with no `v<digit>` (bare-version templates
    // like nushell's `0.107.0-nightly.4+sha`) is scanned whole.
    let scan_from = tag
        .char_indices()
        .rfind(|&(i, c)| c == 'v' && tag[i + 1..].starts_with(|n: char| n.is_ascii_digit()))
        .map(|(i, _)| i + 1)
        .unwrap_or(0);
    let scan = &tag[scan_from..];
    const DELIMS: [char; 3] = ['-', '.', '+'];
    let bytes = scan.as_bytes();
    let mut from = 0;
    while let Some(pos) = scan[from..].find("nightly") {
        let start = from + pos;
        let end = start + "nightly".len();
        let preceded = start > 0 && DELIMS.contains(&(bytes[start - 1] as char));
        let followed = end == scan.len() || DELIMS.contains(&(bytes[end] as char));
        if preceded && followed {
            return true;
        }
        from = end;
    }
    false
}

/// Built-in `git describe --exclude` globs equivalent to [`is_nightly_tag`]
/// for the describe-based previous-tag path. Anchored the same way: the
/// `nightly` token must follow a `v<digit>` version start (or begin a
/// bare-version tag with a leading digit), so a crate named `app-nightly`
/// keeps its stable `app-nightly-v1.0.0` tags visible to describe.
const NIGHTLY_EXCLUDE_GLOBS: [&str; 5] = [
    "nightly",
    "*v[0-9]*[-.+]nightly",
    "*v[0-9]*[-.+]nightly[-.+]*",
    "[0-9]*[-.+]nightly",
    "[0-9]*[-.+]nightly[-.+]*",
];

/// [`NIGHTLY_EXCLUDE_GLOBS`] rendered as `--exclude=<glob>` arguments for any
/// `git describe` invocation that must not resolve to a nightly tag.
pub(crate) fn nightly_exclude_describe_args() -> Vec<String> {
    NIGHTLY_EXCLUDE_GLOBS
        .iter()
        .map(|pat| format!("--exclude={}", pat))
        .collect()
}

/// Filter an arbitrary tag list through the user's `ignore_tags` (glob) /
/// `ignore_tag_prefixes` (starts-with) config plus the unconditional
/// [`is_nightly_tag`] exclusion — the same semantics
/// [`find_latest_tag_matching_in`](crate::git::find_latest_tag_matching_in)
/// applies to its candidate set, packaged for callers that obtain tags
/// elsewhere (e.g. tags-at-HEAD crate selection).
/// Ignore patterns are template-rendered when `vars` is provided.
pub fn filter_ignored_tags(
    tags: &[String],
    git_config: Option<&GitConfig>,
    vars: Option<&TemplateVars>,
) -> Vec<String> {
    let (rendered_ignore_tags, rendered_ignore_prefixes) = render_ignore_patterns(git_config, vars);
    let ignore_tag_globs: Vec<glob::Pattern> = rendered_ignore_tags
        .iter()
        .filter_map(|pat| glob::Pattern::new(pat).ok())
        .collect();
    tags.iter()
        .filter(|t| !is_nightly_tag(t))
        .filter(|t| !ignore_tag_globs.iter().any(|g| g.matches(t)))
        .filter(|t| {
            !rendered_ignore_prefixes
                .iter()
                .any(|p| !p.is_empty() && t.starts_with(p.as_str()))
        })
        .cloned()
        .collect()
}

/// The four accepted placeholder forms for the version variable in tag templates.
pub(super) const VERSION_PLACEHOLDERS: &[&str] = &[
    "{{ .Version }}",
    "{{.Version}}",
    "{{ Version }}",
    "{{Version}}",
];

/// Check whether a tag template string contains any recognised version placeholder.
pub fn has_version_placeholder(template: &str) -> bool {
    VERSION_PLACEHOLDERS.iter().any(|p| template.contains(p))
}

/// Borrowed form of [`extract_tag_prefix`]: the slice of `template` preceding
/// the first recognised version placeholder.
fn tag_prefix_slice(template: &str) -> Option<&str> {
    VERSION_PLACEHOLDERS
        .iter()
        .find_map(|ph| template.find(ph).map(|idx| &template[..idx]))
}

/// The tag template of a family named by its literal prefix alone: the prefix
/// followed by the version placeholder, the shape of every tag
/// `anodizer tag` creates (`<prefix><version>`).
///
/// # Examples
/// ```
/// # use anodizer_core::git::prefix_tag_template;
/// assert_eq!(prefix_tag_template("core-v"), "core-v{{ Version }}");
/// ```
pub fn prefix_tag_template(prefix: &str) -> String {
    format!("{prefix}{{{{ Version }}}}")
}

/// Extract the prefix portion of a tag template by locating the version placeholder.
///
/// Returns the substring before the first recognised placeholder, or `None` if no
/// placeholder is found.
///
/// A template that starts with the placeholder (`{{ Version }}`) yields
/// `Some("")` — a prefix that scopes nothing. Callers scoping a tag *family*
/// must route through
/// [`find_previous_tag_in_family_in`](crate::git::find_previous_tag_in_family_in)
/// rather than feeding that empty string to a prefix filter.
pub fn extract_tag_prefix(template: &str) -> Option<String> {
    tag_prefix_slice(template).map(str::to_string)
}

/// The set of tags one `tag_template` creates, as a filter both the git-side
/// (`--match=<glob>`) and the Rust-side (list + parse) previous-tag paths can
/// apply.
///
/// A literal prefix covers every ordinary template (`v`, `core-v`,
/// `subproject1/`). It cannot express the bare `{{ Version }}` family: its
/// extracted prefix is the empty string, which matches every tag in the
/// repository — including a sibling track's `core-v0.6.0` — and so would
/// silently un-scope the search it was meant to narrow.
///
/// The prefix is OWNED because a monorepo namespace and a template prefix
/// compose into a string neither input contains (`sub/` + `core-v` →
/// `sub/core-v`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TagFamilyScope {
    /// Tags starting with a literal prefix.
    Prefix(String),
    /// Tags that are a bare version (`0.6.0`), issued by a template whose
    /// version placeholder sits at position zero.
    BareVersion,
}

impl TagFamilyScope {
    /// The glob for `git describe --match=<glob>`.
    pub(super) fn describe_glob(&self) -> String {
        match self {
            Self::Prefix(p) => format!("{p}*"),
            Self::BareVersion => "[0-9]*".to_string(),
        }
    }

    /// Whether `tag` belongs to this family.
    fn contains(&self, tag: &str) -> bool {
        match self {
            Self::Prefix(p) => tag.starts_with(p),
            Self::BareVersion => tag.starts_with(|c: char| c.is_ascii_digit()),
        }
    }

    /// The tag with this family's prefix removed, ready for SemVer parsing.
    pub(super) fn strip<'t>(&self, tag: &'t str) -> &'t str {
        match self {
            Self::Prefix(p) => strip_monorepo_prefix(tag, p.as_str()),
            Self::BareVersion => tag,
        }
    }
}

/// The glob describing the tag family `tag_template` creates — literally the
/// filter [`find_previous_tag_in_family_in`](crate::git::find_previous_tag_in_family_in)
/// applies, so a diagnostic quoting it cannot drift from the search that was
/// actually performed. `None` when
/// nothing scopes the search.
///
/// # Examples
/// ```
/// # use anodizer_core::git::tag_family_glob;
/// assert_eq!(tag_family_glob("v{{ .Version }}", None).as_deref(), Some("v*"));
/// assert_eq!(tag_family_glob("{{ Version }}", None).as_deref(), Some("[0-9]*"));
/// assert_eq!(tag_family_glob("nightly", None), None);
/// ```
pub fn tag_family_glob(tag_template: &str, monorepo_prefix: Option<&str>) -> Option<String> {
    tag_family_scope(tag_template, monorepo_prefix).map(|s| s.describe_glob())
}

/// Whether `tag` belongs to the family `tag_template` creates — the membership
/// half of [`tag_family_glob`], for callers holding tag names rather than a
/// git search (the GitHub retention sweep enumerates releases over the API).
///
/// `false` when the template creates no family at all (a literal tag name with
/// no version placeholder, outside any monorepo namespace): such a template
/// names one tag, not a track.
///
/// # Examples
/// ```
/// # use anodizer_core::git::tag_in_family;
/// assert!(tag_in_family("v0.5.2-abc1234-nightly", "v{{ Version }}", None));
/// // An empty-prefix family must not swallow a sibling track.
/// assert!(!tag_in_family("operator-v0.5.2-abc1234-nightly", "v{{ Version }}", None));
/// assert!(!tag_in_family("v0.5.2-abc1234-nightly", "operator-v{{ Version }}", None));
/// assert!(!tag_in_family("nightly", "nightly", None));
/// ```
pub fn tag_in_family(tag: &str, tag_template: &str, monorepo_prefix: Option<&str>) -> bool {
    tag_family_scope(tag_template, monorepo_prefix).is_some_and(|s| s.contains(tag))
}

/// The literal prefix of the family `tag_template` creates, honouring
/// `monorepo.tag_prefix` exactly as [`tag_in_family`] does — so a tag built
/// by gluing this prefix onto a literal name ends up inside the family the
/// matcher will later test it against.
///
/// `Some("")` for a bare-version family (nothing to glue on); `None` when the
/// template creates no family at all.
///
/// # Examples
/// ```
/// # use anodizer_core::git::tag_family_prefix;
/// assert_eq!(tag_family_prefix("operator-v{{ Version }}", None).as_deref(), Some("operator-v"));
/// assert_eq!(tag_family_prefix("{{ Version }}", Some("sub/")).as_deref(), Some("sub/"));
/// // A namespace and a track compose; they do not replace one another.
/// assert_eq!(
///     tag_family_prefix("core-v{{ Version }}", Some("sub/")).as_deref(),
///     Some("sub/core-v")
/// );
/// assert_eq!(tag_family_prefix("nightly", None), None);
/// ```
pub fn tag_family_prefix(tag_template: &str, monorepo_prefix: Option<&str>) -> Option<String> {
    match tag_family_scope(tag_template, monorepo_prefix)? {
        TagFamilyScope::Prefix(p) => Some(p),
        TagFamilyScope::BareVersion => Some(String::new()),
    }
}

/// Whether `tag` belongs to the family `tag_template` creates **and** to no
/// narrower family in `sibling_templates`.
///
/// A bare `v` prefix is a proper prefix of every `<name>-v` sibling only in
/// the other direction, but it does swallow any tag that merely starts with
/// the letter: `vault-v1.0.0-nightly` "starts with" `v`, and a sweep that
/// believed it deletes another track's release and the git ref behind it.
/// Membership is therefore longest-prefix-wins across the workspace's own
/// families — the one piece of context a two-argument prefix test cannot
/// have. A tag no sibling claims stays in the family whose prefix it carries,
/// which is what keeps a prefixed literal (`v` + `nightly` → `vnightly`)
/// inside its own track.
///
/// Exclusion sees only the families this workspace CONFIGURES. A tag left
/// behind by a crate that has since been renamed or removed — or issued by a
/// tool outside anodizer — has no sibling template to claim it, so it stays
/// in whichever configured family its prefix matches.
pub fn tag_in_family_excluding_siblings(
    tag: &str,
    tag_template: &str,
    monorepo_prefix: Option<&str>,
    sibling_templates: &[String],
) -> bool {
    if !tag_in_family(tag, tag_template, monorepo_prefix) {
        return false;
    }
    !excluded_sibling_prefixes(tag_template, monorepo_prefix, sibling_templates)
        .iter()
        .any(|p| tag.starts_with(p))
}

/// The version of `tag` when it is a tag of the family `tag_template` creates
/// (and of no narrower family in `sibling_templates`, as
/// [`tag_in_family_excluding_siblings`] decides); `None` otherwise.
///
/// The tag is read by the whole template, the text before the version
/// placeholder and the text after it, with the same [`TagTemplateMatcher`]
/// the latest tag a release reads is found with, so `v1.2.0-linux` under
/// `v{{ Version }}-linux` is the stable `1.2.0`. The version text between
/// them is read by [`parse_semver`](crate::git::parse_semver), which orders
/// a zero-padded part without its zeros (`v2024.01.15` is `2024.1.15`) and
/// keeps the text as written for `Version`, reads a missing part as `0`
/// (`v1.2` is `1.2.0`) and refuses text that is not a version
/// (`v1.3.0-rc.01`). A tag that merely
/// starts with the prefix (`vendor-v1.0.0` under
/// `v`) or ends in a version (`legacy-tool-9.0.0`) is no tag of the family.
///
/// # Examples
/// ```
/// # use anodizer_core::git::family_tag_version;
/// assert!(family_tag_version("v1.2.3", "v{{ Version }}", None, &[]).is_some());
/// let linux = family_tag_version("v1.2.0-linux", "v{{ Version }}-linux", None, &[]).unwrap();
/// assert!(!linux.is_prerelease());
/// assert!(family_tag_version("legacy-tool-9.0.0", "v{{ Version }}", None, &[]).is_none());
/// assert!(family_tag_version("vendor-v1.0.0", "v{{ Version }}", None, &[]).is_none());
/// let calver = family_tag_version("v2024.01.15", "v{{ Version }}", None, &[]).unwrap();
/// assert_eq!((calver.major, calver.minor, calver.patch), (2024, 1, 15));
/// assert_eq!(calver.version_string(), "2024.01.15");
/// assert!(family_tag_version("vv1.2.3", "v{{ Version }}", None, &[]).is_none());
/// let two_part = family_tag_version("v1.2", "v{{ Version }}", None, &[]).unwrap();
/// assert_eq!((two_part.patch, two_part.version_string()), (0, "1.2".to_string()));
/// assert!(family_tag_version("v1.3.0-rc.01", "v{{ Version }}", None, &[]).is_none());
/// ```
pub fn family_tag_version(
    tag: &str,
    tag_template: &str,
    monorepo_prefix: Option<&str>,
    sibling_templates: &[String],
) -> Option<SemVer> {
    let matcher = TagTemplateMatcher::new(tag_template, monorepo_prefix).ok()?;
    family_tag_version_by(
        &matcher,
        tag,
        tag_template,
        monorepo_prefix,
        sibling_templates,
    )
}

/// [`family_tag_version`] with the template's matcher built once, for a
/// caller reading a whole tag listing.
pub(super) fn family_tag_version_by(
    matcher: &TagTemplateMatcher,
    tag: &str,
    tag_template: &str,
    monorepo_prefix: Option<&str>,
    sibling_templates: &[String],
) -> Option<SemVer> {
    if !tag_in_family_excluding_siblings(tag, tag_template, monorepo_prefix, sibling_templates) {
        return None;
    }
    matcher.version(tag)
}

/// A `tag_template` read as a pattern over tag names: the template's literal
/// text with its version placeholder standing for a version. It is the one
/// reading of a template against a tag, shared by the latest-tag search
/// ([`find_latest_tag_matching_with_prefix_in`](crate::git::find_latest_tag_matching_with_prefix_in)),
/// the `smartsemver` previous-tag search, `anodizer tag`'s base listing
/// ([`get_all_semver_tags_in`](crate::git::get_all_semver_tags_in)) and the
/// family reader ([`family_tag_version`]), so they agree on which tags a
/// template made and on the version each one carries.
pub(super) struct TagTemplateMatcher {
    re: regex::Regex,
    /// The monorepo namespace a tag is read without, set only when the
    /// template leaves it implicit.
    implicit_namespace: Option<String>,
}

impl TagTemplateMatcher {
    pub(super) fn new(tag_template: &str, monorepo_prefix: Option<&str>) -> anyhow::Result<Self> {
        // The placeholders become a sentinel before the template is escaped,
        // so a regex metacharacter in the literal text (a `.` in a project
        // name) is matched as itself.
        const SENTINEL: &str = "\x00VERSION_PLACEHOLDER\x00";
        let mut tmp = tag_template.to_string();
        for placeholder in VERSION_PLACEHOLDERS {
            tmp = tmp.replace(placeholder, SENTINEL);
        }
        let pattern =
            regex::escape(&tmp).replace(SENTINEL, r"(\d+(?:\.\d+){0,2}(?:-[^+]+)?(?:\+.+)?)");
        let re = regex::Regex::new(&format!("^{pattern}$"))?;
        // A template that already opens with the namespace
        // (`sub/v{{ Version }}` under `sub/`) is matched against the full
        // tag; one that leaves it implicit, against the tag without it. The
        // same rule `compose_prefix` applies when the family scope is built.
        let implicit_namespace = monorepo_prefix
            .filter(|p| !p.is_empty() && !tag_template.starts_with(p))
            .map(str::to_string);
        Ok(Self {
            re,
            implicit_namespace,
        })
    }

    /// The version `tag` carries in the template's (first) placeholder, read
    /// by [`parse_semver`](crate::git::parse_semver), or `None` when the tag
    /// is not spelled the way the template spells it or that text is not a
    /// version.
    pub(super) fn version(&self, tag: &str) -> Option<SemVer> {
        let text = self.re.captures(self.view(tag))?.get(1)?.as_str();
        crate::git::semver::parse_semver(text).ok()
    }

    fn view<'t>(&self, tag: &'t str) -> &'t str {
        match &self.implicit_namespace {
            Some(ns) => strip_monorepo_prefix(tag, ns),
            None => tag,
        }
    }
}

/// The sibling family prefixes that [`tag_in_family_excluding_siblings`] takes
/// tags away from this family — every configured family strictly narrower than
/// this one, in `sibling_templates` order, deduplicated.
///
/// The rule and its wording have to agree: a diagnostic that lists a different
/// set from the one membership applies is worse than no diagnostic, so the
/// scope line the nightly retention sweep prints formats THIS list rather than
/// re-deriving it.
///
/// # Examples
/// ```
/// # use anodizer_core::git::excluded_sibling_prefixes;
/// let siblings = vec!["operator-v{{ Version }}".to_string(), "v{{ Version }}".to_string()];
/// assert_eq!(
///     excluded_sibling_prefixes("v{{ Version }}", None, &siblings),
///     vec!["operator-v".to_string()]
/// );
/// ```
pub fn excluded_sibling_prefixes(
    tag_template: &str,
    monorepo_prefix: Option<&str>,
    sibling_templates: &[String],
) -> Vec<String> {
    let own = tag_family_prefix(tag_template, monorepo_prefix).unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    for sib in sibling_templates {
        let Some(prefix) = tag_family_prefix(sib, monorepo_prefix) else {
            continue;
        };
        if prefix.len() > own.len() && !out.contains(&prefix) {
            out.push(prefix);
        }
    }
    out
}

/// Resolve the family a crate's `tag_template` creates, COMPOSED with the
/// monorepo namespace rather than replaced by it.
///
/// A monorepo namespace and a per-crate track are two independent coordinates
/// of the same tag: `subproject1/` + `core-v` names `subproject1/core-v1.2.3`.
/// Taking only the template's own prefix drops the namespace, so the family
/// spans every subproject at once; taking only the namespace drops the track,
/// so a `core-v` question is answered with the neighbouring `cli-v` tag. The
/// namespace is skipped when the template already spells it out, so an
/// operator who wrote the full `subproject1/core-v{{ Version }}` does not get
/// it twice.
pub(super) fn tag_family_scope(
    tag_template: &str,
    monorepo_prefix: Option<&str>,
) -> Option<TagFamilyScope> {
    let namespace = monorepo_prefix.filter(|p| !p.is_empty()).unwrap_or("");
    match tag_prefix_slice(tag_template) {
        Some(p) if !p.is_empty() => Some(TagFamilyScope::Prefix(compose_prefix(namespace, p))),
        // A bare `{{ Version }}` under a monorepo namespace still lives inside
        // that namespace (`subproject1/0.6.0`), so the namespace is the family.
        Some(_) if namespace.is_empty() => Some(TagFamilyScope::BareVersion),
        // A template with no version placeholder creates one literal tag, not a
        // track; only the namespace can still scope it.
        None if namespace.is_empty() => None,
        _ => Some(TagFamilyScope::Prefix(namespace.to_string())),
    }
}

/// Glue `prefix` onto `value` without doubling it: a `value` that already
/// spells the prefix out comes back unchanged.
///
/// Two coordinates of one tag compose this way — a monorepo namespace onto a
/// per-crate track (`subproject1/` + `core-v`), and `tag.tag_prefix` onto the
/// tag name git reported (`v` + `v1.2.3`). Both are idempotent because the
/// operator may already have written the composed form, and prepending
/// blindly turns `v1.2.3` into `vv1.2.3`.
pub fn compose_prefix(prefix: &str, value: &str) -> String {
    if prefix.is_empty() || value.starts_with(prefix) {
        value.to_string()
    } else {
        format!("{prefix}{value}")
    }
}

/// The tag-family prefix used for a crate: the prefix extracted from its
/// `tag_template`, falling back to the `<name>-v` convention when the
/// template is empty or carries no recognised version placeholder.
///
/// Every command that scans or creates per-crate tags (`tag`, `bump` range
/// inference, `changelog` tag-owner resolution and crate selection) must
/// resolve the SAME family from the same inputs: a drifted fallback makes
/// the last-tag probe come up empty and silently widens the commit range
/// to full history.
pub fn per_crate_tag_prefix(name: &str, tag_template: &str) -> String {
    extract_tag_prefix(tag_template).unwrap_or_else(|| default_per_crate_tag_prefix(name))
}

/// The `<name>-v` convention itself, spelled once.
fn default_per_crate_tag_prefix(name: &str) -> String {
    format!("{name}-v")
}

/// The tag family a crate with no `tag_template:` falls back to —
/// [`default_per_crate_tag_prefix`] with the version placeholder appended.
///
/// [`CrateConfig::tag_family_template`](crate::config::CrateConfig::tag_family_template)
/// is what consumers read; this is the fallback it returns, kept here so the
/// template and the prefix extracted from it cannot spell the convention
/// differently.
pub(crate) fn per_crate_tag_family_template(name: &str) -> String {
    format!("{}{{{{ Version }}}}", default_per_crate_tag_prefix(name))
}

/// Strip a monorepo tag prefix from a tag string.
///
/// If `tag` starts with `prefix`, returns the remainder; otherwise returns
/// the original tag unchanged.
///
/// # Examples
/// ```
/// # use anodizer_core::git::strip_monorepo_prefix;
/// assert_eq!(strip_monorepo_prefix("subproject1/v1.2.3", "subproject1/"), "v1.2.3");
/// assert_eq!(strip_monorepo_prefix("v1.2.3", "subproject1/"), "v1.2.3");
/// ```
pub fn strip_monorepo_prefix<'a>(tag: &'a str, prefix: &str) -> &'a str {
    tag.strip_prefix(prefix).unwrap_or(tag)
}

/// Which form of a tag the `ignore_tags` / `ignore_tag_prefixes` filters match
/// against in a monorepo context.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum IgnoreMatchTarget {
    /// Match ignores against the monorepo-stripped tag (so user patterns like
    /// `v*-rc*` work without the prefix). Used by
    /// [`find_latest_tag_matching_in`](crate::git::find_latest_tag_matching_in).
    Stripped,
    /// Match ignores against the full tag name — identical to the legacy
    /// `git describe --exclude=<pat>` path regardless of `monorepo_prefix`.
    /// Used by [`super::previous`]'s `smartsemver_previous_tag_in`.
    Full,
}

/// Parse `tags_output` lines into `(SemVer, tag)` pairs, applying the shared
/// family membership filter, the `ignore_tags` glob filter, the
/// `ignore_tag_prefixes` starts-with filter, and SemVer parsing: through
/// `matcher` when the caller has the family's template, else of the tag with
/// the family prefix stripped. Unsorted — the caller picks ascending vs
/// descending and may layer additional per-site filters (regex match,
/// current-tag exclusion, prerelease skip).
///
/// `ignore_target` selects whether the ignore filters see the stripped or full
/// tag. `skip_empty_ignore_prefix` controls whether an empty rendered
/// `ignore_tag_prefixes` entry is ignored (`true`) or allowed to match every
/// tag (`false`) — preserving each call site's historical behavior.
pub(super) fn semver_pairs_filtered(
    tags_output: &str,
    scope: Option<TagFamilyScope>,
    ignore_tag_globs: &[glob::Pattern],
    rendered_ignore_prefixes: &[String],
    ignore_target: IgnoreMatchTarget,
    skip_empty_ignore_prefix: bool,
    matcher: Option<&TagTemplateMatcher>,
) -> Vec<(SemVer, String)> {
    let strip = |t: &str| -> String { scope.as_ref().map(|s| s.strip(t)).unwrap_or(t).to_string() };
    let ignore_view = |t: &str| -> String {
        match ignore_target {
            IgnoreMatchTarget::Stripped => strip(t),
            IgnoreMatchTarget::Full => t.to_string(),
        }
    };
    tags_output
        .lines()
        .filter(|t| !is_nightly_tag(t))
        .filter(|t| scope.as_ref().map(|s| s.contains(t)).unwrap_or(true))
        .filter(|t| {
            let view = ignore_view(t);
            !ignore_tag_globs.iter().any(|g| g.matches(&view))
        })
        .filter(|t| {
            let view = ignore_view(t);
            !rendered_ignore_prefixes.iter().any(|p| {
                (!skip_empty_ignore_prefix || !p.is_empty()) && view.starts_with(p.as_str())
            })
        })
        .filter_map(|t| {
            let version = match matcher {
                Some(m) => m.version(t),
                None => parse_semver_tag(&strip(t)).ok(),
            };
            version.map(|v| (v, t.to_string()))
        })
        .collect()
}
