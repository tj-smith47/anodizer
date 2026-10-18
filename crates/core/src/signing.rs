//! Sign / docker-sign config types.
//!
//! Lifted out of the monolithic `crate::config` module. The historical
//! `anodizer_core::config::{SignConfig, DockerSignConfig}` import path
//! is preserved by re-exports at the bottom of `config.rs`.
//!
//! ## Default-resolution policy
//!
//! Both [`SignConfig`] and [`DockerSignConfig`] keep their fields as
//! `Option<T>` so the schema can distinguish "user set this explicitly"
//! from "user left it default" (preserves YAML round-trip identity and
//! lets a future override-resolution step inject values without losing
//! provenance). Stages MUST read defaults through the `resolved_*()`
//! accessors below — no inline `unwrap_or_else(|| "cosign".to_string())`
//! at call sites — so the answer to "what's the default?" lives in one
//! place per stage and a future default change (or override resolution)
//! ends up in one place too. This is the lazy-vs-eager defaults policy
//! anodizer uses across stage configs; precedent commit `ff3be47`
//! (stage-checksum).

use crate::config::{StringOrBool, deserialize_string_or_bool_opt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SignConfig {
    /// Unique identifier for this sign config. The entry's log lines and
    /// skip records name it `sign[<id>]` (`binary-sign[<id>]`), or by its
    /// position (`sign[0]`) when `id` is unset, so an id of digits only is
    /// refused.
    pub id: Option<String>,
    /// Artifact types to sign: "none" (default), "all", "any", "archive",
    /// "binary", "checksum", "package", "installer", "diskimage",
    /// "macos_package", "snap", "source", "sbom" or "windows". `none` skips
    /// only this entry; a failing sibling entry still fails the stage.
    pub artifacts: Option<String>,
    /// Signing command to invoke (default: "cosign" or "gpg").
    pub cmd: Option<String>,
    /// Arguments passed to the signing command (supports templates with ${artifact} and ${signature}).
    pub args: Option<Vec<String>>,
    /// Signature output filename template (supports templates).
    pub signature: Option<String>,
    /// `binary_signs:` only — override the release-asset name a binary
    /// signature uploads under.
    ///
    /// Renders the asset's BASE name; the suffix the `signature:` /
    /// `certificate:` template appended to the binary's own file name still
    /// carries over, so one template names both assets
    /// (`app-1.0.0-linux-amd64` → `app-1.0.0-linux-amd64.sig` and
    /// `app-1.0.0-linux-amd64.pem`). Rendered in the same per-target scope an
    /// archive `name_template` renders under (`Os`, `Arch`, `Target`, the
    /// micro-architecture variants, `CrateName`, `Binary`).
    ///
    /// ```yaml
    /// binary_signs:
    ///   - artifacts: binary
    ///     asset_name_template: "{{ Binary }}-{{ Version }}-{{ Target }}"
    /// ```
    ///
    /// Unset, the name is derived from the crate's `archives:` config — see
    /// the signing docs.
    pub asset_name_template: Option<String>,
    /// Content written to the signing command's stdin (e.g. a passphrase),
    /// rendered as a template (`{{ Env.GPG_PASSPHRASE }}`). The rendered
    /// value is a credential: leading and trailing whitespace is removed,
    /// and a template that does not render is an error naming
    /// `signs[<id or index>].stdin` without the template's text.
    pub stdin: Option<String>,
    /// Path to a file whose content is written to the signing command's stdin.
    pub stdin_file: Option<String>,
    /// Build IDs filter: only sign artifacts from builds whose `id` is in this list.
    pub ids: Option<Vec<String>>,
    /// Environment variables passed to the signing command.
    #[serde(default)]
    pub env: Option<Vec<String>>,
    /// Certificate file to embed in the signature (Cosign bundle signing).
    pub certificate: Option<String>,
    /// Capture and log stdout/stderr of the signing command.
    /// Accepts bool or template string (e.g., "{{ IsSnapshot }}").
    #[serde(deserialize_with = "deserialize_string_or_bool_opt", default)]
    pub output: Option<StringOrBool>,
    /// Authenticode (Windows PE/MSI) signing backend. When set, this sign
    /// config signs Windows artifacts in place via osslsigncode (Linux/cross)
    /// or signtool (Windows), and no detached cosign/gpg signature is
    /// written. The signing command, argv, timestamp URL, and artifact
    /// selector are all derived; supply only the cert (a secret).
    pub authenticode: Option<AuthenticodeConfig>,
    /// Post-sign verification knobs. Verification is ON by default wherever
    /// its inputs are derivable (keyed cosign, keyless cosign on GitHub
    /// Actions, gpg); set `verify: { enabled: false }` to disable, or supply
    /// the keyless certificate identity / issuer when they cannot be derived
    /// from the environment.
    pub verify: Option<SignVerifyConfig>,
    /// Template-conditional: skip this sign config when the gate renders `false`,
    /// `0`, `no` or empty (any letter case).
    /// An absent, empty or blank `if:` imposes no gate and always runs; the
    /// falsy test applies to what a non-blank gate renders.
    #[serde(rename = "if")]
    pub if_condition: Option<String>,
    /// The longest one signer run may take, as a duration (`"10m"`, `"90s"`). A
    /// run still going at the limit is killed with its whole process tree, and
    /// the stage fails naming this key. Default: `10m`, a signer runs in
    /// seconds and a keyless one also waits on its transparency log; a
    /// passphrase prompt on the terminal of an interactive run is not bounded,
    /// except where `CI` is `true` or `1`.
    /// A cosign run killed at the limit is not tried again. Zero is refused
    /// when the config loads.
    #[serde(default, deserialize_with = "crate::config::deserialize_time_limit")]
    pub timeout: Option<crate::config::HumanDuration>,
}

impl SignConfig {
    /// The limit one run is held to when `timeout` is unset.
    pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);
}

