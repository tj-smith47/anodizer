//! Offline schema validation of generated publisher artifacts.
//!
//! Each package-manager publisher renders a manifest — a winget YAML, a scoop
//! JSON, a krew plugin spec, a chocolatey nuspec, and so on — whose shape the
//! destination registry enforces at submission time. Required-field presence
//! checks elsewhere prove the inputs are populated, but they do not prove the
//! *whole rendered document* conforms to the registry's published schema: a
//! wrong-typed value, a misnamed key, or an out-of-enum field sails through
//! every local check and is only rejected after a real release has already
//! uploaded the manifest.
//!
//! This module is the shared foundation for closing that gap. It vendors the
//! registry schemas (offline, at fixed versions — see `schemas/SOURCES.md`), exposes a
//! `validate_json` helper that runs any instance against any JSON Schema and
//! reports each violation as a field-named `SchemaFinding`, and defines the
//! `PublisherSchemaValidator` trait each publisher implements to render and
//! check its own artifacts. [`validate_publisher_schemas`] drives every
//! registered validator and fails the emission-validate pass loud (in every
//! mode — snapshot, dry-run, nightly, and real releases), naming the
//! publisher, the offending field, and what the schema expected.

use crate::publisher_helpers::count_noun;
use anodizer_core::run::RecordedCommand as _;
use std::ffi::OsString;
use std::fmt;

use anodizer_core::config::CrateConfig;
use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anyhow::{Context as _, Result, bail};
use serde_json::Value;

/// A per-crate tag resolver: maps a crate to the release tag (monorepo prefix
/// stripped) whose version its manifest should render under. Production passes
/// [`anodizer_core::crate_scope::resolve_crate_tag`] (git-backed); tests inject
/// a fixed-tag closure so the version dimension can be exercised without a git
/// fixture.
pub type TagResolver<'a> = &'a dyn Fn(&Context, &CrateConfig) -> Option<String>;

#[cfg(test)]
mod acceptance;
mod aur;
mod chocolatey;
mod homebrew;
mod krew;
mod mcp;
mod nfpm;
mod nix;
mod scoop;
mod snapcraft;
mod winget;

/// A single schema-conformance violation in a rendered publisher artifact.
///
/// Carries enough to point an operator straight at the defect: which publisher
/// produced the artifact, the JSON-Pointer path to the offending field, and the
/// registry schema's own expectation for that field.
#[derive(Debug)]
pub(crate) struct SchemaFinding {
    /// Stable registry id of the publisher whose artifact failed, e.g. `winget`.
    pub publisher: String,
    /// JSON-Pointer path to the offending field (e.g. `/PackageVersion`), or
    /// `(root)` when the violation is on the document itself (e.g. a missing
    /// top-level required key).
    pub field: String,
    /// The registry schema's expectation for the field — the validator's own
    /// error message, e.g. `"oops" is not of type "number"`.
    pub expected: String,
}

impl fmt::Display for SchemaFinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: field '{}' — {}",
            self.publisher, self.field, self.expected
        )
    }
}

/// Validate a JSON `instance` against the JSON-Schema text `schema_src`,
/// returning one [`SchemaFinding`] per violation (an empty Vec means the
/// instance conforms).
///
/// `publisher` is the registry id stamped onto each finding. `schema_src` is the
/// vendored schema JSON text (embedded via `include_str!`). A malformed schema
/// or schema text is an error. The vendored schema is the tool's own asset,
/// so a parse failure is a bug in the tool to report as an error.
pub(crate) fn validate_json(
    publisher: &str,
    instance: &Value,
    schema_src: &str,
) -> Result<Vec<SchemaFinding>> {
    let schema: Value = serde_json::from_str(schema_src)
        .with_context(|| format!("parse vendored schema for publisher '{publisher}'"))?;
    let validator = jsonschema::validator_for(&schema)
        .with_context(|| format!("compile vendored schema for publisher '{publisher}'"))?;

    let findings = validator
        .iter_errors(instance)
        .map(|error| {
            let path = error.instance_path().as_str();
            let field = if path.is_empty() {
                "(root)".to_string()
            } else {
                path.to_string()
            };
            SchemaFinding {
                publisher: publisher.to_string(),
                field,
                expected: error.to_string(),
            }
        })
        .collect();
    Ok(findings)
}

