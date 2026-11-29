use super::*;

/// Warn on unrecognized target triples in `defaults.targets` and per-build
/// `targets`.
pub(super) fn check_target_triples(config: &Config, warnings: &mut Vec<String>) {
    let known_prefixes = [
        "x86_64",
        "aarch64",
        "i686",
        "armv7",
        "arm",
        "riscv64gc",
        "s390x",
        "powerpc64le",
    ];
    let known_os = [
        "linux", "darwin", "apple", "windows", "freebsd", "netbsd", "android",
    ];
    let mut check_triple = |triple: &str, context: &str| {
        let parts: Vec<&str> = triple.split('-').collect();
        let arch_ok = parts
            .first()
            .is_some_and(|a| known_prefixes.iter().any(|p| a.starts_with(p)));
        let os_ok = known_os.iter().any(|os| triple.contains(os));
        if !arch_ok || !os_ok {
            warnings.push(format!(
                "unrecognized target triple '{}' in {}",
                triple, context
            ));
        }
    };
    if let Some(defaults) = &config.defaults
        && let Some(targets) = &defaults.targets
    {
        for t in targets {
            check_triple(t, "defaults.targets");
        }
    }
    for c in config.crate_universe() {
        if let Some(builds) = &c.builds {
            for b in builds {
                if let Some(targets) = &b.targets {
                    let bin = anodizer_core::build_plan::binary_or_crate_name(c, b);
                    for t in targets {
                        check_triple(t, &format!("crate '{}' build '{}'", c.name, bin));
                    }
                }
            }
        }
    }
}

/// Refuse a `dockers_v2[].platforms` amd64 level outside the `v1`..`v4`
/// vocabulary of `builds[].amd64_variant`: `linux/amd64/foo` would match no
/// build and stage nothing.
pub(super) fn check_docker_platforms(config: &Config, errors: &mut Vec<String>) {
    use anodizer_core::config::Amd64Variant;
    let levels = [
        Amd64Variant::V1,
        Amd64Variant::V2,
        Amd64Variant::V3,
        Amd64Variant::V4,
    ];
    for c in config.crate_universe() {
        for (i, d) in c.dockers_v2.iter().flatten().enumerate() {
            let mut staged: std::collections::HashMap<String, (usize, &str)> =
                std::collections::HashMap::new();
            for (j, platform) in d.platforms.iter().flatten().enumerate() {
                let dir = anodizer_stage_docker::staging_platform_dir(platform);
                if let Some((k, other)) = staged.insert(dir.clone(), (j, platform)) {
                    errors.push(format!(
                        "crate '{}': dockers_v2[{i}].platforms[{k}] '{other}' and \
                         platforms[{j}] '{platform}' both stage under '{dir}' (the directory \
                         TARGETPLATFORM spells): keep one of them",
                        c.name
                    ));
                }
                let mut parts = platform.split('/');
                if let (Some(_), Some("amd64"), Some(level), None) =
                    (parts.next(), parts.next(), parts.next(), parts.next())
                    && !levels.iter().any(|l| l.as_str() == level)
                {
                    errors.push(format!(
                        "crate '{}': dockers_v2[{i}].platforms[{j}] '{platform}': unknown amd64 \
                         level '{level}': use one of v1, v2, v3, v4 (the builds[].amd64_variant \
                         vocabulary)",
                        c.name
                    ));
                }
            }
        }
    }
}

/// Warn when changelog `skip:true` coexists with other configured fields,
/// and when `use:` has an unrecognized value.
pub(super) fn check_changelog(config: &Config, warnings: &mut Vec<String>) {
    if let Some(cl) = &config.changelog
        && cl.skip == Some(anodizer_core::config::StringOrBool::Bool(true))
    {
        let has_other = cl.sort.is_some()
            || cl.filters.is_some()
            || cl.groups.is_some()
            || cl.header.is_some()
            || cl.footer.is_some()
            || cl.use_source.is_some()
            || cl.abbrev.is_some();
        if has_other {
            warnings.push(
                "changelog.skip is true but other changelog fields are also set (they will be ignored)".to_string(),
            );
        }
    }

    if let Some(cl) = &config.changelog
        && let Some(ref use_source) = cl.use_source
        && !["git", "github", "gitlab", "gitea", "github-native"].contains(&use_source.as_str())
    {
        warnings.push(format!(
            "unrecognized changelog 'use' value '{}' (valid: git, github, gitlab, gitea, github-native)",
            use_source
        ));
    }
}

