//! Find the Cargo workspace a package belongs to, the way cargo finds it.
//!
//! This module is the one reader of a workspace's `[workspace]` table, its
//! `members` and `exclude` lists, and the upward search for a `Cargo.toml`.
//! The release, `tag`, `bump`, `check config`, the build stage and the cargo
//! publisher all ask it, so they agree with cargo on which workspace a crate
//! belongs to, which `[workspace.package]` it inherits, and which `Cargo.lock`
//! a version writeback refreshes.
//!
//! The upward search stops at the root of the git checkout the package sits
//! in (the nearest directory holding `.git`), and at the filesystem root
//! outside a checkout, so a manifest above the repository is never read as
//! the repository's workspace.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result};
use toml::{Table, Value};

/// The `[workspace]` table a manifest declares, as cargo reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceTable {
    /// The `members` list as written, `None` when the key is absent.
    pub members: Option<Vec<String>>,
    /// The `exclude` list as written.
    pub exclude: Vec<String>,
}

/// The `[workspace]` table that `dir/Cargo.toml` declares, or `None` when the
/// manifest is missing, does not parse, or declares none.
///
/// ```
/// # let tmp = tempfile::tempdir().unwrap();
/// std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\nmembers = [\"a\"]\n").unwrap();
/// let table = anodizer_core::config::workspace_table(tmp.path()).unwrap();
/// assert_eq!(table.members, Some(vec!["a".to_string()]));
/// ```
pub fn workspace_table(dir: &Path) -> Option<WorkspaceTable> {
    let doc = read_manifest(dir)?;
    let ws = doc.get("workspace")?.as_table()?;
    Some(parse_workspace_table(ws))
}

fn parse_workspace_table(ws: &Table) -> WorkspaceTable {
    let list = |key: &str| {
        ws.get(key).and_then(Value::as_array).map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
    };
    WorkspaceTable {
        members: list("members"),
        exclude: list("exclude").unwrap_or_default(),
    }
}

/// The directory of the Cargo workspace the package at `dir` belongs to,
/// found the way cargo finds it, or `None` when the package stands alone.
///
/// - A manifest that declares `[workspace]` itself is its own root.
/// - A `package.workspace = "<path>"` key names the root, relative to the
///   package.
/// - Otherwise the nearest ancestor that declares `[workspace]` and does not
///   exclude the package (an `exclude` entry holds it and no `members` entry
///   does), or an ancestor member whose `package.workspace` names a root.
///   That root is the package's only when its members (globs expanded, path
///   dependencies followed, `exclude` taken out) list the package; when they
///   do not, the package stands alone, as it does when there is no such
///   ancestor.
/// - A directory with no `Cargo.toml` of its own (a config directory below
///   its workspace, `crates/.anodizer.yaml`) is read from the nearest
///   manifest above it.
///
/// The search stops at the root of the git checkout holding `dir`, or at the
/// filesystem root outside a checkout.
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
pub fn cargo_workspace_root(dir: &Path) -> Option<PathBuf> {
    let dir = absolute(dir)?;
    let bound = search_bound(&dir);
    let package_dir = nearest_manifest_dir(&dir, &bound)?;
    let own = read_manifest(&package_dir)?;
    if own.get("workspace").is_some_and(Value::is_table) {
        return Some(package_dir);
    }
    if let Some(root) = pointer_root(&package_dir, &own) {
        return Some(root);
    }
    let manifest = package_dir.join("Cargo.toml");
    let ancestors = package_dir.ancestors().skip(1);
    for ancestor in ancestors.take_while(|a| a.starts_with(&bound)) {
        let Some(doc) = read_manifest(ancestor) else {
            continue;
        };
        let root = match doc.get("workspace").and_then(Value::as_table) {
            Some(ws) if excludes(ancestor, &parse_workspace_table(ws), &manifest) => continue,
            Some(_) => ancestor.to_path_buf(),
            None => match pointer_root(ancestor, &doc) {
                Some(root) => root,
                None => continue,
            },
        };
        return lists_package(&root, &package_dir).then_some(root);
    }
    None
}

