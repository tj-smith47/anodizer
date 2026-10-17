//! AUR PKGBUILD + `.SRCINFO` structural and syntax validation.
//!
//! An Arch package has no JSON/YAML schema: a PKGBUILD is a Bash script that
//! `makepkg` sources, and the `.SRCINFO` is a flat `key = value` metadata
//! sidecar. `makepkg` builds, and the AUR accepts an upload, only when the
//! PKGBUILD is syntactically-valid Bash carrying the required variables
//! (`pkgname` / `pkgver` / `pkgrel`, an `arch=(…)` array, at least one
//! `source=`/`source_<arch>=` entry, a matching checksum array, and a
//! `package()` function) and the `.SRCINFO` mirrors the package identity
//! (`pkgbase` / `pkgname` / `pkgver` / `pkgrel` / `arch`). anodizer renders
//! that pair per binary-AUR crate, per source-AUR crate, and per top-level
//! `aur_sources:` entry; this validator renders the exact artifacts a live
//! publish would push — via the same render path — and checks them two ways: an
//! always-on minimum structural check (pure-Rust line scanning) and, when `bash` is on
//! `PATH`, a real `bash -n` syntax check of the PKGBUILD. A structural defect (a
//! missing required variable, an unbalanced template that produced broken Bash)
//! shows up in the emission-validate pass, before a pushed PKGBUILD can fail
//! `makepkg` for every installer.

use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anyhow::{Context as _, Result};

use super::{PublisherSchemaValidator, SchemaFinding, TagResolver, validate_crate_scoped};
use crate::aur::{
    AurRendered, crate_has_aur_linux_archive, is_aur_per_crate_configured,
    render_aur_pkgbuild_and_srcinfo_for_crate,
};
use crate::aur_source::{
    is_aur_source_per_crate_configured, render_aur_source_pkgbuild_and_srcinfo_for_crate,
    render_top_level_aur_source,
};

/// Validates anodizer's rendered AUR PKGBUILD + `.SRCINFO` artifacts.
pub(crate) struct AurSchemaValidator;

impl PublisherSchemaValidator for AurSchemaValidator {
    fn publisher(&self) -> &'static str {
        "aur"
    }

    fn validate(
        &self,
        ctx: &mut Context,
        resolve_tag: TagResolver<'_>,
    ) -> Result<Vec<SchemaFinding>> {
        let log = ctx.logger("publish");
        // Threaded into the `bash -n` layer: an AUR push is a force-push, not a
        // moderation queue, so its validator is not `tool_required` and `strict`
        // leaves a missing `bash` a warn+skip — but the signal is wired uniformly.
        let strict = ctx.render_is_strict();
        let mut findings = Vec::new();
        // Every rendered entry claims its package name on its push remote
        // here; several claims on one pair are reported after all three
        // scans, so each entry is still rendered and validated on its own
        // before the group is named.
        let mut claimed: Vec<AurClaim> = Vec::new();

        // BINARY AUR (`publish.aur`). Visit exactly the crate set the live
        // binary-AUR publisher iterates (honoring `--crate` selection, else
        // every aur-configured crate) so the validated set equals the
        // published set in all config modes.
        let selected_bin =
            crate::publisher_helpers::effective_publish_crates(ctx, is_aur_per_crate_configured);
        for crate_name in &selected_bin {
            if !is_aur_per_crate_configured(ctx, crate_name) {
                continue;
            }

            // Render + validate under THIS crate's own version (workspace
            // per-crate independent-version mode renders each crate's PKGBUILD
            // `pkgver` against its own version, not the first crate's).
            let crate_findings =
                validate_crate_scoped(ctx, self.publisher(), crate_name, resolve_tag, |ctx| {
                    let mut out = Vec::new();
                    let aur_cfg = ctx
                        .config
                        .find_crate(crate_name)
                        .and_then(|c| c.publish.as_ref())
                        .and_then(|p| p.aur.clone());

                    // A real release always builds at least one Linux archive the
                    // PKGBUILD points at, but a target-restricted determinism shard
                    // may build none for this crate (e.g. a macOS/Windows-only shard —
                    // AUR ships Linux archives only). The self-skip is gated on the
                    // partial-shard signal exactly as `validate_nix`/homebrew gate
                    // theirs: on a FULL build, an empty linux-archive set is a genuine
                    // misconfiguration (AUR configured but nothing it can package), so
                    // it must fall through to the render and ERROR — the same "no
                    // linux archives matched" bail the live publish path hits — rather
                    // than silently skip. `crate_has_aur_linux_archive` is
                    // presence-only: a matched-but-broken (missing sha256) archive
                    // still reports present, so the render is called and its `Err`
                    // propagates (`?`) on a partial shard too.
                    if let Some(aur_cfg) = aur_cfg.as_ref()
                        && ctx.is_target_restricted_build()
                        && !crate_has_aur_linux_archive(ctx, aur_cfg, crate_name)?
                    {
                        log.verbose(&format!(
                            "skipped binary PKGBUILD schema validation for crate '{}' — no linux \
                         archive for aur in this target-restricted shard",
                            crate_name
                        ));
                        ctx.emission_skips.remember(
                            crate::snapshot_validation::EMISSION_SKIP_STAGE,
                            &format!("{crate_name} aur"),
                            "no linux archive in this target-restricted shard",
                        );
                        return Ok(out);
                    }

                    // Here the render is a validation verdict, not a publish: the
                    // entry-skip reason is bare because the publish path's skip
                    // line supplies the label, so this caller adds it.
                    if let Some(rendered) =
                        render_aur_pkgbuild_and_srcinfo_for_crate(ctx, crate_name, &log)
                            .with_context(|| format!("aur: '{crate_name}'"))?
                    {
                        validate_rendered(&mut out, &rendered, strict, &log)?;
                        claimed.push(AurClaim::new(
                            format!("crate '{crate_name}' (publish.aur)"),
                            aur_cfg.as_ref().and_then(|c| c.git_url.as_deref()),
                            rendered.package_name,
                        ));
                    }
                    Ok(out)
                })?;
            findings.extend(crate_findings);
        }

        // SOURCE AUR per-crate (`publish.aur_source`). No built-artifact gate —
        // a source package builds from the upstream tarball, so nothing in this
        // shard could be absent; the only skip is the skip/`if` gate, evaluated
        // inside the render fn.
        let selected_src = crate::publisher_helpers::effective_publish_crates(
            ctx,
            is_aur_source_per_crate_configured,
        );
        for crate_name in &selected_src {
            if !is_aur_source_per_crate_configured(ctx, crate_name) {
                continue;
            }
            // Render + validate under THIS crate's own version.
            let crate_findings =
                validate_crate_scoped(ctx, self.publisher(), crate_name, resolve_tag, |ctx| {
                    let mut out = Vec::new();
                    if let Some(rendered) =
                        render_aur_source_pkgbuild_and_srcinfo_for_crate(ctx, crate_name, &log)?
                    {
                        validate_rendered(&mut out, &rendered, strict, &log)?;
                        let git_url = ctx
                            .config
                            .find_crate(crate_name)
                            .and_then(|c| c.publish.as_ref())
                            .and_then(|p| p.aur_source.as_ref())
                            .and_then(|s| s.git_url.clone());
                        claimed.push(AurClaim::new(
                            format!("crate '{crate_name}' (publish.aur_source)"),
                            git_url.as_deref(),
                            rendered.package_name,
                        ));
                    }
                    Ok(out)
                })?;
            findings.extend(crate_findings);
        }

        // Top-level `aur_sources:` array (not per-crate). Empty when unset or
        // every entry is skipped. Rendered under the release owner's tag, as
        // the publisher renders it.
        let owner = ctx.config.release_owner_crate_name().to_string();
        let top_level = {
            let scope = anodizer_core::crate_scope::own_crate_scope_if_tagged(ctx, &owner)?;
            render_top_level_aur_source(&scope, &log)?
        };
        for (i, rendered) in top_level {
            validate_rendered(&mut findings, &rendered, strict, &log)?;
            let git_url = ctx
                .config
                .aur_sources
                .as_ref()
                .and_then(|entries| entries.get(i))
                .and_then(|entry| entry.git_url.clone());
            claimed.push(AurClaim::new(
                format!("aur_sources[{i}]"),
                git_url.as_deref(),
                rendered.package_name,
            ));
        }

        findings.extend(duplicate_name_findings(&claimed));
        Ok(findings)
    }
}

