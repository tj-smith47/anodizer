use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::archives::{ArchiveFileSpec, ExtraFileSpec, TemplatedExtraFile};
use super::build::BuildHooksConfig;
use super::{Amd64Variant, StringOrBool, deserialize_string_or_bool_opt};

// DmgConfig

#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DmgConfig {
    /// Unique identifier for this DMG config.
    pub id: Option<String>,
    /// Build IDs to include. Empty means all builds.
    pub ids: Option<Vec<String>>,
    /// Output DMG filename (supports templates).
    pub name: Option<String>,
    /// Additional files to include in the DMG (glob or {glob, name_template}).
    pub extra_files: Option<Vec<ExtraFileSpec>>,
    /// Extra files whose contents are rendered through the template engine before inclusion.
    /// Unlike `extra_files` which copy as-is, template variables like `{{ Tag }}` are expanded.
    /// Conditional-skip gate.
    pub templated_extra_files: Option<Vec<TemplatedExtraFile>>,
    /// Remove source archives from artifacts, keeping only DMG.
    pub replace: Option<bool>,
    /// Output timestamp for reproducible builds.
    pub mod_timestamp: Option<String>,
    /// Skip this DMG config. Accepts bool or template string.
    #[serde(deserialize_with = "deserialize_string_or_bool_opt", default)]
    pub skip: Option<StringOrBool>,
    /// Which artifact type to package: "binary" (default) or "appbundle".
    #[serde(rename = "use")]
    pub use_: Option<String>,
    /// amd64 microarchitecture variant filter (`v1` / `v2` / `v3` / `v4`),
    /// set via the `amd64_variant:` key. When set, only artifacts with the
    /// matching `amd64_variant` metadata are included. The legacy `goamd64:`
    /// spelling is accepted via serde alias for back-compat with imported
    /// configs. When unset, all amd64 variants are included (no filtering).
    /// Typed as [`Amd64Variant`], so any value outside `v1`..`v4` is
    /// rejected when the config is parsed.
    #[serde(alias = "goamd64")]
    pub amd64_variant: Option<Amd64Variant>,
    /// Template-conditional: skip this DMG config when the gate renders `false`,
    /// `0`, `no` or empty (any letter case). Render failure hard-errors (not silent-skip).
    /// An absent, empty or blank `if:` imposes no gate and always runs; the
    /// falsy test applies to what a non-blank gate renders.
    #[serde(rename = "if")]
    pub if_condition: Option<String>,
    /// Volume label shown in Finder when the image is mounted.
    ///
    /// Supports template variables. Defaults to the project name.
    pub volume_name: Option<String>,
    /// The longest one hdiutil attempt may take, as a duration (`"10m"`,
    /// `"90s"`). A run still going at the limit is killed with its whole
    /// process tree, and the stage fails naming this key. Default: `10m`, about
    /// 16 times what `upx --best --lzma` takes on a 50 MB binary, for a tool
    /// that makes one pass over the artifact, and well under a hosted runner's
    /// job limit.
    /// Zero is refused when the config loads.
    #[serde(default, deserialize_with = "crate::config::deserialize_time_limit")]
    pub timeout: Option<crate::config::HumanDuration>,
}

impl DmgConfig {
    /// The limit one run is held to when `timeout` is unset.
    pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);
}

// MsiConfig