/// Warn when the top-level `release:` block is set and no crate is
/// configured: the block reaches a release only through the crates it is
/// folded into, so with none it makes no GitHub release.
pub(super) fn check_root_release_without_crates(config: &Config, warnings: &mut Vec<String>) {
    if config.release.is_some() && config.crate_universe().is_empty() {
        warnings.push(
            "release: is set but no crate is configured, so no GitHub release is made".to_string(),
        );
    }
}

/// Warn when a recipient-visible announce template references a secret-named
/// `Env` variable (e.g. `{{ Env.GITHUB_TOKEN }}`).
///
/// Outbound redaction masks any secret-named env value before it reaches a
/// recipient (sent as the literal `$NAME`), so embedding such a reference in
/// the message/title/body a reader will see is almost always an authoring
/// mistake. Only content fields are scanned — routing fields (webhook URLs,
/// bot tokens, channel IDs, SMTP credentials) legitimately carry secrets and
/// are skipped to avoid noise. `reddit.url_template` is treated as content
/// because a token-named reference in a public link is a leak.
pub(super) fn check_announce_secret_exposure(config: &Config, warnings: &mut Vec<String>) {
    let Some(announce) = &config.announce else {
        return;
    };

    let scan = |field: &str, value: &Option<String>, warnings: &mut Vec<String>| {
        if let Some(text) = value {
            warn_secret_env_refs(field, text, warnings);
        }
    };

    if let Some(b) = &announce.bluesky {
        scan(
            "announce.bluesky.message_template",
            &b.message_template,
            warnings,
        );
    }
    if let Some(d) = &announce.discourse {
        scan(
            "announce.discourse.title_template",
            &d.title_template,
            warnings,
        );
        scan(
            "announce.discourse.message_template",
            &d.message_template,
            warnings,
        );
    }
    if let Some(l) = &announce.linkedin {
        scan(
            "announce.linkedin.message_template",
            &l.message_template,
            warnings,
        );
    }
    if let Some(o) = &announce.opencollective {
        scan(
            "announce.opencollective.title_template",
            &o.title_template,
            warnings,
        );
        scan(
            "announce.opencollective.message_template",
            &o.message_template,
            warnings,
        );
    }
    if let Some(t) = &announce.twitter {
        scan(
            "announce.twitter.message_template",
            &t.message_template,
            warnings,
        );
    }
    if let Some(m) = &announce.mastodon {
        scan(
            "announce.mastodon.message_template",
            &m.message_template,
            warnings,
        );
    }
    if let Some(d) = &announce.discord {
        scan(
            "announce.discord.message_template",
            &d.message_template,
            warnings,
        );
        scan("announce.discord.author", &d.author, warnings);
    }
    if let Some(w) = &announce.webhook {
        scan(
            "announce.webhook.message_template",
            &w.message_template,
            warnings,
        );
    }
    if let Some(t) = &announce.telegram {
        scan(
            "announce.telegram.message_template",
            &t.message_template,
            warnings,
        );
    }
    if let Some(t) = &announce.teams {
        scan(
            "announce.teams.message_template",
            &t.message_template,
            warnings,
        );
        scan("announce.teams.title_template", &t.title_template, warnings);
    }
    if let Some(m) = &announce.mattermost {
        scan(
            "announce.mattermost.message_template",
            &m.message_template,
            warnings,
        );
        scan(
            "announce.mattermost.title_template",
            &m.title_template,
            warnings,
        );
    }
    if let Some(e) = &announce.email {
        scan(
            "announce.email.subject_template",
            &e.subject_template,
            warnings,
        );
        scan(
            "announce.email.message_template",
            &e.message_template,
            warnings,
        );
    }
    if let Some(r) = &announce.reddit {
        scan(
            "announce.reddit.title_template",
            &r.title_template,
            warnings,
        );
        scan("announce.reddit.url_template", &r.url_template, warnings);
    }
    if let Some(s) = &announce.slack {
        scan(
            "announce.slack.message_template",
            &s.message_template,
            warnings,
        );
        // The announcer renders every string of a block or attachment, the
        // flattened block-specific fields included, so the lint reads the
        // tree the announcer renders.
        for (field, entries) in [
            (
                "announce.slack.blocks",
                s.blocks.as_deref().map(serde_json::to_value),
            ),
            (
                "announce.slack.attachments",
                s.attachments.as_deref().map(serde_json::to_value),
            ),
        ] {
            match entries {
                Some(Ok(tree)) => scan_json_strings(field, &tree, warnings),
                Some(Err(e)) => warnings.push(format!(
                    "{field}: could not be read for the secret-exposure lint: {e}"
                )),
                None => {}
            }
        }
    }
}