/// Run both layers (minimum structural check + `bash -n`) over one rendered
/// PKGBUILD/.SRCINFO pair, appending each finding to `findings`.
fn validate_rendered(
    findings: &mut Vec<SchemaFinding>,
    rendered: &AurRendered,
    strict: bool,
    log: &StageLogger,
) -> Result<()> {
    findings.extend(validate_pkgbuild_structural(&rendered.pkgbuild));
    findings.extend(validate_srcinfo_structural(&rendered.srcinfo));
    findings.extend(validate_pkgbuild_syntax(&rendered.pkgbuild, strict, log)?);
    Ok(())
}

/// One rendered entry's claim on an AUR repository: the package name it
/// rendered and the remote it pushes that package to, as the key
/// [`anodizer_core::git::remote_identity`] gives it, so two spellings of one
/// remote (`ssh://aur@aur.archlinux.org/x.git`, `aur@aur.archlinux.org:x.git`)
/// claim one repository.
struct AurClaim {
    label: String,
    remote: String,
    name: String,
}

impl AurClaim {
    fn new(label: String, git_url: Option<&str>, name: String) -> Self {
        Self {
            label,
            remote: anodizer_core::git::remote_identity(&crate::util::aur_push_git_url(
                git_url, &name,
            )),
            name,
        }
    }
}

/// One finding per group of entries that rendered the same package name onto
/// the same push remote.
///
/// An AUR host keys a package on its name, so entries sharing one would push
/// one PKGBUILD over the other and all but the last config would ship
/// silently. `git_url:` is a per-entry override, so one name on two remotes is
/// two packages and is accepted. Only rendered entries are in `claimed`: a
/// skipped entry pushes nothing and so claims no name.
fn duplicate_name_findings(claimed: &[AurClaim]) -> Vec<SchemaFinding> {
    let mut out = Vec::new();
    for (i, first) in claimed.iter().enumerate() {
        let same = |c: &&AurClaim| c.remote == first.remote && c.name == first.name;
        if claimed[..i].iter().any(|c| same(&c)) {
            continue;
        }
        let labels: Vec<&str> = claimed[i..]
            .iter()
            .filter(same)
            .map(|c| c.label.as_str())
            .collect();
        let (by, count) = match labels.as_slice() {
            [_] => continue,
            [a, b] => (format!("both {a} and {b}"), "two"),
            [rest @ .., last] => (format!("{} and {last}", rest.join(", ")), "several"),
            [] => continue,
        };
        out.push(finding(
            "pkgname",
            &format!(
                "package name '{}' is rendered by {by} — {count} entries sharing one AUR \
                 package push one PKGBUILD over the other; give each entry its own `name:`",
                first.name
            ),
        ));
    }
    out
}

fn finding(field: &str, expected: &str) -> SchemaFinding {
    SchemaFinding {
        publisher: "aur".to_string(),
        field: field.to_string(),
        expected: expected.to_string(),
    }
}

/// True when `text` carries a line that, after trimming leading whitespace,
/// begins with `<key>=` — the shape of a PKGBUILD scalar/array assignment. The
/// `=` anchor (not a bare substring) keeps a `pkgver` mention inside a comment
/// or a `pkgdesc` string from satisfying the `pkgver=` requirement.
fn has_assignment(text: &str, key: &str) -> bool {
    let prefix = format!("{key}=");
    text.lines()
        .any(|line| line.trim_start().starts_with(&prefix))
}

/// True when `text` carries a non-empty scalar assignment `<key>=<value>` whose
/// value (the run up to the first whitespace) is non-empty — used for the
/// `pkgname` / `pkgver` / `pkgrel` variables `makepkg` aborts on when empty.
/// Tolerates the `name='value'` and `name=value` quoting both renderers emit.
fn has_nonempty_assignment(text: &str, key: &str) -> bool {
    let prefix = format!("{key}=");
    text.lines().any(|line| {
        line.trim_start()
            .strip_prefix(&prefix)
            .map(|rest| {
                let value = rest.split_whitespace().next().unwrap_or("");
                let value = value.trim_matches(|c| c == '\'' || c == '"');
                !value.is_empty()
            })
            .unwrap_or(false)
    })
}

/// The checksum-array variable names `makepkg` recognizes — a base form
/// (`sha256sums`) or any `<algo>sums_<arch>` per-arch form. At least one must
/// appear, or the PKGBUILD has no integrity-check input and `makepkg` rejects
/// it (a missing checksum array is a hard error, not a `namcap` advisory).
const CHECKSUM_PREFIXES: &[&str] = &[
    "md5sums",
    "sha1sums",
    "sha224sums",
    "sha256sums",
    "sha384sums",
    "sha512sums",
    "b2sums",
    "cksums",
];

/// The always-on, hermetic minimum structural check for a rendered PKGBUILD: scan for
/// the variables and the `package()` function `makepkg` HARD-requires, and
/// report one [`SchemaFinding`] per missing one. An empty Vec means the script
/// passes the check. Runs with no external tools, so it holds even where `bash`
/// is absent.
///
/// The rendered output is template-controlled, so targeted line scanning is
/// sufficient — this is deliberately NOT a Bash parser. It is LENIENT about
/// optional variables: `license` / `depends` / `optdepends` / `provides` /
/// `conflicts` / `url` are all optional per the PKGBUILD spec
/// (<https://wiki.archlinux.org/title/PKGBUILD>), so requiring them would
/// false-reject valid output — itself a defect.
pub(crate) fn validate_pkgbuild_structural(text: &str) -> Vec<SchemaFinding> {
    let mut findings = Vec::new();

    // `pkgname` / `pkgver` / `pkgrel` — the package identity makepkg aborts on
    // when any is missing or empty.
    for key in ["pkgname", "pkgver", "pkgrel"] {
        if !has_nonempty_assignment(text, key) {
            findings.push(finding(
                key,
                &format!("a PKGBUILD must carry a non-empty `{key}=` assignment"),
            ));
        }
    }

    // `arch=(…)` — the architecture array. `makepkg` requires it to know which
    // hosts the package targets.
    if !has_assignment(text, "arch") {
        findings.push(finding(
            "arch",
            "a PKGBUILD must declare an `arch=(…)` array",
        ));
    }

    // At least one `source=` / `source_<arch>=` entry — without a source there
    // is nothing for `makepkg` to fetch and build.
    let has_source = text.lines().any(|line| {
        let t = line.trim_start();
        t.starts_with("source=") || t.starts_with("source_")
    });
    if !has_source {
        findings.push(finding(
            "source",
            "a PKGBUILD must declare at least one `source=`/`source_<arch>=` entry",
        ));
    }

    // A checksum array (`sha256sums` / `b2sums` / `sha256sums_<arch>` / …) — the
    // integrity-check input `makepkg` requires alongside the sources.
    let has_checksum = text.lines().any(|line| {
        let t = line.trim_start();
        CHECKSUM_PREFIXES.iter().any(|p| {
            t.strip_prefix(p)
                .is_some_and(|rest| rest.starts_with('=') || rest.starts_with('_'))
        })
    });
    if !has_checksum {
        findings.push(finding(
            "sha256sums",
            "a PKGBUILD must declare a checksum array (sha256sums/sha512sums/b2sums/…) \
             matching its sources",
        ));
    }

    // `package()` — the function `makepkg` calls to stage files into `$pkgdir`.
    // Without it the package installs nothing.
    let has_package_fn = text.lines().any(|line| {
        let t = line.trim_start();
        t.starts_with("package()") || t.starts_with("package ()")
    });
    if !has_package_fn {
        findings.push(finding(
            "package",
            "a PKGBUILD must define a `package()` function",
        ));
    }

    findings
}

/// `.SRCINFO` keys the AUR requires — the package identity it indexes a
/// submission by. Each is matched as a `<key> =` assignment (the `.SRCINFO`
/// `key = value` shape, with `pkgbase`/`pkgname` flush-left and the per-pkg
/// keys tab-indented).
const REQUIRED_SRCINFO_KEYS: &[&str] = &["pkgbase", "pkgname", "pkgver", "pkgrel", "arch"];