/// The nearest directory at or above `dir`, inside the search bound
/// ([`cargo_search_bound`]), holding a `Cargo.toml`: the package or
/// workspace manifest cargo reads first when run from `dir`.
///
/// ```
/// # let tmp = tempfile::tempdir().unwrap();
/// std::fs::create_dir_all(tmp.path().join("sub")).unwrap();
/// std::fs::write(tmp.path().join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
/// let found = anodizer_core::config::cargo_manifest_dir(&tmp.path().join("sub")).unwrap();
/// assert_eq!(found, std::fs::canonicalize(tmp.path()).unwrap());
/// ```
pub fn cargo_manifest_dir(dir: &Path) -> Option<PathBuf> {
    let dir = absolute(dir)?;
    nearest_manifest_dir(&dir, &search_bound(&dir))
}

/// The directory whose `Cargo.lock` cargo writes for the package at `dir`:
/// its workspace root ([`cargo_workspace_root`]), else the nearest directory
/// at or above `dir`, inside the same bound, holding a `Cargo.toml`.
///
/// ```
/// # let tmp = tempfile::tempdir().unwrap();
/// std::fs::write(tmp.path().join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
/// let found = anodizer_core::config::cargo_lock_root(tmp.path()).unwrap();
/// assert_eq!(found, std::fs::canonicalize(tmp.path()).unwrap());
/// ```
pub fn cargo_lock_root(dir: &Path) -> Option<PathBuf> {
    cargo_workspace_root(dir).or_else(|| cargo_manifest_dir(dir))
}

/// The root of the git checkout holding `dir` (the nearest directory at or
/// above it holding `.git`), or the filesystem root outside a checkout.
pub fn cargo_search_bound(dir: &Path) -> PathBuf {
    let dir = absolute(dir).unwrap_or_else(|| dir.to_path_buf());
    search_bound(&dir)
}

/// The directory of every member of the workspace rooted at `root`, sorted,
/// as cargo lists them: each `members` entry (globs expanded to the
/// directories that hold a `Cargo.toml`), the root package, and the path
/// dependencies of each member inside the root, with the `exclude` entries
/// taken out.
///
/// An explicit `members` entry with no `Cargo.toml` is passed over. A member
/// manifest that cannot be read or parsed, and a `members` glob that does not
/// compile, are errors naming the file.
pub fn cargo_workspace_members(root: &Path) -> Result<Vec<PathBuf>> {
    let root = absolute(root).unwrap_or_else(|| root.to_path_buf());
    let manifest = root.join("Cargo.toml");
    let doc = parse_manifest(&manifest)?;
    let Some(table) = doc
        .get("workspace")
        .and_then(Value::as_table)
        .map(parse_workspace_table)
    else {
        // A package with no `[workspace]` is a workspace of one: cargo lists
        // no path dependency of it as a member.
        let alone = doc.get("package").is_some().then(|| root.clone());
        return Ok(alone.into_iter().collect());
    };
    let mut walk = MemberWalk {
        root: &root,
        table: &table,
        workspace_deps: workspace_dependency_paths(&root, &doc),
        found: BTreeSet::new(),
    };
    for entry in table.members.iter().flatten() {
        for dir in expand_members_entry(&root, entry)? {
            walk.visit(&dir, false)?;
        }
    }
    if doc.get("package").is_some() {
        walk.visit(&root, false)?;
    }
    Ok(walk.found.into_iter().collect())
}

struct MemberWalk<'a> {
    root: &'a Path,
    table: &'a WorkspaceTable,
    workspace_deps: Vec<(String, PathBuf)>,
    found: BTreeSet<PathBuf>,
}