/// Convert a YAML manifest into a [`serde_json::Value`] so YAML publishers
/// (winget, snapcraft, krew, …) can reuse [`validate_json`] against a JSON
/// Schema. The JSON data model is a superset of what these manifests use, so
/// the round-trip is lossless for validation purposes.
pub(crate) fn yaml_to_json(yaml: &str) -> Result<Value> {
    serde_yaml_ng::from_str(yaml).context("parse publisher manifest as YAML")
}

/// How an external-validator run renders the offending stderr into findings.
///
/// Each language/registry publisher (aur via `bash -n`, nix via
/// `nix-instantiate --parse`, homebrew via `ruby -c`, chocolatey via
/// `xmllint --schema`) shells out to the real tool to catch a defect the
/// minimum structural check cannot. The scaffold around the spawn — tool-presence gate,
/// hermetic tempdir, file write, success short-circuit, and the
/// never-silent-pass empty fallback — is identical; only these fields differ.
pub(crate) struct ExternalValidator<'a> {
    /// Stable registry id stamped onto the fallback `(root)` finding, e.g.
    /// `aur` (also used in error/skip context strings).
    pub publisher: &'a str,
    /// Executable to probe and spawn, e.g. `bash`, `ruby`, `nix-instantiate`.
    pub tool: &'a str,
    /// Leading flags passed before the materialized file paths, e.g. `["-n"]`
    /// for `bash` or `["--noout", "--schema"]` for `xmllint`.
    pub flags: &'a [&'a str],
    /// Files to materialize in the tempdir as `(name, contents)`. Their written
    /// paths are appended to `flags` in this order to form the tool's argv, so
    /// validators needing a vendored schema (chocolatey: `<xsd> <nuspec>`) list
    /// the schema first. Publishers that validate a single rendered artifact
    /// pass one entry.
    pub files: &'a [(&'a str, &'a str)],
    /// `warn` line logged when `tool` is absent (or unprobeable) and the
    /// validation gate is NOT escalating — a lenient local `check`/dry-run, or
    /// a reversible publisher. There the minimum structural check stands and a
    /// dev missing the tool gets a skip. When `tool_required` is
    /// set AND the validation gate runs strict, a missing tool shows up as a
    /// finding instead — see [`run_external_validator`].
    pub skip_message: &'a str,
    /// `(root)` finding expectation when the tool fails but emits no parseable
    /// diagnostic. Returning empty here would silently report a failed
    /// validator as PASS, so a real failure must always be reported.
    pub empty_fallback: &'a str,
    /// Whether a MISSING (or unprobeable) `tool` is itself a reported finding
    /// when the validation gate runs strict, and is not skipped in silence.
    ///
    /// Set `true` only for moderation one-way-door publishers (chocolatey):
    /// their submission queue is irreversible, so a missing validator on the
    /// real publish/preflight gate would let a malformed artifact clear the
    /// validation gate and show up only after the registry already holds it.
    /// For those, `strict` (the pre-publish guard, or global `--strict`) turns
    /// an absent tool into a `(root)` [`SchemaFinding`] that fails the gate.
    /// Reversible publishers leave it `false`: a missing tool stays a
    /// warn+skip in every mode, so a dev without the validator installed
    /// locally is never blocked.
    pub tool_required: bool,
}

/// Whether this is the first time the process has found `tool` absent.
fn first_absence_of(tool: &str) -> bool {
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    SEEN.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(tool.to_string())
}

