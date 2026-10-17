//! Config-derived environment preflight: requirement vocabulary + check engine.
//!
//! Before any release stage runs, every enabled publisher and stage declares
//! the environment it needs — CLI tools on PATH, env vars/secrets, endpoint
//! reachability, loadable key material — derived from the **same resolved
//! config its run path reads** (publishers via
//! [`crate::Publisher::requirements`], stages via their crate's
//! `env_requirements` function). The engine checks every requirement in one
//! pass and reports **all** failures together, so one run shows the complete
//! environment state and keeps going past the first missing secret.
//!
//! Failure messages never include env-var *values* — only names, tool names,
//! configured URLs, and structural descriptions of key material.

use serde::Serialize;

// Requirement vocabulary

/// Key-material families the preflight can structurally validate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyKind {
    /// OpenSSH / PEM private key (AUR pushes over ssh).
    SshPrivate,
    /// PGP private key — ASCII-armored block or binary keyring packet
    /// (gpg signing, nfpm deb/rpm signatures).
    PgpPrivate,
    /// Cosign / sigstore private key (`COSIGN_KEY`, `env://` refs).
    Cosign,
}

impl KeyKind {
    /// Human label used in failure messages.
    pub fn label(self) -> &'static str {
        match self {
            KeyKind::SshPrivate => "SSH private key",
            KeyKind::PgpPrivate => "PGP private key",
            KeyKind::Cosign => "cosign private key",
        }
    }
}

/// One environment prerequisite a publisher or stage derives from its
/// resolved config.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EnvRequirement {
    /// A CLI tool that must be resolvable on PATH.
    Tool { name: String },
    /// At least one of the listed CLI tools must be resolvable on PATH
    /// (stages with a detection ladder, e.g. dmg's
    /// hdiutil → genisoimage → mkisofs).
    ToolAnyOf { names: Vec<String> },
    /// Every listed env var must be present and non-empty.
    EnvAllOf { vars: Vec<String> },
    /// At least one of the listed env vars must be present and non-empty.
    EnvAnyOf { vars: Vec<String> },
    /// An HTTP(S) endpoint from config that must be reachable.
    Endpoint { url: String },
    /// A reachable docker daemon (`docker info` must succeed).
    DockerDaemon,
    /// An env var that must hold parseable key material of `kind`.
    KeyEnv { kind: KeyKind, var: String },
    /// A file path (already template-rendered) that must hold parseable
    /// key material of `kind`.
    KeyFile { kind: KeyKind, path: String },
}

/// A requirement tagged with the publisher/stage that declared it.
#[derive(Debug, Clone)]
pub struct SourcedRequirement {
    /// Declaring stage or publisher, e.g. `"publish:aur"` or `"stage:nfpm"`.
    pub source: String,
    pub requirement: EnvRequirement,
    /// When `true`, a failed probe is a non-fatal WARNING and no gate
    /// failure: the declaring stage degrades gracefully without it. The
    /// canonical case is the build stage's cross-compilation toolchain, which
    /// falls back `zigbuild → cargo → system gcc` per target — so a missing
    /// `zig`/`cargo-zigbuild` must show as "recommended" and let the
    /// release proceed. `anodizer tools` still reports advisory requirements; only the
    /// pass/fail gate treats them as non-blocking.
    pub advisory: bool,
}

impl SourcedRequirement {
    /// A hard requirement: a failed probe fails the preflight gate.
    pub fn new(source: impl Into<String>, requirement: EnvRequirement) -> Self {
        Self {
            source: source.into(),
            requirement,
            advisory: false,
        }
    }

    /// An advisory requirement: a failed probe WARNS and does not fail the
    /// gate, because the declaring stage degrades gracefully without it (see
    /// [`SourcedRequirement::advisory`]).
    pub fn new_advisory(source: impl Into<String>, requirement: EnvRequirement) -> Self {
        Self {
            source: source.into(),
            requirement,
            advisory: true,
        }
    }
}

// Report

/// Classification of a preflight failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    MissingTool,
    MissingEnv,
    EndpointUnreachable,
    DockerUnavailable,
    BadKeyMaterial,
}

/// One failed check, with every publisher/stage that needs it.
#[derive(Debug, Clone, Serialize)]
pub struct EnvCheckFailure {
    pub kind: FailureKind,
    /// Human-readable description. Never contains secret values.
    pub message: String,
    /// Sources (publishers/stages) whose declared requirement failed.
    pub needed_by: Vec<String>,
}

/// Aggregate result of one preflight pass.
#[derive(Debug, Clone, Serialize)]
pub struct EnvPreflightReport {
    /// Distinct checks evaluated (after de-duplication across sources).
    pub checks: usize,
    pub failures: Vec<EnvCheckFailure>,
    /// Advisory checks that failed: the environment lacks a tool the run would
    /// PREFER but does not require, because the declaring stage degrades
    /// gracefully (e.g. a missing cross-compile toolchain that the build stage
    /// falls back from). Reported as warnings; never flips [`ok`](Self::ok).
    #[serde(default)]
    pub warnings: Vec<EnvCheckFailure>,
}

impl EnvPreflightReport {
    pub fn ok(&self) -> bool {
        self.failures.is_empty()
    }

    /// Record a failure discovered outside the requirement-evaluation engine
    /// (e.g. the offline cosign key-load verification, which needs to spawn a
    /// tool and so cannot live in this pure module). Counts toward `checks` and
    /// flips `ok()` to `false`, so a single non-ok report still drives the
    /// caller's abort/exit-non-zero decision.
    pub fn note_failure(&mut self, needed_by: &str, message: &str) {
        self.checks += 1;
        self.failures.push(EnvCheckFailure {
            kind: FailureKind::BadKeyMaterial,
            message: message.to_string(),
            needed_by: vec![needed_by.to_string()],
        });
    }
}

impl std::fmt::Display for EnvPreflightReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `checks` counts every evaluated requirement; a failed advisory check
        // is neither a pass nor a hard failure, so it must not inflate the
        // "passed" count. Detail for each warning is emitted separately by the
        // caller's warning logger — this line only summarises the count.
        let warned = self.warnings.len();
        let advisory_note = if warned > 0 {
            format!(
                " ({})",
                crate::text::count_noun(warned, "advisory warning", "advisory warnings")
            )
        } else {
            String::new()
        };
        if self.failures.is_empty() {
            return write!(
                f,
                "{} passed{advisory_note}",
                crate::text::count_noun(
                    self.checks.saturating_sub(warned),
                    "preflight check",
                    "preflight checks"
                )
            );
        }
        writeln!(
            f,
            "{} of {} failed{advisory_note}:",
            self.failures.len(),
            crate::text::count_noun(self.checks, "preflight check", "preflight checks")
        )?;
        for failure in &self.failures {
            writeln!(
                f,
                "  ✗ {} [needed by: {}]",
                failure.message,
                failure.needed_by.join(", ")
            )?;
        }
        Ok(())
    }
}

// Probes — injectable so the engine stays pure and unit-testable

/// Side-effecting probes injected into [`evaluate`]. Production callers wire
/// `tool` to [`crate::tool_detect::on_path`] (a pure PATH lookup mirroring how
/// stages spawn commands), `endpoint` to [`crate::http`], and `docker` to
/// [`crate::tool_detect`]; tests inject closures.
pub struct EnvProbes<'a> {
    /// `true` when the tool resolves on PATH.
    pub tool: &'a dyn Fn(&str) -> bool,
    /// `Ok(())` when the endpoint answers HTTP; `Err(reason)` otherwise.
    pub endpoint: &'a dyn Fn(&str) -> Result<(), String>,
    /// `true` when a docker daemon answers `docker info`.
    pub docker: &'a dyn Fn() -> bool,
}

// Engine