/// Run [`warn_secret_env_refs`] over every string leaf of `val`, labelling
/// each with its JSON path below `path` (`announce.slack.blocks[0].text.text`).
fn scan_json_strings(path: &str, val: &serde_json::Value, warnings: &mut Vec<String>) {
    use serde_json::Value;
    match val {
        Value::String(s) => warn_secret_env_refs(path, s, warnings),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                scan_json_strings(&format!("{path}[{i}]"), item, warnings);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                scan_json_strings(&format!("{path}.{k}"), v, warnings);
            }
        }
        _ => {}
    }
}

/// Push a warning for every `Env.<NAME>` reference inside a render block of
/// `text` whose `NAME` looks like a secret.
///
/// Only refs inside a `{{ ... }}` expression or a `{% ... %}` statement are
/// considered — bare prose like `set Env.GITHUB_TOKEN first` never renders
/// under Tera, so it cannot leak and must not warn. The blocks are the ones
/// [`anodizer_core::template::live_block_ranges`] finds, so a `}}` inside a
/// string literal (`{{ "}}" ~ Env.GITHUB_TOKEN }}`) does not end its block.
/// Each block is scanned with [`anodizer_core::template::ENV_REF_PATTERN`],
/// so multiple refs in one block (e.g. `{{ Env.A | default(Env.B_TOKEN) }}`)
/// are all caught. Both Tera (`Env.X`) and Go-style (`.Env.X`) forms match —
/// the capture starts after the dot, so a leading `.` is irrelevant.
pub(super) fn warn_secret_env_refs(field: &str, text: &str, warnings: &mut Vec<String>) {
    static ENV_REF: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        anodizer_core::util::static_regex(anodizer_core::template::ENV_REF_PATTERN)
    });
    for range in anodizer_core::template::live_block_ranges(text) {
        let inner = &text[range.start + 2..range.end - 2];
        for cap in ENV_REF.captures_iter(inner) {
            let name = &cap[1];
            let upper = name.to_uppercase();
            if anodizer_core::redact::SECRET_KEY_SUFFIXES
                .iter()
                .any(|suffix| upper.ends_with(suffix))
            {
                warnings.push(format!(
                    "{field} references secret-named var Env.{name}; its value is masked by outbound redaction (sent as \"${name}\"), so embedding it here is almost certainly a mistake — remove the reference"
                ));
            }
        }
    }
}

/// Warn when checksum `skip:true` coexists with other configured fields
/// (both `defaults.checksum` and per-crate `checksum`).
pub(super) fn check_checksum_skip_conflicts(config: &Config, warnings: &mut Vec<String>) {
    if let Some(defaults) = &config.defaults
        && let Some(cksum) = &defaults.checksum
        && cksum.skip.as_ref().is_some_and(|d| d.as_bool())
    {
        let has_other = cksum.algorithm.is_some()
            || cksum.name_template.is_some()
            || cksum.extra_files.is_some()
            || cksum.ids.is_some();
        if has_other {
            warnings.push(
                "defaults.checksum.skip is true but other checksum fields are also set (they will be ignored)".to_string(),
            );
        }
    }

    for c in config.crate_universe() {
        if let Some(cksum) = &c.checksum
            && cksum.skip.as_ref().is_some_and(|d| d.as_bool())
        {
            let has_other = cksum.algorithm.is_some()
                || cksum.name_template.is_some()
                || cksum.extra_files.is_some()
                || cksum.ids.is_some();
            if has_other {
                warnings.push(format!(
                    "checksum skip is true for crate '{}' but other checksum fields are also set (they will be ignored)",
                    c.name,
                ));
            }
        }
    }
}

