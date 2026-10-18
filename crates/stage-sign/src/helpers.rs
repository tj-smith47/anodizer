//! Pure helpers for sign-stage decisions: artifact-kind filter resolution,
//! signature-path templating, stdin plumbing, default-cmd discovery, and
//! shell-style variable expansion. Lifted out of the SignStage monolith
//! so the per-decision logic is independently reviewable.

use anodizer_core::run::RecordedCommand as _;
use std::collections::HashMap;
use std::process::Stdio;

use anyhow::{Context as _, Result};

use anodizer_core::artifact::ArtifactKind;
use anodizer_core::config::SignConfig;
use anodizer_core::env_expand::expand_with_preserve;
use anodizer_core::template::TemplateVars;

/// The complete set of recognized `signs[].artifacts` /
/// `docker_signs[].artifacts` filter strings, in match-arm order.
///
/// This is the single source of truth shared between the runtime resolver
/// (`should_sign_artifact`) and the config-time validator
/// (`anodizer check config`). The `valid_filters_match_resolver` drift-guard
/// test asserts every entry here is accepted by `should_sign_artifact` and
/// that the resolver rejects anything not listed, so the two cannot diverge.
pub const VALID_SIGN_ARTIFACT_FILTERS: &[&str] = &[
    "none",
    "all",
    "any",
    "source",
    "archive",
    "binary",
    "package",
    "installer",
    "diskimage",
    "sbom",
    "snap",
    "macos_package",
    "checksum",
    "windows",
];

/// Whether a sign config's `if:` lets the config run at all. In a workspace
/// whose crates tag separately each crate's version differs, so the gate is
/// read per artifact by [`if_gate_admits_crate`] and the config always runs.
pub(crate) fn if_gate_admits_config(
    ctx: &anodizer_core::context::Context,
    if_condition: Option<&str>,
    label: &str,
) -> Result<bool> {
    if anodizer_core::crate_scope::crates_tagged_separately(ctx) {
        return Ok(true);
    }
    anodizer_core::config::evaluate_if_condition(if_condition, label, |t| ctx.render_template(t))
}

/// Whether a sign config's `if:` admits an artifact of `crate_name`: read in
/// that crate's scope when the crates tag separately, and always true
/// otherwise, where [`if_gate_admits_config`] already read it for the config.
pub(crate) fn if_gate_admits_crate(
    ctx: &anodizer_core::context::Context,
    if_condition: Option<&str>,
    crate_name: &str,
) -> Result<bool> {
    if !anodizer_core::crate_scope::crates_tagged_separately(ctx) {
        return Ok(true);
    }
    Ok(anodizer_core::entry_gate::artifact_gate(ctx, crate_name, None, if_condition)?.is_active())
}

