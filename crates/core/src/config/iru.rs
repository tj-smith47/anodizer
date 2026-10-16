use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use super::{StringOrBool, deserialize_string_or_bool_opt};

/// Iru (formerly Kandji) Custom App publisher configuration.
///
/// Uploads each selected macOS artifact (`.pkg`, `.dmg` or `.zip`) to an Iru
/// library as a Custom App: the file goes to the pre-signed S3 location Iru
/// hands out, then a Custom App library item is created, or the one named by
/// `library_item_id` is updated to point at the new file.
///
/// ```yaml
/// iru:
///   url: "https://acme.api.kandji.io"
///   name: "MyApp {{ Version }}"
///   ids: [macos-pkg]
/// ```
#[derive(Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct IruConfig {
    /// Iru API base URL, e.g. `https://acme.api.kandji.io` (US) or
    /// `https://acme.api.eu.kandji.io` (EU). Templated; a trailing `/` is
    /// removed. Unset or empty leaves the publisher off.
    pub url: Option<String>,

    /// Name of the Custom App in the library. Rendered once per artifact, so
    /// `{{ Os }}`, `{{ Arch }}` and `{{ ArtifactName }}` are available; each
    /// artifact in create mode becomes its own Custom App, so the name should
    /// differ per artifact when more than one matches. Default: the project
    /// name. On update the name is sent only when this field is set.
    pub name: Option<String>,

    /// Artifact ids to publish. Default: every macOS archive, binary,
    /// universal binary, disk image and installer package.
    pub ids: Option<Vec<String>>,

    /// Iru API token. Templated. Default: the `IRU_API_TOKEN` environment
    /// variable. A value that renders blank counts as unset.
    pub api_token: Option<String>,

    /// ID of an existing Custom App library item to update instead of
    /// creating a new one on every release. Templated. A Custom App holds a
    /// single file, so exactly one artifact must match when this is set.
    pub library_item_id: Option<String>,

    /// How the file is installed: `package` (`.pkg`), `zip` (`.zip`) or
    /// `image` (`.dmg`). When creating and unset, it is derived from each
    /// artifact's extension. When updating and unset, it is not sent and the
    /// library item keeps its type.
    pub install_type: Option<IruInstallType>,

    /// Installation enforcement: `install_once`, `continuously_enforce` or
    /// `no_enforcement`. Default when creating: `install_once`. When
    /// updating and unset, it is not sent.
    pub install_enforcement: Option<IruInstallEnforcement>,

    /// Path a zip file is extracted to, e.g. `/Applications`. Required when
    /// the install type is `zip`, and only allowed with it. An empty value is
    /// sent as empty, which clears it on the library item.
    pub unzip_location: Option<String>,

    /// Audit script, sent as written. Required when `install_enforcement` is
    /// `continuously_enforce`, and only allowed with it. An empty value clears
    /// it on the library item.
    pub audit_script: Option<String>,

    /// Script run before the install, sent as written. An empty value clears
    /// it on the library item.
    pub preinstall_script: Option<String>,

    /// Script run after the install, sent as written. An empty value clears
    /// it on the library item.
    pub postinstall_script: Option<String>,

    /// Whether the app is shown in Self Service. Required to be `true` when
    /// `install_enforcement` is `no_enforcement`. Unset is not sent.
    pub show_in_self_service: Option<bool>,

    /// Self Service category ID. Templated. Required when
    /// `show_in_self_service` is `true`, and only allowed with it.
    pub self_service_category_id: Option<String>,

    /// Whether the app is flagged as recommended in Self Service. Requires
    /// `show_in_self_service: true`. Unset is not sent.
    pub self_service_recommended: Option<bool>,

    /// Whether the Custom App is active and installable. Unset is not sent.
    pub active: Option<bool>,

    /// Whether the device restarts after a successful install. Unset is not
    /// sent.
    pub restart: Option<bool>,

    /// Skip this publisher when the value is, or a Tera template renders,
    /// `true` or `1` (any letter case); `false`, `0` or empty runs it (e.g.
    /// `"{{ if .IsSnapshot }}true{{ endif }}"`). Accepts the legacy
    /// `disable:` spelling.
    #[serde(
        default,
        alias = "disable",
        deserialize_with = "deserialize_string_or_bool_opt"
    )]
    pub skip: Option<StringOrBool>,

    /// Template-conditional gate: when the rendered result is falsy
    /// (`"false"` / `"0"` / `"no"` / empty), the Iru publisher is skipped.
    /// Render failure hard-errors.
    /// An absent, empty or blank `if:` imposes no gate and always runs; the
    /// falsy test applies to what a non-blank gate renders.
    #[serde(rename = "if")]
    pub if_condition: Option<String>,

    /// Override whether this publisher failing should fail the overall
    /// release.
    ///
    /// Default: `true` — a failed upload fails the release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,

    /// When `true`, a triggered rollback leaves this publisher's work in
    /// place and does not try to undo it. Default `false`.
    pub retain_on_rollback: Option<bool>,
}

