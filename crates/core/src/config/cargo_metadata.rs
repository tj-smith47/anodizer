//! Derive publisher metadata (description / license / homepage / authors)
//! from a crate's `Cargo.toml [package]` table.
//!
//! Publishers (winget, snapcraft, nfpm, homebrew, nix, chocolatey, scoop,
//! aur, krew, mcp) expose `description` / `license` / `homepage` /
//! `maintainer` fields and fall back to project [`MetadataConfig`] when their
//! own field is unset. A plain Rust project already declares these facts in
//! `Cargo.toml [package]`, so requiring the operator to repeat them in a
//! top-level `metadata:` YAML block is redundant — and omitting them today
//! hard-errors winget ("license is required"), snapcraft ("summary is
//! required"), and nfpm ("maintainer is empty").
//!
//! This module reads each crate's `Cargo.toml [package]` and synthesises a
//! [`MetadataConfig`] holding only the fields it could derive. Resolution
//! precedence (highest first) is enforced by the crate-aware accessors on
//! [`super::Config`]: a per-publisher override wins, then a hand-written
//! top-level `metadata:` field, then this Cargo.toml-derived value.
//!
//! Workspace inheritance (`license.workspace = true`) is resolved against the
//! workspace root's `[workspace.package]` table so a crate that inherits its
//! license/homepage/authors from the workspace still contributes a value.

use std::path::Path;

use toml::Value;

use super::MetadataConfig;

/// Derive a [`MetadataConfig`] from the `Cargo.toml [package]` table at
/// `crate_dir/Cargo.toml`.
///
/// Returns a config holding only the fields that could be read:
/// - `description` ← `package.description`
/// - `license` ← `package.license` (an SPDX string). When the crate uses
///   `license-file` instead, no SPDX id can be synthesised, so `license`
///   is left unset.
/// - `homepage` ← `package.homepage`, falling back to `package.repository`.
/// - `repository` ← `package.repository`.
/// - `documentation` ← `package.documentation`.
/// - `maintainers` ← `package.authors`.
///
/// A field that is `{ workspace = true }` is resolved against the workspace
/// root's `[workspace.package]` table (searched in each parent directory in turn
/// for a `Cargo.toml` declaring `[workspace]`).
///
/// Missing / unreadable / unparsable `Cargo.toml` yields an all-`None`
/// [`MetadataConfig`] — derivation is a best-effort enrichment and cannot fail the
/// load (the publisher's own "required field" error still fires if nothing
/// supplies the value).
pub fn derive_metadata_from_cargo_toml(crate_dir: &Path) -> MetadataConfig {
    let cargo_toml = crate_dir.join("Cargo.toml");
    let Ok(content) = std::fs::read_to_string(&cargo_toml) else {
        return MetadataConfig::default();
    };
    // `toml::from_str` (not `str::parse`/`FromStr`): toml 1.x routes `Value`
    // deserialization through serde, and the bare `FromStr` path rejects a
    // real `Cargo.toml` here. Matches every other parse site in the workspace.
    let Ok(doc) = toml::from_str::<Value>(&content) else {
        return MetadataConfig::default();
    };

    // Lazily parsed workspace-root `[workspace.package]` table, used only when
    // a `package` field is `{ workspace = true }`.
    let workspace_pkg = WorkspacePackage::resolve(crate_dir);

    let Some(package) = doc.get("package").and_then(Value::as_table) else {
        return MetadataConfig::default();
    };

    let description = string_field(package, &workspace_pkg, "description");

    // `license` is an SPDX expression; `license-file` points at a file whose
    // contents are NOT an SPDX id, so it cannot be synthesised into the
    // `license` slot. Leave empty when only `license-file` is present.
    let license = string_field(package, &workspace_pkg, "license");

    let repository = string_field(package, &workspace_pkg, "repository");

    let homepage = string_field(package, &workspace_pkg, "homepage").or_else(|| repository.clone());

    let documentation = string_field(package, &workspace_pkg, "documentation");

    let maintainers = string_array_field(package, &workspace_pkg, "authors");

    MetadataConfig {
        description,
        homepage,
        documentation,
        license,
        repository,
        maintainers,
        mod_timestamp: None,
        full_description: None,
        commit_author: None,
    }
}

type Table = toml::map::Map<String, Value>;

/// The `[workspace.package].version` of the Cargo workspace `base_dir` belongs
/// to, or `None` when no ancestor manifest declares one.
///
/// The lockstep signal: one manifest field driving every member's version means
/// one shared release tag, which is what `anodizer tag` cuts for such a
/// workspace.
pub fn workspace_package_version(base_dir: &Path) -> Option<String> {
    WorkspacePackage::resolve(base_dir).string("version")
}