/// Returns `true` if an artifact of `kind` should be signed given the `filter`
/// string from `SignConfig::artifacts` / `DockerSignConfig::artifacts`.
///
/// Filter values:
/// - `"none"`          → nothing is signed
/// - `"all"` / `"any"` → the PRIMARY subject kinds
///   (`signable_subject_kinds()`: Archive, UploadableBinary, SourceArchive,
///   UploadableFile, Makeself, AppImage, LinuxPackage, Flatpak, SourceRpm,
///   Installer, DiskImage, MacOsPackage, Sbom) PLUS every `Checksum`
///   (combined `checksums.txt` AND per-artifact split `.sha256` sidecars).
///   `Signature` and `Certificate` ARE excluded: signing a signature is never valid. Signing a checksum
///   yields one legitimate `X.sha256.sig` and CANNOT recurse — see below.
/// - `"source"`        → only `ArtifactKind::SourceArchive`
/// - `"archive"`       → only `ArtifactKind::Archive`
/// - `"binary"`        → `ArtifactKind::Binary` and
///   `ArtifactKind::UniversalBinary`, so a lipo-merged macOS universal binary
///   is signed under the default filter. `ids` still discriminates, and a
///   universal binary is selected by its own `universal_binaries.id`, not by
///   the source build IDs it was merged from
/// - `"package"`       → only `ArtifactKind::LinuxPackage`
/// - `"installer"`     → only `ArtifactKind::Installer`
/// - `"diskimage"`     → only `ArtifactKind::DiskImage`
/// - `"sbom"`          → only `ArtifactKind::Sbom`
/// - `"snap"`          → only `ArtifactKind::Snap`
/// - `"macos_package"` → only `ArtifactKind::MacOsPackage`
/// - `"checksum"`      → every `ArtifactKind::Checksum`, combined file and
///   per-artifact split sidecars alike. Each yields one `X.sha256.sig`.
///
/// ## Why this cannot recurse into `X.sha256.sig.sha256`
///
/// Signing a checksum produces a `Signature` (`X.sha256.sig`). The
/// anti-recursion guard is NOT in this filter — it is upstream. Two upstream
/// facts close
/// the loop: the checksum stage's subject set is
/// `checksummable_subject_kinds()` (PRIMARY only — it never hashes a `.sig`
/// or a `.sha256`), and
/// `refresh_combined_checksums` skips every `is_derived_sidecar_kind`. So a
/// freshly-produced `X.sha256.sig` is never re-checksummed (no third level
/// forms) and never re-signed (`Signature` is excluded here). The second
/// level `X.sha256.sig` is legitimate; the third level is unrepresentable.
///
/// Any other value returns an error.
pub(crate) fn should_sign_artifact(kind: ArtifactKind, filter: &str) -> Result<bool> {
    match filter {
        "none" => Ok(false),
        "all" | "any" => Ok(
            anodizer_core::artifact::signable_subject_kinds().contains(&kind)
                || kind == ArtifactKind::Checksum,
        ),
        "source" => Ok(kind == ArtifactKind::SourceArchive),
        "archive" => Ok(kind == ArtifactKind::Archive),
        "binary" => Ok(matches!(
            kind,
            ArtifactKind::Binary | ArtifactKind::UniversalBinary
        )),
        "package" => Ok(kind == ArtifactKind::LinuxPackage),
        "installer" => Ok(kind == ArtifactKind::Installer),
        "diskimage" => Ok(kind == ArtifactKind::DiskImage),
        "sbom" => Ok(kind == ArtifactKind::Sbom),
        "snap" => Ok(kind == ArtifactKind::Snap),
        "macos_package" => Ok(kind == ArtifactKind::MacOsPackage),
        "checksum" => Ok(kind == ArtifactKind::Checksum),
        // The "windows" selector (Authenticode backend) is a two-step filter:
        // the kind pre-filter here admits the container kinds that a Windows
        // PE/MSI/DLL can end up in (.exe → Binary, .msi/NSIS → Installer,
        // .dll → Library), and the EXTENSION refinement happens in
        // `process_sign_configs` where the artifact path is in scope. The kind
        // alone is insufficient (a Linux ELF is also Binary), so this MUST be
        // paired with `windows_artifact_extension_matches` on the path.
        "windows" => Ok(matches!(
            kind,
            ArtifactKind::Binary | ArtifactKind::Installer | ArtifactKind::Library
        )),
        other => anyhow::bail!("invalid sign artifacts filter: {other}"),
    }
}

/// Every artifact kind an `artifacts:` filter can admit — the universe
/// [`sign_filters_can_overlap`] asks `should_sign_artifact` about.
///
/// Unioned from the kind sets core already publishes rather than listed
/// here, so a kind added to one of them joins this question with no second
/// enumeration to keep in step.
fn filterable_kinds() -> impl Iterator<Item = ArtifactKind> {
    anodizer_core::artifact::size_reportable_kinds()
        .iter()
        .chain(anodizer_core::artifact::signable_subject_kinds())
        .copied()
}

/// Whether two `artifacts:` filters can ever select one artifact.
///
/// Asked of RESOLVED filter strings — the slice's own default (`"none"` for
/// `signs:`, `"binary"` for `binary_signs:`) already applied — and answered
/// by `should_sign_artifact` itself, so the kinds each value admits are
/// spelled once, where the run reads them.
///
/// A value the resolver does not recognize admits nothing here. That run
/// fails rather than signing, so a diagnostic built on this answer says
/// nothing about a config that is already broken for another reason.
pub fn sign_filters_can_overlap(left: &str, right: &str) -> bool {
    filterable_kinds().any(|kind| {
        should_sign_artifact(kind, left).unwrap_or(false)
            && should_sign_artifact(kind, right).unwrap_or(false)
    })
}

/// File extensions an Authenticode (`artifacts: windows`) signer can sign.
///
/// The `"windows"` kind pre-filter (`should_sign_artifact`) admits
/// Binary/Installer/Library — but a Linux ELF is also `Binary`, so the
/// final say is this extension check against the artifact's on-disk path.
pub(crate) const WINDOWS_SIGNABLE_EXTENSIONS: &[&str] = &["exe", "msi", "dll"];

/// `true` when `path` ends in a Windows-signable extension
/// (`.exe`, `.msi`, `.dll`, case-insensitive).
///
/// Paired with the `"windows"` kind pre-filter so the Authenticode backend
/// signs a Windows `.exe` Binary but skips a Linux ELF Binary that shares the
/// `ArtifactKind::Binary` kind but carries no signable extension.
pub(crate) fn windows_artifact_extension_matches(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            let lower = ext.to_ascii_lowercase();
            WINDOWS_SIGNABLE_EXTENSIONS.contains(&lower.as_str())
        })
        .unwrap_or(false)
}