crate::redact::debug_redacted!(SignConfig {
    id,
    timeout,
    artifacts,
    cmd,
    args,
    signature,
    asset_name_template,
    stdin_file,
    ids,
    env,
    certificate,
    output,
    authenticode,
    verify,
    if_condition,
} redact {
    stdin,
});

/// Post-sign verification settings of a `signs:` / `binary_signs:` entry and
/// a `docker_signs:` entry.
///
/// After each signature is produced, the sign stage re-verifies it with the
/// matching verifier (`cosign verify-blob` for detached cosign signatures,
/// `cosign verify` for registry-attached docker signatures, `gpg --verify`
/// for gpg) so "the signer exited 0" is upgraded to "the signature actually
/// verifies". Everything is derived when possible:
///
/// - **keyed cosign** — the public key is derived once per run via
///   `cosign public-key --key <ref>`; nothing to configure.
/// - **keyless cosign** — the certificate identity/issuer are derived from
///   the ambient GitHub Actions OIDC environment
///   (`GITHUB_SERVER_URL`/`GITHUB_WORKFLOW_REF`); outside GitHub Actions,
///   supply them here or verification skips with a named reason.
/// - **gpg** — verified against the same keyring that signed.
///
/// ```yaml
/// signs:
///   - cmd: cosign
///     args: ["sign-blob", "--bundle={{ Signature }}", "--yes", "{{ Artifact }}"]
///     verify:
///       certificate_identity: "https://github.com/acme/app/.github/workflows/release.yml@refs/tags/v1.0.0"
///       certificate_oidc_issuer: "https://token.actions.githubusercontent.com"
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SignVerifyConfig {
    /// Whether to verify each produced signature (default: `true`).
    pub enabled: Option<bool>,
    /// Exact certificate identity (SAN) expected in a keyless signing
    /// certificate (`cosign --certificate-identity`). Overrides the value
    /// derived from the GitHub Actions environment.
    pub certificate_identity: Option<String>,
    /// Regular expression matched against the keyless certificate identity
    /// (`cosign --certificate-identity-regexp`). Ignored when
    /// [`certificate_identity`](Self::certificate_identity) is set.
    pub certificate_identity_regexp: Option<String>,
    /// Expected OIDC issuer of the keyless signing certificate
    /// (`cosign --certificate-oidc-issuer`). Overrides the derived
    /// GitHub Actions issuer.
    pub certificate_oidc_issuer: Option<String>,
}

impl SignVerifyConfig {
    /// Whether verification is enabled (default: `true`).
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

/// Authenticode (Windows PE/MSI/DLL) signing backend for a `signs:` or
/// `binary_signs:` entry.
///
/// Unlike the generic cosign/gpg `signs:` path — which produces a *detached*
/// `.sig` next to the artifact — Authenticode signing **embeds** the signature
/// into the PE/MSI container, mutating the artifact in place. Downstream
/// checksums and archives then pick up the signed bytes; no separate signature
/// artifact is registered.
///
/// Everything is derived so the opt-in is minimal — `authenticode: {}` plus a
/// `WINDOWS_CERT_FILE` (and optional `WINDOWS_CERT_PASSWORD`) env var is enough:
///
/// ```yaml
/// signs:
///   - authenticode: {}   # signs every .exe/.msi/.dll via osslsigncode/signtool
/// ```
///
/// A fully-specified config overrides the derived defaults:
///
/// ```yaml
/// signs:
///   - id: authenticode
///     authenticode:
///       cert_file: "{{ .Env.MY_CERT }}"     # or cert_env: MY_CERT_PATH
///       password_env: MY_CERT_PASSWORD
///       timestamp_url: "http://timestamp.sectigo.com"
///       name: "Acme Corp"
///       url: "https://acme.example"
///       tool: osslsigncode
///       artifacts: windows
///       required: true
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AuthenticodeConfig {
    /// Literal path to the PKCS#12 (`.p12` / `.pfx`) cert file. May be a
    /// template (e.g. `"{{ .Env.MY_CERT }}"`). For a non-secret cert path
    /// checked into config; for a secret path prefer [`cert_env`](Self::cert_env).
    pub cert_file: Option<String>,
    /// Name of the env var holding the **path** to the PKCS#12 cert file (never
    /// the cert bytes). Defaults to `WINDOWS_CERT_FILE` when neither this nor
    /// [`cert_file`](Self::cert_file) is set.
    pub cert_env: Option<String>,
    /// Name of the env var holding the cert password. Defaults to
    /// `WINDOWS_CERT_PASSWORD`. The value is read at execution time, trimmed
    /// of leading and trailing whitespace, passed to the signer, and redacted
    /// from all logs. A blank value counts as no password, and a password
    /// whose own first or last character is whitespace cannot be passed.
    pub password_env: Option<String>,
    /// RFC 3161 timestamp server URL. Defaults to
    /// `http://timestamp.digicert.com`.
    pub timestamp_url: Option<String>,
    /// Product / publisher name embedded in the signature (osslsigncode `-n`,
    /// signtool `/d`). Templated. Derived from the project name when unset.
    pub name: Option<String>,
    /// Info URL embedded in the signature (osslsigncode `-i`, signtool `/du`).
    /// Omitted when unset.
    pub url: Option<String>,
    /// Override the signer binary. Defaults to `signtool` on a Windows host,
    /// `osslsigncode` elsewhere.
    pub tool: Option<String>,
    /// Artifact selector. Defaults to `"windows"` — Binary/Installer/Library
    /// artifacts whose path ends in `.exe`, `.msi`, or `.dll`.
    pub artifacts: Option<String>,
    /// When `true`, a missing cert HARD-FAILS the sign stage. When `false`
    /// (the default), a missing cert SKIPS gracefully (mirrors the
    /// keyless-cosign-under-harness skip).
    pub required: Option<bool>,
}

impl AuthenticodeConfig {
    /// Default env var naming the cert **path** when neither `cert_file` nor
    /// `cert_env` is set (`"WINDOWS_CERT_FILE"`).
    pub const DEFAULT_CERT_ENV: &'static str = "WINDOWS_CERT_FILE";