/// Evaluate every requirement, de-duplicating identical requirements across
/// sources, and return a collect-all report.
///
/// `env` resolves an env-var name to its value (callers typically merge the
/// template `Env` map — which includes `env_files` entries — with the
/// process environment). Values are only tested for presence/shape; they
/// never appear in the report.
pub fn evaluate(
    requirements: &[SourcedRequirement],
    env: &dyn Fn(&str) -> Option<String>,
    probes: &EnvProbes<'_>,
) -> EnvPreflightReport {
    // De-duplicate while preserving first-seen order; N is small enough
    // that linear scan beats pulling in an ordered-map dependency. A merged
    // requirement is advisory only when EVERY source that needs it is advisory —
    // one hard source makes a failed probe a gate failure.
    let mut unique: Vec<(EnvRequirement, Vec<String>, bool)> = Vec::new();
    for sr in requirements {
        match unique.iter_mut().find(|(r, _, _)| *r == sr.requirement) {
            Some((_, sources, advisory)) => {
                if !sources.contains(&sr.source) {
                    sources.push(sr.source.clone());
                }
                *advisory = *advisory && sr.advisory;
            }
            None => unique.push((sr.requirement.clone(), vec![sr.source.clone()], sr.advisory)),
        }
    }

    let mut failures = Vec::new();
    let mut warnings = Vec::new();
    let checks = unique.len();
    for (req, needed_by, advisory) in unique {
        if let Some((kind, message)) = check_one(&req, env, probes) {
            let failure = EnvCheckFailure {
                kind,
                message,
                needed_by,
            };
            // Advisory failures warn; the stage degrades gracefully without
            // the tool, so they must not flip `ok()` or block the release gate.
            if advisory {
                warnings.push(failure);
            } else {
                failures.push(failure);
            }
        }
    }
    EnvPreflightReport {
        checks,
        failures,
        warnings,
    }
}

fn present(env: &dyn Fn(&str) -> Option<String>, var: &str) -> bool {
    env(var)
        .as_deref()
        .and_then(crate::git::non_blank_token)
        .is_some()
}

fn check_one(
    req: &EnvRequirement,
    env: &dyn Fn(&str) -> Option<String>,
    probes: &EnvProbes<'_>,
) -> Option<(FailureKind, String)> {
    match req {
        // No "required" in the message: the same text serves hard failures and
        // advisory warnings. Required-ness is conveyed by the surrounding frame
        // (a hard `✗ … [needed by]` vs an advisory `Warning … [recommended by]`),
        // so "required tool 'zig' … [recommended by]" would self-contradict.
        EnvRequirement::Tool { name } => (!(probes.tool)(name)).then(|| {
            (
                FailureKind::MissingTool,
                format!("tool '{name}' not found on PATH"),
            )
        }),
        EnvRequirement::ToolAnyOf { names } => {
            let any = names.iter().any(|n| (probes.tool)(n));
            (!any).then(|| {
                (
                    FailureKind::MissingTool,
                    format!(
                        "none of the {} [{}] found on PATH",
                        crate::text::count_noun(names.len(), "tool", "tools"),
                        names.join(", ")
                    ),
                )
            })
        }
        EnvRequirement::EnvAllOf { vars } => {
            let missing: Vec<&str> = vars
                .iter()
                .filter(|v| !present(env, v))
                .map(String::as_str)
                .collect();
            (!missing.is_empty()).then(|| {
                (
                    FailureKind::MissingEnv,
                    format!(
                        "{} missing or empty: {}",
                        crate::text::count_noun(missing.len(), "env var", "env vars"),
                        missing.join(", ")
                    ),
                )
            })
        }
        EnvRequirement::EnvAnyOf { vars } => {
            let any = vars.iter().any(|v| present(env, v));
            (!any).then(|| {
                (
                    FailureKind::MissingEnv,
                    format!(
                        "none of the {} [{}] is set and non-empty",
                        crate::text::count_noun(vars.len(), "env var", "env vars"),
                        vars.join(", ")
                    ),
                )
            })
        }
        EnvRequirement::Endpoint { url } => match (probes.endpoint)(url) {
            Ok(()) => None,
            Err(reason) => Some((
                FailureKind::EndpointUnreachable,
                // A probe needs the host alone, and the rest of a rendered
                // endpoint can hold a token templated into its path or query.
                format!(
                    "endpoint '{}' unreachable: {reason}",
                    crate::http::display_secret_url(url)
                ),
            )),
        },
        EnvRequirement::DockerDaemon => (!(probes.docker)()).then(|| {
            (
                FailureKind::DockerUnavailable,
                "docker daemon unreachable ('docker info' failed)".to_string(),
            )
        }),
        EnvRequirement::KeyEnv { kind, var } => match env(var).filter(|v| !v.is_empty()) {
            None => Some((
                FailureKind::MissingEnv,
                format!("1 env var missing or empty: {var}"),
            )),
            Some(value) => validate_key_material(*kind, &value).err().map(|reason| {
                (
                    FailureKind::BadKeyMaterial,
                    format!(
                        "env var {var} does not hold a usable {}: {reason}",
                        kind.label()
                    ),
                )
            }),
        },
        EnvRequirement::KeyFile { kind, path } => match std::fs::read(path) {
            Err(e) => Some((
                FailureKind::BadKeyMaterial,
                format!(
                    "key file '{path}' not readable ({}): {}",
                    kind.label(),
                    e.kind()
                ),
            )),
            Ok(bytes) => {
                // Binary (non-UTF-8) content is accepted for PGP keyring
                // exports; the armored validators only apply to text.
                match String::from_utf8(bytes) {
                    Err(_) if *kind == KeyKind::PgpPrivate => None,
                    Err(_) => Some((
                        FailureKind::BadKeyMaterial,
                        format!(
                            "key file '{path}' is not valid UTF-8 (expected {})",
                            kind.label()
                        ),
                    )),
                    Ok(text) => validate_key_material(*kind, &text).err().map(|reason| {
                        (
                            FailureKind::BadKeyMaterial,
                            format!(
                                "key file '{path}' does not hold a usable {}: {reason}",
                                kind.label()
                            ),
                        )
                    }),
                }
            }
        },
    }
}

// Key-material validation (structural parse — never echoes content)

/// Structurally validate key material. Returns `Err(reason)` with a
/// description that never includes the key content.
pub fn validate_key_material(kind: KeyKind, content: &str) -> Result<(), String> {
    match kind {
        KeyKind::SshPrivate => validate_ssh_private_key(content),
        KeyKind::PgpPrivate => validate_pgp_private_key(content),
        KeyKind::Cosign => validate_cosign_key(content),
    }
}

fn validate_ssh_private_key(content: &str) -> Result<(), String> {
    let trimmed_start = content.trim_start();
    if !trimmed_start.starts_with("-----BEGIN ") {
        return Err("missing '-----BEGIN ... PRIVATE KEY-----' header".to_string());
    }
    let header_line = trimmed_start.lines().next().unwrap_or("");
    if !header_line.contains("PRIVATE KEY-----") {
        return Err("first line is not a PRIVATE KEY PEM header".to_string());
    }
    let Some(end_pos) = content.rfind("-----END ") else {
        return Err("missing '-----END ... PRIVATE KEY-----' footer".to_string());
    };
    let footer = &content[end_pos..];
    if !footer.contains("PRIVATE KEY-----") {
        return Err("footer is not a PRIVATE KEY PEM footer".to_string());
    }
    // A missing trailing newline after the END marker is NOT an error:
    // the key writer normalizes the content to exactly one trailing
    // newline before ssh ever reads it, so a secret stored via a tool
    // that strips the final newline still works at run time. Failing
    // here would reject input the pipeline provably tolerates.
    Ok(())
}

fn validate_pgp_private_key(content: &str) -> Result<(), String> {
    let trimmed = content.trim_start();
    if trimmed.starts_with("-----BEGIN PGP PRIVATE KEY BLOCK-----") {
        if !content.contains("-----END PGP PRIVATE KEY BLOCK-----") {
            return Err("missing '-----END PGP PRIVATE KEY BLOCK-----' footer".to_string());
        }
        return Ok(());
    }
    // Binary OpenPGP packet: first byte has the packet-tag high bit set.
    if trimmed.as_bytes().first().is_some_and(|b| b & 0x80 == 0x80) {
        return Ok(());
    }
    Err(
        "missing '-----BEGIN PGP PRIVATE KEY BLOCK-----' header (not armored or binary OpenPGP)"
            .to_string(),
    )
}

