use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use crate::artifact::ArtifactKind;
use crate::config::HumanDuration;

/// A lifecycle hook block: `before:`, `after:`, `on_error:`, `always:`,
/// or `before_publish:`. Each block carries a list of hook commands that
/// run around the entire pipeline (not individual stages); which block a
/// list sits under decides when it fires.
///
/// The key is `hooks:` in every block. The older `post:` spelling is still
/// accepted, so `after: { post: [...] }` keeps working, with a deprecation
/// warning. When a block sets a non-empty `hooks:` list and `post:`, the
/// `hooks:` list runs and `post:` is ignored; an empty `hooks: []` beside a
/// non-empty `post:` list runs the `post:` commands.
#[derive(Debug, Clone, PartialEq, Default, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HooksConfig {
    /// Commands to run when the block fires. The older `post:` key is read
    /// as this list.
    pub hooks: Option<Vec<HookEntry>>,
    /// Deprecated spelling of `hooks:` (anodizer before v0.4). Its commands
    /// run as the `hooks:` list, and it is ignored when `hooks:` is also set
    /// and non-empty.
    // Deserialization writes the legacy key here; `merge_hook_aliases` moves
    // it into `hooks` and leaves this field empty.
    #[doc(hidden)]
    pub post: Option<Vec<HookEntry>>,
    /// Whether `hooks` holds the commands of the older `post:` key, so a
    /// message names the key the commands were written under.
    #[doc(hidden)]
    #[schemars(skip)]
    pub from_post: bool,
}

impl HooksConfig {
    /// Fold the deprecated `post:` spelling into `hooks:` so downstream
    /// readers consult one field. Emits a `tracing::warn!` with one of two
    /// suffixes depending on whether both spellings appeared or only the
    /// legacy one — both messages carry the same "switch to 'hooks:'"
    /// guidance, with the conflict case adding the "and ignoring 'post:'"
    /// note so the user knows which side won.
    fn merge_hook_aliases(&mut self) {
        let has_hooks = self.hooks.as_ref().is_some_and(|v| !v.is_empty());
        let has_post = self.post.as_ref().is_some_and(|v| !v.is_empty());
        match (has_hooks, has_post) {
            (true, true) => {
                tracing::warn!(
                    "DEPRECATION: top-level hooks block has both 'hooks:' and 'post:' \
                     — using 'hooks:' and ignoring 'post:'. The 'post:' spelling is \
                     renamed to 'hooks:'; remove the 'post:' \
                     key from your config."
                );
                self.post = None;
            }
            (false, true) => {
                tracing::warn!(
                    "DEPRECATION: top-level 'after.post:' / 'before.post:' is renamed to \
                     'hooks:'. The 'post:' spelling still works \
                     but will be removed in a future release; switch to 'hooks:'."
                );
                self.hooks = self.post.take();
                self.from_post = true;
            }
            _ => {}
        }
    }
}

impl Serialize for HooksConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let count = self.hooks.is_some() as usize + self.post.is_some() as usize;
        let mut state = serializer.serialize_struct("HooksConfig", count)?;
        if let Some(ref h) = self.hooks {
            state.serialize_field("hooks", h)?;
        }
        if let Some(ref p) = self.post {
            state.serialize_field("post", p)?;
        }
        state.end()
    }
}

