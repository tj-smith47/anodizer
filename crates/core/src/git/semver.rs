use anyhow::Result;
use regex::Regex;
use std::sync::LazyLock;

#[derive(Debug, Clone)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub prerelease: Option<String>,
    pub build_metadata: Option<String>,
    /// The version as the tag spells it, without its leading `v`
    /// (`2024.01.15`, `1.2`), or `None` for a version made from its parts.
    /// It is the `Version` a release of that tag carries; the numeric parts
    /// above order the tag.
    pub text: Option<String>,
}

impl SemVer {
    pub fn is_prerelease(&self) -> bool {
        self.prerelease.is_some()
    }

    /// Canonical `RawVersion` string: `major.minor.patch`, with no prerelease
    /// or build-metadata suffix.
    pub fn raw_version_string(&self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.patch)
    }

    /// The `Version` template var of a release of this version: the text the
    /// tag spells ([`Self::text`]), as GoReleaser takes the tag with its `v`
    /// trimmed, so `v2024.01.15` releases as `2024.01.15` under its own tag.
    /// A version made from its parts gives [`Self::normalized_version_string`].
    /// This is the single source of truth for deriving the `Version` template
    /// var from a parsed tag, used by both
    /// [`Context::populate_git_vars`](crate::context::Context::populate_git_vars)
    /// and the build stage's per-crate re-scoping so the two never drift.
    pub fn version_string(&self) -> String {
        match &self.text {
            Some(text) => text.clone(),
            None => self.normalized_version_string(),
        }
    }

    /// `major.minor.patch` plus the optional `-prerelease` and
    /// `+build-metadata` suffixes, each numeric part without leading zeros:
    /// the form a Cargo manifest and a tag `anodizer tag` creates carry.
    pub fn normalized_version_string(&self) -> String {
        let mut version = self.raw_version_string();
        if let Some(ref pre) = self.prerelease {
            version.push('-');
            version.push_str(pre);
        }
        if let Some(ref meta) = self.build_metadata {
            version.push('+');
            version.push_str(meta);
        }
        version
    }
}

impl PartialEq for SemVer {
    fn eq(&self, other: &Self) -> bool {
        self.major == other.major
            && self.minor == other.minor
            && self.patch == other.patch
            && self.prerelease == other.prerelease
    }
}

impl Eq for SemVer {}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.major
            .cmp(&other.major)
            .then(self.minor.cmp(&other.minor))
            .then(self.patch.cmp(&other.patch))
            .then(match (&self.prerelease, &other.prerelease) {
                (Some(_), None) => std::cmp::Ordering::Less, // prerelease < release
                (None, Some(_)) => std::cmp::Ordering::Greater, // release > prerelease
                (Some(a), Some(b)) => compare_prerelease(a, b),
                (None, None) => std::cmp::Ordering::Equal,
            })
    }
}