/// Build the derived signer argv for an Authenticode sign job.
///
/// Pure function — no I/O, no `Context` — so the exact argv is unit-testable.
/// Two shapes depending on `tool`:
///
/// - **osslsigncode** (Linux/cross): `sign -pkcs12 <cert> [-pass <pw>]
///   [-n <name>] [-i <url>] -ts <ts_url> -in <artifact> -out <out_tmp>`.
///   osslsigncode requires distinct `-in`/`-out`, so the caller writes to a
///   sibling temp then atomically renames it over the original on success.
/// - **signtool** (Windows-native): `sign /f <cert> [/p <pw>] /fd sha256
///   /tr <ts_url> /td sha256 [/d <name>] [/du <url>] <artifact>` — signs in
///   place, so `out_tmp` is unused.
///
/// `password` is passed in argv (`-pass` / `/p`); the caller is responsible
/// for redacting it from any echoed command line and spawn output.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_authenticode_argv(
    tool: &str,
    cert_path: &str,
    password: Option<&str>,
    timestamp_url: &str,
    name: Option<&str>,
    url: Option<&str>,
    artifact_path: &str,
    out_tmp: &str,
) -> Vec<String> {
    let tool_base = std::path::Path::new(tool)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(tool);
    let mut args: Vec<String> = Vec::new();
    if tool_base.starts_with("signtool") {
        args.push("sign".to_string());
        args.push("/f".to_string());
        args.push(cert_path.to_string());
        if let Some(pw) = password {
            args.push("/p".to_string());
            args.push(pw.to_string());
        }
        args.push("/fd".to_string());
        args.push("sha256".to_string());
        args.push("/tr".to_string());
        args.push(timestamp_url.to_string());
        args.push("/td".to_string());
        args.push("sha256".to_string());
        if let Some(n) = name {
            args.push("/d".to_string());
            args.push(n.to_string());
        }
        if let Some(u) = url {
            args.push("/du".to_string());
            args.push(u.to_string());
        }
        args.push(artifact_path.to_string());
    } else {
        // osslsigncode (the cross/Linux default and any other tool name).
        args.push("sign".to_string());
        args.push("-pkcs12".to_string());
        args.push(cert_path.to_string());
        if let Some(pw) = password {
            args.push("-pass".to_string());
            args.push(pw.to_string());
        }
        if let Some(n) = name {
            args.push("-n".to_string());
            args.push(n.to_string());
        }
        if let Some(u) = url {
            args.push("-i".to_string());
            args.push(u.to_string());
        }
        args.push("-ts".to_string());
        args.push(timestamp_url.to_string());
        args.push("-in".to_string());
        args.push(artifact_path.to_string());
        args.push("-out".to_string());
        args.push(out_tmp.to_string());
    }
    args
}

/// Render an Authenticode signer argv to a single space-joined echo line with
/// the cert-password SLOT masked as `***`.
///
/// Masks at the argv-element level: the token immediately following a `-pass`
/// (osslsigncode) or `/p` (signtool) flag is replaced with `***`. A blind
/// `str::replace(password, "***")` would corrupt unrelated tokens whenever the
/// password is a common substring (e.g. a password of `sign` would mangle the
/// `sign` subcommand), so the slot-based approach is both exact and password-
/// value-independent.
///
/// Used by the dry-run `(dry-run) would run:` echo so the password never
/// arrives in logs verbatim. The spawn path relies on `redact::string` (fed the
/// password via `SignJob::redact_extra`) instead; this helper covers the
/// dry-run path where no process runs.
pub(crate) fn redact_password_in_argv(args: &[String]) -> String {
    let mut out: Vec<String> = Vec::with_capacity(args.len());
    let mut mask_next = false;
    for arg in args {
        if mask_next {
            out.push("***".to_string());
            mask_next = false;
            continue;
        }
        out.push(arg.clone());
        if arg == "-pass" || arg == "/p" {
            mask_next = true;
        }
    }
    out.join(" ")
}

/// The one label a sign entry is printed and recorded under, in its skip
/// lines, its signing lines and the run's skip summary: `<label>[<id>]` when
/// the entry sets `id:`, else `<label>[<index>]` (`sign[0]`,
/// `binary-sign[cosign]`, `docker-sign[1]`).
pub(crate) fn entry_label(label: &str, index: usize, id: Option<&str>) -> String {
    match id {
        Some(id) => format!("{label}[{id}]"),
        None => format!("{label}[{index}]"),
    }
}