impl<'de> Deserialize<'de> for HooksConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize, Default)]
        #[serde(default, deny_unknown_fields)]
        struct Raw {
            hooks: Option<Vec<HookEntry>>,
            post: Option<Vec<HookEntry>>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let mut out = HooksConfig {
            hooks: raw.hooks,
            post: raw.post,
            from_post: false,
        };
        out.merge_hook_aliases();
        Ok(out)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StructuredHook {
    /// Command to run.
    ///
    /// The entire string is run by the host's shell: `sh -c` on Linux and
    /// macOS and on a Windows host with `sh` on `PATH` (Git for Windows,
    /// MSYS2, Cygwin), and `cmd.exe` on a Windows host without `sh`. A
    /// one-line `cmd` goes on `cmd.exe`'s command line; a multi-line one is
    /// written to a temporary `.cmd` file so every line runs, and a batch
    /// file reads `%` by batch rules (write `%%` for a literal `%`). Shell
    /// metacharacters (`|`, `;`, `&&`,
    /// backticks, `$()`, redirects, globs; `&`, `^` and `%NAME%` under
    /// `cmd.exe`) are honoured, so any templated values folded into `cmd`
    /// become part of the shell command and are subject to word-splitting
    /// and metacharacter expansion. Keep templated user-config values out of
    /// `cmd` when possible, or quote them defensively (`'{{ Env.FOO }}'`
    /// under `sh`; `cmd.exe` reads single quotes as text). A hook inherits
    /// the whole process environment, with `env` layered on top.
    pub cmd: String,
    /// Working directory for the command (defaults to project root).
    pub dir: Option<String>,
    /// Environment variables for the command.
    #[serde(default)]
    pub env: Option<Vec<String>>,
    /// When true, capture and log stdout/stderr of the command.
    pub output: Option<bool>,
    /// Template-conditional: when set, the hook only runs if the rendered
    /// result is truthy (not `"false"` / `"0"` / `"no"` / empty). Render
    /// failure hard-errors and is never skipped silently.
    /// An absent, empty or blank `if:` imposes no gate and always runs; the
    /// falsy test applies to what a non-blank gate renders. The gate is
    /// evaluated before the hook's own `env:` is rendered, so it cannot read
    /// those entries: a skipped hook's env is never rendered and cannot fail.
    #[serde(rename = "if")]
    pub if_condition: Option<String>,
    /// Artifact-id allow-list (`before_publish:` only). When set, the hook
    /// fires only for artifacts whose id matches one of these strings.
    /// Unset (the default) imposes no id constraint. Ignored by lifecycle hook sites
    /// (`before:` / `after:` / per-build / per-archive) — those run once
    /// per pipeline tick and never per artifact.
    pub ids: Option<Vec<String>>,
    /// Artifact-kind filter (`before_publish:` only). When set, the hook
    /// fires only for artifacts whose kind matches the filter. Unset is the
    /// same as `all` (every artifact).
    /// Ignored by lifecycle hook sites for the same reason as `ids`.
    pub artifacts: Option<BeforePublishArtifactFilter>,
    /// Run the hook exactly once before the publish stage, with no per-artifact
    /// runs (`before_publish:` only). With the default
    /// `false`, the hook keeps the per-artifact semantics: it fires once for
    /// each artifact passing the `ids` / `artifacts` filters, with the
    /// per-artifact template vars (`{{ .ArtifactName }}`, `{{ .ArtifactPath }}`, ...) and
    /// the `$ANODIZER_ARTIFACT` channel bound. With `true`, the hook runs a
    /// single time with the run-level template vars (`{{ .Version }}`, `{{ .Tag }}`, ...);
    /// the `ids` / `artifacts` filters and the per-artifact vars do not apply,
    /// so the command is expected to iterate the dist directory itself.
    #[serde(default)]
    pub run_once: bool,
    /// The longest one run of this hook may take, as a duration (`"45m"`,
    /// `"2h"`). A hook still running at the limit is killed with its whole
    /// process tree and the command fails naming the hook. Default: `30m`. A
    /// hook may build the project (a `cargo run --release` that generates man
    /// pages from a cold cache takes minutes), and 30 minutes leaves room for
    /// that while staying under the 360-minute default job limit of a
    /// GitHub-hosted runner, and under a 60-minute `timeout-minutes`. A hook
    /// written as a plain string takes the default; write it as
    /// `{ cmd: …, timeout: 1h }` to raise it. In a run that holds the
    /// terminal (an interactive shell), hooks run without the limit, unless
    /// `CI` is set to any value that is not blank, `false` or `0`.
    /// Zero is refused when the config loads.
    #[serde(default, deserialize_with = "crate::config::deserialize_time_limit")]
    pub timeout: Option<HumanDuration>,
}

impl StructuredHook {
    /// The limit one hook run is held to when `timeout` is unset.
    pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);
}