crate::redact::debug_redacted!(IruConfig {
    url,
    name,
    ids,
    library_item_id,
    install_type,
    install_enforcement,
    unzip_location,
    audit_script,
    preinstall_script,
    postinstall_script,
    show_in_self_service,
    self_service_category_id,
    self_service_recommended,
    active,
    restart,
    skip,
    if_condition,
    required,
    retain_on_rollback,
} redact {
    api_token,
});

/// Install type of an Iru Custom App.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IruInstallType {
    /// An installer package (`.pkg`).
    Package,
    /// A zip archive (`.zip`), extracted to `unzip_location`.
    Zip,
    /// A disk image (`.dmg`).
    Image,
}

impl IruInstallType {
    /// Every install type, in the order the extensions are listed.
    pub const ALL: [IruInstallType; 3] = [Self::Image, Self::Package, Self::Zip];

    /// The value Iru's API takes.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Package => "package",
            Self::Zip => "zip",
            Self::Image => "image",
        }
    }

    /// The file extension Iru accepts for this type.
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Package => ".pkg",
            Self::Zip => ".zip",
            Self::Image => ".dmg",
        }
    }

    /// The type whose extension a file name ends with, ignoring case.
    pub fn from_file_name(name: &str) -> Option<Self> {
        let lower = name.to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|t| lower.ends_with(t.extension()))
    }
}

impl std::fmt::Display for IruInstallType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for IruInstallType {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        Self::ALL
            .into_iter()
            .find(|t| t.as_str() == raw)
            .ok_or_else(|| serde::de::Error::custom(format!("invalid install_type: {raw}")))
    }
}

/// Installation enforcement of an Iru Custom App.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IruInstallEnforcement {
    /// Install once.
    InstallOnce,
    /// Install, and reinstall whenever `audit_script` fails.
    ContinuouslyEnforce,
    /// Offer the app in Self Service only.
    NoEnforcement,
}

impl IruInstallEnforcement {
    const ALL: [IruInstallEnforcement; 3] = [
        Self::InstallOnce,
        Self::ContinuouslyEnforce,
        Self::NoEnforcement,
    ];

    /// The value Iru's API takes.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InstallOnce => "install_once",
            Self::ContinuouslyEnforce => "continuously_enforce",
            Self::NoEnforcement => "no_enforcement",
        }
    }
}

impl std::fmt::Display for IruInstallEnforcement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for IruInstallEnforcement {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        Self::ALL
            .into_iter()
            .find(|t| t.as_str() == raw)
            .ok_or_else(|| serde::de::Error::custom(format!("invalid install_enforcement: {raw}")))
    }
}

impl IruConfig {
    /// `true` when `library_item_id` names no item, so a run creates one.
    pub fn creates(&self) -> bool {
        self.library_item_id.as_deref().unwrap_or("").is_empty()
    }
}