/// Warn on unrecognized checksum algorithm values in `defaults.checksum`
/// and per-crate `checksum`.
pub(super) fn check_checksum_algorithms(config: &Config, warnings: &mut Vec<String>) {
    let valid_algorithms = [
        "sha1", "sha224", "sha256", "sha384", "sha512", "blake2b", "blake2s",
    ];
    if let Some(defaults) = &config.defaults
        && let Some(cksum) = &defaults.checksum
        && let Some(ref algo) = cksum.algorithm
        && !valid_algorithms.contains(&algo.as_str())
    {
        warnings.push(format!(
            "unrecognized defaults.checksum algorithm '{}' (valid: {})",
            algo,
            valid_algorithms.join(", ")
        ));
    }
    for c in config.crate_universe() {
        if let Some(cksum) = &c.checksum
            && let Some(ref algo) = cksum.algorithm
            && !valid_algorithms.contains(&algo.as_str())
        {
            warnings.push(format!(
                "unrecognized checksum algorithm '{1}' for crate '{0}' (valid: {2})",
                c.name,
                algo,
                valid_algorithms.join(", ")
            ));
        }
    }
}

/// A `upx:` entry the release runs with brute compression (`brute: true`, or
/// `--brute` / `--ultra-brute` in its `args`) warns, and under `--strict`
/// without an explicit `timeout` is an error. An entry whose `enabled` is
/// unset or false never runs and is left alone; a templated one is worded
/// "if enabled".
pub(super) fn check_upx_brute(
    config: &Config,
    strict: bool,
    warnings: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    for (index, upx) in config.upx.iter().enumerate() {
        warnings.extend(upx.brute_warning(index));
        if strict {
            errors.extend(upx.brute_strict_refusal(index));
        }
    }
}

/// `source.format` must be one of the supported archive formats.
pub(super) fn check_source_format(config: &Config, errors: &mut Vec<String>) {
    if let Some(ref source) = config.source
        && let Some(ref fmt) = source.format
    {
        let valid_source_formats = ["tar.gz", "tgz", "tar", "zip"];
        if !valid_source_formats.contains(&fmt.as_str()) {
            errors.push(format!(
                "source: unrecognized format '{}' (valid: {})",
                fmt,
                valid_source_formats.join(", ")
            ));
        }
    }
}

/// SBOM `artifacts` values must be from the allow-list.
pub(super) fn check_sbom_configs(config: &Config, errors: &mut Vec<String>) {
    for (i, sbom) in config.sboms.iter().enumerate() {
        let idx_str = i.to_string();
        let label = sbom
            .id
            .as_deref()
            .unwrap_or_else(|| if i == 0 { "default" } else { &idx_str });
        if let Some(ref artifacts) = sbom.artifacts {
            let valid = [
                "source",
                "archive",
                "binary",
                "package",
                "diskimage",
                "installer",
                "any",
            ];
            if !valid.contains(&artifacts.as_str()) {
                errors.push(format!(
                    "sboms[{}]: invalid artifacts type '{}' (valid: {})",
                    label,
                    artifacts,
                    valid.join(", ")
                ));
            }
        }
    }
}