/// The release version of the crate at `crate_dir`: its `[package].version`,
/// resolving `version.workspace = true` against the workspace root's
/// `[workspace.package].version`.
///
/// The one reader of a manifest's own version. A member that inherits its
/// version still HAS that version, so a reader that answered `None` for it
/// reported a versionless crate where the workspace declares one.
///
/// Returns `None` when the manifest is missing, unparsable, declares no
/// `[package]` table, or declares no version on either side.
pub fn package_version(crate_dir: &Path) -> Option<String> {
    let content = std::fs::read_to_string(crate_dir.join("Cargo.toml")).ok()?;
    let doc = toml::from_str::<Value>(&content).ok()?;
    let package = doc.get("package").and_then(Value::as_table)?;
    string_field(package, &WorkspacePackage::resolve(crate_dir), "version")
}

/// The `[workspace.package].version` the crate at `crate_dir` takes through
/// `version.workspace = true`, or `None` when its manifest writes a version of
/// its own, writes none, or cannot be read.
///
/// A member that inherits the shared version has no version of its own to
/// bump, so a crate tagged on a cadence of its own cannot inherit it
/// ([`inherited_version_conflict`]).
pub fn inherited_package_version(crate_dir: &Path) -> Option<String> {
    let content = std::fs::read_to_string(crate_dir.join("Cargo.toml")).ok()?;
    let doc = toml::from_str::<Value>(&content).ok()?;
    let version = doc.get("package")?.as_table()?.get("version")?;
    if !is_workspace_inherited(version) {
        return None;
    }
    WorkspacePackage::resolve(crate_dir).string("version")
}

/// The one statement of why a crate bumped alone cannot inherit the
/// workspace's version. `anodizer tag`, the build stage's `version_sync` and
/// `anodizer check config` each put their own subject in front of it.
///
/// `manifests` names the member's manifest and the workspace manifest it
/// inherits from ([`InheritedManifests::of`]), `inherited` the shared
/// `[workspace.package].version`.
///
/// ```
/// use anodizer_core::config::{InheritedManifests, inherited_version_conflict};
/// let manifests = InheritedManifests {
///     member: "crates/x/Cargo.toml".into(),
///     workspace: "Cargo.toml".into(),
/// };
/// assert_eq!(
///     inherited_version_conflict(&manifests, "1.0.0"),
///     "crates/x/Cargo.toml takes its version from [workspace.package].version (1.0.0) \
///      in Cargo.toml through `version.workspace = true`, so a bump of this crate alone \
///      cannot change the version cargo builds; write the crate's own \
///      `version = \"1.0.0\"` in crates/x/Cargo.toml"
/// );
/// ```
pub fn inherited_version_conflict(manifests: &InheritedManifests, inherited: &str) -> String {
    let InheritedManifests { member, workspace } = manifests;
    format!(
        "{member} takes its version from [workspace.package].version ({inherited}) \
         in {workspace} through `version.workspace = true`, so a bump of this crate alone \
         cannot change the version cargo builds; write the crate's own \
         `version = \"{inherited}\"` in {member}"
    )
}

/// A member manifest that takes `[workspace.package].version` and the
/// workspace manifest it takes it from, as a message names them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InheritedManifests {
    /// The member's `Cargo.toml` (`crates/x/Cargo.toml`).
    pub member: String,
    /// The workspace root's `Cargo.toml` (`Cargo.toml`).
    pub workspace: String,
}

impl InheritedManifests {
    /// The manifests of the crate at `crate_dir`, each relative to the root
    /// of the Cargo workspace it belongs to ([`cargo_workspace_root`]), so a
    /// message reads the same from any config directory: a config sitting in
    /// the crate's own directory still names `crates/x/Cargo.toml`, never a
    /// bare `Cargo.toml` the reader cannot tell from the workspace's.
    pub fn of(crate_dir: &Path) -> Self {
        let dir = std::fs::canonicalize(crate_dir).unwrap_or_else(|_| crate_dir.to_path_buf());
        let root = cargo_workspace_root(&dir).unwrap_or_else(|| dir.clone());
        let show = |path: &Path| crate::path_util::display_under_root(&root, path);
        InheritedManifests {
            member: show(&dir.join("Cargo.toml")),
            workspace: show(&root.join("Cargo.toml")),
        }
    }
}