impl MemberWalk<'_> {
    /// cargo's `find_path_deps`: a member and, through its path
    /// dependencies, every package inside the root that is not excluded.
    fn visit(&mut self, dir: &Path, is_path_dep: bool) -> Result<()> {
        let dir = absolute(dir).unwrap_or_else(|| dir.to_path_buf());
        let manifest = dir.join("Cargo.toml");
        if self.found.contains(&dir) || !manifest.is_file() {
            return Ok(());
        }
        if is_path_dep && (!dir.starts_with(self.root) || dir_declares_workspace(&dir)) {
            return Ok(());
        }
        if excludes(self.root, self.table, &manifest) {
            return Ok(());
        }
        let doc = parse_manifest(&manifest)?;
        if doc.get("package").is_none() {
            return Ok(());
        }
        self.found.insert(dir.clone());
        for dep in path_dependencies(&dir, &doc, &self.workspace_deps) {
            self.visit(&dep, true)?;
        }
        Ok(())
    }
}

/// `true` when the members of the workspace rooted at `root` list the
/// package at `package_dir`. A member list that cannot be read counts as
/// listing it, so the reader that loads the broken manifest reports it.
fn lists_package(root: &Path, package_dir: &Path) -> bool {
    if root == package_dir {
        return true;
    }
    if let Some(table) = workspace_table(root)
        && let Ok(rel) = package_dir.strip_prefix(root)
        && table
            .members
            .iter()
            .flatten()
            .any(|entry| member_entry_matches(entry, rel))
    {
        return true;
    }
    match cargo_workspace_members(root) {
        Ok(members) => members.iter().any(|m| m == package_dir),
        Err(_) => true,
    }
}

/// A `members` entry naming `rel` (a directory relative to the root), the
/// entry read as a glob whose `*` stays inside one path component.
fn member_entry_matches(entry: &str, rel: &Path) -> bool {
    let entry = entry.trim_start_matches("./").trim_end_matches('/');
    let rel = rel.to_string_lossy().replace('\\', "/");
    let options = glob::MatchOptions {
        require_literal_separator: true,
        ..glob::MatchOptions::new()
    };
    glob::Pattern::new(entry).is_ok_and(|p| p.matches_with(&rel, options))
}

/// The directories one `members` entry names: the entry itself, or for a
/// glob every matching directory.
fn expand_members_entry(root: &Path, entry: &str) -> Result<Vec<PathBuf>> {
    let path = root.join(entry);
    if !entry.contains(['*', '?', '[']) {
        return Ok(vec![path]);
    }
    let pattern = path.to_string_lossy().to_string();
    let matches = glob::glob(&pattern)
        .with_context(|| format!("invalid glob in workspace.members: {entry}"))?;
    Ok(matches.flatten().filter(|p| p.is_dir()).collect())
}

/// cargo's `WorkspaceRootConfig::is_excluded`: an `exclude` entry holds the
/// manifest and no `members` entry does.
fn excludes(root: &Path, table: &WorkspaceTable, manifest: &Path) -> bool {
    let holds = |entries: &[String]| {
        entries
            .iter()
            .any(|entry| manifest.starts_with(normalize(&root.join(entry))))
    };
    holds(&table.exclude) && !table.members.as_deref().is_some_and(holds)
}

/// The root a `package.workspace = "<path>"` key names, relative to `dir`.
fn pointer_root(dir: &Path, doc: &Value) -> Option<PathBuf> {
    let named = doc.get("package")?.get("workspace")?.as_str()?;
    let root = normalize(&dir.join(named));
    Some(std::fs::canonicalize(&root).unwrap_or(root))
}

