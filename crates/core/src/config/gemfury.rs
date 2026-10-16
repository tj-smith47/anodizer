use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{StringOrBool, deserialize_string_or_bool_opt};

// GemFury publisher config
//
// The `gemfury:` publisher block.
// Each entry pushes deb / rpm / apk artifacts to `https://push.fury.io/<account>`.
//
// The legacy `furies:` spelling is accepted via a top-level
// `#[serde(alias = "furies")]` on [`crate::config::Config::gemfury`]; a
// one-time deprecation warning is emitted by
// [`crate::config::warn_on_legacy_furies_alias`].

/// Gemfury package registry publisher configuration.
///
/// Pushes deb / rpm / apk artifacts to `https://push.fury.io/<account>`.
/// Authenticates via HTTP Basic auth using the push token as the username
/// (empty password) — the conventional Fury push form.
#[derive(Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct GemFuryConfig {
    /// Unique identifier for selecting this entry from the CLI (`--id=...`).
    pub id: Option<String>,

    /// Build IDs filter: only include artifacts whose archive `id` is in this list.
    pub ids: Option<Vec<String>>,

    /// Glob patterns matched against each artifact's file name; anodizer drops
    /// any artifact whose name matches at least one glob from THIS Gemfury
    /// target only. Use it to keep heavy sidecars off the account while
    /// packages still upload. Composes with `ids:` and the format filter (all
    /// filters apply). Unset or empty keeps everything.
    ///
    /// ```yaml
    /// gemfury:
    ///   - account: my-account
    ///     exclude: ["*.sha256", "*.sig", "*.cdx.json"]
    /// ```
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<Vec<String>>,

    /// Gemfury account name. Required; rendered through the template engine
    /// so `account: "{{ Env.MY_FURY_ACCOUNT }}"` works.
    pub account: Option<String>,

    /// Push token used as the HTTP Basic auth username (empty password).
    /// When unset, the env var named by `secret_name` (default `FURY_PUSH_TOKEN`)
    /// is consulted at publish time. NEVER logged.
    pub token: Option<String>,

    /// Environment variable name carrying the push token. Default
    /// `FURY_PUSH_TOKEN`. The actual token VALUE is read from this env var at
    /// publish/rollback time.
    pub secret_name: Option<String>,

    /// Optional API token used by rollback to issue `DELETE
    /// /<account>/packages/<name>/versions/<version>`. When unset,
    /// the env var named by `api_secret_name` (default `FURY_API_TOKEN`)
    /// is consulted at rollback time. If both are absent at rollback time,
    /// the publisher falls back to a manual-cleanup warn.
    pub api_token: Option<String>,

    /// Environment variable name carrying the API (delete) token. Default
    /// `FURY_API_TOKEN`.
    pub api_secret_name: Option<String>,

    /// Package format filter: only push artifacts matching these formats.
    /// Defaults to `["apk", "deb", "rpm"]`.
    pub formats: Option<Vec<String>>,

    /// Template-conditional skip: skip this publisher entry when the
    /// value is, or a template renders, `true` or `1` (any letter case). Accepts bool or template string.
    /// Accepts the legacy `disable:` spelling via serde alias for back-compat
    /// with imported `gemfury[].disable:` configs.
    #[serde(
        deserialize_with = "deserialize_string_or_bool_opt",
        alias = "disable",
        default
    )]
    pub skip: Option<StringOrBool>,

    /// Override whether this publisher failing should fail the overall release.
    ///
    /// Default: `true` — Gemfury is a Manager-group publisher (mutable but
    /// reversible via the delete API), so a failed publish aborts by default
    /// to avoid surprising the operator with a half-released version. Set to
    /// `false` to log failures but continue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,

    /// Template-conditional gate: when the rendered result is falsy
    /// (`"false"` / `"0"` / `"no"` / empty), the Gemfury publisher entry is
    /// skipped. Render failure hard-errors. Exposes the `gemfury[].if:`
    /// conditional gate; distinct from `skip:` (which expresses "always
    /// skip") and provides config-import parity.
    /// An absent, empty or blank `if:` imposes no gate and always runs; the
    /// falsy test applies to what a non-blank gate renders.
    #[serde(rename = "if")]
    pub if_condition: Option<String>,
    /// When `true`, a triggered rollback leaves this publisher's work in
    /// place and does not try to undo it. Default `false`.
    pub retain_on_rollback: Option<bool>,
}

crate::redact::debug_redacted!(GemFuryConfig {
    id,
    ids,
    exclude,
    account,
    formats,
    skip,
    required,
    if_condition,
    retain_on_rollback,
} redact {
    api_secret_name,
    api_token,
    secret_name,
    token,
});
