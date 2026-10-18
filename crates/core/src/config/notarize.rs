use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    HumanDuration, StringOrBool, deserialize_string_or_bool_opt, evaluate_if_condition,
    is_false_spelling, is_true_spelling,
};

// NotarizeConfig (macOS code signing and notarization)

/// Top-level notarization configuration supporting both cross-platform
/// (`rcodesign`) and native macOS (`codesign` + `xcrun notarytool`) modes.
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct NotarizeConfig {
    /// Skip all notarization. Accepts a bool or a template string; a
    /// template skips when it renders `true` or `1`. When absent,
    /// notarization runs for every entry that is not skipped on its own.
    /// In a config whose crates tag separately a template is read in each
    /// artifact's crate's scope, so `{{ .Version }}` is that crate's version.
    #[serde(deserialize_with = "deserialize_string_or_bool_opt", default)]
    pub skip: Option<StringOrBool>,
    /// Cross-platform signing/notarization (rcodesign-based, works on any OS).
    pub macos: Option<Vec<MacOSSignNotarizeConfig>>,
    /// Native signing/notarization (codesign + xcrun, macOS only).
    pub macos_native: Option<Vec<MacOSNativeSignNotarizeConfig>>,
}

/// Cross-platform macOS signing and notarization via `rcodesign`.
#[derive(Debug, Clone, Serialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct MacOSSignNotarizeConfig {
    /// Build IDs whose darwin binaries and universal binaries this entry
    /// signs. Default: the project name; with no project name, every darwin
    /// binary.
    pub ids: Option<Vec<String>>,
    /// Skip this entry. Accepts a bool or a template string; a template
    /// skips when it renders `true` or `1`. When absent, the entry runs.
    ///
    /// The older `enabled:` key is still accepted and inverted:
    /// `enabled: true` becomes `skip: false`, `enabled: false` becomes
    /// `skip: true`.
    #[serde(deserialize_with = "deserialize_string_or_bool_opt", default)]
    pub skip: Option<StringOrBool>,
    /// Older spelling of `skip:`, inverted: `enabled: true` is
    /// `skip: false` and `enabled: false` is `skip: true`. A template skips
    /// the entry when it renders empty, `false`, `0` or `no`. When both
    /// `enabled` and `skip` are absent, the entry runs.
    // Listed so the generated schema accepts `enabled:`; the deserializer
    // folds it into `skip` and leaves this field empty.
    #[serde(deserialize_with = "deserialize_string_or_bool_opt", default)]
    pub enabled: Option<StringOrBool>,
    /// `true` when [`Self::skip`] holds a templated `enabled:` value that
    /// must be rendered verbatim and have its truthiness NEGATED at
    /// evaluation (a falsy `enabled` → skip). Bool / literal `enabled:`
    /// values are inverted at parse time and leave this `false`. Not part of
    /// the YAML keys; set only by the `enabled:`-alias deserializer.
    #[serde(skip)]
    pub skip_inverts_enabled: bool,
    /// Signing configuration (P12 certificate).
    pub sign: Option<MacOSSignConfig>,
    /// Notarization configuration (App Store Connect API key). Omit for sign-only.
    pub notarize: Option<MacOSNotarizeApiConfig>,
}

/// Wire-format mirror used to accept the `enabled:` field as a
/// deserialize-time alias for the canonical `skip:`. `enabled: true`
/// inverts to `skip: false` (run); `enabled: false` inverts to
/// `skip: true` (skip).
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct MacOSSignNotarizeConfigWire {
    ids: Option<Vec<String>>,
    #[serde(deserialize_with = "deserialize_string_or_bool_opt", default)]
    skip: Option<StringOrBool>,
    #[serde(deserialize_with = "deserialize_string_or_bool_opt", default)]
    enabled: Option<StringOrBool>,
    sign: Option<MacOSSignConfig>,
    notarize: Option<MacOSNotarizeApiConfig>,
}