/// The directories of a manifest's path dependencies: every `path` entry of
/// its dependency tables (`target.*` included), and every `workspace = true`
/// entry whose `[workspace.dependencies]` entry carries a `path`.
fn path_dependencies(
    dir: &Path,
    doc: &Value,
    workspace_deps: &[(String, PathBuf)],
) -> Vec<PathBuf> {
    const TABLES: [&str; 5] = [
        "dependencies",
        "dev-dependencies",
        "dev_dependencies",
        "build-dependencies",
        "build_dependencies",
    ];
    let mut tables: Vec<&Table> = TABLES
        .iter()
        .filter_map(|key| doc.get(*key)?.as_table())
        .collect();
    if let Some(targets) = doc.get("target").and_then(Value::as_table) {
        for target in targets.values() {
            tables.extend(TABLES.iter().filter_map(|key| target.get(*key)?.as_table()));
        }
    }
    let mut out = Vec::new();
    for (name, dep) in tables.into_iter().flatten() {
        if let Some(path) = dep.get("path").and_then(Value::as_str) {
            out.push(normalize(&dir.join(path)));
        } else if dep.get("workspace").and_then(Value::as_bool) == Some(true)
            && let Some((_, path)) = workspace_deps.iter().find(|(n, _)| n == name)
        {
            out.push(path.clone());
        }
    }
    out
}

/// The `[workspace.dependencies]` entries of the root manifest that carry a
/// `path`, each with that path made absolute.
fn workspace_dependency_paths(root: &Path, doc: &Value) -> Vec<(String, PathBuf)> {
    let Some(deps) = doc
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(Value::as_table)
    else {
        return Vec::new();
    };
    deps.iter()
        .filter_map(|(name, dep)| {
            let path = dep.get("path")?.as_str()?;
            Some((name.clone(), normalize(&root.join(path))))
        })
        .collect()
}

fn dir_declares_workspace(dir: &Path) -> bool {
    workspace_table(dir).is_some()
}

/// The nearest directory at or above `dir`, inside `bound`, holding a
/// `Cargo.toml`.
fn nearest_manifest_dir(dir: &Path, bound: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .take_while(|a| a.starts_with(bound))
        .find(|a| a.join("Cargo.toml").is_file())
        .map(Path::to_path_buf)
}

fn search_bound(dir: &Path) -> PathBuf {
    dir.ancestors()
        .find(|a| a.join(".git").exists())
        .or_else(|| dir.ancestors().last())
        .unwrap_or(dir)
        .to_path_buf()
}

fn absolute(dir: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(dir)
        .or_else(|_| std::path::absolute(dir))
        .ok()
}