/// The always-on, hermetic minimum structural check for a rendered `.SRCINFO`: assert
/// each AUR-required identity key is present as a `<key> = …` assignment.
/// Returns one [`SchemaFinding`] per missing key. Lenient about optional keys
/// (`url` / `license` / `depends` / … are optional) — requiring them would
/// false-reject valid metadata.
pub(crate) fn validate_srcinfo_structural(text: &str) -> Vec<SchemaFinding> {
    let mut findings = Vec::new();
    for &key in REQUIRED_SRCINFO_KEYS {
        // `.SRCINFO` assignments are `<key> = <value>`; match the key followed
        // by ` =` after trimming the leading tab so a `pkgver` substring inside
        // a value (e.g. a `pkgdesc` mention) does not satisfy `pkgver`.
        let prefix = format!("{key} =");
        let present = text
            .lines()
            .any(|line| line.trim_start().starts_with(&prefix));
        if !present {
            findings.push(finding(
                key,
                &format!(".SRCINFO must carry a `{key} = …` line"),
            ));
        }
    }
    findings
}

/// The gated layer: when `bash` is on `PATH`, write the rendered PKGBUILD to a
/// tempfile and run `bash -n <file>`. A non-zero exit means a Bash syntax error
/// in the generated PKGBUILD — parse each `<file>: line N: <message>` stderr
/// line into a [`SchemaFinding`]. A non-zero exit with no parseable line still
/// yields a `(root)` finding (never silent-pass). When `bash` is absent, log a
/// visible skip marker and return no findings — the minimum structural check stands; a
/// missing tool is never a manifest defect.
fn validate_pkgbuild_syntax(
    pkgbuild: &str,
    strict: bool,
    log: &StageLogger,
) -> Result<Vec<SchemaFinding>> {
    super::run_external_validator(
        &super::ExternalValidator {
            publisher: "aur",
            tool: "bash",
            flags: &["-n"],
            files: &[("PKGBUILD", pkgbuild)],
            skip_message: "bash not on PATH — relying on the minimum structural check for PKGBUILD \
                 syntax validation",
            empty_fallback: "bash -n reported the generated PKGBUILD invalid but emitted no parseable diagnostic",
            // An AUR push is a force-push (reversible), not a moderation queue —
            // a missing `bash` stays a warn+skip even under strict.
            tool_required: false,
        },
        parse_bash_n_stderr,
        log,
        strict,
    )
}