    /// Default env var holding the cert password (`"WINDOWS_CERT_PASSWORD"`).
    pub const DEFAULT_PASSWORD_ENV: &'static str = "WINDOWS_CERT_PASSWORD";

    /// Default RFC 3161 timestamp server (`"http://timestamp.digicert.com"`).
    pub const DEFAULT_TIMESTAMP_URL: &'static str = "http://timestamp.digicert.com";

    /// Default artifact selector (`"windows"`).
    pub const DEFAULT_ARTIFACTS: &'static str = "windows";

    /// Signer binary on a Windows host (`"signtool"`).
    pub const DEFAULT_TOOL_WINDOWS: &'static str = "signtool";

    /// Signer binary on a non-Windows host (`"osslsigncode"`).
    pub const DEFAULT_TOOL_UNIX: &'static str = "osslsigncode";

    /// Resolve the env var naming the cert path, falling back to
    /// [`DEFAULT_CERT_ENV`](Self::DEFAULT_CERT_ENV).
    pub fn resolved_cert_env(&self) -> &str {
        self.cert_env.as_deref().unwrap_or(Self::DEFAULT_CERT_ENV)
    }

    /// Resolve the env var holding the cert password, falling back to
    /// [`DEFAULT_PASSWORD_ENV`](Self::DEFAULT_PASSWORD_ENV).
    pub fn resolved_password_env(&self) -> &str {
        self.password_env
            .as_deref()
            .unwrap_or(Self::DEFAULT_PASSWORD_ENV)
    }

    /// Resolve the RFC 3161 timestamp URL, falling back to
    /// [`DEFAULT_TIMESTAMP_URL`](Self::DEFAULT_TIMESTAMP_URL).
    pub fn resolved_timestamp_url(&self) -> &str {
        self.timestamp_url
            .as_deref()
            .unwrap_or(Self::DEFAULT_TIMESTAMP_URL)
    }

    /// Resolve the artifact selector, falling back to
    /// [`DEFAULT_ARTIFACTS`](Self::DEFAULT_ARTIFACTS).
    pub fn resolved_artifacts(&self) -> &str {
        self.artifacts.as_deref().unwrap_or(Self::DEFAULT_ARTIFACTS)
    }

    /// Resolve the signer binary, falling back to the host-appropriate default
    /// (`signtool` on Windows, `osslsigncode` elsewhere).
    pub fn resolved_tool(&self) -> &str {
        self.tool.as_deref().unwrap_or({
            if cfg!(windows) {
                Self::DEFAULT_TOOL_WINDOWS
            } else {
                Self::DEFAULT_TOOL_UNIX
            }
        })
    }

    /// Whether a missing cert HARD-FAILS (`true`) versus skips gracefully
    /// (`false`, the default).
    pub fn is_required(&self) -> bool {
        self.required.unwrap_or(false)
    }
}

impl SignConfig {
    /// Default `id` when a sign config has none (`"default"`). Used to
    /// label log lines and uniqueness-error messages.
    pub const DEFAULT_ID: &'static str = "default";

    /// Default `artifacts` filter for top-level `signs:[]`. Mirrors
    /// the canonical `artifacts = "none"` — by default
    /// nothing is signed unless the user opts in.
    pub const DEFAULT_ARTIFACTS: &'static str = "none";

    /// Default `artifacts` filter for `binary_signs:[]`. The binary-only
    /// driver always restricts the artifact-kind filter to binaries even
    /// when the user leaves `artifacts:` unset. Anodizer-specific helper
    /// (anodizer-specific — distinct config type for
    /// binary signing) but kept on `SignConfig` because anodizer unifies
    /// `signs[]` and `binary_signs[]` into one struct.
    pub const DEFAULT_ARTIFACTS_BINARY: &'static str = "binary";

