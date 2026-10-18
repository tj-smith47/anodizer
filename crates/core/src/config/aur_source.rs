use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::publishers::CommitAuthorConfig;
use super::{StringOrBool, deserialize_string_or_bool_opt};

// AurSourceConfig

#[derive(Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AurSourceConfig {
    /// Override the package name (default: crate name, no -bin suffix).
    pub name: Option<String>,
    /// Has no effect on a source package: the PKGBUILD builds from the one
    /// source archive the release carries and reads no build artifacts.
    pub ids: Option<Vec<String>>,
    /// Commit author with optional signing.
    pub commit_author: Option<CommitAuthorConfig>,
    /// Custom commit message template.
    pub commit_msg_template: Option<String>,
    /// Short description of the package.
    pub description: Option<String>,
    /// Project homepage URL.
    pub homepage: Option<String>,
    /// SPDX license identifier.
    pub license: Option<String>,
    /// Skip publishing. `"true"` always skips; `"auto"` skips for prereleases.
    /// A template that does not render fails the publisher, on a strict
    /// run and a non-strict one alike.
    #[serde(deserialize_with = "deserialize_string_or_bool_opt", default)]
    pub skip_upload: Option<StringOrBool>,
    /// Download URL of the source archive (template). Defaults to the release
    /// asset URL of the archive the `source:` stage produced; `{{ .ArtifactName }}`
    /// is that archive's file name.
    pub url_template: Option<String>,
    /// PKGBUILD maintainer entries.
    pub maintainers: Option<Vec<String>>,
    /// Contributors listed in PKGBUILD comments.
    pub contributors: Option<Vec<String>>,
    /// Packages this PKGBUILD provides.
    pub provides: Option<Vec<String>>,
    /// Packages this PKGBUILD conflicts with.
    pub conflicts: Option<Vec<String>>,
    /// Runtime dependencies.
    pub depends: Option<Vec<String>>,
    /// Optional dependencies.
    pub optdepends: Option<Vec<String>>,
    /// Build-time dependencies (source packages need these).
    pub makedepends: Option<Vec<String>>,
    /// Backup files to preserve on upgrade.
    pub backup: Option<Vec<String>>,
    /// Package release number (default: "1").
    pub rel: Option<String>,
    /// Custom `prepare()` function body for PKGBUILD.
    pub prepare: Option<String>,
    /// Custom `build()` function body for PKGBUILD.
    pub build: Option<String>,
    /// Custom `package()` function body for PKGBUILD.
    pub package: Option<String>,
    /// AUR SSH git URL override. Defaults to
    /// `ssh://aur@aur.archlinux.org/<package>.git`, derived from the resolved
    /// package name; set this only for a non-standard endpoint.
    pub git_url: Option<String>,
    /// Custom SSH command for git operations. Takes precedence over
    /// `private_key` when both are set.
    pub git_ssh_command: Option<String>,
    /// The SSH private key itself, as its PEM or OpenSSH text.
    /// Supports templates, so a key is usually read from the environment:
    /// `private_key: "{{ .Env.AUR_SSH_KEY }}"`. Written to a temporary
    /// file with mode 0600 for the push.
    pub private_key: Option<String>,
    /// Subdirectory in the git repo for committed files.
    pub directory: Option<String>,
    /// Skip this config.
    /// Accepts the legacy `disable:` spelling via serde alias for back-compat.
    #[serde(
        alias = "disable",
        deserialize_with = "deserialize_string_or_bool_opt",
        default
    )]
    pub skip: Option<StringOrBool>,
    /// Content for a .install file (post-install/pre-remove scripts).
    pub install: Option<String>,
    /// Pacman architectures for `arch=()`. Defaults to the architectures of the
    /// Linux build targets, `x86_64` when there are none.
    pub arches: Option<Vec<String>>,
    /// `x86_64` micro-architecture variant — `v1` (baseline), `v2`, `v3`
    /// (AVX2), or `v4`. Constrained
    /// to a typed enum because AUR source pkgs build from the upstream
    /// tarball (no binary artifacts to filter), so the value's only role
    /// is as the `Amd64` template var consumed by `prepare:` / `build:` /
    /// `package:` script bodies — typos must fail at parse time and never
    /// silently render an invalid string into the PKGBUILD.
    /// When unset, defaults to `v1` at template-render time.
    pub amd64_variant: Option<Amd64Variant>,
    /// Override whether this publisher failing should fail the overall release.
    ///
    /// Default: `false` — a failure here is logged but does not abort the release.
    /// Set to `true` to fail the release on any error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    /// Template-conditional gate: when the rendered result is falsy
    /// (`"false"` / `"0"` / `"no"` / empty), the AUR source config is
    /// skipped. Render failure hard-errors. The
    /// `aur_sources[].if:`.
    /// An absent, empty or blank `if:` imposes no gate and always runs; the
    /// falsy test applies to what a non-blank gate renders.
    #[serde(rename = "if")]
    pub if_condition: Option<String>,
    /// When `true`, a triggered rollback leaves this publisher's work in
    /// place and does not try to undo it. Default `false`.
    pub retain_on_rollback: Option<bool>,
}