/// Per-crate blob entries require a recognized `provider` and a non-empty
/// `bucket`.
pub(super) fn check_blob_configs(config: &Config, errors: &mut Vec<String>) {
    let valid_blob_providers = ["s3", "gs", "gcs", "azblob", "azure"];
    for c in config.crate_universe() {
        if let Some(ref blobs) = c.blobs {
            for (i, blob) in blobs.iter().enumerate() {
                let idx = i.to_string();
                let label = blob.id.as_deref().unwrap_or(&idx);
                if blob.provider.is_empty() {
                    errors.push(format!(
                        "crate '{}' blobs[{}]: provider is required",
                        c.name, label
                    ));
                } else if !valid_blob_providers.contains(&blob.provider.as_str()) {
                    errors.push(format!(
                        "crate '{}' blobs[{}]: unrecognized provider '{}' (valid: {})",
                        c.name,
                        label,
                        blob.provider,
                        valid_blob_providers.join(", ")
                    ));
                }
                if blob.bucket.is_empty() {
                    errors.push(format!(
                        "crate '{}' blobs[{}]: bucket is required",
                        c.name, label
                    ));
                }
            }
        }
    }
}

/// Report every `targetVariant` call that passes something other than the
/// template context, wherever in the config it is written.
///
/// The call takes the context (`{{ targetVariant . }}`, or `$` inside a
/// `with` / `range` block) and nothing else; any other argument fails the
/// render of that field in the stage that reads it, which for a publisher is
/// after the release exists. Every string of the config is asked, so a field
/// added later is covered without being listed here.
pub(super) fn check_target_variant_calls(config: &Config, errors: &mut Vec<String>) {
    fn walk(value: &serde_json::Value, path: &str, errors: &mut Vec<String>) {
        match value {
            serde_json::Value::String(text) => {
                if let Err(e) = anodizer_core::template::check_target_variant_calls(text) {
                    errors.push(format!("{path}: {e:#}"));
                }
            }
            serde_json::Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    walk(item, &format!("{path}[{index}]"), errors);
                }
            }
            serde_json::Value::Object(fields) => {
                for (key, field) in fields {
                    let child = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    walk(field, &child, errors);
                }
            }
            _ => {}
        }
    }
    if let Ok(value) = serde_json::to_value(config) {
        walk(&value, "", errors);
    }
}

/// Warn when a release repository that several tag families share has a
/// track with `make_latest: false` and no track that sends `true`. `auto`,
/// an explicit `true` and an unset field all send `true` for a stable tag on
/// such a repository; a template is decided at release time and counts as
/// one that may. With none of them, GitHub's latest release stays on
/// whichever release last claimed it.
pub(super) fn check_shared_repository_latest(config: &Config, warnings: &mut Vec<String>) {
    use anodizer_core::config::{MakeLatestConfig, is_false_spelling};

    struct Repository {
        families: HashSet<String>,
        false_tracks: Vec<String>,
        sends_true: bool,
    }
    let mut repositories: Vec<(Option<(String, String)>, Repository)> = Vec::new();
    for c in config.repository_universe() {
        let Some(release) = &c.release else { continue };
        let repo = release
            .github
            .as_ref()
            .map(|g| (g.owner.clone(), g.name.clone()));
        let index = match repositories.iter().position(|(r, _)| *r == repo) {
            Some(i) => i,
            None => {
                repositories.push((
                    repo,
                    Repository {
                        families: HashSet::new(),
                        false_tracks: Vec::new(),
                        sends_true: false,
                    },
                ));
                repositories.len() - 1
            }
        };
        let entry = &mut repositories[index].1;
        entry.families.insert(c.tag_family_template());
        let sets_false = match &release.make_latest {
            Some(MakeLatestConfig::Bool(false)) => true,
            Some(MakeLatestConfig::String(s)) if !s.contains("{{") => {
                let value = s.trim();
                is_false_spelling(value) || value.is_empty()
            }
            _ => false,
        };
        if sets_false {
            entry.false_tracks.push(c.name.clone());
        } else {
            entry.sends_true = true;
        }
    }
    for (repo, entry) in repositories {
        if entry.families.len() < 2 || entry.false_tracks.is_empty() || entry.sends_true {
            continue;
        }
        let name = repo.map_or_else(
            || "the origin remote's repository".to_string(),
            |(owner, name)| format!("release repository '{owner}/{name}'"),
        );
        let crates = entry
            .false_tracks
            .iter()
            .map(|n| format!("'{n}'"))
            .collect::<Vec<_>>()
            .join(", ");
        warnings.push(format!(
            "{name} is shared by {} and none of them sends make_latest true \
             ({} {crates} set{} make_latest: false), so GitHub keeps the latest \
             release on whichever release last claimed it; set make_latest: auto \
             on the track that should hold it",
            anodizer_core::text::count_noun(entry.families.len(), "tag family", "tag families"),
            if entry.false_tracks.len() == 1 {
                "crate"
            } else {
                "crates"
            },
            if entry.false_tracks.len() == 1 {
                "s"
            } else {
                ""
            },
        ));
    }
}