impl<'de> Deserialize<'de> for MacOSSignNotarizeConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = MacOSSignNotarizeConfigWire::deserialize(deserializer)?;
        let ResolvedSkip {
            skip,
            inverts_enabled,
        } = resolve_skip_with_enabled_alias(wire.skip, wire.enabled)
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            ids: wire.ids,
            skip,
            // `enabled:` is folded into `skip` above; the canonical field is
            // schema-only and always `None` at runtime.
            enabled: None,
            skip_inverts_enabled: inverts_enabled,
            sign: wire.sign,
            notarize: wire.notarize,
        })
    }
}

impl MacOSSignNotarizeConfig {
    /// Whether this entry should be SKIPPED (not signed / notarized).
    ///
    /// Renders the [`Self::skip`] template via `render` and applies the
    /// inversion convention recorded in [`Self::skip_inverts_enabled`]:
    /// when the value came from a templated `enabled:`, the rendered
    /// truthiness is negated (a falsy `enabled` → skip). A render failure is
    /// propagated as `Err` so callers FAIL CLOSED and never run a stage the
    /// operator meant to disable.
    pub fn should_skip(
        &self,
        render: impl Fn(&str) -> anyhow::Result<String>,
    ) -> anyhow::Result<bool> {
        resolve_notarize_skip(&self.skip, self.skip_inverts_enabled, render)
    }
}

/// P12-certificate signing configuration for `rcodesign sign`.
#[derive(Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct MacOSSignConfig {
    /// Path to .p12 certificate file or base64-encoded contents. Templates allowed.
    pub certificate: Option<String>,
    /// Password for the .p12 certificate. Templates allowed.
    pub password: Option<String>,
    /// Path to entitlements XML file. Templates allowed.
    pub entitlements: Option<String>,
    /// RFC-3161 timestamp service URL passed to `rcodesign sign --timestamp-url`.
    /// Defaults to Apple's public timestamp service. Override when running
    /// behind a corporate proxy or when Apple's service is unreachable.
    pub timestamp_url: Option<String>,
    /// The longest one `rcodesign sign` run may take, as a duration (`"10m"`,
    /// `"90s"`). A run still going at the limit is killed with its whole
    /// process tree and the stage fails naming this key; a run killed at the
    /// limit is not tried again. Default: `10m`, a signature and a timestamp
    /// request take seconds. Zero is refused when the config loads.
    #[serde(default, deserialize_with = "crate::config::deserialize_time_limit")]
    pub timeout: Option<HumanDuration>,
}

crate::redact::debug_redacted!(MacOSSignConfig {
    entitlements,
    timestamp_url,
    timeout,
} redact {
    certificate,
    password,
});

impl MacOSSignConfig {
    /// Apple's public RFC-3161 timestamp service. Used so the signature
    /// carries a trusted timestamp independent of the host clock; override via
    /// `notarize.macos[*].sign.timestamp_url` when running behind a corporate
    /// proxy or when Apple's service is unreachable.
    pub const DEFAULT_TIMESTAMP_URL: &'static str = "http://timestamp.apple.com/ts01";

    /// Default limit on one `rcodesign sign` run (10 minutes).
    pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

    /// Resolve the timestamp URL, ignoring whitespace-only overrides and
    /// falling back to [`Self::DEFAULT_TIMESTAMP_URL`].
    pub fn resolved_timestamp_url(&self) -> &str {
        self.timestamp_url
            .as_deref()
            .map(|u| u.trim())
            .filter(|u| !u.is_empty())
            .unwrap_or(Self::DEFAULT_TIMESTAMP_URL)
    }
}

/// App Store Connect API key configuration for `rcodesign notary-submit`.
#[derive(Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct MacOSNotarizeApiConfig {
    /// App Store Connect API key issuer UUID. Templates allowed.
    pub issuer_id: Option<String>,
    /// Path to .p8 key file or base64-encoded contents. Templates allowed.
    pub key: Option<String>,
    /// API key ID. Templates allowed.
    pub key_id: Option<String>,
    /// Timeout for notarization status polling. Humantime-style string
    /// (e.g. `"10m"`, `"15s"`). Default when omitted: `"10m"`, maximum
    /// `"20m"`. The App Store Connect token lifetime is derived from this
    /// value and Apple rejects a token that lives longer, so a larger
    /// timeout fails config validation.
    /// Zero is refused when the config loads.
    #[serde(default, deserialize_with = "crate::config::deserialize_time_limit")]
    pub timeout: Option<HumanDuration>,
    /// Whether to wait for notarization to complete. Default: `false`;
    /// `timeout` applies only while waiting.
    pub wait: Option<bool>,
}