/// Compare two prerelease strings per SemVer 2.0.0 section 11.
///
/// Dot-separated identifiers are compared individually: numeric identifiers are
/// compared as integers, alphanumeric identifiers are compared lexicographically,
/// and numeric identifiers always have lower precedence than alphanumeric ones.
/// A shorter set of identifiers has lower precedence when all preceding
/// identifiers are equal.
pub(super) fn compare_prerelease(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let a_ids: Vec<&str> = a.split('.').collect();
    let b_ids: Vec<&str> = b.split('.').collect();

    for (ai, bi) in a_ids.iter().zip(b_ids.iter()) {
        let ord = match (ai.parse::<u64>(), bi.parse::<u64>()) {
            (Ok(an), Ok(bn)) => an.cmp(&bn), // both numeric: compare as integers
            (Ok(_), Err(_)) => Ordering::Less, // numeric < alphanumeric
            (Err(_), Ok(_)) => Ordering::Greater, // alphanumeric > numeric
            (Err(_), Err(_)) => ai.cmp(bi),  // both alpha: lexicographic
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    // Shorter set has lower precedence
    a_ids.len().cmp(&b_ids.len())
}

/// Parse a version from a string like "v1.2.3", "1.2.3", "v1.0.0-rc.1",
/// "v1.0.0+build.42", "v2024.01.15" or "v1.2".
///
/// The string is an optional `v` followed by a version read as GoReleaser's
/// parser (Masterminds semver v3.5.0, `NewVersion` with its default
/// `CoerceNewVersion`) reads it: one to three numeric parts, a missing part
/// read as `0` (`1.2` is `1.2.0`) and a part written with leading zeros read
/// without them (`2024.01.15` is `2024.1.15`), then an optional prerelease
/// and build metadata. A numeric prerelease identifier with a leading zero
/// (`1.3.0-rc.01`), an empty identifier (`1.2.3-`) or any other text that
/// is not a version is refused, as is a text longer than 256 bytes
/// (Masterminds' `MaxVersionLen`, counted on the text as given, its `v`
/// included). The numeric parts order the version; its
/// [`text`](SemVer::text) keeps the version as written, which is the
/// `Version` a release of the tag carries. This is the one version parser in
/// the workspace; every tag reader hands it the version text.
///
/// For prefixed tags like "cfgd-core-v2.1.0", use [`parse_semver_tag`] instead.
pub fn parse_semver(tag: &str) -> Result<SemVer> {
    static VERSION_RE: LazyLock<Regex> = LazyLock::new(|| {
        crate::util::static_regex(
            r"^([0-9]+)(?:\.([0-9]+))?(?:\.([0-9]+))?(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$",
        )
    });
    const MAX_VERSION_LEN: usize = 256;
    if tag.len() > MAX_VERSION_LEN {
        anyhow::bail!("not a valid semver tag: longer than {MAX_VERSION_LEN} bytes");
    }
    let invalid = || anyhow::anyhow!("not a valid semver tag: {}", tag);
    let text = tag.strip_prefix('v').unwrap_or(tag);
    let caps = VERSION_RE.captures(text).ok_or_else(invalid)?;
    let part = |i: usize| -> Result<u64> {
        caps.get(i)
            .map_or(Ok(0), |m| m.as_str().parse::<u64>())
            .map_err(|_| invalid())
    };
    let prerelease = caps.get(4).map(|m| m.as_str().to_string());
    if prerelease.as_deref().is_some_and(|pre| {
        pre.split('.')
            .any(|id| id.len() > 1 && id.starts_with('0') && id.bytes().all(|b| b.is_ascii_digit()))
    }) {
        return Err(invalid());
    }
    Ok(SemVer {
        major: part(1)?,
        minor: part(2)?,
        patch: part(3)?,
        prerelease,
        build_metadata: caps.get(5).map(|m| m.as_str().to_string()),
        text: Some(text.to_string()),
    })
}

/// The version as a registry stores it: `version` read by [`parse_semver`]
/// and written with every numeric part and no leading zero
/// (`2024.01.15` → `2024.1.15`, `1.2` → `1.2.0`). crates.io, npm, PyPI and
/// NuGet each store and answer for this form, so a version sent to one of
/// them, or compared with what one holds, is this. A text that is not a
/// version is returned as it is.
pub fn normalized_version(version: &str) -> String {
    parse_semver(version)
        .map(|sv| sv.normalized_version_string())
        .unwrap_or_else(|_| version.to_string())
}

/// The order of two tags of one family by the versions they carry: SemVer
/// precedence first. SemVer gives `1.2.3` and `1.2.3+b` equal precedence, so
/// on a tie the tag without build metadata ranks higher, and otherwise the
/// tag names decide (the greater name ranks higher). Every reader that picks
/// the newest tag of a family, or lists a family newest first, sorts with
/// this one rule so they never name different tags for one release.
pub fn cmp_tag_versions(a: (&SemVer, &str), b: (&SemVer, &str)) -> std::cmp::Ordering {
    a.0.cmp(b.0)
        .then_with(|| {
            a.0.build_metadata
                .is_none()
                .cmp(&b.0.build_metadata.is_none())
        })
        .then_with(|| a.1.cmp(b.1))
}

/// The normalized version a release tag stamps, whatever its family
/// prefix (`v1.2.3`, `crd-v1.2.3`, `sub/v1.2.3` → `1.2.3`,
/// `v2024.01.15` → `2024.1.15`). `None` for an
/// empty tag (no previous release) or a tag that does not parse as a
/// semver tag. This is the one tag→version derivation shared by every
/// consumer (version rewrites, burn-evidence filtering) so their
/// semantics cannot drift.
pub fn version_from_tag(tag: &str) -> Option<String> {
    if tag.is_empty() {
        return None;
    }
    // Normalized: the version is written into Cargo manifests and
    // version files, which refuse a zero-padded part.
    parse_semver_tag(tag)
        .ok()
        .map(|sv| sv.normalized_version_string())
}

/// Split a release tag into its family prefix and the parsed version it
/// stamps: `crd-v0.5.0` → (`"crd-v"`, 0.5.0), `v1.2.3` → (`"v"`, 1.2.3),
/// `sub/v1.2.3-rc.1` → (`"sub/v"`, 1.2.3-rc.1). Two tags with equal
/// prefixes belong to the same tag family (the same `tag_template`
/// track). `None` when no semver version can be located in the tag.
pub fn split_tag_family(tag: &str) -> Option<(&str, SemVer)> {
    static FAMILY_RE: LazyLock<Regex> = LazyLock::new(|| {
        crate::util::static_regex(r"^((?:|.*[-_/])v?)(\d+\.\d+\.\d+(?:-[^+]+)?(?:\+.+)?)$")
    });
    let caps = FAMILY_RE.captures(tag)?;
    let prefix_len = caps.get(1)?.as_str().len();
    let sv = parse_semver(caps.get(2)?.as_str()).ok()?;
    Some((&tag[..prefix_len], sv))
}

/// Parse a semver version from a tag string with a family prefix, for a
/// caller holding no `tag_template` to read the tag by.
///
/// Finds the version portion after the last `-`, `_` or `/` separator, then
/// delegates to [`parse_semver`]. Handles tags like "cfgd-core-v2.1.0",
/// "my_project-v1.0.0-rc.1", or plain "v1.2.3". A caller that knows the
/// template reads the tag with
/// [`family_tag_version`](crate::git::family_tag_version) instead, so a text
/// after the placeholder (`v1.2.0-linux`) is not read as a prerelease.
pub fn parse_semver_tag(tag: &str) -> Result<SemVer> {
    // Try strict parse first (handles "v1.2.3" and "1.2.3")
    if let Ok(sv) = parse_semver(tag) {
        return Ok(sv);
    }
    // Find the version portion: look for `v?\d+.\d+.\d+` after a separator
    static PREFIX_RE: LazyLock<Regex> =
        LazyLock::new(|| crate::util::static_regex(r"[-_/](v?\d+\.\d+\.\d+(?:-[^+]+)?(?:\+.+)?)$"));
    if let Some(caps) = PREFIX_RE.captures(tag) {
        return parse_semver(&caps[1]);
    }
    anyhow::bail!("not a valid semver tag: {}", tag)
}