fn validate_cosign_key(content: &str) -> Result<(), String> {
    let trimmed = content.trim_start();
    let known = [
        "-----BEGIN ENCRYPTED SIGSTORE PRIVATE KEY-----",
        "-----BEGIN ENCRYPTED COSIGN PRIVATE KEY-----",
        "-----BEGIN PRIVATE KEY-----",
        "-----BEGIN EC PRIVATE KEY-----",
    ];
    if known.iter().any(|h| trimmed.starts_with(h)) {
        if !content.contains("-----END ") {
            return Err("missing PEM END footer".to_string());
        }
        return Ok(());
    }
    Err("missing sigstore/cosign PEM header".to_string())
}

// Template env-reference extraction

/// Extract env-var names referenced as `{{ .Env.NAME }}` / `{{ Env.NAME }}`
/// from a templated config string.
///
/// References inside a template expression that applies a `default(`
/// filter are skipped — a defaulted lookup is satisfiable without the var.
pub fn template_env_refs(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(open) = rest.find("{{") {
        let Some(len) = crate::template_preprocess::block_len(&rest[open..]) else {
            break;
        };
        let expr = &rest[open + 2..open + len - 2];
        if !expr.contains("default(") {
            collect_env_names(expr, &mut out);
        }
        rest = &rest[open + len..];
    }
    out
}

/// The artifact-producing stage tokens a resolved config actually
/// configures — i.e. carries a non-empty config block for. Tokens match the
/// determinism harness's stage names (`nfpm`, `flatpak`, `dmg`, …) and the
/// `--skip=`/preflight vocabulary.
///
/// Each token gates on the SAME `Config` / `CrateConfig` field the matching
/// stage crate's `env_requirements` reads (per-crate blocks unioned across
/// [`crate::config::Config::crate_universe`]; top-level blocks read directly), so a consumer of this
/// set cannot drift from which producers the pipeline will actually run. The
/// determinism harness intersects its OS-native default partition with this
/// set so a `--stages`-absent run only byte-verifies — and, under
/// `--require-tools`, only requires the tools for — producers the project
/// configures.
///
/// Pass a config that has already had [`crate::defaults_merge::apply_defaults`]
/// run on it: `defaults:` materializes producer blocks onto crates, and the
/// stage gates read the post-merge config, so a raw (pre-merge) config would
/// miss any producer declared only under `defaults:`.
///
/// Block PRESENCE (≥1 entry) is the predicate; per-entry `skip:` conditions
/// are not evaluated (a declared block is intent-to-produce — over-covering
/// the determinism set is safe, silently under-covering is the bug this
/// guards). The always-on stages (`build` / `source` / `archive` / `checksum`
/// / `sbom` / `sign` / `upx`) are deliberately NOT enumerated: they carry no
/// installer tool and emit nothing when unconfigured, so the determinism
/// default keeps them unconditionally, with no config gate.
pub fn configured_producer_stages(
    config: &crate::config::Config,
) -> std::collections::BTreeSet<&'static str> {
    let crates = config.crate_universe();
    CONFIGURED_PRODUCERS
        .iter()
        .filter(|p| (p.configured)(config, &crates))
        .map(|p| p.token)
        .collect()
}

/// Stage tokens of every config-gated producer whose payload binary `host_os`
/// natively builds. `host_os` is a `target`-style OS token
/// (`"linux"` / `"macos"` / `"windows"`); an unrecognized value yields an
/// empty list. Order follows `CONFIGURED_PRODUCERS` within the OS group.
///
/// The determinism harness's `--stages`-absent default unions its always-on
/// base with this set so each OS-native installer runs on the shard that
/// builds what it packages — routing one to a shard that lacks its payload
/// binary is how a format silently ships in NO release.
pub fn os_native_producer_tokens(host_os: &str) -> Vec<&'static str> {
    CONFIGURED_PRODUCERS
        .iter()
        .filter(|p| p.native_os == host_os)
        .map(|p| p.token)
        .collect()
}

/// One artifact-producing stage the determinism harness gates on config and
/// routes to the host OS that natively builds its payload binary.
///
/// Single source for both the config-configured producer set
/// ([`configured_producer_stages`]) and the per-host OS-native producer set
/// ([`os_native_producer_tokens`]): adding a producer to `CONFIGURED_PRODUCERS`
/// extends both derivations at once, so the determinism default and the
/// preflight set cannot list a producer the other misses.
struct ConfiguredProducer {
    /// Canonical stage token — matches the determinism harness's `StageId`
    /// token vocabulary and the `--skip=` / `--stages=` names.
    token: &'static str,
    /// `target`-style host-OS token (`"linux"` / `"macos"` / `"windows"`)
    /// whose native toolchain builds this producer's payload binary.
    native_os: &'static str,
    /// Fires when the resolved config carries ≥1 block for this producer
    /// (per-crate blocks unioned across the supplied [`crate::config::Config::crate_universe`];
    /// top-level blocks read off `Config` directly).
    configured: fn(&crate::config::Config, &[&crate::config::CrateConfig]) -> bool,
}

/// Every config-gated artifact producer the determinism harness can verify,
/// with the host OS that natively builds it and the config predicate that
/// decides whether the project configures it.
///
/// Order within each OS group matters for [`os_native_producer_tokens`]:
/// on macOS `appbundle` precedes `dmg`/`pkg` so their `use: appbundle` finds a
/// source `.app`. The always-on base stages (`build` / `source` / `archive` /
/// `checksum` / `sbom` / `sign` / `upx`) are deliberately absent — they carry
/// no installer tool and emit nothing when unconfigured, so the harness keeps
/// them unconditionally, with no config or OS gate.
const CONFIGURED_PRODUCERS: &[ConfiguredProducer] = &[
    ConfiguredProducer {
        token: "nfpm",
        native_os: "linux",
        configured: |_, cs| cs.iter().any(|c| c.nfpms.iter().flatten().next().is_some()),
    },
    ConfiguredProducer {
        token: "makeself",
        native_os: "linux",
        configured: |cfg, _| !cfg.makeselfs.is_empty(),
    },
    ConfiguredProducer {
        token: "snapcraft",
        native_os: "linux",
        configured: |_, cs| {
            cs.iter()
                .any(|c| c.snapcrafts.iter().flatten().next().is_some())
        },
    },
    ConfiguredProducer {
        token: "srpm",
        native_os: "linux",
        configured: |cfg, _| cfg.srpms.is_some(),
    },
    ConfiguredProducer {
        token: "docker",
        native_os: "linux",
        configured: |_, cs| {
            cs.iter()
                .any(|c| c.dockers_v2.iter().flatten().next().is_some())
        },
    },
    ConfiguredProducer {
        token: "appimage",
        native_os: "linux",
        configured: |cfg, _| !cfg.appimages.is_empty(),
    },
    ConfiguredProducer {
        token: "flatpak",
        native_os: "linux",
        configured: |_, cs| {
            cs.iter()
                .any(|c| c.flatpaks.iter().flatten().next().is_some())
        },
    },
    ConfiguredProducer {
        token: "appbundle",
        native_os: "macos",
        configured: |_, cs| {
            cs.iter()
                .any(|c| c.app_bundles.iter().flatten().next().is_some())
        },
    },
    ConfiguredProducer {
        token: "dmg",
        native_os: "macos",
        configured: |_, cs| cs.iter().any(|c| c.dmgs.iter().flatten().next().is_some()),
    },
    ConfiguredProducer {
        token: "pkg",
        native_os: "macos",
        configured: |_, cs| cs.iter().any(|c| c.pkgs.iter().flatten().next().is_some()),
    },
    ConfiguredProducer {
        token: "msi",
        native_os: "windows",
        configured: |_, cs| cs.iter().any(|c| c.msis.iter().flatten().next().is_some()),
    },
    ConfiguredProducer {
        token: "nsis",
        native_os: "windows",
        configured: |_, cs| cs.iter().any(|c| c.nsis.iter().flatten().next().is_some()),
    },
];