/// `path` with its `.` and `..` components resolved by text, as cargo's
/// `normalize_path` does, and canonicalized when it exists.
fn normalize(path: &Path) -> PathBuf {
    if let Ok(found) = std::fs::canonicalize(path) {
        return found;
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn read_manifest(dir: &Path) -> Option<Value> {
    let content = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    toml::from_str::<Value>(&content).ok()
}

fn parse_manifest(manifest: &Path) -> Result<Value> {
    let content = std::fs::read_to_string(manifest)
        .with_context(|| format!("failed to read {}", manifest.display()))?;
    toml::from_str::<Value>(&content)
        .with_context(|| format!("failed to parse {}", manifest.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn checkout() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        tmp
    }

    fn canon(p: &Path) -> PathBuf {
        std::fs::canonicalize(p).unwrap()
    }

    #[test]
    fn a_package_listed_by_a_glob_belongs_to_the_ancestor_workspace() {
        let tmp = checkout();
        write(
            tmp.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n",
        );
        write(
            tmp.path(),
            "crates/a/Cargo.toml",
            "[package]\nname = \"a\"\n",
        );
        assert_eq!(
            cargo_workspace_root(&tmp.path().join("crates/a")),
            Some(canon(tmp.path()))
        );
        assert_eq!(
            cargo_lock_root(&tmp.path().join("crates/a")),
            Some(canon(tmp.path()))
        );
    }

    #[test]
    fn a_package_the_ancestor_does_not_list_stands_alone() {
        let tmp = checkout();
        write(
            tmp.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"other\"]\n",
        );
        write(
            tmp.path(),
            "other/Cargo.toml",
            "[package]\nname = \"other\"\n",
        );
        write(tmp.path(), "n/Cargo.toml", "[package]\nname = \"n\"\n");
        let n = tmp.path().join("n");
        assert_eq!(cargo_workspace_root(&n), None);
        assert_eq!(cargo_lock_root(&n), Some(canon(&n)));
    }

    #[test]
    fn the_search_stops_at_the_checkout_root() {
        let outer = tempfile::tempdir().unwrap();
        write(
            outer.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"n\"]\n",
        );
        write(outer.path(), "n/Cargo.toml", "[package]\nname = \"n\"\n");
        std::fs::create_dir(outer.path().join("n/.git")).unwrap();
        let n = outer.path().join("n");
        assert_eq!(cargo_workspace_root(&n), None);
        assert_eq!(cargo_lock_root(&n), Some(canon(&n)));
        assert_eq!(cargo_search_bound(&n), canon(&n));
    }

    #[test]
    fn a_nested_exclude_hands_the_package_to_the_outer_workspace() {
        let tmp = checkout();
        write(
            tmp.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"mid/c\"]\n",
        );
        write(
            tmp.path(),
            "mid/Cargo.toml",
            "[workspace]\nexclude = [\"c\"]\n",
        );
        write(tmp.path(), "mid/c/Cargo.toml", "[package]\nname = \"c\"\n");
        assert_eq!(
            cargo_workspace_root(&tmp.path().join("mid/c")),
            Some(canon(tmp.path()))
        );
    }

    #[test]
    fn a_glob_member_under_exclude_is_no_member() {
        let tmp = checkout();
        write(
            tmp.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"crates/x\"]\n",
        );
        write(
            tmp.path(),
            "crates/a/Cargo.toml",
            "[package]\nname = \"a\"\n",
        );
        write(
            tmp.path(),
            "crates/x/Cargo.toml",
            "[package]\nname = \"x\"\n",
        );
        assert_eq!(
            cargo_workspace_members(tmp.path()).unwrap(),
            vec![canon(&tmp.path().join("crates/a"))]
        );
        assert_eq!(cargo_workspace_root(&tmp.path().join("crates/x")), None);
    }

    #[test]
    fn a_package_workspace_pointer_names_the_root_above() {
        let tmp = checkout();
        write(
            tmp.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"deep/p\"]\n",
        );
        write(
            tmp.path(),
            "deep/p/Cargo.toml",
            "[package]\nname = \"p\"\nworkspace = \"../..\"\n",
        );
        assert_eq!(
            cargo_workspace_root(&tmp.path().join("deep/p")),
            Some(canon(tmp.path()))
        );
    }

    #[test]
    fn an_ancestor_member_with_a_pointer_hands_on_its_root() {
        let tmp = checkout();
        write(
            tmp.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"group\", \"group/leaf\"]\n",
        );
        write(
            tmp.path(),
            "group/Cargo.toml",
            "[package]\nname = \"group\"\nworkspace = \"..\"\n",
        );
        write(
            tmp.path(),
            "group/leaf/Cargo.toml",
            "[package]\nname = \"leaf\"\n",
        );
        assert_eq!(
            cargo_workspace_root(&tmp.path().join("group/leaf")),
            Some(canon(tmp.path()))
        );
    }

    #[test]
    fn a_path_dependency_inside_the_root_is_a_member() {
        let tmp = checkout();
        write(
            tmp.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"app\"]\n[workspace.dependencies]\nshared = { path = \"libs/shared\" }\n",
        );
        write(
            tmp.path(),
            "app/Cargo.toml",
            "[package]\nname = \"app\"\n[dependencies]\nhelper = { path = \"../libs/helper\" }\nshared = { workspace = true }\n",
        );
        write(
            tmp.path(),
            "libs/helper/Cargo.toml",
            "[package]\nname = \"helper\"\n",
        );
        write(
            tmp.path(),
            "libs/shared/Cargo.toml",
            "[package]\nname = \"shared\"\n",
        );
        let members = cargo_workspace_members(tmp.path()).unwrap();
        assert_eq!(
            members,
            vec![
                canon(&tmp.path().join("app")),
                canon(&tmp.path().join("libs/helper")),
                canon(&tmp.path().join("libs/shared")),
            ]
        );
        assert_eq!(
            cargo_workspace_root(&tmp.path().join("libs/helper")),
            Some(canon(tmp.path()))
        );
    }

    #[test]
    fn a_config_directory_without_a_manifest_reads_the_one_above() {
        let tmp = checkout();
        write(
            tmp.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n",
        );
        write(
            tmp.path(),
            "crates/a/Cargo.toml",
            "[package]\nname = \"a\"\n",
        );
        assert_eq!(
            cargo_workspace_root(&tmp.path().join("crates")),
            Some(canon(tmp.path()))
        );
    }

    #[test]
    fn a_broken_member_manifest_is_an_error_naming_it() {
        let tmp = checkout();
        write(tmp.path(), "Cargo.toml", "[workspace]\nmembers = [\"a\"]\n");
        write(tmp.path(), "a/Cargo.toml", "[package\n");
        let err = cargo_workspace_members(tmp.path()).unwrap_err();
        assert!(format!("{err:#}").contains("failed to parse"), "{err:#}");
    }

    /// The layouts above where cargo answers, asked of cargo itself.
    #[test]
    fn the_resolver_agrees_with_cargo_locate_project() {
        let tmp = checkout();
        let root = tmp.path();
        write(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\", \"mid/c\", \"group\", \"group/leaf\"]\nexclude = [\"crates/x\"]\nresolver = \"2\"\n",
        );
        for (rel, extra) in [
            ("crates/a", ""),
            ("mid/c", ""),
            ("group", "workspace = \"..\"\n"),
            ("group/leaf", ""),
            ("crates/x", ""),
        ] {
            let name = rel.rsplit('/').next().unwrap();
            write(
                root,
                &format!("{rel}/Cargo.toml"),
                &format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{extra}"
                ),
            );
            write(root, &format!("{rel}/src/lib.rs"), "");
        }
        write(root, "mid/Cargo.toml", "[workspace]\nexclude = [\"c\"]\n");
        write(
            root,
            "crates/x/Cargo.toml",
            "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
        );
        for rel in ["crates/a", "mid/c", "group", "group/leaf", "crates/x"] {
            let dir = root.join(rel);
            let out = std::process::Command::new(env!("CARGO"))
                .args([
                    "locate-project",
                    "--workspace",
                    "--message-format",
                    "plain",
                    "--offline",
                ])
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{rel}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let cargo_says = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
            let cargo_root = canon(cargo_says.parent().unwrap());
            assert_eq!(cargo_lock_root(&dir), Some(cargo_root), "{rel}");
        }
    }

    /// The shape a body that finds a Cargo workspace by itself is written in,
    /// or `None`.
    fn discovery_shape(code: &str) -> Option<&'static str> {
        let flat: String = code.split_whitespace().collect();
        let reads_a_list = ["\"members\"", "\"exclude\"", "\"default-members\""]
            .iter()
            .any(|key| flat.contains(key));
        if reads_a_list && flat.contains("\"workspace\"") {
            return Some("reads a [workspace] member list");
        }
        let climbs = flat.contains(".ancestors()")
            || ((flat.contains("loop{") || flat.contains("whileletSome("))
                && flat.contains(".parent()"));
        if flat.contains("\"Cargo.toml\"") && climbs {
            return Some("climbs the directories for a Cargo.toml");
        }
        let mut rest = flat.as_str();
        while let Some(at) = rest.find("get(\"workspace\")") {
            let tail = &rest[at..];
            let window = &tail[..tail.find(';').unwrap_or(tail.len()).min(80)];
            if window.contains(".is_some()") || window.contains(".is_none()") {
                return Some("tests a manifest for a [workspace] table");
            }
            rest = &tail[1..];
        }
        None
    }

    /// Bodies that ask a manifest about `workspace` for something other
    /// than finding the workspace, keyed by file and function.
    const NOT_DISCOVERY: &[(&str, &str, &str)] = &[
        (
            "crates/cli/src/commands/bump/cargo_edit.rs",
            "fn parse_member_manifest",
            "reads whether one dependency entry inherits `workspace = true`",
        ),
        (
            "crates/stage-build/src/version_sync.rs",
            "fn sync_version",
            "reads whether `package.version` inherits `version.workspace = true`",
        ),
    ];

    #[test]
    fn every_cargo_workspace_discovery_goes_through_the_one_resolver() {
        use crate::test_helpers::test_sources::{production_corpus, without_comments};
        let mut found = Vec::new();
        let mut used = vec![false; NOT_DISCOVERY.len()];
        for source in production_corpus() {
            let path = source.path.display().to_string().replace('\\', "/");
            if path.ends_with("crates/core/src/config/cargo_workspace.rs") {
                continue;
            }
            for body in &source.bodies {
                let code = without_comments(body);
                let Some(shape) = discovery_shape(&code) else {
                    continue;
                };
                let allowed = NOT_DISCOVERY.iter().position(|(file, func, _)| {
                    path.ends_with(file) && code.lines().next().is_some_and(|l| l.contains(func))
                });
                match allowed {
                    Some(i) => used[i] = true,
                    None => {
                        let head = code.lines().next().unwrap_or("").trim().to_string();
                        found.push(format!("{path}: {head} ({shape})"));
                    }
                }
            }
        }
        assert!(
            found.is_empty(),
            "these find a Cargo workspace without anodizer_core::config::cargo_workspace \
             (use cargo_workspace_root, cargo_lock_root, cargo_workspace_members or \
             workspace_table):\n{}",
            found.join("\n")
        );
        let stale: Vec<_> = NOT_DISCOVERY
            .iter()
            .zip(&used)
            .filter(|(_, used)| !**used)
            .map(|((file, func, _), _)| format!("{file}: {func}"))
            .collect();
        assert!(
            stale.is_empty(),
            "NOT_DISCOVERY entries match nothing: {stale:?}"
        );
    }

    #[test]
    fn a_hand_written_workspace_discovery_is_found_in_every_shape() {
        let found = [
            "fn a() { let m = doc[\"workspace\"][\"members\"].as_array(); }",
            "fn a() { let x = ws.get(\"workspace\").and_then(|w| w.get(\"exclude\")); }",
            "fn a(d: &Path) { for dir in d.ancestors() { dir.join(\"Cargo.toml\"); } }",
            "fn a(mut d: &Path) { loop { d.join(\"Cargo.toml\"); d = d.parent().unwrap(); } }",
            "fn a(mut d: Option<&Path>) { while let Some(x) = d { x.join(\"Cargo.toml\"); d = x.parent(); } }",
            "fn a(doc: &Value) -> bool { doc.get(\"workspace\")\n    .is_some() }",
            "fn a(doc: &Value) -> bool { doc.get(\"workspace\").and_then(Value::as_table).is_none() }",
        ];
        for code in found {
            assert!(discovery_shape(code).is_some(), "not found: {code}");
        }
        let clean = [
            "fn a() { let m = cfg.members.len(); }",
            "fn a(p: &Path) -> PathBuf { p.join(\"Cargo.toml\").parent().unwrap().into() }",
            "fn a(doc: &Value) { let v = doc.get(\"workspace\"); let ok = other.is_some(); }",
            "fn a() { compile_filter_patterns(exclude, \"exclude\", log); }",
        ];
        for code in clean {
            assert_eq!(discovery_shape(code), None, "found in clean code: {code}");
        }
    }
}