/// Refuse a repository-level entry no run can own.
///
/// An `npms`, `pypis` or `homebrew_cores` entry, a top-level `homebrew_casks`
/// entry, and an `iru:` block that updates one library item are each one
/// remote object, published in the pass of the crate whose artifacts they
/// pack. In a repository whose crates tag separately, an entry no crate's
/// build can feed has no pass to publish in. `release` and `preflight`
/// refuse the same entries with the same lines
/// ([`anodizer_stage_publish::packed_entries::unownable_entry_errors`]).
pub(super) fn check_entry_owners(config: &Config, errors: &mut Vec<String>) {
    errors.extend(anodizer_stage_publish::packed_entries::unownable_entry_errors(config));
}

/// Warn once per crate with no release tag in the checkout at `base_dir`
/// whose publisher entries carry a gate template that reads the version:
/// the release reads such a gate as active and prints the same line
/// ([`anodizer_core::entry_gate::untagged_gate_warning`]). Each configured
/// publisher's gates are read as the release reads them, on a quiet context,
/// and a crate the gate reader claimed the warning for is named.
pub(super) fn check_untagged_crate_gates(
    config: &Config,
    base_dir: &Path,
    warnings: &mut Vec<String>,
) {
    if !config.crates_tag_separately() {
        return;
    }
    let ctx = crate::commands::helpers::command_context(
        config.clone(),
        anodizer_core::context::ContextOptions {
            quiet: true,
            ..Default::default()
        },
        base_dir,
    );
    for publisher in anodizer_stage_publish::registry::selected_publishers(&ctx) {
        let _ = publisher.config_fully_inactive(&ctx);
    }
    // A per-artifact `before_publish:` hook reads its `if:` in each
    // artifact's crate scope, which an untagged crate does not have; only
    // the crates its `ids:` and `artifacts:` filters take are read.
    let hook_crates: Vec<String> = config
        .before_publish
        .as_ref()
        .and_then(|c| c.hooks.as_ref())
        .into_iter()
        .flatten()
        .filter_map(|entry| match entry {
            anodizer_core::config::HookEntry::Structured(h)
                if anodizer_core::config::active_if_gate(h.if_condition.as_deref())
                    .is_some_and(anodizer_core::entry_gate::template_reads_version) =>
            {
                Some(anodizer_core::hooks::before_publish_hook_crates(&ctx, h))
            }
            _ => None,
        })
        .flatten()
        .collect();
    for krate in config.crate_universe() {
        if hook_crates.contains(&krate.name)
            && anodizer_core::crate_scope::crate_tag_unresolved(&ctx, &krate.name)
        {
            anodizer_core::entry_gate::warn_untagged_once(&ctx, &krate.name);
        }
        if anodizer_core::entry_gate::untagged_warning_given(&ctx, &krate.name) {
            warnings.push(anodizer_core::entry_gate::untagged_gate_warning(
                &krate.name,
            ));
        }
    }
}