    /// Default `signature` template for top-level `signs:[]`. Mirrors
    /// the canonical `signature = "${artifact}.sig"`.
    /// Anodizer uses Tera-style `{{ .Artifact }}` placeholders that the
    /// arg-resolver rewrites to the same path at execution time.
    pub const DEFAULT_SIGNATURE_TEMPLATE: &'static str = "{{ .Artifact }}.sig";

    /// Default `signature` template for `binary_signs:[]`.
    ///
    /// Intentional **divergence** from the binary-sign default: the upstream
    /// stores binaries under per-target subdirectories
    /// (`dist/linux_amd64/binname`), so its template appends `_{{ .Os }}_{{ .Arch }}`
    /// to the bare binary name without collision. Anodizer uses a flat `dist/`
    /// layout where stage-build already names binaries with the platform
    /// suffix (`myapp_linux_amd64`, `myapp_darwin_arm64`, etc.). Appending
    /// Os/Arch again would produce `myapp_linux_amd64_linux_amd64` with no
    /// `.sig` extension — a double-suffix bug.
    ///
    /// The correct default for anodizer's layout is `{{ .Artifact }}.sig` —
    /// identical to `DEFAULT_SIGNATURE_TEMPLATE`. Binary names are already
    /// unique per target, so no collision risk exists. Users who want an
    /// explicit per-target suffix can set `signature:` in `binary_signs:`.
    pub const DEFAULT_BINARY_SIGNATURE_TEMPLATE: &'static str = "{{ .Artifact }}.sig";

    /// Default `args` for top-level `signs:[]`
    /// (`["--output", "$signature", "--detach-sig", "$artifact"]`).
    /// Anodizer substitutes `$signature` / `$artifact` for `{{ .Signature }}`
    /// / `{{ .Artifact }}` Tera placeholders that the arg-resolver
    /// rewrites; the wire-level invocation is unchanged.
    pub const DEFAULT_ARGS: &[&'static str] = &[
        "--output",
        "{{ .Signature }}",
        "--detach-sig",
        "{{ .Artifact }}",
    ];

    /// Resolve the sign-config id, falling back to `"default"`.
    pub fn resolved_id(&self) -> &str {
        self.id.as_deref().unwrap_or(Self::DEFAULT_ID)
    }

    /// Resolve the `artifacts` filter, falling back to the supplied
    /// `fallback` (`Self::DEFAULT_ARTIFACTS` for `signs[]`,
    /// `Self::DEFAULT_ARTIFACTS_BINARY` for `binary_signs[]`).
    pub fn resolved_artifacts<'a>(&'a self, fallback: &'a str) -> &'a str {
        self.artifacts.as_deref().unwrap_or(fallback)
    }

    /// Resolve the `signature` template, falling back to the supplied
    /// `default` (`Self::DEFAULT_SIGNATURE_TEMPLATE` for `signs[]`,
    /// `Self::DEFAULT_BINARY_SIGNATURE_TEMPLATE` for `binary_signs[]`).
    pub fn resolved_signature_template<'a>(&'a self, default: &'a str) -> &'a str {
        self.signature.as_deref().unwrap_or(default)
    }

    /// Resolve `args`, materializing the [`Self::DEFAULT_ARGS`] const into
    /// a `Vec<String>` when the user left `args:` unset. Returns a clone
    /// of the user-supplied list otherwise.
    pub fn resolved_args(&self) -> Vec<String> {
        self.args.clone().unwrap_or_else(|| {
            Self::DEFAULT_ARGS
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        })
    }

    /// Whether post-sign verification is enabled (default: `true`; an
    /// absent `verify:` block means "verify with derived inputs").
    pub fn verify_enabled(&self) -> bool {
        self.verify
            .as_ref()
            .is_none_or(SignVerifyConfig::is_enabled)
    }