/// When the entire string is a single `{{ [.]Env.NAME }}` expression,
/// return `NAME`. Used to decide whether a templated secret field maps to
/// validatable key material from one env var (vs. a composite template,
/// where only presence of the referenced vars can be required).
pub fn sole_env_ref(s: &str) -> Option<String> {
    let t = s.trim();
    if !t.starts_with("{{")
        || crate::template_preprocess::block_len(t) != Some(t.len())
        || t[2..].contains("{{")
    {
        return None;
    }
    let refs = template_env_refs(t);
    let inner = t[2..t.len() - 2].trim();
    let bare = inner.strip_prefix('.').unwrap_or(inner);
    match refs.as_slice() {
        [only] if bare == format!("Env.{only}") => Some(only.clone()),
        _ => None,
    }
}

/// Extract env-var names referenced via cosign's `env://NAME` key scheme.
pub fn env_scheme_refs(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(pos) = rest.find("env://") {
        let tail = &rest[pos + 6..];
        let name: String = tail
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if !name.is_empty() && !out.contains(&name) {
            out.push(name.clone());
        }
        rest = &tail[name.len()..];
    }
    out
}

fn collect_env_names(expr: &str, out: &mut Vec<String>) {
    let mut rest = expr;
    while let Some(pos) = rest.find("Env.") {
        // Accept both `.Env.NAME` (Go-template style the preprocessor
        // translates) and bare `Env.NAME` (native Tera object lookup), but
        // not identifiers that merely end in `Env.` (e.g. `MyEnv.`).
        let preceded_ok = match rest[..pos].chars().next_back() {
            None => true,
            Some(c) => !(c.is_ascii_alphanumeric() || c == '_'),
        };
        let tail = &rest[pos + 4..];
        let name: String = tail
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if preceded_ok && !name.is_empty() && !out.contains(&name) {
            out.push(name.clone());
        }
        rest = &tail[name.len().min(tail.len())..];
    }
}

/// Convenience: map every env reference in a templated config string
/// (both `{{ .Env.X }}` and `env://X` forms) to an [`EnvRequirement`],
/// tagged with `source`.
pub fn env_ref_requirements(source: &str, value: &str) -> Vec<SourcedRequirement> {
    let mut out = Vec::new();
    let refs = template_env_refs(value);
    if !refs.is_empty() {
        out.push(SourcedRequirement::new(
            source,
            EnvRequirement::EnvAllOf { vars: refs },
        ));
    }
    for var in env_scheme_refs(value) {
        out.push(SourcedRequirement::new(
            source,
            EnvRequirement::EnvAllOf { vars: vec![var] },
        ));
    }
    out
}

/// True when a config entry is statically inactive for this run: its
/// `skip:` / `skip_upload:` evaluates truthy, or its `if:` condition
/// renders falsy. Mirrors the run-path gating for requirement derivation —
/// a `skip: true` entry must not demand tools or credentials from
/// preflight. Anything unrenderable is treated as ACTIVE so preflight
/// over-collects and never silently drops a requirement.
///
/// `crate_name` is the crate whose scope the gates render in: the crate
/// that declares the entry, or the crate a top-level entry is read for
/// ([`top_level_entry_inactive`], [`owned_entry_inactive`]). The gates render
/// in that crate's own scope
/// ([`crate_scoped_vars`](crate::crate_scope::crate_scoped_vars)), so a
/// separately tagged crate's `if: '{{ eq .Version "2.0.0" }}'` reads its own
/// version. `None` renders in the scope of the crate the publish pass in
/// progress publishes, else in the run's own; it is right only for a block
/// its stage reads in the run's scope (the `notarize:` block's `skip:`).
///
/// A separately tagged crate with no release tag
/// ([`crate_tag_unresolved`](crate::crate_scope::crate_tag_unresolved)) has
/// no version to read, and the run's scope holds a sibling's, so an entry of
/// it whose gate is a template counts as active and one warning per crate
/// names the crate; a literal gate (`skip: true`) reads no version and is
/// honoured.
pub fn entry_inactive(
    ctx: &crate::context::Context,
    crate_name: Option<&str>,
    skip: Option<&crate::config::StringOrBool>,
    skip_upload: Option<&crate::config::StringOrBool>,
    if_condition: Option<&str>,
) -> bool {
    let owner = crate_name
        .map(str::to_string)
        .or_else(|| crate::crate_scope::publish_pass_crate(ctx));
    let templated = skip.is_some_and(|v| v.is_template())
        || skip_upload.is_some_and(|v| v.is_template())
        || crate::config::active_if_gate(if_condition).is_some_and(|c| c.contains('{'));
    if let Some(name) = owner.as_deref()
        && templated
        && crate::crate_scope::crate_tag_unresolved(ctx, name)
    {
        if ctx.claim_once(&format!("untagged-gate:{name}")) {
            ctx.logger("publish").warn(&untagged_gate_warning(name));
        }
        return false;
    }
    let scoped;
    let vars = match owner {
        Some(name) => match crate::crate_scope::crate_scoped_vars_if_tagged(ctx, &name) {
            Ok(v) => {
                scoped = v;
                &scoped
            }
            // The crate's tag is not a version: the run path stops on it, so
            // the entry counts as active here.
            Err(_) => return false,
        },
        None => ctx.template_vars(),
    };
    let render = |t: &str| crate::template::render(t, vars);
    let truthy = |v: &crate::config::StringOrBool| v.try_evaluates_to_true(render).unwrap_or(false);
    if skip.is_some_and(truthy) || skip_upload.is_some_and(truthy) {
        return true;
    }
    crate::config::active_if_gate(if_condition).is_some_and(|cond| {
        matches!(
            crate::config::evaluate_if_condition(Some(cond), "preflight", render),
            Ok(false)
        )
    })
}

/// The warning for a gated entry of a crate with no release tag
/// ([`entry_inactive`]).
pub fn untagged_gate_warning(crate_name: &str) -> String {
    format!(
        "crate '{crate_name}' has no release tag, so a skip or if template on its entries is read as active rather than under another crate's version"
    )
}

/// [`entry_inactive`] for a top-level entry whose `ids:` can select several
/// crates (`artifactories:`, `uploads:`, `cloudsmiths:`, `gemfury:`, `iru:`,
/// a top-level `homebrew_casks:` entry, the `announce:` block, which the
/// announce stage reads per crate). Inside a publish pass, or when the
/// crates share one version, the gates read the pass's or the run's scope.
/// Otherwise they are read under each crate the entry selects
/// ([`top_level_entry_crates`](crate::crate_scope::top_level_entry_crates)),
/// and the entry is inactive only when it is inactive under every one of
/// them: it publishes for any crate whose version lets it through.
pub fn top_level_entry_inactive(
    ctx: &crate::context::Context,
    ids: Option<&[String]>,
    skip: Option<&crate::config::StringOrBool>,
    skip_upload: Option<&crate::config::StringOrBool>,
    if_condition: Option<&str>,
) -> bool {
    let crates = crate::crate_scope::top_level_entry_crates(ctx, ids);
    if crates.is_empty() {
        return entry_inactive(ctx, None, skip, skip_upload, if_condition);
    }
    crates
        .iter()
        .all(|c| entry_inactive(ctx, Some(c), skip, skip_upload, if_condition))
}

/// [`entry_inactive`] for a repository-level entry published once, under
/// one crate (`npms:`, `pypis:`, `homebrew_cores:`, `mcp:`, `schemastore:`,
/// `dockerhub:`, a top-level `aur_sources:` entry): the gates read the scope
/// of the crate that owns it
/// ([`owned_entry_crate`](crate::crate_scope::owned_entry_crate) of
/// `owner`), the scope it publishes under.
pub fn owned_entry_inactive(
    ctx: &crate::context::Context,
    owner: &str,
    skip: Option<&crate::config::StringOrBool>,
    skip_upload: Option<&crate::config::StringOrBool>,
    if_condition: Option<&str>,
) -> bool {
    let crate_name = crate::crate_scope::owned_entry_crate(ctx, owner);
    entry_inactive(ctx, Some(crate_name), skip, skip_upload, if_condition)
}

