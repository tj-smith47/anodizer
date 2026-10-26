//! Which crates the archive stage will produce archives for.
//!
//! The archive stage's multi-vs-single decision (more than one crate of the
//! universe [`produces_archives`], whatever the `--crate` selection) drives
//! per-crate `ProjectName` rebinding and the default `name_template`
//! selection, and name-deriving consumers (cargo-binstall `pkg_url`
//! derivation, the remote installer) must reproduce the exact asset names
//! the stage uploads. This module owns the one selection predicate both
//! sides resolve through, so a consumer's naming decision can never drift
//! from the stage's real work list (the "binstall 404" class).

use crate::artifact::{ArtifactKind, ArtifactRegistry};
use crate::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};

/// Artifact kinds eligible for archiving: binaries, universal binaries,
/// C headers, C static archives, and C shared libraries.
pub const ARCHIVABLE_KINDS: &[ArtifactKind] = &[
    ArtifactKind::Binary,
    ArtifactKind::UniversalBinary,
    ArtifactKind::Header,
    ArtifactKind::CArchive,
    ArtifactKind::CShared,
];

/// The crates the archive stage will produce archives for this run: every
/// [`Config::crate_universe`] crate that passes the `selected` scope filter
/// (empty = all) and [`produces_archives`].
///
/// The builds / meta components are pure config, so they answer identically
/// at any pipeline point; the registered-artifact component reflects
/// `artifacts` as passed, which callers earlier in the pipeline than the
/// archive stage see partially populated. That only affects crates with no
/// configured builds and no meta-archive (artifact-only crates, e.g. merge
/// mode), where the deriving callers run after artifacts are loaded.
pub fn archive_producing_crates<'a>(
    config: &'a Config,
    artifacts: &ArtifactRegistry,
    selected: &[String],
) -> Vec<&'a CrateConfig> {
    config
        .selected_crates(selected)
        .into_iter()
        .filter(|c| produces_archives(c, artifacts))
        .collect()
}

/// Whether the archive stage archives `krate`: its archives are not turned
/// off, and it has a build that yields an artifact (configured, or the
/// default `--bin <crate>` build [`crate::build_plan::planned_builds`] gives a
/// crate declaring that binary; a library's `defaults.builds` entry and a
/// build whose `skip:` is a literal true yield none), a meta-archive, or
/// archivable artifacts in `artifacts`.
pub fn produces_archives(krate: &CrateConfig, artifacts: &ArtifactRegistry) -> bool {
    match &krate.archives {
        ArchivesConfig::Disabled => false,
        ArchivesConfig::Configs(cfgs) => {
            crate::build_plan::planned_builds(krate).is_some_and(|builds| {
                builds.iter().any(|b| {
                    crate::build_plan::build_produces(krate, b)
                        && !crate::build_plan::build_is_skipped(b, |t| Ok(t.to_string()))
                })
            }) || cfgs.iter().any(|cfg| cfg.meta.unwrap_or(false))
                || !artifacts
                    .by_kinds_and_crate(ARCHIVABLE_KINDS, &krate.name)
                    .is_empty()
        }
    }
}