crate::redact::debug_redacted!(MacOSNotarizeApiConfig {
    key_id,
    timeout,
    wait,
} redact {
    issuer_id,
    key,
});

impl MacOSNotarizeApiConfig {
    /// Default notarization wait window (10 minutes).
    pub const DEFAULT_TIMEOUT: &'static str = "10m";

    /// Longest notarization wait window Apple's authentication accepts.
    ///
    /// The App Store Connect token issued for the submission takes its
    /// lifetime from this timeout, and Apple refuses a token that lives
    /// longer, so a bigger value is not a longer wait — it is an
    /// authentication failure whose message says nothing about the timeout.
    pub const MAX_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20 * 60);

    /// Resolve `wait`, falling back to `false` (don't block on notary).
    pub fn resolved_wait(&self) -> bool {
        self.wait.unwrap_or(false)
    }

    /// Resolve `timeout` as a humantime string, falling back to
    /// [`Self::DEFAULT_TIMEOUT`]. Returns an owned `String` because the
    /// stored representation (`HumanDuration`) needs to be re-serialized
    /// when materializing — there's no zero-cost view into it.
    pub fn resolved_timeout(&self) -> String {
        self.timeout
            .map(|d| d.as_humantime_string())
            .unwrap_or_else(|| Self::DEFAULT_TIMEOUT.to_string())
    }
}

/// Artifact-type selector for native macOS notarization. Constrains the YAML
/// `use:` field on `notarize.macos_native` so an unsupported value fails at
/// parse time. Only `dmg` and `pkg` are valid — `notarytool` (the only
/// supported tool) is implicit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MacOSNativeArtifactKind {
    Dmg,
    Pkg,
}

/// Native macOS signing and notarization via `codesign` + `xcrun notarytool`.
#[derive(Debug, Clone, Serialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct MacOSNativeSignNotarizeConfig {
    /// Build IDs whose darwin artifacts this entry signs and notarizes: app
    /// bundles and DMGs with `use: dmg`, PKGs with `use: pkg`. Default: the
    /// project name; with no project name, every matching artifact.
    pub ids: Option<Vec<String>>,
    /// Skip this entry. Accepts a bool or a template string; a template
    /// skips when it renders `true` or `1`. When absent, the entry runs.
    ///
    /// The older `enabled:` key is still accepted and inverted:
    /// `enabled: true` becomes `skip: false`, `enabled: false` becomes
    /// `skip: true`.
    #[serde(deserialize_with = "deserialize_string_or_bool_opt", default)]
    pub skip: Option<StringOrBool>,
    /// Older spelling of `skip:`, inverted: `enabled: true` is
    /// `skip: false` and `enabled: false` is `skip: true`. A template skips
    /// the entry when it renders empty, `false`, `0` or `no`. When both
    /// `enabled` and `skip` are absent, the entry runs.
    // Listed so the generated schema accepts `enabled:`; the deserializer
    // folds it into `skip` and leaves this field empty.
    #[serde(deserialize_with = "deserialize_string_or_bool_opt", default)]
    pub enabled: Option<StringOrBool>,
    /// `true` when [`Self::skip`] holds a templated `enabled:` value to be
    /// rendered verbatim and NEGATED at evaluation. See
    /// [`MacOSSignNotarizeConfig::skip_inverts_enabled`].
    #[serde(skip)]
    pub skip_inverts_enabled: bool,
    /// Artifact type to sign and notarize: `dmg` (default) or `pkg`. Any
    /// other value (`zip`, `app`, …) fails when the config loads.
    #[serde(rename = "use")]
    pub use_: Option<MacOSNativeArtifactKind>,
    /// Native signing configuration (Keychain).
    pub sign: Option<MacOSNativeSignConfig>,
    /// Native notarization configuration (xcrun notarytool).
    pub notarize: Option<MacOSNativeNotarizeConfig>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct MacOSNativeSignNotarizeConfigWire {
    ids: Option<Vec<String>>,
    #[serde(deserialize_with = "deserialize_string_or_bool_opt", default)]
    skip: Option<StringOrBool>,
    #[serde(deserialize_with = "deserialize_string_or_bool_opt", default)]
    enabled: Option<StringOrBool>,
    #[serde(rename = "use")]
    use_: Option<MacOSNativeArtifactKind>,
    sign: Option<MacOSNativeSignConfig>,
    notarize: Option<MacOSNativeNotarizeConfig>,
}