#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct MsiConfig {
    /// Unique identifier for this MSI config.
    pub id: Option<String>,
    /// Build IDs to include. Empty means all builds.
    pub ids: Option<Vec<String>>,
    /// Path to the WiX source file (.wxs). Goes through template engine. Required.
    pub wxs: Option<String>,
    /// Output MSI filename (supports templates).
    pub name: Option<String>,
    /// WiX schema version: v3 or v4 (auto-detected from .wxs if omitted).
    pub version: Option<String>,
    /// Remove source archives from artifacts, keeping only MSI.
    pub replace: Option<bool>,
    /// Output timestamp for reproducible builds.
    pub mod_timestamp: Option<String>,
    /// Skip this MSI config. Accepts bool or template string.
    /// Accepts the legacy `disable:` spelling via serde alias for back-compat
    /// with imported configs.
    #[serde(
        default,
        alias = "disable",
        deserialize_with = "deserialize_string_or_bool_opt"
    )]
    pub skip: Option<StringOrBool>,
    /// amd64 microarchitecture variant filter (`v1` / `v2` / `v3` / `v4`),
    /// set via the `amd64_variant:` key. When set, only artifacts with the
    /// matching `amd64_variant` metadata are included. The legacy `goamd64:`
    /// spelling is accepted via serde alias for back-compat with imported
    /// configs.
    /// Typed as [`Amd64Variant`], so any value outside `v1`..`v4` is
    /// rejected when the config is parsed.
    #[serde(alias = "goamd64")]
    pub amd64_variant: Option<Amd64Variant>,
    /// Additional files available in the WiX build context (simple filenames).
    pub extra_files: Option<Vec<String>>,
    /// WiX extensions to enable (e.g., "WixUIExtension"). Templates allowed.
    pub extensions: Option<Vec<String>>,
    /// Template-conditional: skip this MSI config when the gate renders `false`,
    /// `0`, `no` or empty (any letter case). Render failure hard-errors (not silent-skip).
    /// An absent, empty or blank `if:` imposes no gate and always runs; the
    /// falsy test applies to what a non-blank gate renders.
    #[serde(rename = "if")]
    pub if_condition: Option<String>,
    /// Pre/post MSI-build hooks, under the keys `pre` and `post`. Runs
    /// before / after candle+light for each matched artifact.
    pub hooks: Option<BuildHooksConfig>,
    /// The longest one WiX tool run may take, as a duration (`"10m"`, `"90s"`).
    /// A run still going at the limit is killed with its whole process tree,
    /// and the stage fails naming this key. Default: `10m`, about 16 times what
    /// `upx --best --lzma` takes on a 50 MB binary, for a tool that makes one
    /// pass over the artifact, and well under a hosted runner's job limit.
    /// Zero is refused when the config loads.
    #[serde(default, deserialize_with = "crate::config::deserialize_time_limit")]
    pub timeout: Option<crate::config::HumanDuration>,
}

impl MsiConfig {
    /// The limit one run is held to when `timeout` is unset.
    pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);
}

// PkgConfig (macOS .pkg installer)

#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PkgConfig {
    /// Unique identifier for this PKG config.
    pub id: Option<String>,
    /// Build IDs to include. Empty means all builds.
    pub ids: Option<Vec<String>>,
    /// Package identifier in reverse-domain notation (e.g. com.example.myapp). Required.
    /// Templates allowed (e.g. `com.example.{{ ProjectName }}`).
    pub identifier: Option<String>,
    /// Output PKG filename (supports templates).
    /// Default: `{{ ProjectName }}_{{ Arch }}` (no extension enforced; user controls it).
    pub name: Option<String>,
    /// Installation path. Default: /usr/local/bin. Templates allowed.
    pub install_location: Option<String>,
    /// Path to scripts directory containing preinstall/postinstall scripts. Templates allowed.
    pub scripts: Option<String>,
    /// Additional files to include in the package (glob or {glob, name_template}).
    /// Anodizer-additive.
    pub extra_files: Option<Vec<ExtraFileSpec>>,
    /// Extra files whose contents are rendered through the template engine before inclusion.
    /// Unlike `extra_files` which copy as-is, template variables like `{{ Tag }}` are expanded.
    /// Anodizer-additive.
    pub templated_extra_files: Option<Vec<TemplatedExtraFile>>,
    /// Remove source archives from artifacts, keeping only PKG.
    pub replace: Option<bool>,
    /// Output timestamp for reproducible builds. Templates allowed (e.g. `{{ CommitTimestamp }}`).
    pub mod_timestamp: Option<String>,
    /// Which artifact type to package: "binary" (default) or "appbundle".
    #[serde(rename = "use")]
    pub use_: Option<String>,
    /// Minimum macOS version (e.g. "10.13"). Forwarded to `pkgbuild --min-os-version`.
    pub min_os_version: Option<String>,
    /// Skip this PKG config. Accepts bool or template string.
    /// Accepts the legacy `disable:` spelling via serde alias for back-compat
    /// with imported configs.
    #[serde(
        default,
        alias = "disable",
        deserialize_with = "deserialize_string_or_bool_opt"
    )]
    pub skip: Option<StringOrBool>,
    /// Template-conditional: skip this PKG config when the gate renders `false`,
    /// `0`, `no` or empty (any letter case). Render failure hard-errors (not silent-skip).
    /// An absent, empty or blank `if:` imposes no gate and always runs; the
    /// falsy test applies to what a non-blank gate renders.
    #[serde(rename = "if")]
    pub if_condition: Option<String>,
    /// The longest one pkgbuild run, or one run of a Linux builder tool, may
    /// take, as a duration (`"10m"`, `"90s"`). A run still going at the limit
    /// is killed with its whole process tree, and the stage fails naming this
    /// key. Default: `10m`, about 16 times what `upx --best --lzma` takes on a
    /// 50 MB binary, for a tool that makes one pass over the artifact, and well
    /// under a hosted runner's job limit.
    /// Zero is refused when the config loads.
    #[serde(default, deserialize_with = "crate::config::deserialize_time_limit")]
    pub timeout: Option<crate::config::HumanDuration>,
}