    /// `true` when this sign config will invoke gpg.
    ///
    /// The top-level `signs:` driver defaults to gpg when `cmd:` is unset
    /// (see `stage-sign::helpers::default_sign_cmd` which falls back to
    /// `git config gpg.program` then to literal `"gpg"`). Any
    /// cmd whose basename starts with `gpg` (e.g., `gpg`, `gpg2`,
    /// `/usr/local/bin/gpg`) counts as a gpg invocation. A cmd of `"cosign"`,
    /// `"notation"`, etc. returns false.
    ///
    /// Entries with `artifacts: "none"` (the default for top-level
    /// `signs:`) are treated as not-configured — the loop never fires.
    pub fn is_gpg(&self) -> bool {
        // Effectively-disabled entries don't count as configured.
        let artifacts = self.resolved_artifacts(Self::DEFAULT_ARTIFACTS);
        if artifacts == "none" {
            return false;
        }
        match self.cmd.as_deref() {
            None => true, // default cmd is gpg
            Some(cmd) => is_gpg_command(cmd),
        }
    }
}

/// True when `cmd` names a gpg binary: its basename starts with `gpg`,
/// so `gpg`, `gpg2`, `gpg.exe`, and absolute paths thereto all qualify
/// while `cosign`, `notation`, etc. do not.
///
/// The single gpg-detection predicate: every site that branches on
/// "is this signing command gpg" (config classification, signature
/// verification arg derivation, deterministic-timestamp injection)
/// must route through it so a `gpg2`/absolute-path cmd behaves like
/// plain `gpg` everywhere.
pub fn is_gpg_command(cmd: &str) -> bool {
    std::path::Path::new(cmd)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(cmd)
        .starts_with("gpg")
}

#[derive(Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DockerSignConfig {
    /// Unique identifier for this docker sign config. The entry's log lines
    /// and skip records name it `docker-sign[<id>]`, or by its position
    /// (`docker-sign[0]`) when `id` is unset, so an id of digits only is
    /// refused.
    pub id: Option<String>,
    /// Which docker artifacts to sign: `all`, `images`, `manifests`, `none`,
    /// or empty.
    /// Empty is the default and signs the canonical docker images. The
    /// singular `image` and `manifest` are refused: the sign stage fails the
    /// run, so a misspelled filter cannot sign nothing in silence.
    pub artifacts: Option<String>,
    /// Signing command to invoke (default: "cosign").
    pub cmd: Option<String>,
    /// Arguments passed to the signing command. `{{ .Artifact }}` is
    /// replaced by the image reference with its digest and `{{ .Signature }}`
    /// by the synthesized `<image>@<digest>.sig` name before the rest is
    /// rendered as a template; `{{ .Digest }}` renders the image digest.
    /// Shell variables such as `${artifact}` are never expanded on the docker
    /// path and reach the signing command as literal text.
    pub args: Option<Vec<String>>,
    /// Ignored. A container signature is stored in the registry beside the
    /// image, and no file is written, so the docker sign stage
    /// synthesizes the `<image>@<digest>.sig` name its argv substitutes and
    /// reads this template nowhere.
    pub signature: Option<String>,
    /// Certificate file whose PRESENCE selects cosign's bundle verification
    /// mode. The path itself never reaches the signing command:
    /// `{{ .Certificate }}` in `args:` renders empty on the docker path.
    pub certificate: Option<String>,
    /// Docker config IDs filter: only sign images from configs whose `id` is in this list.
    pub ids: Option<Vec<String>>,
    /// Content written to the signing command's stdin. Rendered as a
    /// template with nothing substituted first, so neither `{{ .Artifact }}`
    /// nor `${artifact}` names anything here. The rendered value is a
    /// credential: leading and trailing whitespace is removed, and a
    /// template that does not render is an error naming
    /// `docker_signs[<id>].stdin` without the template's text.
    pub stdin: Option<String>,
    /// Path to a file whose content is written to the signing command's stdin.
    pub stdin_file: Option<String>,
    /// Environment variables passed to the signing command.
    #[serde(default)]
    pub env: Option<Vec<String>>,
    /// Capture and log stdout/stderr of the docker signing command.
    #[serde(deserialize_with = "deserialize_string_or_bool_opt", default)]
    pub output: Option<StringOrBool>,
    /// Verification of each signature after signing. Docker signatures are
    /// verified with `cosign verify` against the registry the signature was
    /// just pushed to.
    pub verify: Option<SignVerifyConfig>,
    /// Template-conditional: skip this docker sign config when the gate renders `false`,
    /// `0`, `no` or empty (any letter case).
    /// An absent, empty or blank `if:` imposes no gate and always runs; the
    /// falsy test applies to what a non-blank gate renders.
    #[serde(rename = "if")]
    pub if_condition: Option<String>,
    /// The longest one image signer run may take, as a duration (`"10m"`,
    /// `"90s"`). A run still going at the limit is killed with its whole
    /// process tree, and the stage fails naming this key. Default: `10m`, a
    /// signer runs in seconds and a keyless one also waits on its transparency
    /// log; a passphrase prompt on the terminal of an interactive run is not
    /// bounded, except where `CI` is `true` or `1`.
    /// A cosign run killed at the limit is not tried again. Zero is refused
    /// when the config loads.
    #[serde(default, deserialize_with = "crate::config::deserialize_time_limit")]
    pub timeout: Option<crate::config::HumanDuration>,
}

impl DockerSignConfig {
    /// The limit one run is held to when `timeout` is unset.
    pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);
}

crate::redact::debug_redacted!(DockerSignConfig {
    id,
    timeout,
    artifacts,
    cmd,
    args,
    signature,
    certificate,
    ids,
    stdin_file,
    env,
    output,
    verify,
    if_condition,
} redact {
    stdin,
});

impl DockerSignConfig {
    /// Default `id` when a docker-sign config has none (`"default"`).
    pub const DEFAULT_ID: &'static str = "default";

    /// Default signing `cmd`
    /// (`cfg.Cmd = "cosign"`). Unlike top-level `signs:[]` (which falls
    /// back to git's `gpg.program` config), docker signing only ever
    /// targets cosign, so the default is a static literal.
    pub const DEFAULT_CMD: &'static str = "cosign";

    /// Default `artifacts` filter when unset. Empty string is treated by
    /// the docker-sign driver as "DockerImageV2 only" (post-buildx
    /// canonical case). An empty `artifacts` is treated identically.
    pub const DEFAULT_ARTIFACTS: &'static str = "";