/// Validate a sign-config list's ids: unique, and never colliding with the
/// positional labels (`sign[0]`, `binary-sign[1]`, …, [`entry_label`]) used
/// when `id:` is unset. Skip records and the expected-asset derivation key
/// configs by that label, so an id of digits only would alias another
/// config's positional label (`id: "0"` is `sign[0]`); rejecting it up front
/// makes the collision unrepresentable.
///
/// `label` is the stage label the entry's label carries (`sign` /
/// `binary-sign`); `list_name` is the config key for error messages
/// (`signs` / `binary_signs`).
pub(crate) fn validate_sign_config_ids(
    configs: &[SignConfig],
    label: &str,
    list_name: &str,
) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for cfg in configs {
        let id = cfg.resolved_id();
        if !seen.insert(id.to_string()) {
            anyhow::bail!("found 2 {} with the ID '{}'", list_name, id);
        }
        refuse_positional_id(cfg.id.as_deref(), label, list_name)?;
    }
    Ok(())
}

/// Refuse an `id:` of digits only, which [`entry_label`] would print as the
/// position label of a config without an id (`id: "0"` is `sign[0]`).
pub(crate) fn refuse_positional_id(id: Option<&str>, label: &str, list_name: &str) -> Result<()> {
    if let Some(id) = id.filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())) {
        anyhow::bail!(
            "{list_name} config id '{id}' is digits only, which reads as the position \
             label '{label}[{id}]' of a config without an id; choose a different id"
        );
    }
    Ok(())
}

/// Returns `true` when an artifact passes a sign config's `ids:` filter.
///
/// The sign-stage `ids:` semantic matches either the artifact's `id` metadata
/// (its build id) or its `name` metadata; an absent filter matches everything.
/// Shared by the execution path (`process_sign_configs`) and the
/// expected-asset derivation so the two cannot diverge on which artifacts a
/// sign config selects.
pub(crate) fn sign_ids_match(
    metadata: &HashMap<String, String>,
    ids: Option<&Vec<String>>,
) -> bool {
    let Some(ids) = ids else { return true };
    let matches_id = metadata
        .get("id")
        .map(|id| ids.contains(id))
        .unwrap_or(false);
    let matches_name = metadata
        .get("name")
        .map(|name| ids.contains(name))
        .unwrap_or(false);
    matches_id || matches_name
}

/// Resolve the signature output path from a `SignConfig::signature` template,
/// falling back to `default_template`.
///
/// Caller passes `SignConfig::DEFAULT_SIGNATURE_TEMPLATE` for normal signs
/// (`{{ .Artifact }}.sig`) or `SignConfig::DEFAULT_BINARY_SIGNATURE_TEMPLATE`
/// for binary_signs (also `{{ .Artifact }}.sig` — anodizer's flat dist
/// layout means binary names already carry the platform suffix; no
/// duplication needed).
pub(crate) fn resolve_signature_path(
    sign_cfg: &SignConfig,
    artifact_path: &str,
    vars: &TemplateVars,
    default_template: &str,
) -> Result<String> {
    let sig_template = sign_cfg.resolved_signature_template(default_template);
    let preprocessed = sig_template
        .replace("{{ .Artifact }}", artifact_path)
        .replace("{{ Artifact }}", artifact_path);
    anodizer_core::template::render(&preprocessed, vars).with_context(|| {
        format!(
            "sign: render signature template '{}' for artifact {}",
            sig_template, artifact_path
        )
    })
}

/// `path` made absolute, with `.` and `..` folded away lexically.
///
/// `std::path::absolute` keeps `..` on POSIX and collapses it on Windows,
/// where it is `GetFullPathNameW`. A comparison built straight on it therefore
/// answers differently per platform for a spelling like `dist/../dist/x`, so
/// one config would pass the Windows determinism shards and fail the Linux and
/// macOS ones. Folding here gives every platform one answer.
///
/// A Windows verbatim path (`\\?\…`) survives with its `..` components
/// intact: the fold itself leaves one unchanged, since Windows normalizes
/// nothing behind `\\?\`.
///
/// Lexical like `absolute` itself: no symlink is resolved and the path need
/// not exist, which every path asked about here does not yet. `None` is the
/// error `absolute` reports for an empty or syntactically invalid path.
pub(crate) fn lexical_absolute(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let absolute = std::path::absolute(path).ok()?;
    Some(anodizer_core::util::fold_dot_components(&absolute))
}