impl<'de> Deserialize<'de> for MacOSNativeSignNotarizeConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = MacOSNativeSignNotarizeConfigWire::deserialize(deserializer)?;
        let ResolvedSkip {
            skip,
            inverts_enabled,
        } = resolve_skip_with_enabled_alias(wire.skip, wire.enabled)
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            ids: wire.ids,
            skip,
            // `enabled:` is folded into `skip` above; schema-only at runtime.
            enabled: None,
            skip_inverts_enabled: inverts_enabled,
            use_: wire.use_,
            sign: wire.sign,
            notarize: wire.notarize,
        })
    }
}

impl MacOSNativeSignNotarizeConfig {
    /// Whether this native entry should be SKIPPED. Mirrors
    /// [`MacOSSignNotarizeConfig::should_skip`]: renders the [`Self::skip`]
    /// template, negates when it came from a templated `enabled:`, and
    /// FAILS CLOSED (propagates `Err`) on a render failure.
    pub fn should_skip(
        &self,
        render: impl Fn(&str) -> anyhow::Result<String>,
    ) -> anyhow::Result<bool> {
        resolve_notarize_skip(&self.skip, self.skip_inverts_enabled, render)
    }
}

/// Resolved per-config skip plus whether its evaluation must invert (the
/// value originated from a templated `enabled:`).
struct ResolvedSkip {
    skip: Option<StringOrBool>,
    /// `true` only when `skip` carries a templated `enabled:` value that
    /// must be rendered verbatim and have its truthiness negated.
    inverts_enabled: bool,
}

/// Fold the `enabled:` alias into anodizer's canonical `skip:`. With
/// neither key set the entry runs. Both keys may be present; if they
/// conflict (e.g. `skip: true` AND `enabled: true`), return a clear error.
///
/// Bool and literal `"true"`/`"false"` `enabled:` values are inverted right
/// here. A *templated* `enabled:` (e.g. `{{ IsSnapshot }}`) cannot be
/// inverted by rewriting the template string — splicing it into a `{% if %}`
/// head yields malformed Tera. Instead the raw template is kept and the
/// returned [`ResolvedSkip::inverts_enabled`] flag tells the evaluator to
/// render it verbatim and negate the result's truthiness.
fn resolve_skip_with_enabled_alias(
    skip: Option<StringOrBool>,
    enabled: Option<StringOrBool>,
) -> Result<ResolvedSkip, String> {
    match (skip, enabled) {
        (Some(s), None) => Ok(ResolvedSkip {
            skip: Some(s),
            inverts_enabled: false,
        }),
        (None, Some(e)) => Ok(invert_enabled(e)),
        (None, None) => Ok(ResolvedSkip {
            skip: None,
            inverts_enabled: false,
        }),
        (Some(s), Some(e)) => {
            // Both spellings present. Allow the case where they agree on
            // intent ("don't run") to be lenient with imported configs;
            // disagreement is a config error. Only comparable when the
            // `enabled:` value resolves to a plain bool — a templated
            // `enabled:` cannot be statically compared to a `skip:` value.
            let resolved = invert_enabled(e);
            if !resolved.inverts_enabled && string_or_bool_eq(&s, resolved.skip.as_ref()) {
                Ok(ResolvedSkip {
                    skip: Some(s),
                    inverts_enabled: false,
                })
            } else {
                Err(format!(
                    "notarize: both `skip:` and `enabled:` are set and disagree (`skip={}` / inverted `enabled={}`); use one or the other",
                    s.as_str(),
                    resolved.skip.as_ref().map_or("unset", StringOrBool::as_str)
                ))
            }
        }
    }
}