/// Warn on a top-level publisher entry whose gate reads `.CrateName` in a
/// config whose crates share one version, where the gate is read in the
/// run's scope and `CrateName` is empty
/// ([`anodizer_stage_publish::crate_name_gates::crate_name_gate_warnings`]),
/// and name the owner a packed entry's `.CrateName` gate reads
/// ([`anodizer_stage_publish::crate_name_gates::packed_owner_gate_notes`],
/// through the owner function the plan and the publish read).
pub(super) fn check_crate_name_gates(config: &Config, base_dir: &Path, warnings: &mut Vec<String>) {
    warnings.extend(anodizer_stage_publish::crate_name_gates::crate_name_gate_warnings(config));
    let ctx = crate::commands::helpers::command_context(
        config.clone(),
        anodizer_core::context::ContextOptions {
            quiet: true,
            ..Default::default()
        },
        base_dir,
    );
    warnings.extend(anodizer_stage_publish::crate_name_gates::packed_owner_gate_notes(&ctx));
}

/// Warn on a config `anodizer tag` refuses for its version sources: crates
/// sharing one tag prefix whose versions differ (a literal member beside the
/// inherited `[workspace.package].version` included), and a release track
/// whose bump would move the inherited version of a crate in another track.
pub(super) fn check_inherited_versions(
    config: &Config,
    base_dir: &Path,
    warnings: &mut Vec<String>,
) {
    use crate::commands::tag::{
        RepoShape, detect_repo_shape, guard_flat_aggregate_coherence, inheriting_crates_outside,
    };
    let workspace = crate::commands::bump::cargo_edit::load_workspace(base_dir)
        .ok()
        .flatten();
    if let Err(e) = guard_flat_aggregate_coherence(Some(config), workspace.as_ref(), base_dir) {
        warnings.push(format!("{e:#}"));
    }
    if let Err(e) = crate::commands::tag::refuse_a_workspace_version_above_the_root(
        base_dir,
        Some(config),
        workspace.as_ref(),
        "tag or bump",
    ) {
        warnings.push(format!("{e:#}"));
    }
    // The remote lines are also reported by the run's own listing; the one
    // process-wide record keeps each to a single line.
    warnings.extend(
        crate::commands::tag::families_ahead_warnings(config, base_dir)
            .into_iter()
            .filter(|warning| anodizer_core::git::first_report_of(warning)),
    );
    check_lockstep_latest_owner(config, base_dir, warnings);
    let RepoShape::PerCrate(groups) = detect_repo_shape(base_dir, Some(config), workspace.as_ref())
    else {
        return;
    };
    for group in &groups {
        let names: Vec<&str> = group.iter().map(|c| c.name.as_str()).collect();
        for c in group {
            let crate_dir = base_dir.join(&c.path);
            let Some(inherited) = anodizer_core::config::inherited_package_version(&crate_dir)
            else {
                continue;
            };
            let siblings = inheriting_crates_outside(config, base_dir, &names, &crate_dir);
            if siblings.is_empty() {
                continue;
            }
            warnings.push(format!(
                "crate '{}' is tagged on its own cadence: {}",
                c.name,
                anodizer_core::config::inherited_version_shared_conflict(
                    &anodizer_core::config::InheritedManifests::of(base_dir, &crate_dir),
                    &inherited,
                    &siblings,
                    "list them in one `workspaces:` group",
                )
            ));
        }
    }
}

/// Warn when the crate whose tag family holds latest for a lockstep
/// workspace's shared version turns its own release off, as
/// [`anodizer_core::crate_scope::release_skipped_by_config`] reads it: a
/// `release.skip` that renders true, or a `skip:` of its workspace naming
/// `release` or `github-release`. The release then hands latest to the next crate in
/// repository order that takes the shared version and releases
/// ([`anodizer_stage_release::lockstep_latest_owner`]), and the warning
/// names that crate's family.
pub(super) fn check_lockstep_latest_owner(
    config: &Config,
    base_dir: &Path,
    warnings: &mut Vec<String>,
) {
    let ctx = crate::commands::helpers::command_context(
        config.clone(),
        anodizer_core::context::ContextOptions::default(),
        base_dir,
    );
    let skip_reason = |c: &anodizer_core::config::CrateConfig| -> Option<String> {
        anodizer_core::crate_scope::release_skipped_by_config(&ctx, &c.name)
            .ok()
            .flatten()
    };
    let universe = config.repository_universe();
    let mut seen: Vec<String> = Vec::new();
    for own in &universe {
        let Some(owner) =
            anodizer_stage_release::lockstep_latest_owner(&universe, base_dir, own, |_| false)
        else {
            continue;
        };
        if seen.contains(&owner.name) {
            continue;
        }
        seen.push(owner.name.clone());
        let Some(why) = skip_reason(owner) else {
            continue;
        };
        let Some(next) =
            anodizer_stage_release::lockstep_latest_owner(&universe, base_dir, own, |c| {
                skip_reason(c).is_some()
            })
        else {
            continue;
        };
        if next.tag_family_template() == owner.tag_family_template() {
            continue;
        }
        warnings.push(format!(
            "crate '{}' would hold latest for the shared version under tag family '{}', but \
             its release is skipped ({why}); latest goes to tag family '{}' of crate '{}'",
            owner.name,
            owner.tag_family_template(),
            next.tag_family_template(),
            next.name,
        ));
    }
}