/// Run an external syntax/schema validator over freshly rendered publisher
/// artifacts, returning one [`SchemaFinding`] per diagnostic.
///
/// Probes `cfg.tool`. When it is absent or unprobeable the outcome depends on
/// `strict` and `cfg.tool_required`:
/// - `strict && cfg.tool_required` (a moderation one-way-door publisher on the
///   real publish/preflight gate): the missing tool is a `(root)`
///   [`SchemaFinding`] that fails the validation gate — a malformed artifact must not
///   clear this gate and show up only in the registry's irreversible queue.
/// - otherwise (lenient local check/dry-run, or a reversible publisher): notes
///   `cfg.skip_message` under `-v`, once per tool per process, and returns no
///   findings; the minimum structural check stands. Preflight has already named the
///   absent tool once as a recommendation.
///
/// A probe *error* is never silently coerced into "tool absent" — it routes
/// through the same escalation as a clean "not on PATH" so a wedged probe on a
/// one-way-door publisher still fails the strict gate.
///
/// When the tool runs, writes every `cfg.files` entry into a hermetic tempdir,
/// spawns `cfg.tool` with `cfg.flags` followed by the written paths in order,
/// and — on a non-zero exit — runs `parse_stderr` over the tool's stderr. A
/// non-zero exit that yields no parseable finding still emits a `(root)`
/// finding carrying `cfg.empty_fallback` (or the raw stderr when present), so a
/// failed validator never reads as PASS. A clean exit returns no findings.
pub(crate) fn run_external_validator<P>(
    cfg: &ExternalValidator<'_>,
    parse_stderr: P,
    log: &StageLogger,
    strict: bool,
) -> Result<Vec<SchemaFinding>>
where
    P: FnOnce(&str) -> Vec<SchemaFinding>,
{
    let publisher = cfg.publisher;
    let tool = cfg.tool;

    // A missing validator drops real schema coverage. For a moderation
    // one-way-door publisher (chocolatey) on the strict gate that gap is
    // unacceptable — a malformed artifact would clear this gate unchecked and
    // show up only in the irreversible queue — so escalate it to a finding.
    // Clean absence uses the curated skip_message; a GENUINE probe I/O
    // failure (permissions, exec-format, …) gets the louder "could not
    // probe" warn instead of masquerading as tool absence. In every
    // unavailable case a moderation one-way-door publisher on the strict
    // gate escalates to a finding.
    let unavailable: Option<(String, bool)> = match anodizer_core::tool_detect::runs(tool) {
        anodizer_core::tool_detect::ToolProbe::Available => None,
        anodizer_core::tool_detect::ToolProbe::Unavailable => {
            Some((format!("{tool} is not on PATH"), false))
        }
        anodizer_core::tool_detect::ToolProbe::ProbeFailed(e) => {
            Some((format!("could not probe {tool} availability ({e})"), true))
        }
    };
    if let Some((detail, is_probe_failure)) = unavailable {
        if let Some(finding) = missing_required_tool_finding(cfg, strict, &detail) {
            return Ok(vec![finding]);
        }
        if is_probe_failure {
            log.warn(&format!(
                "{publisher}: {detail}; skipping {tool} schema validation"
            ));
        } else if first_absence_of(tool) {
            // Preflight already reported the recommended tool once at default
            // verbosity; the minimum structural check standing in is detail, said once per tool
            // however many entries (or passes) render through it.
            log.verbose(cfg.skip_message);
        }
        return Ok(Vec::new());
    }

    let dir = tempfile::tempdir()
        .with_context(|| format!("{publisher}: create temp dir for {tool} validation"))?;
    let mut args: Vec<OsString> = cfg.flags.iter().map(OsString::from).collect();
    for (name, contents) in cfg.files {
        let path = dir.path().join(name);
        std::fs::write(&path, contents)
            .with_context(|| format!("{publisher}: write {name} for {tool}"))?;
        args.push(path.into_os_string());
    }

    let output = anodizer_core::tool_detect::command(tool)
        .args(&args)
        .recorded_output()
        .with_context(|| format!("{publisher}: run {tool}"))?;
    if output.status.success() {
        return Ok(Vec::new());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut findings = parse_stderr(&stderr);
    if findings.is_empty() {
        let trimmed = stderr.trim();
        let expected = if trimmed.is_empty() {
            cfg.empty_fallback.to_string()
        } else {
            trimmed.to_string()
        };
        findings.push(SchemaFinding {
            publisher: publisher.to_string(),
            field: "(root)".to_string(),
            expected,
        });
    }
    Ok(findings)
}

/// The `(root)` finding a missing/unprobeable validator becomes on a moderation
/// one-way-door publisher's strict gate, or `None` (warn+skip) otherwise.
///
/// `detail` describes why the tool is unavailable (absent, or the probe error).
/// Returns `Some` only when BOTH the validation gate runs strict and the publisher marks
/// its validator required — the irreversible-submit case where an unvalidated
/// artifact must fail here rather than in the registry's moderation queue.
fn missing_required_tool_finding(
    cfg: &ExternalValidator<'_>,
    strict: bool,
    detail: &str,
) -> Option<SchemaFinding> {
    (strict && cfg.tool_required).then(|| SchemaFinding {
        publisher: cfg.publisher.to_string(),
        field: "(root)".to_string(),
        expected: format!(
            "{detail}: the {} artifact cannot be schema-validated before submission to a \
             moderation one-way door — install {} on the release runner so a malformed \
             artifact fails here, not after the registry's irreversible queue already holds it",
            cfg.publisher, cfg.tool
        ),
    })
}

/// Run a single crate's manifest render+validate body with that crate's OWN
/// version/name/tag template vars in scope, restoring the prior scope after.
///
/// Each per-crate validator wraps its render call in this helper so the
/// validated manifest carries the crate's own version — matching what the live
/// publish path renders. In workspace per-crate independent-version mode the
/// global `Version` is the FIRST crate's, so an unscoped render would validate
/// a per-field `PackageVersion` (etc.) against the wrong version. In
/// single-crate / lockstep mode the per-crate tag resolves to the same version
/// the global context already carries, so behavior is identical.
///
/// `crate_cfg` is looked up from the crate universe by name; `resolve_tag` is
/// the per-crate tag source (production
/// [`resolve_crate_tag`](anodizer_core::crate_scope::resolve_crate_tag); tests a fixed
/// closure). Fails loud when the crate is absent or has no resolvable tag —
/// the same fail-loud contract the live path carries.
pub(crate) fn with_validated_crate_scope<T>(
    ctx: &mut Context,
    crate_name: &str,
    resolve_tag: TagResolver<'_>,
    body: impl FnOnce(&mut Context) -> Result<T>,
) -> Result<T> {
    // Cloned (not borrowed) because `body` takes `ctx` mutably while the
    // scope guard still needs the crate's tag template.
    let crate_cfg = ctx.config.find_crate(crate_name).cloned().ok_or_else(|| {
        anyhow::anyhow!(
            "schema-validation: crate '{crate_name}' is not present in the crate universe"
        )
    })?;
    anodizer_core::crate_scope::with_crate_scope(ctx, &crate_cfg, resolve_tag, body)
}

/// Run one crate's render-and-validate body under that crate's scope, turning a
/// per-entry disqualification into a recorded skip.
///
/// A condition that disqualifies ONE crate — two archives claiming the same
/// platform, a `repository:` with no owner/name — must not abort this pass. The
/// live publisher records the same skip and carries on to the next crate, so a
/// pass that runs ahead of it and stops there would block every publisher the
/// release still has to run. The reason is recorded exactly as the live path
/// records it (`skipped <publisher> for '<crate>' — <reason>`) and the crate
/// contributes no findings. Every other error still propagates.
pub(crate) fn validate_crate_scoped<T: Default>(
    ctx: &mut Context,
    publisher: &str,
    crate_name: &str,
    resolve_tag: TagResolver<'_>,
    body: impl FnOnce(&mut Context) -> Result<T>,
) -> Result<T> {
    let log = ctx.logger("publish");
    let scoped = with_validated_crate_scope(ctx, crate_name, resolve_tag, body);
    let reason = scoped
        .as_ref()
        .err()
        .and_then(anodizer_core::pipe_skip::entry_skip_reason)
        .map(str::to_string);
    match crate::publisher_helpers::absorb_entry_skip(ctx, &log, publisher, crate_name, scoped)? {
        Some(value) => Ok(value),
        None => {
            // The emission-validate pass counts every expectation it could not
            // check, and a crate this pass stopped short on is one of them.
            if let Some(reason) = reason {
                ctx.emission_skips.remember(
                    crate::snapshot_validation::EMISSION_SKIP_STAGE,
                    &format!("{crate_name} {publisher}"),
                    &reason,
                );
            }
            Ok(T::default())
        }
    }
}

/// A publisher's self-contained artifact-schema validator.
///
/// Each implementation renders the manifests the publisher would emit for
/// every in-scope crate — in-memory, with no side effects — and validates each
/// against its vendored registry schema, returning a [`SchemaFinding`] per
/// violation. `Ok(vec![])` means every rendered artifact conforms.
#[allow(clippy::type_complexity)]
pub(crate) trait PublisherSchemaValidator: Send + Sync {
    /// Stable registry id of this publisher, e.g. `winget`.
    fn publisher(&self) -> &'static str;

    /// Render this publisher's configured artifacts for every in-scope crate
    /// and validate them against the vendored schema. `Ok(vec![])` means pass.
    ///
    /// `resolve_tag` supplies each crate's release tag so a per-crate render
    /// can be scoped to the crate's own version (via
    /// [`with_validated_crate_scope`]). The validator takes `&mut Context`
    /// because that scoping mutates and restores the template vars.
    fn validate(
        &self,
        ctx: &mut Context,
        resolve_tag: TagResolver<'_>,
    ) -> Result<Vec<SchemaFinding>>;
}

/// The registered set of per-publisher schema validators.
///
/// Each per-publisher implementation appends its validator here so
/// [`validate_publisher_schemas`] picks it up automatically.
fn validators() -> Vec<Box<dyn PublisherSchemaValidator>> {
    vec![
        Box::new(winget::WingetSchemaValidator),
        Box::new(scoop::ScoopSchemaValidator),
        Box::new(krew::KrewSchemaValidator),
        Box::new(mcp::McpSchemaValidator),
        Box::new(chocolatey::ChocolateySchemaValidator),
        Box::new(snapcraft::SnapcraftSchemaValidator),
        Box::new(homebrew::HomebrewSchemaValidator),
        Box::new(nfpm::NfpmSchemaValidator),
        Box::new(aur::AurSchemaValidator),
        Box::new(nix::NixSchemaValidator),
    ]
}

/// Render and schema-validate every registered publisher's artifacts for the
/// in-scope crates, failing loud on the first run that produces any violations.
///
/// Drives every validator from `validators`, aggregates all findings, and —
/// if any exist — aborts with a multi-line message listing each violation by
/// publisher, field, and expectation. With no registered validators this is a
/// no-op that returns `Ok(())`.
///
/// The validators run once per publish pass
/// ([`anodizer_core::crate_scope::for_each_publish_pass`]), as the publishers
/// do. `resolve_tag` is threaded to each validator so its per-crate render is
/// scoped to that crate's own version. Production callers pass
/// [`anodizer_core::crate_scope::resolve_crate_tag`]; tests inject a fixed-tag
/// closure.
pub fn validate_publisher_schemas(
    ctx: &mut Context,
    log: &StageLogger,
    resolve_tag: TagResolver<'_>,
) -> Result<()> {
    let mut findings: Vec<SchemaFinding> = Vec::new();
    // The publish stage runs once per separately tagged crate, in that
    // crate's scope over its own artifacts, so a top-level entry is rendered
    // here as each pass renders it.
    anodizer_core::crate_scope::for_each_publish_pass(ctx, |ctx| {
        // A pass whose crate's workspace skips `publish` publishes nothing,
        // so its templates are not checked, as the publish stage skips it.
        if ctx.should_skip("publish") {
            return Ok(());
        }
        for validator in validators() {
            let publisher = validator.publisher();
            // A publisher excluded by `--skip` / `--publishers` never dispatches, so
            // its artifact schema is irrelevant to this run. Validating it anyway
            // would block a scoped publish (e.g. `--publishers npm`) on an unselected
            // publisher's config — the guard must mirror the dispatch's deselection.
            if ctx.publisher_deselected(publisher) {
                log.verbose(&format!(
                    "publisher '{publisher}' deselected; skipping schema validation"
                ));
                continue;
            }
            let outcome = validator
                .validate(ctx, resolve_tag)
                .with_context(|| format!("schema-validate publisher '{publisher}' artifacts"));
            // A whole-publisher render that disqualifies itself (a project-wide
            // manifest with nothing to name) is a skip for that publisher, not the
            // end of the pass: the publishers after it still have to be validated
            // before the release runs them.
            let result = crate::publisher_helpers::absorb_entry_skip(
                ctx, log, publisher, publisher, outcome,
            )?
            .unwrap_or_default();
            log.verbose(&format!(
                "publisher '{}' produced {}",
                publisher,
                count_noun(
                    result.len(),
                    "schema-validation finding",
                    "schema-validation findings"
                )
            ));
            findings.extend(result);
        }
        Ok(())
    })?;

    if findings.is_empty() {
        return Ok(());
    }

    let mut message = String::from("publisher artifact schema validation failed:");
    for finding in &findings {
        message.push('\n');
        message.push_str(&finding.to_string());
    }
    bail!(message);
}

/// Test-only per-crate tag resolver: returns the version currently scoped on
/// `ctx` as the crate's tag, so [`with_validated_crate_scope`] re-derives the
/// SAME version the test pre-set. Lets validator unit tests exercise the
/// per-crate-scoped render path without a git fixture: a test that scopes
/// `Version` (single-crate / lockstep / per-crate-via-`--crate`) keeps that
/// version through the scope.
#[cfg(test)]
pub(crate) fn test_current_version_resolver() -> impl Fn(&Context, &CrateConfig) -> Option<String> {
    |ctx: &Context, _: &CrateConfig| {
        let v = ctx.version();
        if v.trim().is_empty() { None } else { Some(v) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SCHEMA: &str = r#"{
        "type": "object",
        "required": ["name"],
        "properties": {
            "age": { "type": "number" }
        }
    }"#;

    #[test]
    fn wrong_typed_field_is_reported_with_its_pointer_path() {
        let instance = json!({ "name": "ok", "age": "oops" });
        let findings = validate_json("winget", &instance, SCHEMA).expect("validation runs");

        let age = findings
            .iter()
            .find(|f| f.field == "/age")
            .expect("a finding for the wrong-typed /age field");
        assert_eq!(age.publisher, "winget");
        assert!(
            age.expected.contains("number"),
            "expected message names the schema type, got: {}",
            age.expected
        );
    }

    #[test]
    fn missing_required_field_is_reported_at_root() {
        let instance = json!({ "age": "oops" });
        let findings = validate_json("winget", &instance, SCHEMA).expect("validation runs");

        let required = findings
            .iter()
            .find(|f| f.field == "(root)")
            .expect("a root finding for the missing required key");
        assert!(
            required.expected.contains("name"),
            "expected message names the missing key, got: {}",
            required.expected
        );

        // The wrong-typed field is independently reported alongside it.
        assert!(
            findings.iter().any(|f| f.field == "/age"),
            "both the missing-required and wrong-typed violations are reported"
        );
    }

    #[test]
    fn conforming_instance_yields_no_findings() {
        let instance = json!({ "name": "ok", "age": 42 });
        let findings = validate_json("winget", &instance, SCHEMA).expect("validation runs");
        assert!(
            findings.is_empty(),
            "a conforming instance must produce zero findings, got: {findings:?}"
        );
    }

    #[test]
    fn finding_display_renders_one_line() {
        let finding = SchemaFinding {
            publisher: "winget".to_string(),
            field: "/PackageVersion".to_string(),
            expected: r#""1" is not of type "number""#.to_string(),
        };
        assert_eq!(
            finding.to_string(),
            r#"winget: field '/PackageVersion' — "1" is not of type "number""#
        );
    }

    #[test]
    fn yaml_manifest_round_trips_to_json_for_validation() {
        let yaml = "name: ok\nage: oops\n";
        let instance = yaml_to_json(yaml).expect("yaml parses");
        let findings = validate_json("winget", &instance, SCHEMA).expect("validation runs");
        assert!(
            findings.iter().any(|f| f.field == "/age"),
            "a YAML manifest reuses the same JSON-Schema check"
        );
    }

    /// A tool name guaranteed absent on any host, so `tool_detect::runs`
    /// reports `Unavailable` and the missing-tool path is exercised
    /// deterministically.
    const ABSENT_TOOL: &str = "anodizer-nonexistent-validator-xyz";

    fn quiet_log() -> StageLogger {
        StageLogger::new("publish", anodizer_core::log::Verbosity::Quiet)
    }

    fn missing_tool_cfg(tool_required: bool) -> ExternalValidator<'static> {
        ExternalValidator {
            publisher: "chocolatey",
            tool: ABSENT_TOOL,
            flags: &[],
            files: &[("artifact", "<x/>")],
            skip_message: "tool absent — relying on the minimum structural check",
            empty_fallback: "validator failed with no parseable diagnostic",
            tool_required,
        }
    }

    fn run_missing(tool_required: bool, strict: bool) -> Vec<SchemaFinding> {
        let log = quiet_log();
        run_external_validator(
            &missing_tool_cfg(tool_required),
            |_| Vec::new(),
            &log,
            strict,
        )
        .expect("a missing tool is never an Err — it escalates to a finding or skips")
    }

    /// A REQUIRED validator missing on the STRICT pre-publish gate reports a
    /// `(root)` finding, which fails the validation gate. This is the moderation
    /// one-way-door case where an unchecked artifact must not clear here.
    #[test]
    fn missing_required_tool_under_strict_is_a_root_finding() {
        let findings = run_missing(true, true);
        assert_eq!(
            findings.len(),
            1,
            "exactly one root finding, got: {findings:?}"
        );
        assert_eq!(findings[0].field, "(root)");
        assert_eq!(findings[0].publisher, "chocolatey");
        assert!(
            findings[0].expected.contains(ABSENT_TOOL)
                && findings[0].expected.contains("moderation one-way door"),
            "the finding names the tool + the one-way-door consequence: {}",
            findings[0].expected
        );
    }

    /// The SAME required validator missing in a LENIENT local check/dry-run
    /// (not strict) is a warn+skip — a dev without the tool installed is never
    /// blocked, and the minimum structural check still stands.
    #[test]
    fn missing_required_tool_when_lenient_skips_without_a_finding() {
        assert!(
            run_missing(true, false).is_empty(),
            "a non-strict local check must warn+skip, not fail"
        );
    }

    /// An OPTIONAL (reversible-publisher) validator missing is a warn+skip in
    /// BOTH modes — strictness only escalates a `tool_required` validator.
    #[test]
    fn missing_optional_tool_skips_in_both_modes() {
        assert!(
            run_missing(false, true).is_empty(),
            "an optional validator missing under strict must still skip"
        );
        assert!(
            run_missing(false, false).is_empty(),
            "an optional validator missing when lenient must skip"
        );
    }

    /// Every per-crate validator renders through [`validate_crate_scoped`], so a
    /// disqualified crate is a recorded skip and the crates and publishers after
    /// it are still validated. `with_validated_crate_scope` is reachable only
    /// through that wrapper: a validator calling it directly would turn one
    /// crate's misconfiguration back into a release-aborting error.
    #[test]
    fn every_per_crate_validator_renders_through_the_entry_skip_absorber() {
        use anodizer_core::test_helpers::test_sources::{
            function_bodies, production_half, rust_sources,
        };

        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/schema_validation");
        let mut wrapped: Vec<String> = Vec::new();
        for path in rust_sources(&dir) {
            let text = std::fs::read_to_string(&path).expect("readable source");
            let prod = production_half(&text).to_string();
            let file = path
                .file_name()
                .and_then(|n| n.to_str())
                .expect("named source")
                .to_string();
            if file != "mod.rs" {
                for body in function_bodies(&prod) {
                    assert!(
                        !body.contains("with_validated_crate_scope("),
                        "{file} renders a crate outside validate_crate_scoped; a disqualified \
                         crate there aborts the pass instead of being skipped"
                    );
                }
            }
            if file != "mod.rs" && prod.contains("validate_crate_scoped(") {
                wrapped.push(file);
            }
        }
        wrapped.sort();
        assert_eq!(
            wrapped,
            [
                "aur.rs",
                "chocolatey.rs",
                "homebrew.rs",
                "krew.rs",
                "nfpm.rs",
                "nix.rs",
                "scoop.rs",
                "snapcraft.rs",
                "winget.rs",
            ],
            "every per-crate validator goes through the wrapper; mcp renders one \
             project-wide document and has no per-crate scope"
        );
    }

    /// A validator that disqualifies its whole publisher is skipped, and the
    /// publishers registered after it are still validated.
    #[test]
    fn a_publisher_that_disqualifies_itself_does_not_end_the_pass() {
        let mut ctx = anodizer_core::test_helpers::TestContextBuilder::new()
            .tag("v1.0.0")
            .build();
        let log = quiet_log();
        let skipped: Result<Vec<SchemaFinding>> = Err(anodizer_core::pipe_skip::entry_skip(
            "repository.name is not set",
        ));

        let absorbed =
            crate::publisher_helpers::absorb_entry_skip(&ctx, &log, "krew", "krew", skipped)
                .expect("an entry skip is absorbed, not propagated");
        assert!(
            absorbed.is_none(),
            "the disqualified publisher yields no findings"
        );
        assert!(
            ctx.skip_memento
                .snapshot()
                .iter()
                .any(|e| e.stage == "krew" && e.reason == "repository.name is not set"),
            "the reason reaches the run summary"
        );

        // The pass itself still completes over the remaining publishers.
        validate_publisher_schemas(&mut ctx, &log, &test_current_version_resolver())
            .expect("the pass runs to completion");
    }
}