    /// The values `artifacts:` accepts, in the order the sign stage names
    /// them when it refuses one. The empty string is the default.
    ///
    /// Crate-private: the sign stage reads the rendered sentence through
    /// [`Self::artifact_filters_phrase`], never the slice, so publishing the
    /// slice would be API nobody asked for.
    pub(crate) const ARTIFACT_FILTERS: &[&'static str] =
        &["all", "images", "manifests", "none", ""];

    /// Default `args` for `docker_signs:[]`
    /// (`["sign", "--key=cosign.key", "{{ .Artifact }}@{{ .Digest }}",
    /// "--yes"]`). `{{ .Artifact }}` is replaced by the image reference with
    /// its digest before the render, and `{{ .Digest }}` renders the digest,
    /// so the argument names the image by digest even when the reference
    /// carried only a tag.
    pub const DEFAULT_ARGS: &[&'static str] = &[
        "sign",
        "--key=cosign.key",
        "{{ .Artifact }}@{{ .Digest }}",
        "--yes",
    ];

    /// Resolve the docker-sign id, falling back to `"default"`.
    pub fn resolved_id(&self) -> &str {
        self.id.as_deref().unwrap_or(Self::DEFAULT_ID)
    }

    /// Resolve the signing command, falling back to `"cosign"`.
    pub fn resolved_cmd(&self) -> &str {
        self.cmd.as_deref().unwrap_or(Self::DEFAULT_CMD)
    }

    /// Resolve the `artifacts` filter, falling back to `""` (DockerImageV2 only).
    pub fn resolved_artifacts(&self) -> &str {
        self.artifacts.as_deref().unwrap_or(Self::DEFAULT_ARTIFACTS)
    }

    /// Resolve `args`, materializing the [`Self::DEFAULT_ARGS`] const into
    /// a `Vec<String>` when the user left `args:` unset.
    pub fn resolved_args(&self) -> Vec<String> {
        self.args.clone().unwrap_or_else(|| {
            Self::DEFAULT_ARGS
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        })
    }

    /// Whether post-sign verification is enabled (default: `true`).
    pub fn verify_enabled(&self) -> bool {
        self.verify
            .as_ref()
            .is_none_or(SignVerifyConfig::is_enabled)
    }

    /// The accepted `artifacts:` values written as prose, for a diagnostic
    /// that has to name them: `all, images, manifests, none, or empty`.
    pub fn artifact_filters_phrase() -> String {
        let named: Vec<&str> = Self::ARTIFACT_FILTERS
            .iter()
            .map(|filter| if filter.is_empty() { "empty" } else { filter })
            .collect();
        match named.split_last() {
            Some((last, rest)) => format!("{}, or {last}", rest.join(", ")),
            None => String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // SignConfig::resolved_*() (lazy-defaults policy)

    #[test]
    fn sign_resolved_id_default() {
        assert_eq!(SignConfig::default().resolved_id(), "default");
    }

    #[test]
    fn sign_resolved_id_user_value_wins() {
        let cfg = SignConfig {
            id: Some("cosign".to_string()),
            ..Default::default()
        };
        assert_eq!(cfg.resolved_id(), "cosign");
    }

    #[test]
    fn sign_resolved_artifacts_falls_back_to_supplied_default() {
        let cfg = SignConfig::default();
        assert_eq!(
            cfg.resolved_artifacts(SignConfig::DEFAULT_ARTIFACTS),
            "none"
        );
        assert_eq!(
            cfg.resolved_artifacts(SignConfig::DEFAULT_ARTIFACTS_BINARY),
            "binary"
        );
    }

    #[test]
    fn sign_resolved_artifacts_user_value_wins_over_fallback() {
        let cfg = SignConfig {
            artifacts: Some("checksum".to_string()),
            ..Default::default()
        };
        assert_eq!(
            cfg.resolved_artifacts(SignConfig::DEFAULT_ARTIFACTS),
            "checksum"
        );
        assert_eq!(
            cfg.resolved_artifacts(SignConfig::DEFAULT_ARTIFACTS_BINARY),
            "checksum"
        );
    }

    #[test]
    fn sign_resolved_signature_template_default_paths() {
        let cfg = SignConfig::default();
        assert_eq!(
            cfg.resolved_signature_template(SignConfig::DEFAULT_SIGNATURE_TEMPLATE),
            "{{ .Artifact }}.sig"
        );
        // Binary default now equals the simple .sig template — flat layout means
        // binary names already carry the platform suffix.
        assert_eq!(
            cfg.resolved_signature_template(SignConfig::DEFAULT_BINARY_SIGNATURE_TEMPLATE),
            "{{ .Artifact }}.sig"
        );
    }

    #[test]
    fn sign_resolved_signature_template_user_value_wins() {
        let cfg = SignConfig {
            signature: Some("custom-{{ .Artifact }}.asc".to_string()),
            ..Default::default()
        };
        assert_eq!(
            cfg.resolved_signature_template(SignConfig::DEFAULT_SIGNATURE_TEMPLATE),
            "custom-{{ .Artifact }}.asc"
        );
    }

    #[test]
    fn sign_resolved_args_default_matches_goreleaser() {
        let cfg = SignConfig::default();
        assert_eq!(
            cfg.resolved_args(),
            vec![
                "--output".to_string(),
                "{{ .Signature }}".to_string(),
                "--detach-sig".to_string(),
                "{{ .Artifact }}".to_string(),
            ]
        );
    }

    #[test]
    fn sign_resolved_args_user_value_wins() {
        let custom = vec!["sign".to_string(), "--key=k".to_string()];
        let cfg = SignConfig {
            args: Some(custom.clone()),
            ..Default::default()
        };
        assert_eq!(cfg.resolved_args(), custom);
    }

    // DockerSignConfig::resolved_*()

    #[test]
    fn docker_sign_resolved_id_default() {
        assert_eq!(DockerSignConfig::default().resolved_id(), "default");
    }

    #[test]
    fn docker_sign_resolved_id_user_value_wins() {
        let cfg = DockerSignConfig {
            id: Some("custom".to_string()),
            ..Default::default()
        };
        assert_eq!(cfg.resolved_id(), "custom");
    }

    #[test]
    fn docker_sign_resolved_cmd_default() {
        assert_eq!(DockerSignConfig::default().resolved_cmd(), "cosign");
    }

    #[test]
    fn docker_sign_resolved_cmd_user_value_wins() {
        let cfg = DockerSignConfig {
            cmd: Some("notation".to_string()),
            ..Default::default()
        };
        assert_eq!(cfg.resolved_cmd(), "notation");
    }

    #[test]
    fn docker_sign_resolved_artifacts_default() {
        assert_eq!(DockerSignConfig::default().resolved_artifacts(), "");
    }

    #[test]
    fn docker_sign_resolved_artifacts_user_value_wins() {
        let cfg = DockerSignConfig {
            artifacts: Some("manifests".to_string()),
            ..Default::default()
        };
        assert_eq!(cfg.resolved_artifacts(), "manifests");
    }

    #[test]
    fn docker_sign_resolved_args_default_matches_goreleaser() {
        assert_eq!(
            DockerSignConfig::default().resolved_args(),
            vec![
                "sign".to_string(),
                "--key=cosign.key".to_string(),
                "{{ .Artifact }}@{{ .Digest }}".to_string(),
                "--yes".to_string(),
            ]
        );
    }

    #[test]
    fn docker_sign_resolved_args_user_value_wins() {
        let custom = vec!["verify".to_string(), "--cert=c".to_string()];
        let cfg = DockerSignConfig {
            args: Some(custom.clone()),
            ..Default::default()
        };
        assert_eq!(cfg.resolved_args(), custom);
    }
    // SignConfig::is_gpg()

    #[test]
    fn is_gpg_default_cmd_with_signing_artifacts_is_true() {
        // No cmd set + artifacts set to something other than "none" =
        // default gpg invocation, treated as gpg-configured.
        let cfg = SignConfig {
            artifacts: Some("all".to_string()),
            ..Default::default()
        };
        assert!(cfg.is_gpg());
    }

    #[test]
    fn is_gpg_default_artifacts_none_is_false() {
        // Default artifacts filter is "none" — entry is effectively
        // disabled, so it does not count as gpg-configured.
        let cfg = SignConfig::default();
        assert!(!cfg.is_gpg());
    }

    #[test]
    fn is_gpg_cosign_cmd_is_false() {
        let cfg = SignConfig {
            artifacts: Some("all".to_string()),
            cmd: Some("cosign".to_string()),
            ..Default::default()
        };
        assert!(!cfg.is_gpg());
    }

    #[test]
    fn is_gpg_gpg2_cmd_is_true() {
        let cfg = SignConfig {
            artifacts: Some("checksum".to_string()),
            cmd: Some("gpg2".to_string()),
            ..Default::default()
        };
        assert!(cfg.is_gpg());
    }

    #[test]
    fn is_gpg_absolute_gpg_path_is_true() {
        let cfg = SignConfig {
            artifacts: Some("binary".to_string()),
            cmd: Some("/usr/local/bin/gpg".to_string()),
            ..Default::default()
        };
        assert!(cfg.is_gpg());
    }

    // is_gpg_command()

    #[test]
    fn is_gpg_command_matches_gpg_variants() {
        for cmd in [
            "gpg",
            "gpg2",
            "gpg.exe",
            "/usr/bin/gpg",
            "/usr/local/bin/gpg2",
        ] {
            assert!(is_gpg_command(cmd), "{cmd} must classify as gpg");
        }
    }

    #[test]
    fn is_gpg_command_rejects_non_gpg() {
        for cmd in [
            "cosign",
            "notation",
            "/usr/bin/cosign",
            "mygpg-wrapper/cosign",
        ] {
            assert!(!is_gpg_command(cmd), "{cmd} must not classify as gpg");
        }
    }

    // AuthenticodeConfig::resolved_*() (lazy-defaults policy)

    #[test]
    fn authenticode_resolved_cert_env_default() {
        assert_eq!(
            AuthenticodeConfig::default().resolved_cert_env(),
            "WINDOWS_CERT_FILE"
        );
        assert_eq!(AuthenticodeConfig::DEFAULT_CERT_ENV, "WINDOWS_CERT_FILE");
    }

    #[test]
    fn authenticode_resolved_cert_env_user_value_wins() {
        let cfg = AuthenticodeConfig {
            cert_env: Some("MY_CERT_PATH".to_string()),
            ..Default::default()
        };
        assert_eq!(cfg.resolved_cert_env(), "MY_CERT_PATH");
    }

    #[test]
    fn authenticode_resolved_password_env_default() {
        assert_eq!(
            AuthenticodeConfig::default().resolved_password_env(),
            "WINDOWS_CERT_PASSWORD"
        );
        assert_eq!(
            AuthenticodeConfig::DEFAULT_PASSWORD_ENV,
            "WINDOWS_CERT_PASSWORD"
        );
    }

    #[test]
    fn authenticode_resolved_password_env_user_value_wins() {
        let cfg = AuthenticodeConfig {
            password_env: Some("CERT_PW".to_string()),
            ..Default::default()
        };
        assert_eq!(cfg.resolved_password_env(), "CERT_PW");
    }

    #[test]
    fn authenticode_resolved_timestamp_url_default() {
        assert_eq!(
            AuthenticodeConfig::default().resolved_timestamp_url(),
            "http://timestamp.digicert.com"
        );
        assert_eq!(
            AuthenticodeConfig::DEFAULT_TIMESTAMP_URL,
            "http://timestamp.digicert.com"
        );
    }

    #[test]
    fn authenticode_resolved_timestamp_url_user_value_wins() {
        let cfg = AuthenticodeConfig {
            timestamp_url: Some("http://timestamp.sectigo.com".to_string()),
            ..Default::default()
        };
        assert_eq!(cfg.resolved_timestamp_url(), "http://timestamp.sectigo.com");
    }

    #[test]
    fn authenticode_resolved_artifacts_default() {
        assert_eq!(
            AuthenticodeConfig::default().resolved_artifacts(),
            "windows"
        );
        assert_eq!(AuthenticodeConfig::DEFAULT_ARTIFACTS, "windows");
    }

    #[test]
    fn authenticode_resolved_artifacts_user_value_wins() {
        let cfg = AuthenticodeConfig {
            artifacts: Some("binary".to_string()),
            ..Default::default()
        };
        assert_eq!(cfg.resolved_artifacts(), "binary");
    }

    #[test]
    fn authenticode_resolved_tool_host_default() {
        // The host-derived default is signtool on Windows, osslsigncode
        // elsewhere — assert whichever this build targets.
        let expected = if cfg!(windows) {
            "signtool"
        } else {
            "osslsigncode"
        };
        assert_eq!(AuthenticodeConfig::default().resolved_tool(), expected);
    }

    #[test]
    fn authenticode_resolved_tool_user_value_wins() {
        let cfg = AuthenticodeConfig {
            tool: Some("osslsigncode".to_string()),
            ..Default::default()
        };
        assert_eq!(cfg.resolved_tool(), "osslsigncode");
    }

    #[test]
    fn authenticode_is_required_default_false() {
        assert!(!AuthenticodeConfig::default().is_required());
    }

    #[test]
    fn authenticode_is_required_user_value_wins() {
        let cfg = AuthenticodeConfig {
            required: Some(true),
            ..Default::default()
        };
        assert!(cfg.is_required());
    }
    /// The `artifacts:` description generates into `schema.json` and the
    /// configuration reference, so a value named there that the sign stage
    /// refuses sends an operator to write a config that fails the run. The
    /// field's first sentence and the stage's own list are therefore read
    /// from one constant.
    #[test]
    fn the_docker_artifacts_rustdoc_names_exactly_the_filters_the_stage_accepts() {
        let src = include_str!("signing.rs");
        let struct_body = src
            .split_once("pub struct DockerSignConfig")
            .expect("the struct lives in this file")
            .1;
        let before_field = struct_body
            .split_once("    pub artifacts:")
            .expect("the field lives in that struct")
            .0;
        let mut doc: Vec<&str> = before_field
            .lines()
            .rev()
            .map_while(|line| line.trim_start().strip_prefix("///"))
            .map(str::trim)
            .collect();
        doc.reverse();
        let doc = doc.join(" ");
        let sentence = doc
            .split_once(". ")
            .map_or(doc.as_str(), |(first, _)| first);

        let quoted: Vec<&str> = sentence.split('`').skip(1).step_by(2).collect();
        let accepted: Vec<&str> = DockerSignConfig::ARTIFACT_FILTERS
            .iter()
            .copied()
            .filter(|filter| !filter.is_empty())
            .collect();
        assert_eq!(quoted, accepted, "documented: {sentence:?}");
        assert!(
            sentence.contains("or empty"),
            "the empty filter is accepted and unnamed: {sentence:?}"
        );
        assert_eq!(
            DockerSignConfig::artifact_filters_phrase(),
            "all, images, manifests, none, or empty"
        );
    }

    /// The docker sign page prints the `args:` default in a Default column,
    /// which is a claim about this const's bytes. Both spellings of the
    /// placeholder resolve, so a drifted cell breaks nothing at release
    /// time and nothing else would catch it.
    #[test]
    fn the_docker_args_default_documented_is_the_constant() {
        let page = crate::test_helpers::docs_pages::read_docs_page("sign/docker.md");
        let row = page
            .lines()
            .find(|line| line.starts_with("| `args` |"))
            .expect("the page documents the args field");
        let documented = row
            .split('|')
            .nth(3)
            .expect("the row has a Default column")
            .trim()
            .trim_matches('`');
        let expected = format!(
            "[{}]",
            DockerSignConfig::DEFAULT_ARGS
                .iter()
                .map(|arg| format!("\"{arg}\""))
                .collect::<Vec<_>>()
                .join(", ")
        );
        assert_eq!(documented, expected);
    }
}