/// Artifact-type filter for `before_publish[*].artifacts`.
///
/// The `before_publish[*].artifacts` enum
/// (`checksum` / `source` / `package` / `installer` / `diskimage` /
/// `archive` / `binary` / `sbom` / `image` / `all`). Maps each variant
/// to a predicate over [`ArtifactKind`]:
///
/// | Variant | Matched [`ArtifactKind`] values |
/// |---|---|
/// | `Checksum` | `Checksum` |
/// | `Source` | `SourceArchive`, `SourcePkgBuild`, `SourceSrcInfo`, `SourceRpm` |
/// | `Package` | `LinuxPackage`, `Snap`, `PublishableSnapcraft`, `Flatpak` |
/// | `Installer` | `Installer`, `MacOsPackage` |
/// | `DiskImage` | `DiskImage` |
/// | `Archive` | `Archive`, `Makeself` |
/// | `Binary` | `Binary`, `UploadableBinary`, `UniversalBinary` |
/// | `Sbom` | `Sbom` |
/// | `Image` | `DockerImage`, `DockerImageV2`, `PublishableDockerImage` (multi-arch `DockerManifest` excluded — covers individual images only) |
/// | `All` | every kind |
///
/// Mapping notes:
/// - `Source` includes RPM-source variants since all source-derived
///   artifacts under one bucket.
/// - `Installer` covers macOS `.pkg` (`MacOsPackage`) alongside Windows
///   MSI/NSIS — "installer" is used without OS qualification.
/// - `Image` deliberately excludes [`ArtifactKind::DockerManifest`] /
///   [`ArtifactKind::DockerDigest`]; those are multi-arch index entries
///   and don't correspond to a scannable image blob. The
///   per-image hook semantics (the multi-arch manifest is published
///   separately and isn't a vulnerability scan target).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BeforePublishArtifactFilter {
    Checksum,
    Source,
    Package,
    Installer,
    #[serde(alias = "diskimage")]
    DiskImage,
    Archive,
    Binary,
    Sbom,
    Image,
    #[default]
    All,
}