/// Check the field combinations Iru's API requires, before anything is
/// uploaded.
///
/// `creating` is whether the run creates a library item. `install_type` is
/// the type the item ends up with when it is known: the configured one, or,
/// when creating, the one derived from the artifact. A rule applies only
/// when every value it reads is known: a field is known when it is set, and
/// when creating, where leaving it out means empty or `false`. On update an
/// unset field keeps the library item's value, which is not known here.
pub fn validate_iru(
    cfg: &IruConfig,
    creating: bool,
    install_type: Option<IruInstallType>,
) -> Result<(), String> {
    fn known_str(v: Option<&String>, creating: bool) -> Option<&str> {
        match v {
            Some(s) => Some(s.as_str()),
            None if creating => Some(""),
            None => None,
        }
    }
    fn known_bool(v: Option<bool>, creating: bool) -> Option<bool> {
        v.or(creating.then_some(false))
    }
    let enforcement = cfg
        .install_enforcement
        .or(creating.then_some(IruInstallEnforcement::InstallOnce));
    let unzip = known_str(cfg.unzip_location.as_ref(), creating);
    let audit = known_str(cfg.audit_script.as_ref(), creating);
    let category = known_str(cfg.self_service_category_id.as_ref(), creating);
    let self_service = known_bool(cfg.show_in_self_service, creating);
    let recommended = known_bool(cfg.self_service_recommended, creating);

    if let (Some(unzip), Some(t)) = (unzip, install_type) {
        if t == IruInstallType::Zip && unzip.is_empty() {
            return Err("install_type is zip, but unzip_location is not set".into());
        }
        if t != IruInstallType::Zip && !unzip.is_empty() {
            return Err(format!(
                "unzip_location is set, but install_type is {t} instead of zip"
            ));
        }
    }
    if let (Some(audit), Some(e)) = (audit, enforcement) {
        if e == IruInstallEnforcement::ContinuouslyEnforce && audit.is_empty() {
            return Err(
                "install_enforcement is continuously_enforce, but audit_script is not set".into(),
            );
        }
        if e != IruInstallEnforcement::ContinuouslyEnforce && !audit.is_empty() {
            return Err(format!(
                "audit_script is set, but install_enforcement is {e} instead of continuously_enforce"
            ));
        }
    }
    if enforcement == Some(IruInstallEnforcement::NoEnforcement) && self_service == Some(false) {
        return Err(
            "install_enforcement is no_enforcement, but show_in_self_service is not enabled".into(),
        );
    }
    if recommended == Some(true) && self_service == Some(false) {
        return Err(
            "self_service_recommended is enabled, but show_in_self_service is not enabled".into(),
        );
    }
    if let (Some(category), Some(shown)) = (category, self_service) {
        if shown && category.is_empty() {
            return Err(
                "show_in_self_service is enabled, but self_service_category_id is not set".into(),
            );
        }
        if !shown && !category.is_empty() {
            return Err(
                "self_service_category_id is set, but show_in_self_service is not enabled".into(),
            );
        }
    }
    Ok(())
}

/// Load-time check of the `iru:` block: the field rules that hold for every
/// artifact. When creating with `install_type` unset, the type is derived per
/// artifact at publish time, so the rules that read it wait until then.
///
/// The check runs only on a block that is on: `url` set, `skip` a plain
/// `false` or unset, and no `if` gate. A `skip` template, an `if` gate and a
/// templated `self_service_category_id` are known only once rendered, so
/// such a block is checked at publish time, after the gate and the render.
pub fn validate_iru_config(config: &super::Config) -> anyhow::Result<()> {
    let cfg = &config.iru;
    if cfg.url.as_deref().unwrap_or("").trim().is_empty()
        || cfg
            .skip
            .as_ref()
            .is_some_and(|s| s.is_template() || s.as_bool())
        || super::active_if_gate(cfg.if_condition.as_deref()).is_some()
        || cfg
            .self_service_category_id
            .as_deref()
            .is_some_and(|c| c.contains('{'))
    {
        return Ok(());
    }
    validate_iru(cfg, cfg.creates(), cfg.install_type).map_err(|e| anyhow::anyhow!("iru: {e}"))
}

#[cfg(test)]
mod tests;