/// The on-disk location a rendered `signature:` / `certificate:` template
/// names. A rendering already under `dist` is kept; any other one is placed
/// under `dist`. The two
/// are compared as absolute paths so `./dist/x` and `dist/x` agree.
///
/// The rendering that gets placed under `dist` has its `.` and `..` folded
/// away first, so `dist/../elsewhere/x.sig` resolves to
/// `dist/elsewhere/x.sig` rather than `dist/dist/../elsewhere/x.sig` — a
/// spelling the kernel can only open once a `dist/dist` directory nothing
/// creates exists.
///
/// The signer receives this path AND the stage registers it, so the two can
/// never disagree: a template that rendered outside `dist` used to be handed
/// to the signer unjoined while the artifact was registered joined, leaving a
/// registered signature that pointed at nothing.
pub(crate) fn dist_joined(dist: &std::path::Path, rendered: &str) -> std::path::PathBuf {
    let resolved = std::path::PathBuf::from(rendered);
    let under_dist = match (lexical_absolute(&resolved), lexical_absolute(dist)) {
        (Some(abs), Some(abs_dist)) => abs.starts_with(abs_dist),
        _ => resolved.starts_with(dist),
    };
    if under_dist {
        resolved
    } else {
        dist.join(anodizer_core::util::fold_dot_components(&resolved))
    }
}

/// Whether two rendered `signature:` / `certificate:` templates name one
/// output FILE.
///
/// The stage's own answer, asked with the stage's own pieces: each rendering
/// is placed under `dist` the way the sign stage places it, then the two are
/// compared as absolute paths. `app.sig` and `dist/app.sig` name one file,
/// so `anodizer check config` warns about the pair the signer would
/// overwrite instead of comparing two strings that differ.
pub fn sign_outputs_are_one_file(dist: &std::path::Path, left: &str, right: &str) -> bool {
    crate::asset_names::same_file(&dist_joined(dist, left), &dist_joined(dist, right))
}

/// Seed the per-target scope a `binary_signs:` entry's `signature:`,
/// `certificate:` and `args:` templates render under for one binary: `Os`,
/// `Arch`, `Target` (with `Abi`) and every variant var, the amd64 level read
/// from the binary's own `amd64_variant` metadata. A binary with no target
/// clears the whole scope.
///
/// The sign stage seeds the run's variables with it and the release gate
/// seeds a clone, so a per-target template names one file on both sides.
pub(crate) fn seed_binary_sign_scope(
    vars: &mut TemplateVars,
    target: Option<&str>,
    artifact_metadata: &HashMap<String, String>,
) {
    anodizer_core::archive_name::seed_artifact_target_vars(
        vars,
        target,
        artifact_metadata.get("amd64_variant").map(String::as_str),
    );
}

/// The (signature, optional certificate) output PATHS one sign config
/// resolves for one artifact, rendered against `vars` and placed under
/// `dist`.
///
/// Shell variables are expanded BEFORE the `dist` join: a `${artifact}` that
/// resolves to a path already under `dist` is kept there, where joining first
/// would place the literal `${artifact}` under `dist` and expand it into a
/// doubled `dist/dist/…`. The sign stage and the release gate both call this,
/// so the file the stage writes is the file the gate claims.
pub(crate) fn resolve_output_paths(
    cfg: &SignConfig,
    artifact_path: &std::path::Path,
    artifact_metadata: &HashMap<String, String>,
    vars: &TemplateVars,
    dist: &std::path::Path,
    default_template: &str,
) -> Result<(std::path::PathBuf, Option<std::path::PathBuf>)> {
    let artifact_str = artifact_path.to_string_lossy();
    let artifact_name = artifact_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let artifact_id = artifact_metadata
        .get("id")
        .map(|s| s.as_str())
        .unwrap_or("");

    let signature_str = resolve_signature_path(cfg, &artifact_str, vars, default_template)?;
    let certificate_str = cfg
        .certificate
        .as_ref()
        .map(|tmpl| {
            let preprocessed = tmpl
                .replace("{{ .Artifact }}", &artifact_str)
                .replace("{{ Artifact }}", &artifact_str);
            anodizer_core::template::render(&preprocessed, vars).with_context(|| {
                format!(
                    "sign: render certificate template '{}' for artifact {}",
                    tmpl, artifact_str
                )
            })
        })
        .transpose()?;

    let certificate_for_vars = certificate_str.clone();
    let shell_vars: HashMap<&str, &str> = HashMap::from([
        ("artifact", artifact_str.as_ref()),
        ("signature", signature_str.as_str()),
        ("certificate", certificate_for_vars.as_deref().unwrap_or("")),
        (
            "digest",
            artifact_metadata
                .get("digest")
                .map(|s| s.as_str())
                .unwrap_or(""),
        ),
        ("artifactName", artifact_name),
        ("artifactID", artifact_id),
    ]);
    let signature_str = expand_shell_vars(&signature_str, &shell_vars);
    let certificate_str = certificate_str
        .as_deref()
        .map(|c| expand_shell_vars(c, &shell_vars));

    Ok((
        dist_joined(dist, &signature_str),
        certificate_str.as_deref().map(|c| dist_joined(dist, c)),
    ))
}