impl BeforePublishArtifactFilter {
    /// Returns `true` when `kind` should run the hook under this filter.
    pub fn matches(self, kind: ArtifactKind) -> bool {
        match self {
            Self::All => true,
            Self::Checksum => matches!(kind, ArtifactKind::Checksum),
            Self::Source => matches!(
                kind,
                ArtifactKind::SourceArchive
                    | ArtifactKind::SourcePkgBuild
                    | ArtifactKind::SourceSrcInfo
                    | ArtifactKind::SourceRpm
            ),
            Self::Package => matches!(
                kind,
                ArtifactKind::LinuxPackage
                    | ArtifactKind::Snap
                    | ArtifactKind::PublishableSnapcraft
                    | ArtifactKind::Flatpak
            ),
            Self::Installer => matches!(kind, ArtifactKind::Installer | ArtifactKind::MacOsPackage),
            Self::DiskImage => matches!(kind, ArtifactKind::DiskImage),
            Self::Archive => matches!(kind, ArtifactKind::Archive | ArtifactKind::Makeself),
            Self::Binary => matches!(
                kind,
                ArtifactKind::Binary
                    | ArtifactKind::UploadableBinary
                    | ArtifactKind::UniversalBinary
            ),
            Self::Sbom => matches!(kind, ArtifactKind::Sbom),
            Self::Image => matches!(
                kind,
                ArtifactKind::DockerImage
                    | ArtifactKind::DockerImageV2
                    | ArtifactKind::PublishableDockerImage
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum HookEntry {
    Simple(String),
    Structured(StructuredHook),
}

impl PartialEq<&str> for HookEntry {
    fn eq(&self, other: &&str) -> bool {
        match self {
            HookEntry::Simple(s) => s.as_str() == *other,
            HookEntry::Structured(h) => h.cmd.as_str() == *other,
        }
    }
}

impl<'de> Deserialize<'de> for HookEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // A visitor rather than a buffered value, so an error inside a
        // structured hook keeps its field in the path (`hooks[0].timeout`).
        struct EntryVisitor;
        impl<'de> serde::de::Visitor<'de> for EntryVisitor {
            type Value = HookEntry;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a string or an object with cmd/dir/env/output")
            }
            fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<HookEntry, E> {
                Ok(HookEntry::Simple(s.to_string()))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<HookEntry, A::Error> {
                StructuredHook::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(HookEntry::Structured)
            }
        }
        deserializer.deserialize_any(EntryVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::tracing_capture::capture_tracing_warnings;

    /// Legacy-only spelling (post: set, hooks: unset) folds into `hooks`
    /// and emits a DEPRECATION warning that points at the canonical name.
    #[test]
    #[serial_test::serial(tracing)]
    fn legacy_post_only_folds_and_warns() {
        let captured = capture_tracing_warnings(|| {
            let mut cfg = HooksConfig {
                from_post: false,
                hooks: None,
                post: Some(vec![HookEntry::Simple("legacy.sh".to_string())]),
            };
            cfg.merge_hook_aliases();
            assert_eq!(
                cfg.hooks.as_deref().map(|v| v.len()),
                Some(1),
                "post: should have moved into hooks:"
            );
            assert!(cfg.post.is_none(), "post: must be cleared after merge");
        });
        assert!(
            captured.contains("DEPRECATION"),
            "expected DEPRECATION marker in warning: {captured}"
        );
        assert!(
            captured.contains("renamed to 'hooks:'"),
            "legacy-only warning must guide to 'hooks:' rename: {captured}"
        );
    }

    /// A config that loads with an empty `hooks: []` beside a non-empty
    /// `post:` list carries the `post:` commands as the hook list of every
    /// hook block, as the `HooksConfig` doc says.
    #[test]
    #[serial_test::serial(tracing)]
    fn an_empty_hooks_list_beside_post_loads_the_post_commands_as_the_hook_list() {
        let block = "{ hooks: [], post: [legacy.sh] }";
        let yaml = format!(
            "project_name: p\nbefore: {block}\nafter: {block}\non_error: {block}\n\
             always: {block}\nbefore_publish: {block}\n"
        );
        let _ = capture_tracing_warnings(|| {
            let cfg: crate::config::Config = serde_yaml_ng::from_str(&yaml).expect("loads");
            for (name, hooks) in [
                ("before", &cfg.before),
                ("after", &cfg.after),
                ("on_error", &cfg.on_error),
                ("always", &cfg.always),
                ("before_publish", &cfg.before_publish),
            ] {
                let hooks = hooks.as_ref().expect(name);
                assert_eq!(
                    hooks.hooks,
                    Some(vec![HookEntry::Simple("legacy.sh".to_string())]),
                    "{name}"
                );
                assert!(hooks.post.is_none(), "{name}");
            }
        });
    }

    /// Both spellings set: `hooks:` wins, `post:` is dropped, and the
    /// emitted warning explicitly calls out the conflict.
    #[test]
    #[serial_test::serial(tracing)]
    fn both_present_keeps_hooks_drops_post_and_warns() {
        let captured = capture_tracing_warnings(|| {
            let mut cfg = HooksConfig {
                from_post: false,
                hooks: Some(vec![HookEntry::Simple("modern.sh".to_string())]),
                post: Some(vec![HookEntry::Simple("legacy.sh".to_string())]),
            };
            cfg.merge_hook_aliases();
            assert!(cfg.post.is_none(), "post: must be cleared on conflict");
            let names: Vec<&str> = cfg
                .hooks
                .as_deref()
                .unwrap()
                .iter()
                .map(|h| match h {
                    HookEntry::Simple(s) => s.as_str(),
                    HookEntry::Structured(s) => s.cmd.as_str(),
                })
                .collect();
            assert_eq!(names, vec!["modern.sh"], "hooks: must win on conflict");
        });
        assert!(
            captured.contains("DEPRECATION"),
            "expected DEPRECATION marker: {captured}"
        );
        assert!(
            captured.contains("ignoring 'post:'"),
            "conflict warning must mention 'ignoring post': {captured}"
        );
    }

    /// Canonical `hooks:`-only block emits no warning and stays as-is.
    #[test]
    #[serial_test::serial(tracing)]
    fn canonical_hooks_only_emits_no_warning() {
        let captured = capture_tracing_warnings(|| {
            let mut cfg = HooksConfig {
                from_post: false,
                hooks: Some(vec![HookEntry::Simple("modern.sh".to_string())]),
                post: None,
            };
            cfg.merge_hook_aliases();
            assert!(cfg.post.is_none());
            assert_eq!(cfg.hooks.as_deref().map(|v| v.len()), Some(1));
        });
        assert!(
            !captured.contains("DEPRECATION"),
            "canonical hooks-only must not warn: {captured}"
        );
    }

    #[test]
    fn filter_all_matches_every_kind() {
        let f = BeforePublishArtifactFilter::All;
        assert!(f.matches(ArtifactKind::Checksum));
        assert!(f.matches(ArtifactKind::Binary));
        assert!(f.matches(ArtifactKind::DockerManifest));
        assert!(f.matches(ArtifactKind::Sbom));
    }

    #[test]
    fn filter_default_is_all() {
        assert_eq!(
            BeforePublishArtifactFilter::default(),
            BeforePublishArtifactFilter::All
        );
    }

    #[test]
    fn filter_source_buckets_all_source_kinds() {
        let f = BeforePublishArtifactFilter::Source;
        assert!(f.matches(ArtifactKind::SourceArchive));
        assert!(f.matches(ArtifactKind::SourcePkgBuild));
        assert!(f.matches(ArtifactKind::SourceSrcInfo));
        assert!(f.matches(ArtifactKind::SourceRpm));
        assert!(!f.matches(ArtifactKind::Archive));
        assert!(!f.matches(ArtifactKind::Binary));
    }

    #[test]
    fn filter_package_excludes_archives_and_binaries() {
        let f = BeforePublishArtifactFilter::Package;
        assert!(f.matches(ArtifactKind::LinuxPackage));
        assert!(f.matches(ArtifactKind::Snap));
        assert!(f.matches(ArtifactKind::PublishableSnapcraft));
        assert!(f.matches(ArtifactKind::Flatpak));
        assert!(!f.matches(ArtifactKind::Archive));
        assert!(!f.matches(ArtifactKind::SourceRpm));
    }

    #[test]
    fn filter_installer_covers_msi_and_macos_pkg() {
        let f = BeforePublishArtifactFilter::Installer;
        assert!(f.matches(ArtifactKind::Installer));
        assert!(f.matches(ArtifactKind::MacOsPackage));
        assert!(!f.matches(ArtifactKind::DiskImage));
    }

    #[test]
    fn filter_archive_includes_makeself_but_not_source_archive() {
        let f = BeforePublishArtifactFilter::Archive;
        assert!(f.matches(ArtifactKind::Archive));
        assert!(f.matches(ArtifactKind::Makeself));
        assert!(!f.matches(ArtifactKind::SourceArchive));
    }

    #[test]
    fn filter_binary_covers_three_binary_kinds() {
        let f = BeforePublishArtifactFilter::Binary;
        assert!(f.matches(ArtifactKind::Binary));
        assert!(f.matches(ArtifactKind::UploadableBinary));
        assert!(f.matches(ArtifactKind::UniversalBinary));
        assert!(!f.matches(ArtifactKind::Library));
    }

    #[test]
    fn filter_image_excludes_multiarch_manifest() {
        let f = BeforePublishArtifactFilter::Image;
        assert!(f.matches(ArtifactKind::DockerImage));
        assert!(f.matches(ArtifactKind::DockerImageV2));
        assert!(f.matches(ArtifactKind::PublishableDockerImage));
        // multi-arch index entries are not scannable image blobs
        assert!(!f.matches(ArtifactKind::DockerManifest));
        assert!(!f.matches(ArtifactKind::DockerDigest));
    }

    #[test]
    fn filter_narrow_variants_match_only_themselves() {
        assert!(BeforePublishArtifactFilter::Checksum.matches(ArtifactKind::Checksum));
        assert!(!BeforePublishArtifactFilter::Checksum.matches(ArtifactKind::Sbom));
        assert!(BeforePublishArtifactFilter::DiskImage.matches(ArtifactKind::DiskImage));
        assert!(!BeforePublishArtifactFilter::DiskImage.matches(ArtifactKind::Installer));
        assert!(BeforePublishArtifactFilter::Sbom.matches(ArtifactKind::Sbom));
        assert!(!BeforePublishArtifactFilter::Sbom.matches(ArtifactKind::Checksum));
    }

    #[test]
    fn filter_deserializes_snake_case_and_diskimage_alias() {
        let f: BeforePublishArtifactFilter = serde_yaml_ng::from_str("disk_image").unwrap();
        assert_eq!(f, BeforePublishArtifactFilter::DiskImage);
        // legacy single-word `diskimage` alias parses to the same variant
        let aliased: BeforePublishArtifactFilter = serde_yaml_ng::from_str("diskimage").unwrap();
        assert_eq!(aliased, BeforePublishArtifactFilter::DiskImage);
    }

    #[test]
    fn hook_entry_string_deserializes_as_simple() {
        let h: HookEntry = serde_yaml_ng::from_str("\"echo hi\"").unwrap();
        assert!(matches!(h, HookEntry::Simple(ref s) if s == "echo hi"));
    }

    #[test]
    fn hook_entry_object_deserializes_as_structured() {
        let h: HookEntry = serde_yaml_ng::from_str("cmd: build.sh\ndir: subdir").unwrap();
        match h {
            HookEntry::Structured(s) => {
                assert_eq!(s.cmd, "build.sh");
                assert_eq!(s.dir.as_deref(), Some("subdir"));
            }
            HookEntry::Simple(_) => panic!("expected structured hook"),
        }
    }

    #[test]
    fn hook_entry_rejects_non_string_non_object() {
        // a bare list is neither a command string nor a structured hook
        let err = serde_yaml_ng::from_str::<HookEntry>("- a\n- b");
        assert!(err.is_err());
    }

    #[test]
    fn hook_entry_if_alias_maps_to_if_condition() {
        let h: HookEntry = serde_yaml_ng::from_str("cmd: x\nif: \"{{ .IsSnapshot }}\"").unwrap();
        match h {
            HookEntry::Structured(s) => {
                assert_eq!(s.if_condition.as_deref(), Some("{{ .IsSnapshot }}"));
            }
            HookEntry::Simple(_) => panic!("expected structured hook"),
        }
    }

    #[test]
    fn hook_entry_partial_eq_str_matches_both_variants() {
        assert!(HookEntry::Simple("go test".to_string()) == "go test");
        assert!(HookEntry::Simple("go test".to_string()) != "go vet");
        let structured = HookEntry::Structured(StructuredHook {
            cmd: "make lint".to_string(),
            ..Default::default()
        });
        assert!(structured == "make lint");
        assert!(structured != "make build");
    }

    #[test]
    fn deserialize_then_serialize_drops_post_field() {
        let cfg: HooksConfig = serde_yaml_ng::from_str("post:\n  - legacy.sh").unwrap();
        assert!(cfg.post.is_none());
        let out = serde_yaml_ng::to_string(&cfg).unwrap();
        assert!(out.contains("hooks"), "serialized: {out}");
        assert!(
            !out.contains("post"),
            "serialized must not carry post: {out}"
        );
    }

    #[test]
    #[serial_test::serial(tracing)]
    fn empty_block_neither_spelling_stays_empty_and_silent() {
        let captured = capture_tracing_warnings(|| {
            let mut cfg = HooksConfig {
                from_post: false,
                hooks: None,
                post: None,
            };
            cfg.merge_hook_aliases();
            assert!(cfg.hooks.is_none());
            assert!(cfg.post.is_none());
        });
        assert!(
            !captured.contains("DEPRECATION"),
            "empty block must not warn: {captured}"
        );
    }

    #[test]
    #[serial_test::serial(tracing)]
    fn empty_post_vec_does_not_trigger_fold_or_warn() {
        let captured = capture_tracing_warnings(|| {
            let mut cfg = HooksConfig {
                from_post: false,
                hooks: None,
                post: Some(vec![]),
            };
            cfg.merge_hook_aliases();
            assert!(cfg.hooks.is_none(), "empty post must not become hooks");
        });
        assert!(
            !captured.contains("DEPRECATION"),
            "empty post must not warn: {captured}"
        );
    }

    #[test]
    fn default_hooks_config_is_all_none() {
        let cfg = HooksConfig::default();
        assert!(cfg.hooks.is_none());
        assert!(cfg.post.is_none());
    }

    #[test]
    fn raw_deserialize_rejects_unknown_key() {
        let err = serde_yaml_ng::from_str::<HooksConfig>("befor:\n  - x");
        assert!(err.is_err(), "deny_unknown_fields on Raw must reject typos");
    }

    #[test]
    fn structured_hook_full_fields_parse() {
        let h: HookEntry = serde_yaml_ng::from_str(
            "cmd: build.sh\nenv: [FOO=1, BAR=2]\noutput: true\nids: [linux-bin]\nartifacts: binary\n",
        )
        .unwrap();
        match h {
            HookEntry::Structured(s) => {
                assert_eq!(s.cmd, "build.sh");
                assert_eq!(
                    s.env.as_deref(),
                    Some(&["FOO=1".to_string(), "BAR=2".to_string()][..])
                );
                assert_eq!(s.output, Some(true));
                assert_eq!(s.ids.as_deref(), Some(&["linux-bin".to_string()][..]));
                assert_eq!(s.artifacts, Some(BeforePublishArtifactFilter::Binary));
            }
            HookEntry::Simple(_) => panic!("expected structured hook"),
        }
    }

    #[test]
    fn structured_hook_rejects_unknown_field() {
        // StructuredHook is deny_unknown_fields; deserialize routes objects here.
        let err = serde_yaml_ng::from_str::<HookEntry>("cmd: x\nbogus: 1");
        assert!(
            err.is_err(),
            "unknown structured-hook field must be rejected"
        );
    }

    #[test]
    fn hook_entry_simple_serializes_untagged_as_bare_string() {
        let h = HookEntry::Simple("echo hi".to_string());
        let out = serde_yaml_ng::to_string(&h).unwrap();
        // untagged: a Simple serializes to a bare scalar, not a tagged map
        assert_eq!(out.trim(), "echo hi");
    }

    #[test]
    fn hook_entry_structured_serializes_to_mapping() {
        let h = HookEntry::Structured(StructuredHook {
            cmd: "make".to_string(),
            output: Some(true),
            ..Default::default()
        });
        let out = serde_yaml_ng::to_string(&h).unwrap();
        assert!(out.contains("cmd: make"), "serialized: {out}");
        assert!(out.contains("output: true"), "serialized: {out}");
    }

    #[test]
    fn filter_installer_distinct_from_package_and_diskimage() {
        // Installer must NOT swallow package/diskimage kinds — guards the
        // most error-prone overlap in the matches() table.
        let f = BeforePublishArtifactFilter::Installer;
        assert!(!f.matches(ArtifactKind::LinuxPackage));
        assert!(!f.matches(ArtifactKind::DiskImage));
        assert!(!f.matches(ArtifactKind::Archive));
    }
}