/// Invert a single `enabled:` value into a [`ResolvedSkip`].
///
/// `Bool(b)` flips to `Bool(!b)`; literal `true`/`1` and `false`/`0`
/// strings, in any letter case, map to the inverse bool; any other string is
/// treated as a template, kept verbatim with `inverts_enabled = true` so the
/// evaluator renders it on its own and negates the rendered truthiness (no
/// `{{ }}` is ever spliced into a condition head).
fn invert_enabled(v: StringOrBool) -> ResolvedSkip {
    match v {
        StringOrBool::Bool(b) => ResolvedSkip {
            skip: Some(StringOrBool::Bool(!b)),
            inverts_enabled: false,
        },
        StringOrBool::String(s) if is_true_spelling(&s) => ResolvedSkip {
            skip: Some(StringOrBool::Bool(false)),
            inverts_enabled: false,
        },
        StringOrBool::String(s) if is_false_spelling(&s) => ResolvedSkip {
            skip: Some(StringOrBool::Bool(true)),
            inverts_enabled: false,
        },
        StringOrBool::String(s) => ResolvedSkip {
            skip: Some(StringOrBool::String(s)),
            inverts_enabled: true,
        },
    }
}

/// Resolve a per-config notarize `skip` to a "should skip" bool.
///
/// A `Bool` short-circuits without rendering. A template renders first, then:
///
/// - **direct `skip:`** (`inverts_enabled == false`) → skip when the rendered
///   value is `true` or `1`, trimmed and in any letter case
///   ([`StringOrBool::try_evaluates_to_true`]); any other render runs. This
///   keeps notarize's `skip:` evaluation identical to `should_skip_upload`
///   and every other publisher gate.
/// - **inverted `enabled:`** (`inverts_enabled == true`) → the value is a
///   templated `enabled:` kept verbatim; skip when its render is empty or
///   `false`, `0` or `no`, trimmed and in any letter case (the `if:` reading,
///   [`evaluate_if_condition`]). Any other render enables, so an
///   `enabled: "{{ … }}"` rendering to `yes`, `on` or `1` runs.
///
/// A render failure propagates as `Err` — callers FAIL CLOSED (treat the
/// entry as skipped), so a stage the operator meant to disable is never
/// signed or notarized.
fn resolve_notarize_skip(
    skip: &Option<StringOrBool>,
    inverts_enabled: bool,
    render: impl Fn(&str) -> anyhow::Result<String>,
) -> anyhow::Result<bool> {
    let Some(value) = skip else {
        return Ok(false);
    };
    if inverts_enabled {
        // Inverted `enabled:`: skip when the enabled expression is falsy.
        // `evaluate_if_condition` returns `true` (proceed/enabled) for any
        // non-falsy render and `Err` on render failure — negate to get
        // "should skip".
        let enabled = evaluate_if_condition(Some(value.as_str()), "notarize: enabled", render)?;
        Ok(!enabled)
    } else {
        // Direct `skip:`: sibling truthy semantics (`"true"`/`"1"` skip).
        value.try_evaluates_to_true(render)
    }
}

fn string_or_bool_eq(a: &StringOrBool, b: Option<&StringOrBool>) -> bool {
    match (a, b) {
        (StringOrBool::Bool(a), Some(StringOrBool::Bool(b))) => a == b,
        (StringOrBool::String(a), Some(StringOrBool::String(b))) => a == b,
        _ => false,
    }
}

impl MacOSNativeSignNotarizeConfig {
    /// Default `use:` selector. Anodizer-original — no native
    /// notarize. DMG is the canonical signed-app distribution format
    /// for macOS releases; PKG opt-in handles installers.
    pub const DEFAULT_USE: MacOSNativeArtifactKind = MacOSNativeArtifactKind::Dmg;

    /// Resolve the `use:` selector, falling back to [`Self::DEFAULT_USE`].
    pub fn resolved_use(&self) -> MacOSNativeArtifactKind {
        self.use_.unwrap_or(Self::DEFAULT_USE)
    }
}