/// Why a crate that inherits `[workspace.package].version` cannot be tagged
/// apart from the other released crates that inherit it: its tag moves the
/// shared field, so their version would change with no tag of theirs.
///
/// `siblings` names those crates, `together` says how to tag them as one
/// (`run \`anodizer tag\` without --crate`).
///
/// ```
/// use anodizer_core::config::{InheritedManifests, inherited_version_shared_conflict};
/// let manifests = InheritedManifests {
///     member: "core/Cargo.toml".into(),
///     workspace: "Cargo.toml".into(),
/// };
/// assert_eq!(
///     inherited_version_shared_conflict(&manifests, "0.1.0", &["app"], "run `anodizer tag` without --crate"),
///     "core/Cargo.toml takes its version from [workspace.package].version (0.1.0) in \
///      Cargo.toml through `version.workspace = true`, and so does crate 'app', so a tag of \
///      this crate alone would move crate 'app''s version with no tag of its own; run \
///      `anodizer tag` without --crate to tag them together, or write the crate's own \
///      `version = \"0.1.0\"` in core/Cargo.toml"
/// );
/// ```
pub fn inherited_version_shared_conflict<S: AsRef<str>>(
    manifests: &InheritedManifests,
    inherited: &str,
    siblings: &[S],
    together: &str,
) -> String {
    let InheritedManifests {
        member: manifest,
        workspace,
    } = manifests;
    format!(
        "{manifest} takes its version from [workspace.package].version ({inherited}) \
         in {workspace} through `version.workspace = true`, and so does {}, so a tag of this \
         crate alone would move {} with no tag of {}; {together} to tag them together, or \
         write the crate's own `version = \"{inherited}\"` in {manifest}",
        crates_phrase(siblings),
        moved_versions_phrase(siblings),
        if siblings.len() > 1 {
            "their own"
        } else {
            "its own"
        },
    )
}

/// Why a release tag of a crate that inherits `[workspace.package].version`
/// is refused when the tag names another version: cargo builds the shared
/// version, so the artifacts would carry one version and the tag another.
/// The remedy moves the shared field to the version the tag names, which
/// also moves `siblings`, the other released crates inheriting it, or
/// releases the tag that carries the shared version.
///
/// ```
/// use anodizer_core::config::{InheritedManifests, inherited_tag_conflict};
/// let manifests = InheritedManifests {
///     member: "core/Cargo.toml".into(),
///     workspace: "Cargo.toml".into(),
/// };
/// assert_eq!(
///     inherited_tag_conflict("core-v0.1.1", &manifests, "0.1.0", "0.1.1", &["app"]),
///     "tag core-v0.1.1 does not carry [workspace.package].version 0.1.0 in Cargo.toml, \
///      which core/Cargo.toml builds through `version.workspace = true`; set \
///      [workspace.package].version to 0.1.1 (it moves crate 'app''s version too), or \
///      release the tag carrying 0.1.0"
/// );
/// ```
pub fn inherited_tag_conflict<S: AsRef<str>>(
    tag: &str,
    manifests: &InheritedManifests,
    inherited: &str,
    tagged: &str,
    siblings: &[S],
) -> String {
    let InheritedManifests {
        member: manifest,
        workspace,
    } = manifests;
    let moves = if siblings.is_empty() {
        String::new()
    } else {
        format!(" (it moves {} too)", moved_versions_phrase(siblings))
    };
    format!(
        "tag {tag} does not carry [workspace.package].version {inherited} in {workspace}, \
         which {manifest} builds through `version.workspace = true`; set \
         [workspace.package].version to {tagged}{moves}, or release the tag carrying \
         {inherited}"
    )
}

/// `crate 'a'` or `crates 'a' and 'b'`.
fn crates_phrase<S: AsRef<str>>(names: &[S]) -> String {
    let quoted: Vec<String> = names.iter().map(|s| format!("'{}'", s.as_ref())).collect();
    match quoted.as_slice() {
        [] => String::from("no other crate"),
        [one] => format!("crate {one}"),
        [init @ .., last] => format!("crates {} and {last}", init.join(", ")),
    }
}

/// `crate 'a''s version` or `the versions of crates 'a' and 'b'`.
fn moved_versions_phrase<S: AsRef<str>>(names: &[S]) -> String {
    if names.len() > 1 {
        format!("the versions of {}", crates_phrase(names))
    } else {
        format!("{}'s version", crates_phrase(names))
    }
}