/// Pipe `stdin_content` or the contents of `stdin_file` to a child process's
/// stdin. Returns the appropriate `Stdio` and an optional content buffer.
///
/// Shared by both `SignConfig` and `DockerSignConfig` — both expose the same
/// `stdin` / `stdin_file` fields.
pub(crate) fn prepare_stdin_from(
    stdin: Option<&str>,
    stdin_file: Option<&str>,
    label: &str,
) -> Result<(Stdio, Option<Vec<u8>>)> {
    if let Some(content) = stdin {
        Ok((Stdio::piped(), Some(content.as_bytes().to_vec())))
    } else if let Some(path) = stdin_file {
        let data = std::fs::read(path)
            .with_context(|| format!("{}: failed to read stdin_file '{}'", label, path))?;
        Ok((Stdio::piped(), Some(data)))
    } else {
        Ok((Stdio::inherit(), None))
    }
}

/// Determine the default signing command by checking `git config gpg.program`
/// first, falling back to "gpg" if unset or unavailable. Cached for the
/// life of the process — `git config` is shelled out at most once.
pub(crate) fn default_sign_cmd() -> String {
    use std::sync::OnceLock;
    static CACHED: OnceLock<String> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            if let Ok(output) = anodizer_core::git::git_command()
                .args(["config", "gpg.program"])
                .recorded_output()
            {
                let cmd = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !cmd.is_empty() {
                    return cmd;
                }
            }
            "gpg".to_string()
        })
        .clone()
}

/// Expand shell-style variable references (`$var` and `${var}`) in a string
/// against the signing-arg variable map.
///
/// Delegates to `anodizer_core::env_expand::expand_with_preserve` for
/// consistent `$VAR`/`${VAR}` parsing (shell-identifier rules). Unmatched
/// names are preserved literally so paths containing unrelated `$TOKEN`
/// values survive this pass unchanged.
pub(crate) fn expand_shell_vars(s: &str, vars: &HashMap<&str, &str>) -> String {
    expand_with_preserve(s, |name| vars.get(name).map(|v| (*v).to_string()))
}

/// Pin a Docker image reference to its content digest, producing the
/// `<repo>:<tag>@sha256:<digest>` form cosign must sign.
///
/// Signing a bare `<repo>:<tag>` is a TOCTOU integrity hole: the tag can
/// move between build and sign, so a tag-signature may certify a different
/// image than the one anodizer built (cosign warns and is removing tag
/// signing). The build stage records the digest it produced; signing the
/// digest-pinned reference certifies exactly that image.
///
/// Idempotent: any existing `@sha256:...` suffix on `image_ref` is stripped
/// before re-pinning, so feeding an already-pinned reference (or a user
/// `args` template that also appends `@{{ .Digest }}`) cannot produce a
/// doubled `@sha256:...@sha256:...` token. When `digest` is empty (no
/// digest was captured) the reference is returned unpinned — the caller
/// warns rather than silently dropping the signature.
pub(crate) fn pin_image_ref_to_digest(image_ref: &str, digest: &str) -> String {
    let base = strip_digest_suffix(image_ref);
    if digest.is_empty() {
        base.to_string()
    } else {
        format!("{base}@{digest}")
    }
}

/// Strip a trailing `@sha256:<hex>` (or any `@<alg>:<value>`) digest suffix
/// from an image reference, returning the bare `<repo>:<tag>` (or `<repo>`)
/// part. A reference with no digest suffix is returned unchanged.
fn strip_digest_suffix(image_ref: &str) -> &str {
    // A digest suffix is the final `@`-delimited segment containing a `:`
    // (the `<algorithm>:<hex>` shape). Splitting on the LAST `@` is safe
    // because a registry/repo/tag cannot contain `@` — only the digest
    // delimiter does.
    match image_ref.rsplit_once('@') {
        Some((base, suffix)) if suffix.contains(':') => base,
        _ => image_ref,
    }
}

/// Collapse a doubled trailing image digest (`@<alg>:<v>@<alg>:<v>`, the two
/// halves identical) down to a single pin.
///
/// `{{ .Artifact }}` now resolves to the already-digest-pinned reference, so
/// an `args` template that ALSO appends `@{{ .Digest }}` (the historical
/// default, and a natural hand-written value) would otherwise produce
/// `<repo>:<tag>@sha256:X@sha256:X`. This keeps exactly one pin so the
/// resulting cosign reference is valid for both args shapes. Only collapses
/// when the two digest segments are byte-identical — a genuinely different
/// trailing token is left untouched.
pub(crate) fn collapse_doubled_digest(arg: &str) -> String {
    if let Some((head, last)) = arg.rsplit_once('@')
        && last.contains(':')
        && let Some((base, prev)) = head.rsplit_once('@')
        && prev == last
    {
        return format!("{base}@{last}");
    }
    arg.to_string()
}