/// Keychain-based signing configuration for native `codesign`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct MacOSNativeSignConfig {
    /// Keychain identity (e.g., "Developer ID Application: Name"). Templates allowed.
    pub identity: Option<String>,
    /// Path to Keychain file. Templates allowed.
    pub keychain: Option<String>,
    /// Options to pass to codesign (e.g., ["runtime"]). Only used for DMGs.
    pub options: Option<Vec<String>>,
    /// Path to entitlements XML file. Only used for DMGs. Templates allowed.
    pub entitlements: Option<String>,
    /// The longest one `codesign` (DMG mode) or `productsign` (PKG mode) run
    /// may take, as a duration (`"10m"`, `"90s"`). A run still going at the
    /// limit is killed with its whole process tree and the stage fails naming
    /// this key. Default: `10m`, a signature and a timestamp request take
    /// seconds. Zero is refused when the config loads.
    #[serde(default, deserialize_with = "crate::config::deserialize_time_limit")]
    pub timeout: Option<HumanDuration>,
}

impl MacOSNativeSignConfig {
    /// Default limit on one `codesign` or `productsign` run (10 minutes).
    pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);
}

/// Native notarization configuration for `xcrun notarytool`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct MacOSNativeNotarizeConfig {
    /// Notarytool stored credentials profile name. Templates allowed.
    pub profile_name: Option<String>,
    /// Whether to wait for notarization to complete and staple the
    /// ticket. Default: `false`.
    pub wait: Option<bool>,
    /// Timeout for `xcrun notarytool submit --timeout`. Humantime-style
    /// string (e.g. `"10m"`, `"15s"`, `"1h"`). Default: `"10m"`. It is also
    /// the longest one `xcrun stapler staple` run may take: a run still going
    /// at the limit is killed with its whole process tree and the stage fails
    /// naming this key.
    /// Zero is refused when the config loads.
    #[serde(default, deserialize_with = "crate::config::deserialize_time_limit")]
    pub timeout: Option<HumanDuration>,
}

impl MacOSNativeNotarizeConfig {
    /// Default notarization wait window. Aligns with the cross-platform
    /// rcodesign path (a 10-minute wait window).
    pub const DEFAULT_TIMEOUT: &'static str = "10m";

    /// Default limit on one `xcrun stapler staple` run: [`Self::DEFAULT_TIMEOUT`]
    /// as a duration.
    pub const DEFAULT_STAPLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

    /// Resolve `wait`, falling back to `false`. The native xcrun path
    /// prints a "submit only" message and does not poll when `wait`
    /// is false; this accessor holds that fallback in one place.
    pub fn resolved_wait(&self) -> bool {
        self.wait.unwrap_or(false)
    }