/// The directory of the Cargo workspace the package at `crate_dir` belongs
/// to, found the way cargo finds it, or `None` when there is none.
///
/// - A `package.workspace = "<path>"` key names the root, relative to the
///   package.
/// - A manifest that declares `[workspace]` itself is its own root.
/// - Otherwise the nearest ancestor whose manifest declares `[workspace]`,
///   passing over one whose `exclude` list holds the package unless its
///   `members` list names it too.
///
/// The one reader of a workspace root: the release, `tag`, `bump`, the build
/// stage and the cargo publisher all ask it, so they agree with
/// `cargo metadata` on which `[workspace.package]` a crate inherits.
///
/// ```
/// # let tmp = tempfile::tempdir().unwrap();
/// # let root = tmp.path();
/// std::fs::create_dir_all(root.join("mid/c")).unwrap();
/// std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"mid/c\"]\n").unwrap();
/// std::fs::write(root.join("mid/Cargo.toml"), "[workspace]\nexclude = [\"c\"]\n").unwrap();
/// std::fs::write(root.join("mid/c/Cargo.toml"), "[package]\nname = \"c\"\n").unwrap();
/// let found = anodizer_core::config::cargo_workspace_root(&root.join("mid/c")).unwrap();
/// assert_eq!(found, std::fs::canonicalize(root).unwrap());
/// ```
pub fn cargo_workspace_root(crate_dir: &Path) -> Option<std::path::PathBuf> {
    let dir = std::fs::canonicalize(crate_dir)
        .or_else(|_| std::path::absolute(crate_dir))
        .ok()?;
    if let Some(own) = read_manifest(&dir) {
        if own.get("workspace").is_some_and(Value::is_table) {
            return Some(dir);
        }
        if let Some(named) = own
            .get("package")
            .and_then(|p| p.get("workspace"))
            .and_then(Value::as_str)
        {
            let root = dir.join(named);
            return Some(std::fs::canonicalize(&root).unwrap_or(root));
        }
    }
    let manifest = dir.join("Cargo.toml");
    dir.ancestors().skip(1).find_map(|ancestor| {
        let doc = read_manifest(ancestor)?;
        let ws = doc.get("workspace")?.as_table()?;
        (!excludes(ancestor, ws, &manifest)).then(|| ancestor.to_path_buf())
    })
}

/// cargo's `WorkspaceRootConfig::is_excluded`: an `exclude` entry holds the
/// manifest and no `members` entry does.
fn excludes(root: &Path, ws: &Table, manifest: &Path) -> bool {
    let holds = |key: &str| {
        ws.get(key)
            .and_then(Value::as_array)
            .is_some_and(|entries| {
                entries
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|entry| manifest.starts_with(root.join(entry)))
            })
    };
    holds("exclude") && !holds("members")
}

fn read_manifest(dir: &Path) -> Option<Value> {
    let content = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    toml::from_str::<Value>(&content).ok()
}

/// The workspace root's `[workspace.package]` table, resolved once so
/// `{ workspace = true }` field inheritance can be honoured.
struct WorkspacePackage {
    table: Option<Table>,
}

impl WorkspacePackage {
    /// The `[workspace.package]` table of the workspace [`cargo_workspace_root`]
    /// finds for `crate_dir`.
    fn resolve(crate_dir: &Path) -> Self {
        let table = cargo_workspace_root(crate_dir)
            .and_then(|root| read_manifest(&root))
            .and_then(|doc| doc.get("workspace")?.get("package")?.as_table().cloned());
        WorkspacePackage { table }
    }

    fn string(&self, key: &str) -> Option<String> {
        non_empty_string(self.table.as_ref()?.get(key)?)
    }

    fn string_array(&self, key: &str) -> Option<Vec<String>> {
        string_array_from_value(self.table.as_ref()?.get(key)?)
    }
}

/// Read a `[package]` string field, honouring `{ workspace = true }`
/// inheritance. Empty strings collapse to `None`.
fn string_field(package: &Table, workspace: &WorkspacePackage, key: &str) -> Option<String> {
    match package.get(key) {
        Some(item) if is_workspace_inherited(item) => workspace.string(key),
        Some(item) => non_empty_string(item),
        None => None,
    }
}

/// Read a `[package]` string-array field, honouring `{ workspace = true }`
/// inheritance. Empty arrays collapse to `None`.
fn string_array_field(
    package: &Table,
    workspace: &WorkspacePackage,
    key: &str,
) -> Option<Vec<String>> {
    match package.get(key) {
        Some(item) if is_workspace_inherited(item) => workspace.string_array(key),
        Some(item) => string_array_from_value(item),
        None => None,
    }
}