/// `release`'s release-level values, each rendered in `c`'s own scope; one
/// that cannot render before the run (it reads the tag of a crate with none
/// yet) is compared as written.
fn release_values_in_scope(
    ctx: &anodizer_core::context::Context,
    c: &anodizer_core::config::CrateConfig,
    release: &anodizer_core::config::ReleaseConfig,
) -> serde_json::Map<String, serde_json::Value> {
    let vars = anodizer_core::crate_scope::crate_scoped_vars_if_tagged(ctx, &c.name).ok();
    release.release_level_values(&|t| {
        vars.as_ref()
            .and_then(|v| anodizer_core::template::render(t, v).ok())
    })
}

/// Refuse crates that share one release (the same `release.github`
/// repository, both unset counting as the same, under the same tag: their
/// `release.tag`, else their tag template) whose release blocks set a
/// release-level field differently. One release takes one value for each,
/// and the release run refuses the pair the same way
/// ([`anodizer_core::config::ReleaseConfig::release_level_values`], each
/// rendered in its own crate's scope).
pub(super) fn check_shared_release_fields(
    config: &Config,
    base_dir: &Path,
    errors: &mut Vec<String>,
) {
    let ctx = crate::commands::helpers::command_context(
        config.clone(),
        anodizer_core::context::ContextOptions::default(),
        base_dir,
    );
    let values = |c: &anodizer_core::config::CrateConfig,
                  r: &anodizer_core::config::ReleaseConfig| {
        release_values_in_scope(&ctx, c, r)
    };
    // Keyed by the release's repository (owner and name folded) and tag.
    type ReleaseKey = (Option<(String, String)>, String);
    let mut firsts: Vec<(ReleaseKey, &anodizer_core::config::CrateConfig)> = Vec::new();
    for c in config.repository_universe() {
        let Some(release) = &c.release else { continue };
        let repo = release
            .github
            .as_ref()
            .map(|g| (g.owner.to_ascii_lowercase(), g.name.to_ascii_lowercase()));
        let tag = release
            .tag
            .clone()
            .unwrap_or_else(|| c.tag_family_template());
        let key = (repo, tag);
        let Some((_, first)) = firsts.iter().find(|(k, _)| *k == key) else {
            firsts.push((key, c));
            continue;
        };
        let release_name = format!("release of tag '{}'", key.1);
        if let Some(first_release) = first.release.as_ref() {
            let a = values(first, first_release);
            let b = values(c, release);
            let differing = anodizer_core::config::ReleaseConfig::differing_release_levels(&a, &b);
            if !differing.is_empty() {
                errors.push(
                    anodizer_core::config::ReleaseConfig::shared_release_conflict(
                        &first.name,
                        &a,
                        &c.name,
                        &b,
                        &release_name,
                        &differing,
                        &|krate, field| config.release_taken_from_top_level(krate, field),
                    ),
                );
            }
        }
        errors.extend(
            anodizer_core::config::ReleaseConfig::shared_release_checksum_conflict(
                &first.name,
                config.checksum_algorithm_of(first),
                &c.name,
                config.checksum_algorithm_of(c),
                &release_name,
            ),
        );
    }
}