impl PkgConfig {
    /// The limit one run is held to when `timeout` is unset.
    pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);
}

// NsisConfig (Windows NSIS installer)

#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct NsisConfig {
    /// Unique identifier for this NSIS config.
    pub id: Option<String>,
    /// Build IDs to include. Empty means all builds.
    pub ids: Option<Vec<String>>,
    /// Output installer filename (supports templates).
    pub name: Option<String>,
    /// Path to the NSIS script template (.nsi). Goes through template engine.
    pub script: Option<String>,
    /// Additional files to include alongside the installer (glob or {glob, name_template}).
    pub extra_files: Option<Vec<ExtraFileSpec>>,
    /// Extra files whose contents are rendered through the template engine before inclusion.
    /// Unlike `extra_files` which copy as-is, template variables like `{{ Tag }}` are expanded.
    /// Conditional-skip gate.
    pub templated_extra_files: Option<Vec<TemplatedExtraFile>>,
    /// Skip this NSIS config. Accepts bool or template string.
    /// Accepts the legacy `disable:` spelling via serde alias for back-compat
    /// with imported configs.
    #[serde(
        default,
        alias = "disable",
        deserialize_with = "deserialize_string_or_bool_opt"
    )]
    pub skip: Option<StringOrBool>,
    /// amd64 microarchitecture variant filter (`v1` / `v2` / `v3` / `v4`),
    /// set via the `amd64_variant:` key. When set, only artifacts with the
    /// matching `amd64_variant` metadata are included. The legacy `goamd64:`
    /// spelling is accepted via serde alias for back-compat with imported
    /// configs.
    /// Typed as [`Amd64Variant`], so any value outside `v1`..`v4` is
    /// rejected when the config is parsed.
    #[serde(alias = "goamd64")]
    pub amd64_variant: Option<Amd64Variant>,
    /// Remove source archives from artifacts, keeping only the installer.
    pub replace: Option<bool>,
    /// Output timestamp for reproducible builds.
    pub mod_timestamp: Option<String>,
    /// Template-conditional: skip this NSIS config when the gate renders `false`,
    /// `0`, `no` or empty (any letter case). Render failure hard-errors (not silent-skip).
    /// An absent, empty or blank `if:` imposes no gate and always runs; the
    /// falsy test applies to what a non-blank gate renders.
    #[serde(rename = "if")]
    pub if_condition: Option<String>,
    /// The longest one makensis run may take, as a duration (`"10m"`, `"90s"`).
    /// A run still going at the limit is killed with its whole process tree,
    /// and the stage fails naming this key. Default: `10m`, about 16 times what
    /// `upx --best --lzma` takes on a 50 MB binary, for a tool that makes one
    /// pass over the artifact, and well under a hosted runner's job limit.
    /// Zero is refused when the config loads.
    #[serde(default, deserialize_with = "crate::config::deserialize_time_limit")]
    pub timeout: Option<crate::config::HumanDuration>,
}

impl NsisConfig {
    /// The limit one run is held to when `timeout` is unset.
    pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);
}

// AppBundleConfig (macOS .app bundle)

#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AppBundleConfig {
    /// Unique identifier for this app bundle config.
    pub id: Option<String>,
    /// Build IDs to include. Empty means all builds.
    pub ids: Option<Vec<String>>,
    /// Output .app bundle name (supports templates).
    pub name: Option<String>,
    /// Path to .icns icon file for the app bundle (supports templates).
    pub icon: Option<String>,
    /// Bundle identifier in reverse-DNS notation (e.g. `com.example.myapp`). Required.
    ///
    /// Must be set explicitly; there is no default. A missing value is caught at
    /// validation time with an actionable error message.
    pub bundle: Option<String>,
    /// Additional files to include in the bundle (glob strings, or objects
    /// with `src`, `dst`, `info` and `strip_parent` keys).
    pub extra_files: Option<Vec<ArchiveFileSpec>>,
    /// Extra files whose contents are rendered through the template engine before inclusion.
    /// Unlike `extra_files` which copy as-is, template variables like `{{ Tag }}` are expanded.
    /// Conditional-skip gate.
    pub templated_extra_files: Option<Vec<TemplatedExtraFile>>,
    /// Output timestamp for reproducible builds.
    pub mod_timestamp: Option<String>,
    /// Remove source archives from artifacts, keeping only the app bundle.
    ///
    /// Anodizer-additive: `replace:` on `app_bundles`.
    pub replace: Option<bool>,
    /// Minimum macOS version written to `LSMinimumSystemVersion` in `Info.plist`.
    ///
    /// Defaults to `"10.13"` when unset. The same default as `pkgs[].min_os_version`.
    pub min_os_version: Option<String>,
    /// Skip this app bundle config. Accepts bool or template string.
    #[serde(deserialize_with = "deserialize_string_or_bool_opt", default)]
    pub skip: Option<StringOrBool>,
    /// Template-conditional: skip this app bundle config when the gate renders `false`,
    /// `0`, `no` or empty (any letter case). Render failure hard-errors (not silent-skip).
    /// An absent, empty or blank `if:` imposes no gate and always runs; the
    /// falsy test applies to what a non-blank gate renders.
    #[serde(rename = "if")]
    pub if_condition: Option<String>,
}