/// The effective archive-config list for a crate: its configured list, or one
/// default config when the list is empty. Lives beside
/// [`archive_producing_crates`] so the stage's per-crate work shaping shares
/// this module's `Disabled` policy instead of re-encoding it — `Disabled`
/// yields no configs, which keeps a consumer's work list aligned with the
/// selection even if the selection predicate ever changes.
pub fn effective_archive_configs(krate: &CrateConfig) -> Vec<ArchiveConfig> {
    match &krate.archives {
        ArchivesConfig::Disabled => Vec::new(),
        ArchivesConfig::Configs(cfgs) if cfgs.is_empty() => vec![ArchiveConfig::default()],
        ArchivesConfig::Configs(cfgs) => cfgs.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BuildConfig, WorkspaceConfig};

    fn crate_with_build(name: &str) -> CrateConfig {
        CrateConfig {
            name: name.to_string(),
            builds: Some(vec![BuildConfig {
                binary: Some(name.to_string()),
                ..BuildConfig::default()
            }]),
            ..CrateConfig::default()
        }
    }

    #[test]
    fn workspace_crate_counts_toward_multi_crate_selection() {
        // 1 root crate + 1 workspace crate must select BOTH, so the
        // multi-vs-single naming decision matches the archive stage's
        // real work list rather than the top-level `crates:` length.
        let config = Config {
            crates: vec![crate_with_build("root")],
            workspaces: Some(vec![WorkspaceConfig {
                name: "grp".to_string(),
                crates: vec![crate_with_build("member")],
                ..WorkspaceConfig::default()
            }]),
            ..Config::default()
        };
        let artifacts = ArtifactRegistry::new();

        let producing = archive_producing_crates(&config, &artifacts, &[]);
        let names: Vec<&str> = producing.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["root", "member"]);
    }

    #[test]
    fn disabled_archives_and_nothing_to_archive_are_excluded() {
        let config = Config {
            crates: vec![
                crate_with_build("bin"),
                CrateConfig {
                    name: "off".to_string(),
                    builds: Some(vec![BuildConfig::default()]),
                    archives: ArchivesConfig::Disabled,
                    ..CrateConfig::default()
                },
                // No builds, no meta, no registered artifacts: nothing to
                // archive, so it must not count toward the multi decision.
                CrateConfig {
                    name: "lib".to_string(),
                    ..CrateConfig::default()
                },
            ],
            ..Config::default()
        };
        let artifacts = ArtifactRegistry::new();

        let producing = archive_producing_crates(&config, &artifacts, &[]);
        let names: Vec<&str> = producing.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["bin"]);
    }

    /// A library given a `defaults.builds` entry (no binary) and a crate whose
    /// every build is `skip: true` archive nothing, so a library beside one
    /// binary leaves that binary's archive under the project name.
    #[test]
    fn a_library_build_and_a_skipped_build_produce_no_archive() {
        let lib = CrateConfig {
            name: "lib".to_string(),
            builds: Some(vec![BuildConfig::default()]),
            ..CrateConfig::default()
        };
        let mut skipped = crate_with_build("skipped");
        skipped.builds.as_mut().unwrap()[0].skip = Some(crate::config::StringOrBool::Bool(true));
        let config = Config {
            project_name: "demo".to_string(),
            crates: vec![lib, skipped, crate_with_build("cli")],
            ..Config::default()
        };
        let artifacts = ArtifactRegistry::new();
        let producing = archive_producing_crates(&config, &artifacts, &[]);
        let names: Vec<&str> = producing.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["cli"]);
        assert!(!config.several_crates_produce(|c| produces_archives(c, &artifacts)));
    }

    #[test]
    fn effective_archive_configs_shapes_per_policy() {
        use crate::config::ArchiveConfig;
        // Empty list → one default config; explicit list → as-is; Disabled →
        // nothing (the selection already excluded it, but the policy must
        // hold here too so the two can never diverge).
        let empty = crate_with_build("a");
        assert_eq!(effective_archive_configs(&empty).len(), 1);

        let mut explicit = crate_with_build("b");
        explicit.archives =
            ArchivesConfig::Configs(vec![ArchiveConfig::default(), ArchiveConfig::default()]);
        assert_eq!(effective_archive_configs(&explicit).len(), 2);

        let mut disabled = crate_with_build("c");
        disabled.archives = ArchivesConfig::Disabled;
        assert!(effective_archive_configs(&disabled).is_empty());
    }

    #[test]
    fn selected_scope_filters_the_work_list() {
        let config = Config {
            crates: vec![crate_with_build("a"), crate_with_build("b")],
            ..Config::default()
        };
        let artifacts = ArtifactRegistry::new();

        let producing = archive_producing_crates(&config, &artifacts, &["b".to_string()]);
        let names: Vec<&str> = producing.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["b"]);
    }
}