crate::redact::debug_redacted!(AurSourceConfig {
    name,
    ids,
    commit_author,
    commit_msg_template,
    description,
    homepage,
    license,
    skip_upload,
    url_template,
    maintainers,
    contributors,
    provides,
    conflicts,
    depends,
    optdepends,
    makedepends,
    backup,
    rel,
    prepare,
    build,
    package,
    git_url,
    git_ssh_command,
    directory,
    skip,
    install,
    arches,
    amd64_variant,
    required,
    if_condition,
    retain_on_rollback,
} redact {
    private_key,
});

/// `x86_64` micro-architecture level — `v1` (baseline), `v2`, `v3`, or `v4`.
/// Typed so a typo fails at config-parse time and never flows on as an
/// arbitrary string. This is the ONE type for every `amd64_variant:` config
/// field: [`BuildConfig::amd64_variant`](super::BuildConfig::amd64_variant) —
/// where the declared level names a tuned group's artifacts and derived asset
/// names — [`AurSourceConfig::amd64_variant`], where it constrains the
/// `prepare:` / `build:` / `package:` template var to a known set
/// (AUR source pkgs build from the upstream tarball, so an invalid value
/// would otherwise render silently into the PKGBUILD), and the variant
/// *selector* on every installer/packager/publisher config
/// (dmg/msi/nsis/nfpm, homebrew/scoop/chocolatey/winget/krew/nix/aur), where
/// a free-string typo would silently match only variant-less baseline
/// archives and ship the untuned binary. Artifact metadata stays
/// string-typed; selectors compare via [`Amd64Variant::as_str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Amd64Variant {
    V1,
    V2,
    V3,
    V4,
}

impl Amd64Variant {
    /// Canonical lowercase string form (`"v1"`..`"v4"`). Matches the
    /// `Goamd64` external spelling and the value rendered into the PKGBUILD
    /// `Amd64` template var.
    pub fn as_str(&self) -> &'static str {
        match self {
            Amd64Variant::V1 => "v1",
            Amd64Variant::V2 => "v2",
            Amd64Variant::V3 => "v3",
            Amd64Variant::V4 => "v4",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amd64_variant_as_str_covers_every_arm() {
        assert_eq!(Amd64Variant::V1.as_str(), "v1");
        assert_eq!(Amd64Variant::V2.as_str(), "v2");
        assert_eq!(Amd64Variant::V3.as_str(), "v3");
        assert_eq!(Amd64Variant::V4.as_str(), "v4");
    }

    #[test]
    fn amd64_variant_deserializes_snake_case() {
        // The `snake_case` serde rename is the contract that matters: a
        // `v3` in YAML must parse to the typed variant so a typo fails at
        // parse time instead of rendering an invalid PKGBUILD.
        let v: Amd64Variant = serde_json::from_str("\"v3\"").expect("v3 parses");
        assert_eq!(v, Amd64Variant::V3);
        assert!(
            serde_json::from_str::<Amd64Variant>("\"avx2\"").is_err(),
            "an unknown variant must be rejected at parse time"
        );
    }

    #[test]
    fn skip_alias_disable_round_trips() {
        // `disable:` is the legacy spelling; serde alias must map it onto
        // `skip` so old configs keep working.
        let cfg: AurSourceConfig =
            serde_yaml_ng::from_str("disable: true").expect("legacy disable: parses");
        assert!(matches!(cfg.skip, Some(StringOrBool::Bool(true))));
    }
}