/// Replace `{{ .Artifact }}`, `{{ .Signature }}`, and `{{ .Certificate }}`
/// placeholders in each arg.
pub(crate) fn resolve_sign_args(
    args: &[String],
    artifact_path: &str,
    signature_path: &str,
    certificate_path: Option<&str>,
) -> Vec<String> {
    args.iter()
        .map(|arg| {
            let mut resolved = arg
                .replace("{{ .Artifact }}", artifact_path)
                .replace("{{ Artifact }}", artifact_path)
                .replace("{{ .Signature }}", signature_path)
                .replace("{{ Signature }}", signature_path);
            // Replace certificate placeholder: with actual path if set, empty string otherwise.
            // This prevents `{{ .Certificate }}` from being fed to Tera and causing spurious warnings.
            let cert = certificate_path.unwrap_or("");
            resolved = resolved
                .replace("{{ .Certificate }}", cert)
                .replace("{{ Certificate }}", cert);
            resolved
        })
        .collect()
}

#[cfg(test)]
mod dist_joined_tests {
    use super::{dist_joined, lexical_absolute};
    use std::path::{Path, PathBuf};

    #[test]
    fn a_relative_rendering_outside_dist_is_placed_under_dist() {
        assert_eq!(
            dist_joined(Path::new("./dist"), ".det-tmp/target/x/release/app.sig"),
            PathBuf::from("./dist/.det-tmp/target/x/release/app.sig")
        );
    }

    #[test]
    fn a_rendering_under_dist_is_kept_whatever_its_spelling() {
        assert_eq!(
            dist_joined(Path::new("./dist"), "dist/app.tar.gz.sig"),
            PathBuf::from("dist/app.tar.gz.sig")
        );
        assert_eq!(
            dist_joined(Path::new("dist"), "./dist/app.tar.gz.sig"),
            PathBuf::from("./dist/app.tar.gz.sig")
        );
    }

    /// `..` is folded before the comparison, so a rendering that hops out of
    /// `dist` is placed under it and one that hops back in is kept — the same
    /// verdict on every platform. `std::path::absolute` alone keeps `..` on
    /// POSIX and drops it on Windows.
    ///
    /// The rendering that gets placed under `dist` is folded as well: the
    /// signer is handed this path and the stage registers it, and the kernel
    /// resolves a `..` against a real directory, so a doubled
    /// `dist/dist/../elsewhere` would need a `dist/dist` nothing creates.
    #[test]
    fn a_parent_hop_is_folded_before_the_dist_comparison() {
        assert_eq!(
            dist_joined(Path::new("dist"), "dist/../dist/app.tar.gz.sig"),
            PathBuf::from("dist/../dist/app.tar.gz.sig")
        );
        assert_eq!(
            dist_joined(Path::new("dist"), "dist/../elsewhere/app.tar.gz.sig"),
            PathBuf::from("dist/elsewhere/app.tar.gz.sig")
        );
    }

    /// A `..` with nothing to climb into survives the fold: it names a
    /// directory only the filesystem can resolve, and dropping it would
    /// rewrite `../x` into `x`.
    #[test]
    fn a_leading_parent_hop_survives_the_join() {
        assert_eq!(
            dist_joined(Path::new("dist"), "../outside/app.tar.gz.sig"),
            PathBuf::from("dist/../outside/app.tar.gz.sig")
        );
    }

    /// A Windows verbatim path is handed back exactly as `absolute` built it.
    /// Windows normalizes nothing behind `\\?\`, so a `..` there is a
    /// directory named `..` and folding it would call two files one.
    #[test]
    #[cfg(windows)]
    fn a_verbatim_path_keeps_its_parent_components() {
        assert_eq!(
            lexical_absolute(Path::new(r"\\?\C:\a\..\b")),
            Some(PathBuf::from(r"\\?\C:\a\..\b"))
        );
        assert_ne!(
            lexical_absolute(Path::new(r"\\?\C:\a\..\b")),
            lexical_absolute(Path::new(r"\\?\C:\b"))
        );
    }

    /// The same spelling on a platform that does not parse a verbatim prefix
    /// keeps its `..` too — there it is one ordinary component name, so no
    /// platform silently rewrites it.
    #[test]
    fn a_verbatim_spelling_keeps_its_parent_components_everywhere() {
        let folded = lexical_absolute(Path::new(r"\\?\C:\a\..\b")).expect("absolute");
        assert!(
            folded.to_string_lossy().contains(".."),
            "verbatim prefix must not be folded: {}",
            folded.display()
        );
    }