/// Parse `bash -n` stderr into [`SchemaFinding`]s. A syntax error line has the
/// shape `<file>: line <N>: <message>` (e.g.
/// `/tmp/x/PKGBUILD: line 12: syntax error near unexpected token …`); the line
/// number becomes the finding field and the message its expectation. Lines
/// without a `line <digits>:` position are ignored.
///
/// The `<file>` prefix is a full tempfile path that could itself contain `: `,
/// so the parser anchors on the `: line ` marker (not the first `: `) and reads
/// the digits after it — robust to any path shape `bash` emits.
fn parse_bash_n_stderr(stderr: &str) -> Vec<SchemaFinding> {
    const MARKER: &str = ": line ";
    stderr
        .lines()
        .filter_map(|line| {
            // Anchor on the LAST `: line ` so a path containing the marker
            // text does not mis-split before the real position.
            let after = &line[line.rfind(MARKER)? + MARKER.len()..];
            let (lineno, msg) = after.split_once(':')?;
            let lineno = lineno.trim();
            if lineno.is_empty() || !lineno.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            Some(finding(&format!("line {lineno}"), msg.trim()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use anodizer_core::artifact::{Artifact, ArtifactKind};
    use anodizer_core::config::{
        Amd64Variant, AurConfig, AurSourceConfig, BuildConfig, CrateConfig, PublishConfig,
        ReleaseConfig, ScmRepoConfig, StringOrBool,
    };
    use anodizer_core::context::Context;
    use anodizer_core::test_helpers::TestContextBuilder;

    use super::*;

    /// An `AurConfig` (binary AUR) exercising the PKGBUILD-affecting options
    /// with values makepkg/AUR accept.
    fn every_option_aur_cfg() -> AurConfig {
        AurConfig {
            name: Some("widget-bin".to_string()),
            description: Some("A widget management tool".to_string()),
            homepage: Some("https://acme.example/widget".to_string()),
            license: Some("MIT".to_string()),
            maintainers: Some(vec!["Acme Corp <dev@acme.example>".to_string()]),
            contributors: Some(vec!["A Contributor".to_string()]),
            depends: Some(vec!["glibc".to_string()]),
            optdepends: Some(vec!["fzf: fuzzy finder support".to_string()]),
            provides: Some(vec!["widget".to_string()]),
            conflicts: Some(vec!["widget".to_string()]),
            backup: Some(vec!["etc/widget.conf".to_string()]),
            git_url: Some("ssh://aur@aur.archlinux.org/widget-bin.git".to_string()),
            ..Default::default()
        }
    }

    /// An `AurSourceConfig` (source AUR) exercising the PKGBUILD-affecting
    /// options. `url_template` is set explicitly so the source tarball URL is
    /// deterministic regardless of GitURL extraction.
    fn every_option_aur_source_cfg() -> AurSourceConfig {
        AurSourceConfig {
            name: Some("widget".to_string()),
            description: Some("A widget management tool".to_string()),
            homepage: Some("https://acme.example/widget".to_string()),
            license: Some("MIT".to_string()),
            maintainers: Some(vec!["Acme Corp <dev@acme.example>".to_string()]),
            depends: Some(vec!["glibc".to_string()]),
            makedepends: Some(vec!["rust".to_string(), "cargo".to_string()]),
            optdepends: Some(vec!["fzf: fuzzy finder support".to_string()]),
            provides: Some(vec!["widget".to_string()]),
            conflicts: Some(vec!["widget".to_string()]),
            url_template: Some(
                "https://github.com/acme/widget/archive/refs/tags/{{ .Tag }}.tar.gz".to_string(),
            ),
            ..Default::default()
        }
    }

    /// A crate carrying a binary-AUR `publish.aur` block.
    fn aur_crate(crate_name: &str, tag_template: &str, cfg: AurConfig) -> CrateConfig {
        CrateConfig {
            name: crate_name.to_string(),
            path: ".".to_string(),
            tag_template: Some(tag_template.to_string()),
            release: Some(ReleaseConfig {
                github: Some(ScmRepoConfig {
                    owner: "acme".to_string(),
                    name: "widget".to_string(),
                    token: None,
                }),
                ..Default::default()
            }),
            publish: Some(PublishConfig {
                aur: Some(cfg),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// A crate carrying a source-AUR `publish.aur_source` block.
    fn aur_source_crate(crate_name: &str, tag_template: &str, cfg: AurSourceConfig) -> CrateConfig {
        CrateConfig {
            name: crate_name.to_string(),
            path: ".".to_string(),
            tag_template: Some(tag_template.to_string()),
            release: Some(ReleaseConfig {
                github: Some(ScmRepoConfig {
                    owner: "acme".to_string(),
                    name: "widget".to_string(),
                    token: None,
                }),
                ..Default::default()
            }),
            publish: Some(PublishConfig {
                aur_source: Some(cfg),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Re-scope the global template vars to the version a release would stamp,
    /// the same shape the publish stage applies before invoking a per-crate
    /// publisher.
    fn scope_version(ctx: &mut Context, version: &str) {
        ctx.template_vars_mut().set("Version", version);
        ctx.template_vars_mut().set("RawVersion", version);
        ctx.template_vars_mut().set("Tag", &format!("v{version}"));
    }

    /// Add a linux tar.gz archive carrying the url + sha256 the binary-AUR
    /// PKGBUILD `source_<arch>=`/`sha256sums_<arch>=` arrays key off.
    fn add_linux_archive(ctx: &mut Context, crate_name: &str, version: &str) {
        let target = "x86_64-unknown-linux-gnu";
        let mut meta = HashMap::new();
        meta.insert(
            "url".to_string(),
            format!(
                "https://github.com/acme/widget/releases/download/v{version}/{crate_name}-{target}.tar.gz"
            ),
        );
        meta.insert("sha256".to_string(), "a".repeat(64));
        meta.insert("format".to_string(), "tar.gz".to_string());
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            path: std::path::PathBuf::from(format!("/dist/{crate_name}-{target}.tar.gz")),
            name: format!("{crate_name}-{target}.tar.gz"),
            target: Some(target.to_string()),
            crate_name: crate_name.to_string(),
            metadata: meta,
            size: None,
        });
    }

    /// Add the source archive the `source:` stage registers, with the url,
    /// sha256, format and top-level directory the source PKGBUILD reads.
    fn add_source_archive(ctx: &mut Context, project: &str, version: &str) {
        let name = format!("{project}-{version}.tar.gz");
        let mut meta = HashMap::new();
        meta.insert(
            "url".to_string(),
            format!("https://github.com/acme/widget/releases/download/v{version}/{name}"),
        );
        meta.insert("sha256".to_string(), "b".repeat(64));
        meta.insert("format".to_string(), "tar.gz".to_string());
        meta.insert("prefix".to_string(), format!("{project}-{version}"));
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::SourceArchive,
            path: std::path::PathBuf::from(format!("/dist/{name}")),
            name,
            target: None,
            crate_name: project.to_string(),
            metadata: meta,
            size: None,
        });
    }

    /// (a) Single-crate mode, BINARY AUR: one crate, every option set. The
    /// rendered PKGBUILD + .SRCINFO must pass both structural checks with zero
    /// findings and stamp the key fields a release ships.
    #[test]
    fn single_crate_binary_every_option_validates_and_lands_in_fields() {
        let cfg = every_option_aur_cfg();
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![aur_crate("widget", "v{{ .Version }}", cfg)])
            .build();
        scope_version(&mut ctx, "1.0.0");
        add_linux_archive(&mut ctx, "widget", "1.0.0");

        let findings = AurSchemaValidator
            .validate(
                &mut ctx,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect("validation runs");
        assert!(
            findings.is_empty(),
            "every-option single-crate binary PKGBUILD must conform, got: {findings:?}"
        );

        let rendered =
            render_aur_pkgbuild_and_srcinfo_for_crate(&ctx, "widget", &ctx.logger("publish"))
                .expect("render ok")
                .expect("not skipped");
        let pkgbuild = &rendered.pkgbuild;
        assert!(
            pkgbuild
                .lines()
                .any(|l| l.trim_start().starts_with("pkgname='widget-bin'")),
            "PKGBUILD stamps pkgname, got: {pkgbuild}"
        );
        assert!(
            pkgbuild
                .lines()
                .any(|l| l.trim_start().starts_with("pkgver=1.0.0")),
            "PKGBUILD stamps pkgver, got: {pkgbuild}"
        );
        assert!(
            pkgbuild
                .lines()
                .any(|l| l.trim_start().starts_with("arch=(")),
            "PKGBUILD carries arch array, got: {pkgbuild}"
        );
        assert!(
            pkgbuild
                .lines()
                .any(|l| l.trim_start().starts_with("source_x86_64=")),
            "PKGBUILD carries a per-arch source, got: {pkgbuild}"
        );
        assert!(
            pkgbuild
                .lines()
                .any(|l| l.trim_start().starts_with("sha256sums_x86_64=")),
            "PKGBUILD carries a per-arch checksum, got: {pkgbuild}"
        );
        assert!(
            rendered
                .srcinfo
                .lines()
                .any(|l| l.trim_start().starts_with("pkgbase = widget-bin")),
            "SRCINFO stamps pkgbase, got: {}",
            rendered.srcinfo
        );
    }

    /// (a) Single-crate mode, SOURCE AUR: one crate, every option set. The
    /// rendered source PKGBUILD + .SRCINFO must pass both structural checks and stamp the
    /// key fields.
    #[test]
    fn single_crate_source_every_option_validates_and_lands_in_fields() {
        let cfg = every_option_aur_source_cfg();
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![aur_source_crate("widget", "v{{ .Version }}", cfg)])
            .build();
        scope_version(&mut ctx, "1.0.0");

        let findings = AurSchemaValidator
            .validate(
                &mut ctx,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect("validation runs");
        assert!(
            findings.is_empty(),
            "every-option single-crate source PKGBUILD must conform, got: {findings:?}"
        );

        let rendered = render_aur_source_pkgbuild_and_srcinfo_for_crate(
            &ctx,
            "widget",
            &ctx.logger("publish"),
        )
        .expect("render ok")
        .expect("not skipped");
        let pkgbuild = &rendered.pkgbuild;
        assert!(
            pkgbuild
                .lines()
                .any(|l| l.trim_start().starts_with("pkgname='widget'")),
            "source PKGBUILD stamps pkgname, got: {pkgbuild}"
        );
        assert!(
            pkgbuild
                .lines()
                .any(|l| l.trim_start().starts_with("pkgver='1.0.0'")),
            "source PKGBUILD stamps pkgver, got: {pkgbuild}"
        );
        assert!(
            pkgbuild
                .lines()
                .any(|l| l.trim_start().starts_with("arch=(")),
            "source PKGBUILD carries arch array, got: {pkgbuild}"
        );
        assert!(
            pkgbuild
                .lines()
                .any(|l| l.trim_start().starts_with("source=(")),
            "source PKGBUILD carries a source array, got: {pkgbuild}"
        );
        assert!(
            pkgbuild
                .lines()
                .any(|l| l.trim_start().starts_with("sha256sums=(")),
            "source PKGBUILD carries a checksum array, got: {pkgbuild}"
        );
        assert!(
            pkgbuild
                .lines()
                .any(|l| l.trim_start().starts_with("package()")),
            "source PKGBUILD defines package(), got: {pkgbuild}"
        );
        assert!(
            rendered
                .srcinfo
                .lines()
                .any(|l| l.trim_start().starts_with("pkgbase = widget")),
            "source SRCINFO stamps pkgbase, got: {}",
            rendered.srcinfo
        );
    }

    /// Source AUR: the `arch=()` array is DERIVED from the crate's configured
    /// linux build targets (aarch64-only here), not the old hardcoded
    /// `('x86_64' 'aarch64')`. The dual license also renders as a multi-id
    /// array. Per-crate resolution: no cross-crate leakage.
    #[test]
    fn source_arch_derived_from_build_targets_and_dual_license() {
        let mut cfg = AurSourceConfig {
            license: Some("MIT OR Apache-2.0".to_string()),
            ..Default::default()
        };
        // Strip a `directory` / url_template that would require extra vars.
        cfg.git_url = Some("ssh://aur@aur.archlinux.org/widget.git".to_string());

        let mut krate = aur_source_crate("widget", "v{{ .Version }}", cfg);
        // aarch64-only linux build → arch=() must be exactly ('aarch64').
        krate.builds = Some(vec![BuildConfig {
            targets: Some(vec!["aarch64-unknown-linux-gnu".to_string()]),
            ..Default::default()
        }]);

        let mut ctx = TestContextBuilder::new().crates(vec![krate]).build();
        scope_version(&mut ctx, "1.0.0");
        add_source_archive(&mut ctx, "widget", "1.0.0");

        let rendered = render_aur_source_pkgbuild_and_srcinfo_for_crate(
            &ctx,
            "widget",
            &ctx.logger("publish"),
        )
        .expect("render ok")
        .expect("not skipped");
        let pkgbuild = &rendered.pkgbuild;
        assert!(
            pkgbuild
                .lines()
                .any(|l| l.trim_start() == "arch=('aarch64')"),
            "source arch must derive aarch64-only from build targets, got:\n{pkgbuild}"
        );
        assert!(
            !pkgbuild.contains("'x86_64'"),
            "source arch must not include the old hardcoded x86_64, got:\n{pkgbuild}"
        );
        assert!(
            pkgbuild
                .lines()
                .any(|l| l.trim_start() == "license=('MIT' 'Apache-2.0')"),
            "source dual license must render both ids, got:\n{pkgbuild}"
        );
        // .SRCINFO mirrors the derived arch + multi-id license.
        assert!(
            rendered.srcinfo.contains("\tarch = aarch64")
                && !rendered.srcinfo.contains("\tarch = x86_64"),
            "SRCINFO arch must match the derived set, got:\n{}",
            rendered.srcinfo
        );
        assert!(
            rendered.srcinfo.contains("\tlicense = MIT")
                && rendered.srcinfo.contains("\tlicense = Apache-2.0"),
            "SRCINFO must emit one license line per id, got:\n{}",
            rendered.srcinfo
        );
        // Default package() installs LICENSE.
        assert!(
            pkgbuild.contains("usr/share/licenses/$pkgname/"),
            "source package() must install LICENSE, got:\n{pkgbuild}"
        );
    }

    /// (b) Workspace-lockstep mode: multiple crates share one global version.
    /// Each crate's binary + source AUR artifacts must validate independently.
    #[test]
    fn workspace_lockstep_every_option_validates() {
        let alpha = aur_crate(
            "alpha",
            "v{{ .Version }}",
            AurConfig {
                name: Some("alpha-bin".to_string()),
                git_url: Some("ssh://aur@aur.archlinux.org/alpha-bin.git".to_string()),
                ..every_option_aur_cfg()
            },
        );
        let beta = aur_source_crate(
            "beta",
            "v{{ .Version }}",
            AurSourceConfig {
                name: Some("beta".to_string()),
                url_template: Some(
                    "https://github.com/acme/beta/archive/refs/tags/{{ .Tag }}.tar.gz".to_string(),
                ),
                ..every_option_aur_source_cfg()
            },
        );
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![alpha, beta])
            .build();
        scope_version(&mut ctx, "1.0.0");
        add_linux_archive(&mut ctx, "alpha", "1.0.0");

        let findings = AurSchemaValidator
            .validate(
                &mut ctx,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect("validation runs");
        assert!(
            findings.is_empty(),
            "lockstep workspace binary + source AUR must conform, got: {findings:?}"
        );
    }

    /// (c) Workspace per-crate mode: each crate carries its own tag_template /
    /// version. The publish stage scopes the global `Version` to the per-crate
    /// value before invoking the publisher, so each PKGBUILD must stamp its own
    /// pkgver under the per-crate version.
    #[test]
    fn workspace_per_crate_every_option_validates_under_own_version() {
        let alpha = aur_crate(
            "alpha",
            "alpha-v{{ .Version }}",
            AurConfig {
                name: Some("alpha-bin".to_string()),
                git_url: Some("ssh://aur@aur.archlinux.org/alpha-bin.git".to_string()),
                ..every_option_aur_cfg()
            },
        );
        let beta = aur_crate(
            "beta",
            "beta-v{{ .Version }}",
            AurConfig {
                name: Some("beta-bin".to_string()),
                git_url: Some("ssh://aur@aur.archlinux.org/beta-bin.git".to_string()),
                ..every_option_aur_cfg()
            },
        );

        let mut ctx_a = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![alpha.clone(), beta.clone()])
            .selected_crates(vec!["alpha".to_string()])
            .build();
        scope_version(&mut ctx_a, "2.0.0");
        add_linux_archive(&mut ctx_a, "alpha", "2.0.0");
        let findings_a = AurSchemaValidator
            .validate(
                &mut ctx_a,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect("validation runs");
        assert!(
            findings_a.is_empty(),
            "per-crate alpha@2.0.0 must conform, got: {findings_a:?}"
        );
        let rendered_a =
            render_aur_pkgbuild_and_srcinfo_for_crate(&ctx_a, "alpha", &ctx_a.logger("publish"))
                .expect("render ok")
                .expect("not skipped");
        assert!(
            rendered_a
                .pkgbuild
                .lines()
                .any(|l| l.trim_start().starts_with("pkgver=2.0.0")),
            "alpha PKGBUILD stamps its own pkgver, got: {}",
            rendered_a.pkgbuild
        );

        let mut ctx_b = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![alpha, beta])
            .selected_crates(vec!["beta".to_string()])
            .build();
        scope_version(&mut ctx_b, "3.1.0");
        add_linux_archive(&mut ctx_b, "beta", "3.1.0");
        let findings_b = AurSchemaValidator
            .validate(
                &mut ctx_b,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect("validation runs");
        assert!(
            findings_b.is_empty(),
            "per-crate beta@3.1.0 must conform, got: {findings_b:?}"
        );
        let rendered_b =
            render_aur_pkgbuild_and_srcinfo_for_crate(&ctx_b, "beta", &ctx_b.logger("publish"))
                .expect("render ok")
                .expect("not skipped");
        assert!(
            rendered_b
                .pkgbuild
                .lines()
                .any(|l| l.trim_start().starts_with("pkgver=3.1.0")),
            "beta PKGBUILD stamps its own pkgver, got: {}",
            rendered_b.pkgbuild
        );
    }

    /// A target-restricted (partial) shard that built no linux archive for a
    /// binary-AUR-configured crate must SKIP it (zero findings, no error) rather
    /// than trip the publisher's "no linux archives matched" guard. The skip is
    /// gated on the partial-shard signal (`partial_target`); a FULL build with no
    /// linux archive is a real misconfiguration that must ERROR instead, proven by
    /// `full_build_aur_no_linux_archive_errors`.
    #[test]
    fn binary_crate_without_matching_artifact_is_skipped_not_failed() {
        use anodizer_core::partial::PartialTarget;
        let cfg = every_option_aur_cfg();
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![aur_crate("widget", "v{{ .Version }}", cfg)])
            .build();
        scope_version(&mut ctx, "1.0.0");
        // No linux archive in this shard — a macOS-only target restriction.
        ctx.options.partial_target = Some(PartialTarget::Targets(vec![
            "x86_64-apple-darwin".to_string(),
        ]));

        let findings = AurSchemaValidator
            .validate(
                &mut ctx,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect("validation runs without erroring on the absent archive");
        assert!(
            findings.is_empty(),
            "a binary-AUR crate with no archive in this shard must be skipped, got: {findings:?}"
        );
    }

    /// The self-skip is gated on the partial-shard signal. On a FULL build (no
    /// `partial_target`) with binary AUR configured but no linux archive produced
    /// (e.g. a macOS/Windows-only target matrix), there is nothing AUR can
    /// package — a genuine misconfiguration that must ERROR with the same "no
    /// linux archives matched" bail the live publish path hits, not silently skip
    /// (the failure-hiding class this mirrors from homebrew/nix's full-build hard
    /// bail).
    #[test]
    fn full_build_aur_no_linux_archive_errors() {
        let cfg = every_option_aur_cfg();
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![aur_crate("widget", "v{{ .Version }}", cfg)])
            .build();
        scope_version(&mut ctx, "1.0.0");
        // A macOS archive only — no linux archive AUR can point at.
        let target = "x86_64-apple-darwin";
        let mut meta = HashMap::new();
        meta.insert(
            "url".to_string(),
            format!(
                "https://github.com/acme/widget/releases/download/v1.0.0/widget-{target}.tar.gz"
            ),
        );
        meta.insert("sha256".to_string(), "a".repeat(64));
        meta.insert("format".to_string(), "tar.gz".to_string());
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            path: std::path::PathBuf::from(format!("/dist/widget-{target}.tar.gz")),
            name: format!("widget-{target}.tar.gz"),
            target: Some(target.to_string()),
            crate_name: "widget".to_string(),
            metadata: meta,
            size: None,
        });
        // partial_target intentionally None — a full build.

        let err = AurSchemaValidator
            .validate(
                &mut ctx,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect_err("a full build with binary AUR configured but no linux archive must error");
        assert!(
            format!("{err:#}").contains("no linux archives matched"),
            "reports the genuine full-build absence: {err:#}"
        );
    }

    /// A binary-AUR crate WITH a matched Linux archive that is MISSING its
    /// sha256 must NOT be silently skipped as if the artifact were absent: the
    /// probe distinguishes absence (`Ok(false)`) from a broken-artifact ERROR,
    /// so `validate()` reports the same defect the live publish path bails on.
    #[test]
    fn binary_crate_with_matched_archive_missing_sha256_is_not_skipped() {
        let cfg = every_option_aur_cfg();
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![aur_crate("widget", "v{{ .Version }}", cfg)])
            .build();
        scope_version(&mut ctx, "1.0.0");

        // A matched linux archive whose sha256 metadata is absent — exactly the
        // state a missing/incomplete checksum stage leaves behind.
        let target = "x86_64-unknown-linux-gnu";
        let mut meta = HashMap::new();
        meta.insert(
            "url".to_string(),
            format!(
                "https://github.com/acme/widget/releases/download/v1.0.0/widget-{target}.tar.gz"
            ),
        );
        meta.insert("format".to_string(), "tar.gz".to_string());
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            path: std::path::PathBuf::from(format!("/dist/widget-{target}.tar.gz")),
            name: format!("widget-{target}.tar.gz"),
            target: Some(target.to_string()),
            crate_name: "widget".to_string(),
            metadata: meta,
            size: None,
        });

        let result = AurSchemaValidator.validate(
            &mut ctx,
            &crate::schema_validation::test_current_version_resolver(),
        );
        assert!(
            result.is_err(),
            "a matched-but-broken (missing sha256) archive must be returned as an error, \
             not a silent skip; got: {result:?}"
        );
    }

    /// A binary-AUR crate whose `if:` renders falsy must be skipped:
    /// `render_aur_pkgbuild_and_srcinfo_for_crate` returns `None`.
    #[test]
    fn binary_crate_with_falsy_if_is_skipped() {
        let cfg = AurConfig {
            if_condition: Some("false".to_string()),
            ..every_option_aur_cfg()
        };
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![aur_crate("widget", "v{{ .Version }}", cfg)])
            .build();
        scope_version(&mut ctx, "1.0.0");
        add_linux_archive(&mut ctx, "widget", "1.0.0");

        let rendered =
            render_aur_pkgbuild_and_srcinfo_for_crate(&ctx, "widget", &ctx.logger("publish"))
                .expect("render ok");
        assert!(
            rendered.is_none(),
            "a falsy `if` must skip the binary-AUR crate, got a rendered PKGBUILD"
        );

        let findings = AurSchemaValidator
            .validate(
                &mut ctx,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect("validation runs");
        assert!(
            findings.is_empty(),
            "a skipped crate yields no findings, got: {findings:?}"
        );
    }

    /// A source-AUR entry with a truthy `skip` must render to `None`.
    #[test]
    fn source_crate_with_skip_is_skipped() {
        let cfg = AurSourceConfig {
            skip: Some(StringOrBool::Bool(true)),
            ..every_option_aur_source_cfg()
        };
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![aur_source_crate("widget", "v{{ .Version }}", cfg)])
            .build();
        scope_version(&mut ctx, "1.0.0");

        let rendered = render_aur_source_pkgbuild_and_srcinfo_for_crate(
            &ctx,
            "widget",
            &ctx.logger("publish"),
        )
        .expect("render ok");
        assert!(
            rendered.is_none(),
            "a truthy `skip` must suppress the source-AUR entry"
        );

        let findings = AurSchemaValidator
            .validate(
                &mut ctx,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect("validation runs");
        assert!(
            findings.is_empty(),
            "a skipped source entry yields no findings, got: {findings:?}"
        );
    }

    /// The configured `amd64_variant` is scoped as the `{{ .Amd64 }}` template
    /// var for the source entry's per-entry renders: a `url_template`
    /// referencing it must resolve to the configured variant (here `v3`), not a
    /// stale/empty global value. This proves the scoped-vars refactor keeps
    /// `Amd64` in scope for the same templates the global-mutation
    /// version did.
    #[test]
    fn source_amd64_variant_is_scoped_for_url_template() {
        let cfg = AurSourceConfig {
            name: Some("widget".to_string()),
            amd64_variant: Some(Amd64Variant::V3),
            url_template: Some(
                "https://acme.example/{{ .Amd64 }}/widget-{{ .Version }}.tar.gz".to_string(),
            ),
            ..every_option_aur_source_cfg()
        };
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![aur_source_crate("widget", "v{{ .Version }}", cfg)])
            .build();
        scope_version(&mut ctx, "1.0.0");

        let rendered = render_aur_source_pkgbuild_and_srcinfo_for_crate(
            &ctx,
            "widget",
            &ctx.logger("publish"),
        )
        .expect("render ok")
        .expect("not skipped");
        assert!(
            rendered
                .pkgbuild
                .contains("https://acme.example/v3/widget-${pkgver}.tar.gz"),
            "the url_template must resolve {{ .Amd64 }} to the configured v3, got: {}",
            rendered.pkgbuild
        );
        // Sanity: the .SRCINFO source line carries the same resolved URL.
        assert!(
            rendered.srcinfo.contains("https://acme.example/v3/"),
            ".SRCINFO source carries the Amd64-resolved url, got: {}",
            rendered.srcinfo
        );
    }

    /// Top-level `aur_sources:` array entries are rendered and validated.
    #[test]
    fn top_level_aur_source_array_validates() {
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .project_name("widget")
            .build();
        ctx.config.aur_sources = Some(vec![every_option_aur_source_cfg()]);
        scope_version(&mut ctx, "1.0.0");
        ctx.template_vars_mut().set("ProjectName", "widget");

        let rendered =
            render_top_level_aur_source(&ctx, &ctx.logger("publish")).expect("render ok");
        assert_eq!(rendered.len(), 1, "one top-level source entry renders");

        let findings = AurSchemaValidator
            .validate(
                &mut ctx,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect("validation runs");
        assert!(
            findings.is_empty(),
            "top-level aur_sources entry must conform, got: {findings:?}"
        );
    }

    /// The minimum structural check reports a PKGBUILD missing `package()`,
    /// and the corrected script produces zero findings.
    #[test]
    fn pkgbuild_missing_package_fn_is_reported_and_fix_clears_it() {
        let broken = "pkgname='widget'\npkgver=1.0.0\npkgrel=1\narch=('x86_64')\nsource=(\"x.tar.gz\")\nsha256sums=('abc')\n";
        let findings = validate_pkgbuild_structural(broken);
        assert!(
            findings.iter().any(|f| f.field == "package"),
            "a PKGBUILD missing package() must be reported, got: {findings:?}"
        );

        let fixed = format!("{broken}package() {{\n  true\n}}\n");
        let fixed_findings = validate_pkgbuild_structural(&fixed);
        assert!(
            fixed_findings.is_empty(),
            "the corrected PKGBUILD must produce zero findings, got: {fixed_findings:?}"
        );
    }

    /// The minimum structural check reports a PKGBUILD missing its checksum array.
    #[test]
    fn pkgbuild_missing_checksum_is_reported() {
        let broken = "pkgname='widget'\npkgver=1.0.0\npkgrel=1\narch=('x86_64')\nsource=(\"x.tar.gz\")\npackage() {\n  true\n}\n";
        let findings = validate_pkgbuild_structural(broken);
        assert!(
            findings.iter().any(|f| f.field == "sha256sums"),
            "a PKGBUILD missing a checksum array must be reported, got: {findings:?}"
        );
    }

    /// The minimum structural check reports a `.SRCINFO` metadata file missing `pkgver`,
    /// and the corrected file produces zero findings.
    #[test]
    fn srcinfo_missing_pkgver_is_reported_and_fix_clears_it() {
        let broken = "pkgbase = widget\n\tpkgrel = 1\n\tarch = x86_64\npkgname = widget\n";
        let findings = validate_srcinfo_structural(broken);
        assert!(
            findings.iter().any(|f| f.field == "pkgver"),
            "a .SRCINFO missing pkgver must be reported, got: {findings:?}"
        );

        let fixed =
            "pkgbase = widget\n\tpkgver = 1.0.0\n\tpkgrel = 1\n\tarch = x86_64\npkgname = widget\n";
        let fixed_findings = validate_srcinfo_structural(fixed);
        assert!(
            fixed_findings.is_empty(),
            "the corrected .SRCINFO must produce zero findings, got: {fixed_findings:?}"
        );
    }

    /// A `pkgver` mention buried inside a comment / pkgdesc value must NOT
    /// satisfy the `pkgver=` requirement — guards against substring false-passes.
    #[test]
    fn pkgver_inside_comment_does_not_satisfy_requirement() {
        let broken = "# this pkgver= is just a comment\npkgname='widget'\npkgdesc=\"see pkgver=X\"\npkgrel=1\narch=('x86_64')\nsource=(\"x\")\nsha256sums=('a')\npackage() {\n  true\n}\n";
        let findings = validate_pkgbuild_structural(broken);
        assert!(
            findings.iter().any(|f| f.field == "pkgver"),
            "a pkgver only mentioned in a comment/string must still be reported, got: {findings:?}"
        );
    }

    /// The `bash -n` stderr parser maps a `<file>: line <N>: <message>` syntax
    /// line to a finding whose field is the line number and whose expectation is
    /// the message. Exercises the REAL full-path prefix `bash` emits (a tempdir
    /// path that itself contains `: line `-adjacent segments would still parse
    /// because the marker is anchored on the LAST `: line `). Holds even where
    /// bash itself is absent.
    #[test]
    fn bash_n_stderr_parses_into_findings() {
        let stderr = "/tmp/.tmpAb12/PKGBUILD: line 12: syntax error near unexpected token `}'\n\
             /tmp/.tmpAb12/PKGBUILD: line 12: `}'\n";
        let findings = parse_bash_n_stderr(stderr);
        assert!(
            findings.iter().any(|f| f.field == "line 12"),
            "a full-path syntax line maps to its line-number field, got: {findings:?}"
        );
        assert_eq!(findings[0].publisher, "aur");
        assert!(
            findings[0].expected.contains("syntax error"),
            "expectation carries the diagnostic, got: {}",
            findings[0].expected
        );

        // A path that itself embeds `: line ` must still resolve to the real
        // trailing position, not the path-internal one.
        let tricky = "/tmp/x: line 99/PKGBUILD: line 7: unexpected EOF\n";
        let tricky_findings = parse_bash_n_stderr(tricky);
        assert!(
            tricky_findings.iter().any(|f| f.field == "line 7"),
            "the LAST `: line ` marker wins, got: {tricky_findings:?}"
        );
    }

    /// The `bash -n` layer must accept the every-option binary PKGBUILD: render
    /// it and run it through the REAL `bash -n`, asserting zero findings.
    /// Skipped (with a visible marker) when `bash` is not on `PATH`.
    #[test]
    fn bash_n_accepts_every_option_pkgbuild() {
        let cfg = every_option_aur_cfg();
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![aur_crate("widget", "v{{ .Version }}", cfg)])
            .build();
        scope_version(&mut ctx, "1.0.0");
        add_linux_archive(&mut ctx, "widget", "1.0.0");
        let log = ctx.logger("publish");

        match anodizer_core::tool_detect::runs("bash") {
            anodizer_core::tool_detect::ToolProbe::Available => {}
            anodizer_core::tool_detect::ToolProbe::Unavailable => {
                log.status("SKIP bash_n_accepts_every_option_pkgbuild: bash not on PATH (syntax layer unexercised)");
                return;
            }
            anodizer_core::tool_detect::ToolProbe::ProbeFailed(e) => {
                log.status(&format!("SKIP bash_n_accepts_every_option_pkgbuild: bash probe failed ({e}) (syntax layer unexercised)"));
                return;
            }
        }

        let rendered = render_aur_pkgbuild_and_srcinfo_for_crate(&ctx, "widget", &log)
            .expect("render ok")
            .expect("not skipped");
        let findings =
            validate_pkgbuild_syntax(&rendered.pkgbuild, false, &log).expect("bash -n runs");
        assert!(
            findings.is_empty(),
            "the every-option PKGBUILD must pass bash -n, got: {findings:?}"
        );
    }

    /// The `bash -n` layer catches a syntactically-broken PKGBUILD (an
    /// unclosed function brace) must produce a finding from the real `bash -n`.
    /// Skipped (with a visible marker) when `bash` is not on `PATH`.
    #[test]
    fn bash_n_rejects_broken_pkgbuild() {
        let ctx = TestContextBuilder::new().snapshot(true).build();
        let log = ctx.logger("publish");

        match anodizer_core::tool_detect::runs("bash") {
            anodizer_core::tool_detect::ToolProbe::Available => {}
            anodizer_core::tool_detect::ToolProbe::Unavailable => {
                log.status(
                    "SKIP bash_n_rejects_broken_pkgbuild: bash not on PATH (syntax layer unexercised)",
                );
                return;
            }
            anodizer_core::tool_detect::ToolProbe::ProbeFailed(e) => {
                log.status(&format!(
                    "SKIP bash_n_rejects_broken_pkgbuild: bash probe failed ({e}) (syntax layer unexercised)"
                ));
                return;
            }
        }

        let broken = "pkgname='widget'\npkgver=1.0.0\npkgrel=1\narch=('x86_64')\npackage() {\n  install -Dm755 x y\n";
        let findings = validate_pkgbuild_syntax(broken, false, &log).expect("bash -n runs");
        assert!(
            !findings.is_empty(),
            "a syntactically-broken PKGBUILD must produce a bash -n finding"
        );
    }

    /// Two binary-AUR crates whose `name:` renders to one package: the guard
    /// reports the pair before any push, and both crates were still rendered
    /// (no other finding, so neither PKGBUILD was skipped on the way).
    #[test]
    fn two_crates_rendering_one_aur_name_are_reported_as_a_duplicate() {
        let alpha = aur_crate("alpha", "v{{ .Version }}", every_option_aur_cfg());
        let beta = aur_crate("beta", "v{{ .Version }}", every_option_aur_cfg());
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![alpha, beta])
            .build();
        scope_version(&mut ctx, "1.0.0");
        add_linux_archive(&mut ctx, "alpha", "1.0.0");
        add_linux_archive(&mut ctx, "beta", "1.0.0");

        let findings = AurSchemaValidator
            .validate(
                &mut ctx,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect("validation runs");
        assert_eq!(
            findings.len(),
            1,
            "one duplicate finding, got: {findings:?}"
        );
        let f = &findings[0];
        assert_eq!(f.publisher, "aur");
        assert_eq!(f.field, "pkgname");
        assert_eq!(
            f.expected,
            "package name 'widget-bin' is rendered by both crate 'alpha' (publish.aur) and \
             crate 'beta' (publish.aur) — two entries sharing one AUR package push one \
             PKGBUILD over the other; give each entry its own `name:`"
        );
    }

    /// The question spans every AUR entry kind: a per-crate `publish.aur_source`
    /// and a top-level `aur_sources[]` entry naming one package collide too.
    #[test]
    fn a_source_crate_and_a_top_level_entry_rendering_one_name_are_reported() {
        let beta = aur_source_crate("beta", "v{{ .Version }}", every_option_aur_source_cfg());
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .project_name("widget")
            .crates(vec![beta])
            .build();
        ctx.config.aur_sources = Some(vec![every_option_aur_source_cfg()]);
        scope_version(&mut ctx, "1.0.0");
        ctx.template_vars_mut().set("ProjectName", "widget");

        let findings = AurSchemaValidator
            .validate(
                &mut ctx,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect("validation runs");
        assert_eq!(
            findings.len(),
            1,
            "one duplicate finding, got: {findings:?}"
        );
        assert!(
            findings[0].expected.starts_with(
                "package name 'widget' is rendered by both crate 'beta' (publish.aur_source) \
                 and aur_sources[0]"
            ),
            "got: {}",
            findings[0].expected
        );
    }

    /// `git_url:` is a per-entry override: one name pushed to two remotes is two
    /// packages, so neither entry overwrites the other and nothing is reported.
    #[test]
    fn one_name_on_two_remotes_is_accepted() {
        let alpha = aur_crate("alpha", "v{{ .Version }}", every_option_aur_cfg());
        let beta = aur_crate(
            "beta",
            "v{{ .Version }}",
            AurConfig {
                git_url: Some("ssh://aur@mirror.example/widget-bin.git".to_string()),
                ..every_option_aur_cfg()
            },
        );
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![alpha, beta])
            .build();
        scope_version(&mut ctx, "1.0.0");
        add_linux_archive(&mut ctx, "alpha", "1.0.0");
        add_linux_archive(&mut ctx, "beta", "1.0.0");

        let findings = AurSchemaValidator
            .validate(
                &mut ctx,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect("validation runs");
        assert!(findings.is_empty(), "got: {findings:?}");
    }

    /// Two spellings of one remote name one repository: an scp-style
    /// `git_url:` beside the default `ssh://` one, with a trailing slash and
    /// an upper-case host, is still the same AUR package.
    #[test]
    fn two_spellings_of_one_remote_are_one_package() {
        let alpha = aur_crate("alpha", "v{{ .Version }}", every_option_aur_cfg());
        let beta = aur_crate(
            "beta",
            "v{{ .Version }}",
            AurConfig {
                git_url: Some("aur@AUR.archlinux.org:widget-bin.git/".to_string()),
                ..every_option_aur_cfg()
            },
        );
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![alpha, beta])
            .build();
        scope_version(&mut ctx, "1.0.0");
        add_linux_archive(&mut ctx, "alpha", "1.0.0");
        add_linux_archive(&mut ctx, "beta", "1.0.0");

        let findings = AurSchemaValidator
            .validate(
                &mut ctx,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect("validation runs");
        assert_eq!(findings.len(), 1, "got: {findings:?}");
        assert!(
            findings[0]
                .expected
                .starts_with("package name 'widget-bin' is rendered by both"),
            "got: {}",
            findings[0].expected
        );
    }

    /// Three entries on one name and one remote are one defect, reported once
    /// with every entry named, and an unwritten `git_url:` is the remote the
    /// name derives.
    #[test]
    fn three_entries_rendering_one_name_are_one_finding() {
        let unset = AurConfig {
            git_url: None,
            ..every_option_aur_cfg()
        };
        let alpha = aur_crate("alpha", "v{{ .Version }}", every_option_aur_cfg());
        let beta = aur_crate("beta", "v{{ .Version }}", unset.clone());
        let gamma = aur_crate("gamma", "v{{ .Version }}", unset);
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![alpha, beta, gamma])
            .build();
        scope_version(&mut ctx, "1.0.0");
        for c in ["alpha", "beta", "gamma"] {
            add_linux_archive(&mut ctx, c, "1.0.0");
        }

        let findings = AurSchemaValidator
            .validate(
                &mut ctx,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect("validation runs");
        assert_eq!(findings.len(), 1, "one finding, got: {findings:?}");
        assert_eq!(
            findings[0].expected,
            "package name 'widget-bin' is rendered by crate 'alpha' (publish.aur), crate 'beta' \
             (publish.aur) and crate 'gamma' (publish.aur) — several entries sharing one AUR \
             package push one PKGBUILD over the other; give each entry its own `name:`"
        );
    }

    /// Distinct names, and skipped entries that would otherwise collide, report
    /// nothing: a skipped entry pushes no PKGBUILD, so it claims no name —
    /// whichever of `skip:`, `skip_upload:` and a falsy `if:` skipped it.
    #[test]
    fn distinct_names_and_a_skipped_duplicate_report_nothing() {
        let alpha = aur_crate("alpha", "v{{ .Version }}", every_option_aur_cfg());
        let beta = aur_crate(
            "beta",
            "v{{ .Version }}",
            AurConfig {
                name: Some("beta-bin".to_string()),
                ..every_option_aur_cfg()
            },
        );
        let gamma = aur_crate(
            "gamma",
            "v{{ .Version }}",
            AurConfig {
                skip: Some(StringOrBool::Bool(true)),
                ..every_option_aur_cfg()
            },
        );
        let delta = aur_crate(
            "delta",
            "v{{ .Version }}",
            AurConfig {
                skip_upload: Some(StringOrBool::Bool(true)),
                ..every_option_aur_cfg()
            },
        );
        let epsilon = aur_crate(
            "epsilon",
            "v{{ .Version }}",
            AurConfig {
                if_condition: Some("false".to_string()),
                ..every_option_aur_cfg()
            },
        );
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![alpha, beta, gamma, delta, epsilon])
            .build();
        scope_version(&mut ctx, "1.0.0");
        for c in ["alpha", "beta", "gamma", "delta", "epsilon"] {
            add_linux_archive(&mut ctx, c, "1.0.0");
        }

        let findings = AurSchemaValidator
            .validate(
                &mut ctx,
                &crate::schema_validation::test_current_version_resolver(),
            )
            .expect("validation runs");
        assert!(findings.is_empty(), "got: {findings:?}");
    }

    /// The AUR page quotes the abort a duplicate package name produces. The
    /// page's own situation — a `publish.aur` crate and an `aur_sources[]`
    /// entry both named `myapp` — is fed to the real pass, so a reworded
    /// finding leaves the page showing bytes the binary no longer prints.
    #[test]
    fn the_abort_quoted_in_the_aur_docs_is_what_the_pass_produces() {
        let page = anodizer_core::test_helpers::docs_pages::read_docs_page("publish/aur.md");
        let quoted: Vec<String> = page
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix("Error "))
            .filter(|line| !line.contains('\u{2026}'))
            .map(str::to_string)
            .collect();

        let cli = aur_crate(
            "cli",
            "v{{ .Version }}",
            AurConfig {
                name: Some("myapp".to_string()),
                git_url: None,
                ..every_option_aur_cfg()
            },
        );
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .project_name("myapp")
            .crates(vec![cli])
            .build();
        ctx.config.aur_sources = Some(vec![AurSourceConfig {
            name: Some("myapp".to_string()),
            ..every_option_aur_source_cfg()
        }]);
        scope_version(&mut ctx, "1.0.0");
        ctx.template_vars_mut().set("ProjectName", "myapp");
        add_linux_archive(&mut ctx, "cli", "1.0.0");

        let log = ctx.logger("publish");
        let err = crate::schema_validation::validate_publisher_schemas(
            &mut ctx,
            &log,
            &crate::schema_validation::test_current_version_resolver(),
        )
        .expect_err("two entries naming one package fail the pass");
        let message = format!("{err:#}");
        let mut lines = message.lines();

        assert_eq!(quoted.len(), 1, "the aborts the page quotes");
        assert_eq!(quoted[0], lines.next().expect("the abort's first line"));
        let finding = lines.next().expect("the abort names the duplicate");
        assert!(
            page.contains(finding),
            "the page quotes the finding line the pass produced, got: {finding}"
        );
        assert!(lines.next().is_none(), "one finding: {message}");
    }

    /// The validator renders a top-level `aur_sources` entry under the
    /// release owner's tag, as the publisher does, whichever crate's release
    /// the root scope holds.
    #[test]
    fn a_top_level_aur_source_is_validated_under_the_release_owners_tag_in_every_config_mode() {
        use anodizer_core::config::AurSourceConfig;
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
        };
        for mode in SCOPE_MODES {
            let repo = two_family_repo();
            let mut config = scope_mode_config(mode, |_| {});
            let owner = config.release_owner_crate_name().to_string();
            config.aur_sources = Some(vec![AurSourceConfig {
                description: Some("a thing".to_string()),
                if_condition: Some(format!(
                    "{{{{ ne .Version \"{}\" }}}}",
                    scope_mode_version(mode, &owner)
                )),
                ..Default::default()
            }]);
            let mut ctx = scope_mode_ctx(repo.path(), config, Default::default());
            let last = ctx.config.crates.last().cloned().expect("a crate");
            let tag = if mode == "per-crate" {
                "app-v2.0.0"
            } else {
                "v1.0.0"
            };
            anodizer_core::release_tag::anchor_crate_tag(
                &mut ctx,
                &last,
                tag,
                anodizer_core::test_helpers::test_logger(),
            );
            let capture = anodizer_core::log::LogCapture::new();
            ctx.with_log_capture(capture.clone());
            AurSchemaValidator
                .validate(
                    &mut ctx,
                    &crate::schema_validation::test_current_version_resolver(),
                )
                .unwrap_or_else(|e| panic!("{mode}: {e:#}"));
            assert!(
                capture
                    .all_messages()
                    .iter()
                    .any(|(_, m)| m == "skipped aur_sources[0] — `if` condition evaluated falsy"),
                "{mode}: {:?}",
                capture.all_messages()
            );
        }
    }
}