    /// Resolve `timeout` as a humantime string, falling back to
    /// [`Self::DEFAULT_TIMEOUT`].
    pub fn resolved_timeout(&self) -> String {
        self.timeout
            .map(|d| d.as_humantime_string())
            .unwrap_or_else(|| Self::DEFAULT_TIMEOUT.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_staple_default_is_the_notarize_default() {
        assert_eq!(
            crate::config::parse_time_limit(MacOSNativeNotarizeConfig::DEFAULT_TIMEOUT),
            Ok(MacOSNativeNotarizeConfig::DEFAULT_STAPLE_TIMEOUT)
        );
    }

    // Renders a template to itself (Tera would leave literals unchanged); used
    // to drive `should_skip` without a real engine.
    fn identity(s: &str) -> anyhow::Result<String> {
        Ok(s.to_string())
    }

    fn parse(yaml: &str) -> MacOSSignNotarizeConfig {
        serde_yaml_ng::from_str(yaml).expect("notarize config should parse")
    }

    // direct `skip:` semantics

    #[test]
    fn should_skip_direct_bool_short_circuits() {
        // Bool skip never renders; a panicking closure proves it.
        assert!(
            parse("skip: true")
                .should_skip(|_| panic!("render must not run for a bool skip"))
                .unwrap()
        );
        assert!(
            !parse("skip: false")
                .should_skip(|_| unreachable!())
                .unwrap()
        );
    }

    #[test]
    fn should_skip_missing_is_false() {
        // No `skip:`/`enabled:` at all → run (don't skip).
        assert!(
            !parse("sign:\n  certificate: c")
                .should_skip(identity)
                .unwrap()
        );
    }

    #[test]
    fn should_skip_direct_template_uses_truthy_semantics() {
        // Direct `skip:` uses `try_evaluates_to_true` — only "true"/"1" skip.
        let cfg = parse("skip: \"{{ flag }}\"");
        assert!(cfg.should_skip(|_| Ok("true".to_string())).unwrap());
        assert!(cfg.should_skip(|_| Ok("1".to_string())).unwrap());
        assert!(!cfg.should_skip(|_| Ok("no".to_string())).unwrap());
    }

    #[test]
    fn should_skip_fails_closed_on_render_error() {
        // A render failure must propagate as Err so callers treat the entry as
        // undecided rather than silently signing.
        let cfg = parse("skip: \"{{ broken\"");
        assert!(cfg.should_skip(|_| anyhow::bail!("render boom")).is_err());
    }

    // `enabled:` alias inversion

    #[test]
    fn enabled_bool_inverts_to_skip_and_evaluates() {
        // `enabled: false` → skip:true (don't run).
        assert!(parse("enabled: false").should_skip(identity).unwrap());
        // `enabled: true` → skip:false (run).
        assert!(!parse("enabled: true").should_skip(identity).unwrap());
    }

    #[test]
    fn templated_enabled_sets_inversion_flag_and_negates() {
        // A non-literal `enabled:` template is kept verbatim with the inversion
        // flag set (no `{{ }}` spliced into a condition head).
        let cfg = parse("enabled: \"{{ e }}\"");
        assert!(
            cfg.skip_inverts_enabled,
            "templated enabled must set the inversion flag"
        );
        // enabled renders truthy → run (should_skip false).
        assert!(!cfg.should_skip(|_| Ok("yes".to_string())).unwrap());
        // enabled renders falsy → skip. The wider falsy set applies here.
        assert!(cfg.should_skip(|_| Ok("false".to_string())).unwrap());
        // Empty render is also falsy → skip.
        assert!(cfg.should_skip(|_| Ok(String::new())).unwrap());
    }

    #[test]
    fn literal_enabled_string_inverts_without_flag() {
        // Literal "true"/"false" strings invert at parse time — no runtime flag.
        let run = parse("enabled: \"true\"");
        assert!(!run.skip_inverts_enabled);
        assert!(
            !run.should_skip(|_| panic!("literal enabled must not render"))
                .unwrap()
        );
        let skip = parse("enabled: \"false\"");
        assert!(skip.should_skip(|_| unreachable!()).unwrap());
    }

    /// A literal `enabled:` string reads `true` / `1` and `false` / `0` in
    /// any letter case, inverted without rendering.
    #[test]
    fn literal_enabled_string_reads_any_case_of_true_false_1_and_0() {
        for (value, skip) in [("TRUE", false), ("1", false), ("False", true), ("0", true)] {
            let cfg = parse(&format!("enabled: \"{value}\""));
            assert!(!cfg.skip_inverts_enabled, "{value:?}");
            assert_eq!(
                cfg.should_skip(|_| panic!("literal enabled must not render"))
                    .unwrap(),
                skip,
                "{value:?}"
            );
        }
    }

    // skip/enabled conflict resolution

    #[test]
    fn both_skip_and_enabled_agreeing_is_accepted() {
        // skip:true and enabled:false both say "don't run" — lenient accept.
        let cfg = parse("skip: true\nenabled: false");
        assert_eq!(cfg.skip, Some(StringOrBool::Bool(true)));
    }

    #[test]
    fn both_skip_and_enabled_disagreeing_is_rejected() {
        // skip:true and enabled:true disagree (skip vs run) — config error.
        let r: Result<MacOSSignNotarizeConfig, _> =
            serde_yaml_ng::from_str("skip: true\nenabled: true");
        let err = r.unwrap_err().to_string();
        assert!(
            err.contains("disagree"),
            "expected disagree error, got: {err}"
        );
    }

    // native config mirrors the same behavior

    #[test]
    fn native_should_skip_mirrors_cross_platform() {
        let cfg: MacOSNativeSignNotarizeConfig = serde_yaml_ng::from_str("enabled: false").unwrap();
        assert!(cfg.should_skip(identity).unwrap());
        let run: MacOSNativeSignNotarizeConfig = serde_yaml_ng::from_str("skip: false").unwrap();
        assert!(!run.should_skip(identity).unwrap());
    }
}