    #[test]
    fn an_absolute_rendering_stays_put() {
        let abs = std::env::temp_dir().join("app.sig");
        assert_eq!(
            dist_joined(Path::new("./dist"), &abs.to_string_lossy()),
            abs
        );
    }
}

#[cfg(test)]
mod filter_drift_tests {
    use super::*;

    /// The published `VALID_SIGN_ARTIFACT_FILTERS` constant and the runtime
    /// `should_sign_artifact` resolver must stay in lockstep: every listed
    /// value resolves without error, and any value NOT listed is rejected.
    /// This is what lets `anodizer check config` validate against the same
    /// vocabulary the sign stage actually honors.
    #[test]
    fn valid_filters_match_resolver() {
        // Any kind works as the probe — `should_sign_artifact` only errors on
        // an unrecognized filter, never on the kind.
        let probe = ArtifactKind::Archive;

        for filter in VALID_SIGN_ARTIFACT_FILTERS {
            assert!(
                should_sign_artifact(probe, filter).is_ok(),
                "filter '{filter}' is listed in VALID_SIGN_ARTIFACT_FILTERS but \
                 the resolver rejects it",
            );
        }

        // Values not in the list must be rejected — proves the const is the
        // complete accepted set, not merely a subset.
        for bogus in ["", "bogus", "All", "ANY", "sboms", "macos-package"] {
            assert!(
                should_sign_artifact(probe, bogus).is_err(),
                "filter '{bogus}' is not listed but the resolver accepted it",
            );
        }
    }

    /// The kind universe `sign_filters_can_overlap` probes must cover every
    /// filter, or two entries selecting only a kind outside it would read as
    /// disjoint. `"none"` is the one value that selects nothing by design.
    #[test]
    fn every_filter_selects_a_kind_the_overlap_universe_holds() {
        for filter in VALID_SIGN_ARTIFACT_FILTERS {
            if *filter == "none" {
                continue;
            }
            assert!(
                filterable_kinds()
                    .any(|kind| should_sign_artifact(kind, filter)
                        .expect("a listed filter resolves")),
                "no kind in the overlap universe is selected by '{filter}', so \
                 an entry carrying it can never be found to overlap",
            );
        }
    }

    /// Every kind a filter can select has to be IN the universe, not merely
    /// one of them: two entries meeting only on a kind the universe leaves
    /// out would read as disjoint, and `check config` would stay quiet about
    /// a pair that really does overwrite one file.
    ///
    /// The kinds come from `ArtifactKind::as_str`'s own match arms rather
    /// than a list here. That match is exhaustive, so a variant added to the
    /// enum joins this question with nothing to keep in step.
    #[test]
    fn the_overlap_universe_holds_every_kind_a_filter_selects() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../core/src/artifact/kind.rs");
        let src = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        let every_kind: Vec<ArtifactKind> = src
            .lines()
            .filter_map(|line| {
                let arm = line.trim().strip_prefix("ArtifactKind::")?;
                let (_, wire) = arm.split_once("=> \"")?;
                ArtifactKind::parse(wire.split('"').next()?)
            })
            .collect();
        assert_eq!(
            every_kind.len(),
            45,
            "the scan of ArtifactKind::as_str found {} kinds, so either a \
             variant was added or the arms no longer look the way this reads \
             them",
            every_kind.len()
        );
        let universe: Vec<ArtifactKind> = filterable_kinds().collect();
        for filter in VALID_SIGN_ARTIFACT_FILTERS {
            for kind in &every_kind {
                assert!(
                    !should_sign_artifact(*kind, filter).expect("a listed filter resolves")
                        || universe.contains(kind),
                    "'{filter}' selects {kind} and the overlap universe does \
                     not hold it, so a pair meeting only there reads as \
                     disjoint",
                );
            }
        }
    }

    /// Two filters overlap when they can name one artifact, and the answer
    /// is the resolver's rather than a second list of kinds: `windows` and
    /// `binary` both take a `Binary`, `archive` and `checksum` take nothing
    /// in common, and `none` meets nothing at all.
    #[test]
    fn filters_overlap_exactly_where_the_resolver_agrees() {
        for (left, right) in [
            ("all", "archive"),
            ("archive", "archive"),
            ("windows", "binary"),
            ("windows", "installer"),
            ("all", "checksum"),
        ] {
            assert!(
                sign_filters_can_overlap(left, right),
                "'{left}' and '{right}' both select at least one kind",
            );
        }
        for (left, right) in [
            ("archive", "checksum"),
            ("binary", "archive"),
            ("none", "all"),
            ("none", "none"),
            ("all", "bogus"),
        ] {
            assert!(
                !sign_filters_can_overlap(left, right),
                "'{left}' and '{right}' select no kind in common",
            );
        }
    }
}