// FlatpakConfig (Linux Flatpak bundle)

#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct FlatpakConfig {
    /// Unique identifier for this Flatpak config.
    pub id: Option<String>,
    /// Build IDs to include. Empty means all builds.
    pub ids: Option<Vec<String>>,
    /// Output .flatpak filename (supports templates).
    pub name_template: Option<String>,
    /// Flatpak application ID in reverse-DNS notation (e.g. org.example.MyApp). Required.
    pub app_id: Option<String>,
    /// Flatpak runtime (e.g. org.freedesktop.Platform). Required.
    pub runtime: Option<String>,
    /// Flatpak runtime version (e.g. "24.08"). Required.
    pub runtime_version: Option<String>,
    /// Flatpak SDK (e.g. org.freedesktop.Sdk). Required.
    pub sdk: Option<String>,
    /// Command to run inside the Flatpak sandbox. Defaults to first binary name.
    pub command: Option<String>,
    /// Sandbox permissions (e.g. --share=network, --socket=x11).
    pub finish_args: Option<Vec<String>>,
    /// Additional files to include alongside the binary (glob or {glob, name_template}).
    pub extra_files: Option<Vec<ExtraFileSpec>>,
    /// Remove source archives from artifacts, keeping only the Flatpak bundle.
    pub replace: Option<bool>,
    /// Output timestamp for reproducible builds.
    pub mod_timestamp: Option<String>,
    /// Skip this Flatpak config. Accepts bool or template string.
    /// Accepts the legacy `disable:` spelling via serde alias for back-compat.
    #[serde(
        alias = "disable",
        deserialize_with = "deserialize_string_or_bool_opt",
        default
    )]
    pub skip: Option<StringOrBool>,
    /// The longest one flatpak-builder or bundle run may take, as a duration
    /// (`"30m"`, `"90s"`). A run still going at the limit is killed with its
    /// whole process tree, and the stage fails naming this key. Default: `30m`,
    /// since a build can first fetch its runtime and SDK, and well under a
    /// hosted runner's job limit.
    /// Zero is refused when the config loads.
    #[serde(default, deserialize_with = "crate::config::deserialize_time_limit")]
    pub timeout: Option<crate::config::HumanDuration>,
}

impl FlatpakConfig {
    /// The limit one run is held to when `timeout` is unset.
    pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);
}

#[cfg(test)]
mod goamd64_alias_tests {
    use super::*;

    #[test]
    fn dmg_goamd64_alias_parses_into_amd64_variant() {
        let dmg: DmgConfig = serde_yaml_ng::from_str("goamd64: v3").unwrap();
        assert_eq!(dmg.amd64_variant, Some(Amd64Variant::V3));
    }

    #[test]
    fn dmg_canonical_amd64_variant_still_parses() {
        let dmg: DmgConfig = serde_yaml_ng::from_str("amd64_variant: v2").unwrap();
        assert_eq!(dmg.amd64_variant, Some(Amd64Variant::V2));
    }

    #[test]
    fn msi_goamd64_alias_parses_into_amd64_variant() {
        let msi: MsiConfig = serde_yaml_ng::from_str("goamd64: v4").unwrap();
        assert_eq!(msi.amd64_variant, Some(Amd64Variant::V4));
    }

    #[test]
    fn nsis_goamd64_alias_parses_into_amd64_variant() {
        let nsis: NsisConfig = serde_yaml_ng::from_str("goamd64: v1").unwrap();
        assert_eq!(nsis.amd64_variant, Some(Amd64Variant::V1));
    }
}