/// Requirement for a templated secret-bearing config value with an env-var
/// fallback: a set value declares its `{{ .Env.X }}` references (a literal
/// declares nothing — the credential is inline); an unset value declares
/// the fallback env var the run path reads instead.
pub fn secret_requirement(
    config_value: Option<&str>,
    fallback_env: &str,
) -> Option<EnvRequirement> {
    match config_value.filter(|v| !v.is_empty()) {
        Some(v) => {
            let refs = template_env_refs(v);
            (!refs.is_empty()).then_some(EnvRequirement::EnvAllOf { vars: refs })
        }
        None => Some(EnvRequirement::EnvAllOf {
            vars: vec![fallback_env.to_string()],
        }),
    }
}

/// The union of build targets this run would compile, composed from the
/// enumeration SSOT ([`crate::build_plan::crate_target_list`]) so the rule it
/// applies — planner synthesis, the compile/artifact gate, the skip veto,
/// per-build `targets:` (an explicitly empty list means "skip this build")
/// else `defaults.targets` — cannot drift here. `defaults.targets` falls back
/// to the canonical default matrix (via
/// [`crate::config::Config::effective_default_targets`]).
///
/// A build the planner compiles nothing for — a library crate's materialized
/// `binary: None` build with no matching `--bin` — contributes nothing; a
/// skipped build (`skip:` truthy) contributes nothing; an unrenderable `skip:`
/// counts as active (over-collect). `--single-target` narrows the union to the
/// requested triple (exact match first, then the same OS/arch alias fallback the
/// build stage applies), so a host-only release never demands cross-platform
/// bundler tools.
pub fn configured_build_targets(ctx: &crate::context::Context) -> Vec<String> {
    let default_targets: Vec<String> = ctx.config.effective_default_targets();
    let mut out: Vec<String> = Vec::new();
    let mut push = |t: &str| {
        if !out.iter().any(|x| x == t) {
            out.push(t.to_string());
        }
    };
    for krate in ctx.config.crate_universe() {
        for t in crate::build_plan::crate_target_list(krate, &default_targets, |build| {
            entry_inactive(
                ctx,
                Some(krate.name.as_str()),
                build.skip.as_ref(),
                None,
                None,
            )
        }) {
            push(&t);
        }
    }
    if let Some(single) = ctx.options.single_target.as_deref() {
        if out.iter().any(|t| t == single) {
            out.retain(|t| t == single);
        } else {
            out = crate::partial::find_runtime_target(single, &out)
                .into_iter()
                .collect();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The calls of [`entry_inactive`] in `text` whose crate argument is the
    /// literal `None`, each as the text from the call to its closing paren.
    fn root_scoped_entry_gates(text: &str) -> Vec<String> {
        let mut found = Vec::new();
        let needle = "entry_inactive(";
        let mut from = 0;
        while let Some(at) = text[from..].find(needle) {
            let start = from + at;
            from = start + needle.len();
            let prev = text[..start].chars().next_back();
            if prev.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let mut depth = 1usize;
            let mut end = from;
            for (i, c) in text[from..].char_indices() {
                match c {
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    end = from + i;
                    break;
                }
            }
            let args = &text[from..end];
            let mut depth = 0usize;
            let mut parts = Vec::new();
            let mut part = String::new();
            for c in args.chars() {
                match c {
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' => depth -= 1,
                    ',' if depth == 0 => {
                        parts.push(std::mem::take(&mut part));
                        continue;
                    }
                    _ => {}
                }
                part.push(c);
            }
            parts.push(part);
            if parts.get(1).is_some_and(|p| p.trim() == "None") {
                found.push(
                    text[start..=end]
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" "),
                );
            }
        }
        found
    }

    /// Each body allowed to read an entry's gates in the run's scope, by file
    /// and function, with its reason.
    const ROOT_SCOPED_GATES: &[(&str, &str, &str)] = &[
        (
            "crates/core/src/env_preflight.rs",
            "top_level_entry_inactive",
            "no crate is selected: inside a publish pass, or when the crates share one version, the run's scope is each crate's",
        ),
        (
            "crates/stage-notarize/src/lib.rs",
            "env_requirements",
            "the notarize stage reads the block's skip once, in the run's scope",
        ),
    ];

    fn body_name(body: &str) -> Option<&str> {
        let at = body.find("fn ")? + 3;
        let rest = &body[at..];
        let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_'))?;
        Some(&rest[..end])
    }

    /// A per-crate-capable entry's gates read the scope of the crate it
    /// publishes for: no production body passes `None` as the crate of
    /// [`entry_inactive`] outside `ROOT_SCOPED_GATES`, and every entry there
    /// still matches a call.
    #[cfg(feature = "test-helpers")]
    #[test]
    fn no_entry_gate_is_read_in_the_runs_scope_outside_the_listed_bodies() {
        use crate::test_helpers::test_sources::production_corpus;
        let mut bare = Vec::new();
        let mut used = vec![false; ROOT_SCOPED_GATES.len()];
        for source in production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            for body in &source.bodies {
                let calls = root_scoped_entry_gates(body);
                if calls.is_empty() {
                    continue;
                }
                let name = body_name(body).unwrap_or("");
                match ROOT_SCOPED_GATES
                    .iter()
                    .position(|(file, f, _)| path.ends_with(file) && *f == name)
                {
                    Some(i) => used[i] = true,
                    None => bare.extend(calls.into_iter().map(|c| format!("{path}: {name}: {c}"))),
                }
            }
        }
        assert!(
            bare.is_empty(),
            "these read an entry's gates in the run's scope; pass the crate the entry publishes for \
             (top_level_entry_inactive, owned_entry_inactive) or list the body with its reason:\n{}",
            bare.join("\n")
        );
        let stale: Vec<_> = ROOT_SCOPED_GATES
            .iter()
            .zip(&used)
            .filter(|(_, u)| !**u)
            .map(|((file, f, _), _)| format!("{file}: {f}"))
            .collect();
        assert!(
            stale.is_empty(),
            "stale ROOT_SCOPED_GATES entries: {stale:?}"
        );
    }

    #[test]
    fn the_root_scope_gate_scan_reads_only_a_literal_none_crate() {
        let calls = |t: &str| root_scoped_entry_gates(t);
        assert_eq!(
            calls("entry_inactive(ctx, None, a.skip.as_ref(), None, None)"),
            vec!["entry_inactive(ctx, None, a.skip.as_ref(), None, None)"]
        );
        assert_eq!(
            calls("x::entry_inactive(\n    ctx,\n    None,\n    s,\n    None,\n    g,\n)").len(),
            1
        );
        assert!(calls("entry_inactive(ctx, Some(c), None, None, None)").is_empty());
        assert!(calls("entry_inactive(ctx, f(None), None, None, None)").is_empty());
        assert!(calls("top_level_entry_inactive(ctx, None, s, None, g)").is_empty());
        assert!(calls("owned_entry_inactive(ctx, None, s, None, g)").is_empty());
        assert!(calls("entry_inactive(ctx, crate_name, s, None, g)").is_empty());
    }

    #[test]
    fn configured_producer_stages_reports_only_present_blocks() {
        use crate::config::{Config, CrateConfig, FlatpakConfig, NfpmConfig, SrpmConfig};

        // Empty config configures no producers.
        let empty = Config {
            crates: vec![CrateConfig {
                name: "x".to_string(),
                path: ".".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(configured_producer_stages(&empty).is_empty());

        // A per-crate block (nfpm/flatpak) and a top-level block (srpm) each
        // report their token; nothing else does.
        let configured = Config {
            crates: vec![CrateConfig {
                name: "x".to_string(),
                path: ".".to_string(),
                nfpms: Some(vec![NfpmConfig::default()]),
                flatpaks: Some(vec![FlatpakConfig::default()]),
                ..Default::default()
            }],
            srpms: Some(SrpmConfig::default()),
            ..Default::default()
        };
        let got = configured_producer_stages(&configured);
        assert!(got.contains("nfpm"));
        assert!(got.contains("flatpak"));
        assert!(got.contains("srpm"));
        assert!(!got.contains("docker"));
        assert!(!got.contains("appimage"));
        // Always-on base stages are never enumerated here.
        assert!(!got.contains("build"));
        assert!(!got.contains("archive"));

        // A `Some(empty vec)` block is NOT "configured".
        let empty_vec = Config {
            crates: vec![CrateConfig {
                name: "x".to_string(),
                path: ".".to_string(),
                nfpms: Some(vec![]),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(!configured_producer_stages(&empty_vec).contains("nfpm"));
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn all_pass_probes() -> EnvProbes<'static> {
        EnvProbes {
            tool: &|_| true,
            endpoint: &|_| Ok(()),
            docker: &|| true,
        }
    }

    fn req(source: &str, r: EnvRequirement) -> SourcedRequirement {
        SourcedRequirement::new(source, r)
    }

    #[test]
    fn empty_requirements_pass() {
        let report = evaluate(&[], &no_env, &all_pass_probes());
        assert!(report.ok());
        assert_eq!(report.checks, 0);
    }

    #[test]
    fn advisory_tool_failure_warns_and_does_not_fail_the_gate() {
        // A missing ADVISORY tool (the cross-compile toolchain the build stage
        // falls back from) must show as a warning and the gate passes —
        // the regression that made `anodizer release` abort on any box without
        // zig/cargo-zigbuild.
        let none = EnvProbes {
            tool: &|_| false,
            endpoint: &|_| Ok(()),
            docker: &|| true,
        };
        let reqs = vec![SourcedRequirement::new_advisory(
            "stage:build",
            EnvRequirement::Tool { name: "zig".into() },
        )];
        let report = evaluate(&reqs, &no_env, &none);
        assert!(report.ok(), "advisory failure must not flip ok()");
        assert!(report.failures.is_empty());
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].message.contains("zig"));
        assert_eq!(report.checks, 1);
    }

    #[test]
    fn hard_source_overrides_advisory_for_the_same_tool() {
        // A tool needed by BOTH a hard and an advisory source is a gate failure
        // when absent: one hard need is enough. (Guards the dedup's advisory AND.)
        let none = EnvProbes {
            tool: &|_| false,
            endpoint: &|_| Ok(()),
            docker: &|| true,
        };
        let reqs = vec![
            SourcedRequirement::new_advisory(
                "stage:build",
                EnvRequirement::Tool { name: "cc".into() },
            ),
            SourcedRequirement::new("stage:other", EnvRequirement::Tool { name: "cc".into() }),
        ];
        let report = evaluate(&reqs, &no_env, &none);
        assert!(
            !report.ok(),
            "a hard source makes the merged check blocking"
        );
        assert_eq!(report.failures.len(), 1);
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn advisory_merge_is_order_independent_and_holds_for_many_advisory_sources() {
        // The dedup `advisory = advisory && sr.advisory` must be commutative:
        // hard-THEN-advisory blocks just like advisory-then-hard, and a tool
        // needed only by several advisory sources stays a warning. `cc` is
        // hard-first then advisory; `zig` is advisory from two sources.
        let none = EnvProbes {
            tool: &|_| false,
            endpoint: &|_| Ok(()),
            docker: &|| true,
        };
        let reqs = vec![
            SourcedRequirement::new("stage:other", EnvRequirement::Tool { name: "cc".into() }),
            SourcedRequirement::new_advisory(
                "stage:build",
                EnvRequirement::Tool { name: "cc".into() },
            ),
            SourcedRequirement::new_advisory(
                "stage:build",
                EnvRequirement::Tool { name: "zig".into() },
            ),
            SourcedRequirement::new_advisory(
                "stage:archive",
                EnvRequirement::Tool { name: "zig".into() },
            ),
        ];
        let report = evaluate(&reqs, &no_env, &none);
        assert_eq!(report.checks, 2, "cc and zig dedup to two checks");
        assert!(
            !report.ok(),
            "hard-first cc still blocks regardless of order"
        );
        assert_eq!(report.failures.len(), 1);
        assert!(report.failures[0].message.contains("cc"));
        assert_eq!(
            report.warnings.len(),
            1,
            "zig stays a single advisory warning"
        );
        assert!(report.warnings[0].message.contains("zig"));
        // Both advisory sources are credited as needing zig.
        assert_eq!(report.warnings[0].needed_by.len(), 2);
    }

    #[test]
    fn tool_any_of_passes_when_one_is_present() {
        let ladder = EnvRequirement::ToolAnyOf {
            names: vec!["hdiutil".into(), "genisoimage".into(), "mkisofs".into()],
        };
        let probes = EnvProbes {
            tool: &|name| name == "mkisofs",
            endpoint: &|_| Ok(()),
            docker: &|| true,
        };
        let report = evaluate(&[req("stage:dmg", ladder.clone())], &no_env, &probes);
        assert!(report.ok(), "one available tool must satisfy the ladder");

        let none_available = EnvProbes {
            tool: &|_| false,
            endpoint: &|_| Ok(()),
            docker: &|| true,
        };
        let report = evaluate(&[req("stage:dmg", ladder)], &no_env, &none_available);
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].kind, FailureKind::MissingTool);
        assert!(
            report.failures[0].message.contains("hdiutil")
                && report.failures[0].message.contains("mkisofs"),
            "message must list the whole ladder: {}",
            report.failures[0].message
        );
    }

    #[test]
    fn collects_all_failures_in_one_pass() {
        let reqs = vec![
            req(
                "stage:nfpm",
                EnvRequirement::Tool {
                    name: "nfpm".into(),
                },
            ),
            req(
                "publish:cargo",
                EnvRequirement::EnvAllOf {
                    vars: vec!["CARGO_REGISTRY_TOKEN".into()],
                },
            ),
            req("stage:docker", EnvRequirement::DockerDaemon),
            req(
                "stage:blob",
                EnvRequirement::Endpoint {
                    url: "http://minio.example".into(),
                },
            ),
        ];
        let probes = EnvProbes {
            tool: &|_| false,
            endpoint: &|_| Err("connection refused".into()),
            docker: &|| false,
        };
        let report = evaluate(&reqs, &no_env, &probes);
        assert_eq!(report.checks, 4);
        assert_eq!(
            report.failures.len(),
            4,
            "every failure must be reported in one pass: {report}"
        );
    }

    #[test]
    fn classifies_tool_vs_env_failures() {
        let reqs = vec![
            req(
                "a",
                EnvRequirement::Tool {
                    name: "syft".into(),
                },
            ),
            req(
                "b",
                EnvRequirement::EnvAllOf {
                    vars: vec!["NPM_TOKEN".into()],
                },
            ),
        ];
        let probes = EnvProbes {
            tool: &|_| false,
            endpoint: &|_| Ok(()),
            docker: &|| true,
        };
        let report = evaluate(&reqs, &no_env, &probes);
        assert_eq!(report.failures[0].kind, FailureKind::MissingTool);
        assert_eq!(report.failures[1].kind, FailureKind::MissingEnv);
    }

    #[test]
    fn dedup_merges_sources_for_identical_requirements() {
        let reqs = vec![
            req(
                "publish:homebrew",
                EnvRequirement::Tool { name: "git".into() },
            ),
            req("publish:scoop", EnvRequirement::Tool { name: "git".into() }),
            req(
                "publish:homebrew",
                EnvRequirement::Tool { name: "git".into() },
            ),
        ];
        let probes = EnvProbes {
            tool: &|_| false,
            endpoint: &|_| Ok(()),
            docker: &|| true,
        };
        let report = evaluate(&reqs, &no_env, &probes);
        assert_eq!(report.checks, 1, "identical requirements must merge");
        assert_eq!(
            report.failures[0].needed_by,
            vec!["publish:homebrew".to_string(), "publish:scoop".to_string()]
        );
    }

    #[test]
    fn env_any_of_passes_when_one_var_present() {
        let reqs = vec![req(
            "publish:release",
            EnvRequirement::EnvAnyOf {
                vars: vec!["ANODIZER_GITHUB_TOKEN".into(), "GITHUB_TOKEN".into()],
            },
        )];
        let env = |k: &str| (k == "GITHUB_TOKEN").then(|| "tok".to_string());
        let report = evaluate(&reqs, &env, &all_pass_probes());
        assert!(report.ok(), "{report}");
    }

    #[test]
    fn empty_env_value_counts_as_missing() {
        let reqs = vec![req(
            "s",
            EnvRequirement::EnvAllOf {
                vars: vec!["EMPTY_VAR".into()],
            },
        )];
        let env = |_: &str| Some(String::new());
        let report = evaluate(&reqs, &env, &all_pass_probes());
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].kind, FailureKind::MissingEnv);
    }

    #[test]
    fn report_never_echoes_secret_values() {
        const SECRET: &str = "hunter2-super-secret-value";
        let reqs = vec![
            req(
                "publish:aur",
                EnvRequirement::KeyEnv {
                    kind: KeyKind::SshPrivate,
                    var: "AUR_SSH_KEY".into(),
                },
            ),
            req(
                "stage:sign",
                EnvRequirement::KeyEnv {
                    kind: KeyKind::Cosign,
                    var: "COSIGN_KEY".into(),
                },
            ),
        ];
        // Both vars hold the secret but are structurally invalid keys, so
        // both checks fail — the failure text must never leak the value.
        let env = |_: &str| Some(SECRET.to_string());
        let report = evaluate(&reqs, &env, &all_pass_probes());
        assert_eq!(report.failures.len(), 2);
        let rendered = report.to_string();
        assert!(
            !rendered.contains(SECRET),
            "report leaked a secret value: {rendered}"
        );
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains(SECRET), "json report leaked a secret value");
    }

    #[test]
    fn ssh_key_valid_openssh_block_passes() {
        let key = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaA==\n-----END OPENSSH PRIVATE KEY-----\n";
        assert!(validate_key_material(KeyKind::SshPrivate, key).is_ok());
    }

    #[test]
    fn ssh_key_missing_trailing_newline_passes() {
        let key =
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaA==\n-----END OPENSSH PRIVATE KEY-----";
        assert!(validate_key_material(KeyKind::SshPrivate, key).is_ok());
    }

    #[test]
    fn ssh_key_garbage_is_rejected_without_echo() {
        let err = validate_key_material(KeyKind::SshPrivate, "not-a-key-material").unwrap_err();
        assert!(!err.contains("not-a-key-material"));
    }

    #[test]
    fn pgp_armored_and_binary_pass_garbage_fails() {
        let armored =
            "-----BEGIN PGP PRIVATE KEY BLOCK-----\nxx\n-----END PGP PRIVATE KEY BLOCK-----\n";
        assert!(validate_key_material(KeyKind::PgpPrivate, armored).is_ok());
        // 0x95 = binary OpenPGP secret-key packet tag byte.
        let binary = "\u{95}binarystuff";
        assert!(validate_key_material(KeyKind::PgpPrivate, binary).is_ok());
        assert!(validate_key_material(KeyKind::PgpPrivate, "plain text").is_err());
    }

    #[test]
    fn cosign_sigstore_header_passes() {
        let key = "-----BEGIN ENCRYPTED SIGSTORE PRIVATE KEY-----\nxx\n-----END ENCRYPTED SIGSTORE PRIVATE KEY-----\n";
        assert!(validate_key_material(KeyKind::Cosign, key).is_ok());
        assert!(validate_key_material(KeyKind::Cosign, "ghp_token").is_err());
    }

    #[test]
    fn key_env_missing_var_classifies_as_missing_env() {
        let reqs = vec![req(
            "publish:aur",
            EnvRequirement::KeyEnv {
                kind: KeyKind::SshPrivate,
                var: "AUR_SSH_KEY".into(),
            },
        )];
        let report = evaluate(&reqs, &no_env, &all_pass_probes());
        assert_eq!(report.failures[0].kind, FailureKind::MissingEnv);
    }

    #[test]
    fn key_file_missing_and_invalid_are_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent.key");
        let invalid = dir.path().join("invalid.key");
        std::fs::write(&invalid, "not a pgp key").unwrap();
        let reqs = vec![
            req(
                "stage:nfpm",
                EnvRequirement::KeyFile {
                    kind: KeyKind::PgpPrivate,
                    path: missing.display().to_string(),
                },
            ),
            req(
                "stage:nfpm",
                EnvRequirement::KeyFile {
                    kind: KeyKind::PgpPrivate,
                    path: invalid.display().to_string(),
                },
            ),
        ];
        let report = evaluate(&reqs, &no_env, &all_pass_probes());
        assert_eq!(report.failures.len(), 2);
        assert!(
            report
                .failures
                .iter()
                .all(|f| f.kind == FailureKind::BadKeyMaterial)
        );
    }

    #[test]
    fn template_env_refs_handles_both_styles_and_default_filter() {
        assert_eq!(
            template_env_refs("{{ .Env.AUR_SSH_KEY }}"),
            vec!["AUR_SSH_KEY"]
        );
        assert_eq!(
            template_env_refs("{{ Env.MINIO_ENDPOINT }}/bucket"),
            vec!["MINIO_ENDPOINT"]
        );
        assert_eq!(
            template_env_refs("{{ Env.A }}-{{ .Env.B }}"),
            vec!["A", "B"]
        );
        assert!(
            template_env_refs(r#"{{ Env.OPTIONAL | default(value="x") }}"#).is_empty(),
            "default()-filtered refs are satisfiable without the var"
        );
        assert!(template_env_refs("no refs here").is_empty());
        assert!(
            template_env_refs("{{ MyEnv.NOT_AN_ENV }}").is_empty(),
            "identifiers ending in 'Env.' must not match"
        );
    }

    #[test]
    fn sole_env_ref_only_matches_whole_single_expressions() {
        assert_eq!(
            sole_env_ref("{{ .Env.AUR_SSH_KEY }}"),
            Some("AUR_SSH_KEY".to_string())
        );
        assert_eq!(
            sole_env_ref("{{ Env.AUR_SSH_KEY }}"),
            Some("AUR_SSH_KEY".to_string())
        );
        assert_eq!(sole_env_ref("prefix {{ .Env.X }}"), None);
        assert_eq!(sole_env_ref("{{ .Env.X }}{{ .Env.Y }}"), None);
        assert_eq!(sole_env_ref("/path/to/key"), None);
    }

    #[test]
    fn env_scheme_refs_extracts_cosign_style() {
        assert_eq!(
            env_scheme_refs("--key=env://COSIGN_KEY"),
            vec!["COSIGN_KEY"]
        );
        assert!(env_scheme_refs("--key=cosign.key").is_empty());
    }

    #[test]
    fn endpoint_failure_includes_url_and_reason() {
        let reqs = vec![req(
            "stage:blob",
            EnvRequirement::Endpoint {
                url: "http://minio.local:9000".into(),
            },
        )];
        let probes = EnvProbes {
            tool: &|_| true,
            endpoint: &|_| Err("timed out".into()),
            docker: &|| true,
        };
        let report = evaluate(&reqs, &no_env, &probes);
        assert!(
            report.failures[0]
                .message
                .contains("http://minio.local:9000")
        );
        assert!(report.failures[0].message.contains("timed out"));
    }

    /// The endpoint is the rendered `blobs[].endpoint`, which a template can
    /// put a token into, so the failure names its origin alone.
    #[test]
    fn endpoint_failure_names_the_origin_without_a_rendered_secret() {
        let reqs = vec![req(
            "stage:blob",
            EnvRequirement::Endpoint {
                url: "http://minio.local:9000/GISTSECRETid4242/ep?sig=GISTSECRETid4242".into(),
            },
        )];
        let probes = EnvProbes {
            tool: &|_| true,
            endpoint: &|_| Err("timed out".into()),
            docker: &|| true,
        };
        let report = evaluate(&reqs, &no_env, &probes);
        let msg = &report.failures[0].message;
        assert!(!msg.contains("GISTSECRET"), "the secret was printed: {msg}");
        assert!(msg.contains("'http://minio.local:9000'"), "{msg}");
    }

    #[test]
    fn configured_build_targets_mirror_build_resolution() {
        use crate::config::{BuildConfig, Config, CrateConfig, StringOrBool};
        use crate::context::{Context, ContextOptions};

        let krate = |name: &str, builds: Option<Vec<BuildConfig>>| CrateConfig {
            name: name.to_string(),
            builds,
            ..Default::default()
        };

        // A producing build with targets unset inherits the default matrix.
        // (A `binary` clears the planner's compile/artifact gate; a `binary:
        // None` build on a crate with no `--bin` would compile nothing.)
        let config = Config {
            crates: vec![krate(
                "app",
                Some(vec![BuildConfig {
                    binary: Some("app".to_string()),
                    ..Default::default()
                }]),
            )],
            ..Default::default()
        };
        let ctx = Context::new(config, ContextOptions::default());
        assert_eq!(
            configured_build_targets(&ctx),
            crate::target::DEFAULT_TARGETS
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );

        // Explicit per-build targets win; a skipped build and an
        // explicitly-empty target list contribute nothing; the union spans
        // crates. Each producing build carries a `binary` so it clears the
        // compile/artifact gate.
        let config = Config {
            crates: vec![
                krate(
                    "app",
                    Some(vec![
                        BuildConfig {
                            binary: Some("app".to_string()),
                            targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
                            ..Default::default()
                        },
                        BuildConfig {
                            binary: Some("app".to_string()),
                            targets: Some(vec!["x86_64-pc-windows-msvc".to_string()]),
                            skip: Some(StringOrBool::Bool(true)),
                            ..Default::default()
                        },
                    ]),
                ),
                krate(
                    "helper",
                    Some(vec![BuildConfig {
                        binary: Some("helper".to_string()),
                        targets: Some(vec![
                            "aarch64-apple-darwin".to_string(),
                            "x86_64-unknown-linux-gnu".to_string(),
                        ]),
                        ..Default::default()
                    }]),
                ),
            ],
            ..Default::default()
        };
        let ctx = Context::new(config.clone(), ContextOptions::default());
        assert_eq!(
            configured_build_targets(&ctx),
            vec![
                "x86_64-unknown-linux-gnu".to_string(),
                "aarch64-apple-darwin".to_string(),
            ]
        );

        // --single-target narrows the union to the requested triple.
        let ctx = Context::new(
            config,
            ContextOptions {
                single_target: Some("aarch64-apple-darwin".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(
            configured_build_targets(&ctx),
            vec!["aarch64-apple-darwin".to_string()]
        );
    }

    /// Preflight's union must be the enumeration SSOT's answer, crate by
    /// crate, read from that rule itself. A copy stops moving the
    /// moment the SSOT learns anything — a new gate, a different reading of an
    /// explicitly empty `targets:` — and preflight then demands (or omits)
    /// toolchains for a matrix the build stage does not compile.
    #[test]
    fn the_preflight_target_union_is_the_enumeration_ssots_answer() {
        use crate::config::{BuildConfig, Config, CrateConfig, StringOrBool};
        use crate::context::{Context, ContextOptions};

        // Every entry names its targets: the union must then be exactly what
        // the SSOT enumerates, with no default matrix masking a rule the copy
        // read differently.
        let build = |binary: &str, targets: Option<Vec<&str>>, skip: bool| BuildConfig {
            binary: Some(binary.to_string()),
            targets: targets.map(|ts| ts.iter().map(|t| (*t).to_string()).collect()),
            skip: skip.then_some(StringOrBool::Bool(true)),
            ..Default::default()
        };
        let config = Config {
            crates: vec![
                CrateConfig {
                    name: "app".to_string(),
                    builds: Some(vec![
                        build("app", Some(vec!["x86_64-unknown-linux-gnu"]), false),
                        build("app", Some(vec!["x86_64-pc-windows-msvc"]), true),
                        build("app", Some(vec![]), false),
                    ]),
                    ..Default::default()
                },
                CrateConfig {
                    name: "helper".to_string(),
                    builds: Some(vec![build(
                        "helper",
                        Some(vec!["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"]),
                        false,
                    )]),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let ctx = Context::new(config, ContextOptions::default());
        let default_targets = ctx.config.effective_default_targets();
        let mut expected: Vec<String> = Vec::new();
        for krate in ctx.config.crate_universe() {
            for t in crate::build_plan::crate_target_list(krate, &default_targets, |b| {
                entry_inactive(&ctx, Some(krate.name.as_str()), b.skip.as_ref(), None, None)
            }) {
                if !expected.contains(&t) {
                    expected.push(t);
                }
            }
        }
        assert_eq!(configured_build_targets(&ctx), expected);
    }

    #[test]
    fn configured_build_targets_no_bin_crate_with_defaults_builds_template_contributes_nothing() {
        use crate::config::{BuildConfig, Config, CrateConfig};
        use crate::context::{Context, ContextOptions};

        // A library crate (no src/main.rs, no [[bin]]) that inherited a
        // `defaults.builds` template carries a build with `binary: None`. The
        // planner's compile/artifact gate compiles nothing for it, so the
        // preflight target union must be empty — no cross bundler tools demanded.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"lib\"\nversion = \"0.0.0\"\n",
        )
        .unwrap();
        let config = Config {
            crates: vec![CrateConfig {
                name: "lib".to_string(),
                path: dir.path().to_string_lossy().into_owned(),
                builds: Some(vec![BuildConfig {
                    // binary: None — the materialized template default.
                    targets: Some(vec!["aarch64-unknown-linux-gnu".to_string()]),
                    ..Default::default()
                }]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let ctx = Context::new(config, ContextOptions::default());
        assert!(
            configured_build_targets(&ctx).is_empty(),
            "library crate with a binary:None template build compiles nothing",
        );
    }

    #[test]
    fn template_env_refs_reads_each_block_past_a_close_delimiter_in_a_string() {
        assert_eq!(
            template_env_refs(r#"{{ "}}" ~ .Env.A }}-{{ "}}" | default(value=.Env.B) }}"#),
            vec!["A".to_string()],
            "each block runs to its own close, so A is read and B keeps its default"
        );
    }

    /// A crate's `skip:` and `if:` read the version of the crate that
    /// declares the entry: `app`'s gate on its own version is active and a
    /// gate on any other version is inactive, in every config mode. Per
    /// crate the root scope is `core`'s `1.0.0`, so a gate on `1.0.0` for
    /// `app` (released as `2.0.0`) is inactive there and active in the
    /// single-crate and lockstep modes, where both crates are `1.0.0`. A
    /// top-level entry reads the publish pass's crate.
    #[test]
    fn a_crates_skip_and_if_gates_read_its_own_version_in_every_config_mode() {
        use crate::config::StringOrBool;
        use crate::context::ContextOptions;
        use crate::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
        };
        for mode in SCOPE_MODES {
            let repo = two_family_repo();
            let mut ctx = scope_mode_ctx(
                repo.path(),
                scope_mode_config(mode, |_| {}),
                ContextOptions::default(),
            );
            let own = scope_mode_version(mode, "app");
            for version in ["1.0.0", "2.0.0", "9.9.9"] {
                let gate = format!(r#"{{{{ eq .Version "{version}" }}}}"#);
                let skip = StringOrBool::String(format!(r#"{{{{ ne .Version "{version}" }}}}"#));
                let expect_inactive = version != own;
                assert_eq!(
                    entry_inactive(&ctx, Some("app"), None, None, Some(&gate)),
                    expect_inactive,
                    "{mode}: if {gate} for app at {own}"
                );
                assert_eq!(
                    entry_inactive(&ctx, Some("app"), Some(&skip), None, None),
                    expect_inactive,
                    "{mode}: skip {skip:?} for app at {own}"
                );
                assert_eq!(
                    entry_inactive(&ctx, Some("app"), None, Some(&skip), None),
                    expect_inactive,
                    "{mode}: skip_upload {skip:?} for app at {own}"
                );
                ctx.publish_pass = Some(crate::crate_scope::PublishPass {
                    crate_name: "app".to_string(),
                    run_selection: Vec::new(),
                    run_artifacts: Vec::new(),
                });
                assert_eq!(
                    entry_inactive(&ctx, None, None, None, Some(&gate)),
                    expect_inactive,
                    "{mode}: a top-level entry in app's pass reads {own}"
                );
                ctx.publish_pass = None;
            }
        }
    }
}