fn non_empty_string(item: &Value) -> Option<String> {
    item.as_str().map(str::to_string).filter(|s| !s.is_empty())
}

fn string_array_from_value(item: &Value) -> Option<Vec<String>> {
    let arr = item.as_array()?;
    let values: Vec<String> = arr
        .iter()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if values.is_empty() {
        None
    } else {
        Some(values)
    }
}

/// `true` when an item is the inline table `{ workspace = true }` used by
/// Cargo for workspace-inherited package fields.
fn is_workspace_inherited(item: &Value) -> bool {
    item.as_table()
        .and_then(|t| t.get("workspace"))
        .and_then(Value::as_bool)
        == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn write(dir: &Path, name: &str, body: &str) {
        fs::write(dir.join(name), body).unwrap();
    }

    #[test]
    fn derives_all_fields_from_package_table() {
        let dir = tempdir().unwrap();
        write(
            dir.path(),
            "Cargo.toml",
            r#"
[package]
name = "demo"
description = "a demo crate"
license = "MIT"
homepage = "https://demo.example"
documentation = "https://docs.rs/demo"
repository = "https://github.com/acme/demo"
authors = ["Ada <ada@example.com>", "Grace"]
"#,
        );
        let m = derive_metadata_from_cargo_toml(dir.path());
        assert_eq!(m.description.as_deref(), Some("a demo crate"));
        assert_eq!(m.license.as_deref(), Some("MIT"));
        assert_eq!(m.homepage.as_deref(), Some("https://demo.example"));
        assert_eq!(m.documentation.as_deref(), Some("https://docs.rs/demo"));
        assert_eq!(
            m.maintainers,
            Some(vec![
                "Ada <ada@example.com>".to_string(),
                "Grace".to_string()
            ])
        );
    }

    #[test]
    fn homepage_falls_back_to_repository() {
        let dir = tempdir().unwrap();
        write(
            dir.path(),
            "Cargo.toml",
            r#"
[package]
name = "demo"
repository = "https://github.com/acme/demo"
"#,
        );
        let m = derive_metadata_from_cargo_toml(dir.path());
        assert_eq!(m.homepage.as_deref(), Some("https://github.com/acme/demo"));
    }

    #[test]
    fn license_file_only_does_not_fabricate_license() {
        let dir = tempdir().unwrap();
        write(
            dir.path(),
            "Cargo.toml",
            r#"
[package]
name = "demo"
license-file = "LICENSE.txt"
"#,
        );
        let m = derive_metadata_from_cargo_toml(dir.path());
        assert!(
            m.license.is_none(),
            "license-file must not synthesise an SPDX id"
        );
    }

    #[test]
    fn resolves_workspace_inherited_fields() {
        let root = tempdir().unwrap();
        write(
            root.path(),
            "Cargo.toml",
            r#"
[workspace]
members = ["crates/demo"]

[workspace.package]
license = "Apache-2.0"
homepage = "https://ws.example"
authors = ["Workspace Author <ws@example.com>"]
"#,
        );
        let crate_dir = root.path().join("crates/demo");
        fs::create_dir_all(&crate_dir).unwrap();
        write(
            &crate_dir,
            "Cargo.toml",
            r#"
[package]
name = "demo"
description = "inherits the rest"
license.workspace = true
homepage.workspace = true
authors.workspace = true
"#,
        );
        let m = derive_metadata_from_cargo_toml(&crate_dir);
        assert_eq!(m.description.as_deref(), Some("inherits the rest"));
        assert_eq!(m.license.as_deref(), Some("Apache-2.0"));
        assert_eq!(m.homepage.as_deref(), Some("https://ws.example"));
        assert_eq!(
            m.maintainers,
            Some(vec!["Workspace Author <ws@example.com>".to_string()])
        );
    }

    #[test]
    fn missing_cargo_toml_yields_empty_metadata() {
        let dir = tempdir().unwrap();
        let m = derive_metadata_from_cargo_toml(dir.path());
        assert!(m.description.is_none());
        assert!(m.license.is_none());
        assert!(m.homepage.is_none());
        assert!(m.maintainers.is_none());
    }

    #[test]
    fn empty_strings_collapse_to_none() {
        let dir = tempdir().unwrap();
        write(
            dir.path(),
            "Cargo.toml",
            r#"
[package]
name = "demo"
description = ""
license = ""
authors = []
"#,
        );
        let m = derive_metadata_from_cargo_toml(dir.path());
        assert!(m.description.is_none());
        assert!(m.license.is_none());
        assert!(m.maintainers.is_none());
    }
}
