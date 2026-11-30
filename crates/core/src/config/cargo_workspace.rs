//! Find the Cargo workspace a package belongs to, by asking cargo.
//!
//! This module is the one reader of a workspace's `[workspace]` table, its
//! `members` and `exclude` lists, and the upward search for a `Cargo.toml`.
//! The release, `tag`, `bump`, `check config`, the build stage and the cargo
//! publisher all ask it, so they agree with cargo on which workspace a crate
//! belongs to, which `[workspace.package]` it inherits, and which `Cargo.lock`
//! a version writeback refreshes.
//!
//! cargo answers: [`cargo_workspace`] runs `cargo metadata --no-deps
//! --offline --format-version 1 --manifest-path <manifest>` for the nearest
//! `Cargo.toml` and reads its `workspace_root` and its packages. A layout
//! cargo refuses is an error that quotes cargo's own message. cargo's search
//! has no git bound: it climbs to the filesystem root (or `CARGO_HOME`), so a
//! workspace above the repository that lists the package is the package's
//! workspace. Only when no `cargo` is on `PATH` does the module read the
//! manifests itself, the same way.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow};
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

/// The Cargo workspace cargo reads for the package (or virtual workspace)
/// whose manifest is the nearest one at or above a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoWorkspace {
    /// The directory of the manifest cargo was pointed at: the nearest one
    /// at or above the directory asked about.
    pub manifest_dir: PathBuf,
    /// The workspace root (`workspace_root`): where cargo writes the
    /// `Cargo.lock` and reads `[workspace.package]`. A package that stands
    /// alone is its own root.
    pub root: PathBuf,
    /// The directory of every workspace member, sorted.
    pub members: Vec<PathBuf>,
}

impl CargoWorkspace {
    /// `true` when the package belongs to no workspace: cargo's root is the
    /// package's own directory and its manifest declares no `[workspace]`.
    pub fn stands_alone(&self) -> bool {
        self.root == self.manifest_dir && workspace_table(&self.root).is_none()
    }
}

/// The Cargo workspace of the package at `dir`, as cargo reads it, or
/// `Ok(None)` when there is no `Cargo.toml` at or above `dir`.
///
/// A directory with no `Cargo.toml` of its own (a config directory below its
/// workspace, `crates/.anodizer.yaml`) is read from the nearest manifest
/// above it, as cargo reads it when run there.
///
/// A layout cargo refuses (a package an ancestor `[workspace]` neither lists
/// nor excludes, a `package.workspace` naming no workspace, a member manifest
/// that does not load) is an error naming the manifest and the command, with
/// cargo's own message after it. With no `cargo` on `PATH` the manifests are
/// read here, the same way.
pub fn cargo_workspace(dir: &Path) -> Result<Option<CargoWorkspace>> {
    let Some(dir) = absolute(dir) else {
        return Ok(None);
    };
    let Some(manifest_dir) = nearest_manifest_dir(&dir) else {
        return Ok(None);
    };
    let manifest = manifest_dir.join("Cargo.toml");
    match crate::cargo_lock::cargo_metadata_no_deps(&manifest)? {
        crate::cargo_lock::CargoMetadata::Read(json) => {
            read_metadata(&json, &manifest).map(|(root, members)| {
                Some(CargoWorkspace {
                    manifest_dir,
                    root,
                    members,
                })
            })
        }
        crate::cargo_lock::CargoMetadata::Refused(message) => {
            Err(cargo_refusal(&manifest, &message))
        }
        crate::cargo_lock::CargoMetadata::NoCargo => read_by_hand(&manifest_dir).map(Some),
    }
}

/// The error for a layout cargo refuses: one line naming the manifest and
/// the command, then cargo's message as cargo printed it.
fn cargo_refusal(manifest: &Path, message: &str) -> anyhow::Error {
    anyhow!(
        "cargo cannot read the Cargo workspace of {} (`{}`):\n{}",
        crate::path_util::display_resolved(manifest),
        crate::cargo_lock::cargo_metadata_command(manifest),
        message
    )
}

/// The `workspace_root` and the member directories of a `cargo metadata`
/// document.
fn read_metadata(json: &[u8], manifest: &Path) -> Result<(PathBuf, Vec<PathBuf>)> {
    let doc: serde_json::Value = serde_json::from_slice(json).with_context(|| {
        format!(
            "read the output of `{}`",
            crate::cargo_lock::cargo_metadata_command(manifest)
        )
    })?;
    let root = doc
        .get("workspace_root")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            anyhow!(
                "`{}` printed no workspace_root",
                crate::cargo_lock::cargo_metadata_command(manifest)
            )
        })?;
    let mut members: Vec<PathBuf> = doc
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| p.get("manifest_path")?.as_str())
        .filter_map(|m| Path::new(m).parent().map(canonical))
        .collect();
    members.sort();
    members.dedup();
    Ok((canonical(Path::new(root)), members))
}

/// The directory of the Cargo workspace the package at `dir` belongs to, as
/// cargo reads it ([`cargo_workspace`]), or `None` when the package stands
/// alone, there is no manifest, or cargo refuses the layout.
///
/// `tag`, `bump`, `check config` and `release` stop on a layout cargo refuses
/// ([`check_cargo_layout`]) before they read this.
///
/// ```
/// # let tmp = tempfile::tempdir().unwrap();
/// # let root = tmp.path();
/// std::fs::create_dir_all(root.join("crates/a/src")).unwrap();
/// std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
/// std::fs::write(root.join("crates/a/Cargo.toml"), "[package]\nname = \"a\"\nversion = \"1.0.0\"\n").unwrap();
/// std::fs::write(root.join("crates/a/src/lib.rs"), "").unwrap();
/// let found = anodizer_core::config::cargo_workspace_root(&root.join("crates/a")).unwrap();
/// assert_eq!(found, anodizer_core::path_util::canonicalize(root).unwrap());
/// ```
pub fn cargo_workspace_root(dir: &Path) -> Option<PathBuf> {
    cargo_workspace(dir)
        .ok()
        .flatten()
        .filter(|ws| !ws.stands_alone())
        .map(|ws| ws.root)
}

/// `Ok(())` when cargo reads the Cargo workspace of the package at `dir`
/// (or there is no manifest at or above it); the refusal
/// ([`cargo_workspace`]) otherwise. A command that writes a manifest or a
/// lockfile asks this first, so a layout cargo refuses stops it before any
/// write.
pub fn check_cargo_layout(dir: &Path) -> Result<()> {
    cargo_workspace(dir).map(|_| ())
}

/// The nearest directory at or above `dir` holding a `Cargo.toml`: the
/// package or workspace manifest cargo reads first when run from `dir`.
///
/// ```
/// # let tmp = tempfile::tempdir().unwrap();
/// std::fs::create_dir_all(tmp.path().join("sub")).unwrap();
/// std::fs::write(tmp.path().join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
/// let found = anodizer_core::config::cargo_manifest_dir(&tmp.path().join("sub")).unwrap();
/// assert_eq!(found, anodizer_core::path_util::canonicalize(tmp.path()).unwrap());
/// ```
pub fn cargo_manifest_dir(dir: &Path) -> Option<PathBuf> {
    nearest_manifest_dir(&absolute(dir)?)
}

/// The directory whose `Cargo.lock` cargo writes for the package at `dir`:
/// the root of its workspace ([`cargo_workspace`]), which is the package's
/// own directory when it stands alone. `None` when there is no manifest or
/// cargo refuses the layout.
pub fn cargo_lock_root(dir: &Path) -> Option<PathBuf> {
    cargo_workspace(dir).ok().flatten().map(|ws| ws.root)
}

/// The root of the git checkout holding `dir` (the nearest directory at or
/// above it holding `.git`), or the filesystem root outside a checkout.
pub fn checkout_root(dir: &Path) -> PathBuf {
    let dir = absolute(dir).unwrap_or_else(|| dir.to_path_buf());
    dir.ancestors()
        .find(|a| a.join(".git").exists())
        .or_else(|| dir.ancestors().last())
        .unwrap_or(&dir)
        .to_path_buf()
}

/// The directory of every member of the workspace rooted at `root`, sorted,
/// as cargo lists them ([`cargo_workspace`]). A package at `root` that is a
/// member of a workspace above it, or stands alone, is a workspace of one.
///
/// A layout cargo refuses is the error [`cargo_workspace`] returns.
pub fn cargo_workspace_members(root: &Path) -> Result<Vec<PathBuf>> {
    let root = absolute(root).unwrap_or_else(|| root.to_path_buf());
    let Some(ws) = cargo_workspace(&root)? else {
        return Ok(Vec::new());
    };
    if ws.root == root {
        return Ok(ws.members);
    }
    let alone = read_manifest(&root).is_some_and(|doc| doc.get("package").is_some());
    Ok(alone.then_some(root).into_iter().collect())
}

/// [`cargo_workspace`] with no `cargo` on `PATH`: the manifests read by
/// hand, the way cargo reads them.
///
/// - A manifest that declares `[workspace]` itself is its own root.
/// - A `package.workspace = "<path>"` key names the root, relative to the
///   package.
/// - Otherwise the nearest ancestor that declares `[workspace]` and does not
///   exclude the package (an `exclude` entry holds it and no `members` entry
///   does), or an ancestor member whose `package.workspace` names a root.
///
/// The search climbs to the filesystem root, stopping at `CARGO_HOME` as
/// cargo does. A root whose members (globs expanded, path dependencies
/// followed, `exclude` taken out) do not list the package, a pointer to a
/// manifest that declares no `[workspace]`, and an ancestor manifest that
/// does not parse are refused, as cargo refuses them. A `members` entry is
/// matched by the path as written and the package by its canonical path, so
/// a member reached through a symlink (`crates/*` holding a link to
/// `real/a`) is refused too.
fn read_by_hand(package_dir: &Path) -> Result<CargoWorkspace> {
    let manifest = package_dir.join("Cargo.toml");
    let own = parse_manifest(&manifest)?;
    let found = if own.get("workspace").is_some_and(Value::is_table) {
        Some(package_dir.to_path_buf())
    } else if let Some(root) = pointer_root(package_dir, &own) {
        Some(root)
    } else {
        ancestor_root(package_dir, &manifest)?
    };
    let Some(root) = found else {
        return Ok(CargoWorkspace {
            manifest_dir: package_dir.to_path_buf(),
            root: package_dir.to_path_buf(),
            members: vec![package_dir.to_path_buf()],
        });
    };
    if workspace_table(&root).is_none() {
        return Err(hand_refusal(
            &manifest,
            &format!(
                "root of a workspace inferred but wasn't a root: {}",
                crate::path_util::display_path(&root.join("Cargo.toml"))
            ),
        ));
    }
    let members = members_by_hand(&root)?;
    for member in &members {
        let own_root = if workspace_table(member).is_some() {
            Some(member.clone())
        } else {
            let doc = parse_manifest(&member.join("Cargo.toml"))?;
            match pointer_root(member, &doc) {
                Some(root) => Some(root),
                None => ancestor_root(member, &member.join("Cargo.toml"))?,
            }
        };
        if own_root.as_deref() != Some(root.as_path()) {
            return Err(hand_refusal(
                &manifest,
                &format!(
                    "package `{}` is a member of the wrong workspace: expected {}",
                    crate::path_util::display_path(&member.join("Cargo.toml")),
                    crate::path_util::display_path(&root.join("Cargo.toml"))
                ),
            ));
        }
    }
    if root != package_dir && !members.iter().any(|m| m == package_dir) {
        return Err(hand_refusal(
            &manifest,
            &format!(
                "current package believes it's in a workspace when it's not: \
                 current: {}, workspace: {}",
                crate::path_util::display_path(&manifest),
                crate::path_util::display_path(&root.join("Cargo.toml"))
            ),
        ));
    }
    Ok(CargoWorkspace {
        manifest_dir: package_dir.to_path_buf(),
        root,
        members,
    })
}

/// The refusal [`read_by_hand`] makes, worded as cargo words it.
fn hand_refusal(manifest: &Path, message: &str) -> anyhow::Error {
    anyhow!(
        "cargo cannot read the Cargo workspace of {} (no cargo on PATH, read by hand):\nerror: {}",
        crate::path_util::display_path(manifest),
        message
    )
}

/// The workspace root an ancestor of `package_dir` names, or `None`.
fn ancestor_root(package_dir: &Path, manifest: &Path) -> Result<Option<PathBuf>> {
    let cargo_home = cargo_home();
    for ancestor in package_dir.ancestors().skip(1) {
        if cargo_home.as_deref() == Some(ancestor) {
            break;
        }
        if !ancestor.join("Cargo.toml").is_file() {
            continue;
        }
        let doc = parse_manifest(&ancestor.join("Cargo.toml"))?;
        match doc.get("workspace").and_then(Value::as_table) {
            Some(ws) if excludes(ancestor, &parse_workspace_table(ws), manifest) => continue,
            Some(_) => return Ok(Some(ancestor.to_path_buf())),
            None => {
                if let Some(root) = pointer_root(ancestor, &doc) {
                    return Ok(Some(root));
                }
            }
        }
    }
    Ok(None)
}

fn cargo_home() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
            Some(PathBuf::from(home).join(".cargo"))
        })
        .map(|p| canonical(&p))
}

/// The members of the workspace rooted at `root`, read by hand: each
/// `members` entry (globs expanded to the directories that hold a
/// `Cargo.toml`), the root package, and the path dependencies of each member
/// inside the root, with the `exclude` entries taken out. A missing explicit
/// member, a member manifest that cannot be read or parsed, and a glob that
/// does not compile are errors naming the file.
fn members_by_hand(root: &Path) -> Result<Vec<PathBuf>> {
    let manifest = root.join("Cargo.toml");
    let doc = parse_manifest(&manifest)?;
    let table = doc
        .get("workspace")
        .and_then(Value::as_table)
        .map(parse_workspace_table)
        .unwrap_or_default();
    let mut walk = MemberWalk {
        root,
        table: &table,
        workspace_deps: workspace_dependency_paths(root, &doc),
        found: BTreeSet::new(),
    };
    for entry in table.members.iter().flatten() {
        for dir in expand_members_entry(root, entry)? {
            walk.visit(&dir, false)?;
        }
    }
    if doc.get("package").is_some() {
        walk.visit(root, false)?;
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
        // cargo keeps a `members` entry as written, `.` and `..` resolved by
        // text, and compares it with the package's canonical path, so a
        // member reached through a symlink is never the package.
        let dir = if is_path_dep {
            absolute(dir).unwrap_or_else(|| dir.to_path_buf())
        } else {
            crate::path_util::lexically_normal(dir)
        };
        let manifest = dir.join("Cargo.toml");
        if self.found.contains(&dir) {
            return Ok(());
        }
        if is_path_dep
            && (!manifest.is_file()
                || !dir.starts_with(self.root)
                || workspace_table(&dir).is_some())
        {
            return Ok(());
        }
        if excludes(self.root, self.table, &manifest) {
            return Ok(());
        }
        let doc = parse_manifest(&manifest).with_context(|| {
            format!(
                "failed to load manifest for workspace member {}",
                crate::path_util::display_path(&dir)
            )
        })?;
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
    Some(normalize(&dir.join(named)))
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

/// The nearest directory at or above `dir` holding a `Cargo.toml`, up to
/// the filesystem root, as cargo's own search goes.
fn nearest_manifest_dir(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|a| a.join("Cargo.toml").is_file())
        .map(Path::to_path_buf)
}

fn absolute(dir: &Path) -> Option<PathBuf> {
    crate::path_util::canonicalize(dir)
        .or_else(|_| std::path::absolute(dir))
        .ok()
}

fn canonical(path: &Path) -> PathBuf {
    crate::path_util::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `path` with its `.` and `..` components resolved by text, as cargo's
/// `normalize_path` does, and canonicalized when it exists.
fn normalize(path: &Path) -> PathBuf {
    crate::path_util::canonicalize(path)
        .unwrap_or_else(|_| crate::path_util::lexically_normal(path))
}

fn read_manifest(dir: &Path) -> Option<Value> {
    let content = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    toml::from_str::<Value>(&content).ok()
}

fn parse_manifest(manifest: &Path) -> Result<Value> {
    let content = std::fs::read_to_string(manifest).with_context(|| {
        format!(
            "failed to read {}",
            crate::path_util::display_path(manifest)
        )
    })?;
    toml::from_str::<Value>(&content).with_context(|| {
        format!(
            "failed to parse {}",
            crate::path_util::display_path(manifest)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// A package cargo loads: a name, a version, an edition and a target.
    fn pkg(root: &Path, rel: &str, extra: &str) {
        let name = Path::new(rel).file_name().map_or("root".to_string(), |n| {
            n.to_string_lossy().replace('.', "_")
        });
        write(
            root,
            &format!("{rel}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"1.0.0\"\nedition = \"2021\"\n{extra}"
            ),
        );
        write(root, &format!("{rel}/src/lib.rs"), "");
    }

    fn git_init(dir: &Path) {
        std::fs::create_dir_all(dir.join(".git")).unwrap();
    }

    fn canon(p: &Path) -> PathBuf {
        crate::path_util::canonicalize(p).unwrap()
    }

    /// `Some(root)` for the workspace root `cargo metadata` prints when run in
    /// `dir`, `None` when cargo refuses the layout.
    fn cargo_metadata_root(dir: &Path) -> Option<PathBuf> {
        let out = std::process::Command::new(env!("CARGO"))
            .args([
                "metadata",
                "--no-deps",
                "--format-version",
                "1",
                "--offline",
            ])
            .current_dir(dir)
            .output()
            .unwrap();
        if !out.status.success() {
            return None;
        }
        let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        Some(canon(Path::new(doc["workspace_root"].as_str().unwrap())))
    }

    /// The reviewer's layout matrix, each with the directory cargo is asked
    /// about and the workspace root cargo answers (relative to the layout),
    /// `None` where cargo refuses.
    fn layout_matrix(m: &Path) -> Vec<(&'static str, PathBuf, Option<PathBuf>)> {
        let ws = |dir: &str, text: &str| write(m, &format!("{dir}/Cargo.toml"), text);
        let mut rows = Vec::new();
        let mut row = |name: &'static str, q: &str, root: Option<&str>| {
            rows.push((name, m.join(q), root.map(|r| m.join(r))));
        };
        git_init(&m.join("L1"));
        pkg(m, "L1", "");
        row("L1 plain package", "L1", Some("L1"));
        git_init(&m.join("L2"));
        ws(
            "L2",
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
        );
        pkg(m, "L2/crates/a", "");
        row("L2 glob member", "L2/crates/a", Some("L2"));
        git_init(&m.join("L3"));
        ws(
            "L3",
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"crates/x\"]\nresolver = \"2\"\n",
        );
        pkg(m, "L3/crates/a", "");
        pkg(m, "L3/crates/x", "");
        row("L3 glob excluded", "L3/crates/x", Some("L3/crates/x"));
        git_init(&m.join("L4"));
        ws(
            "L4",
            "[workspace]\nmembers = [\"mid/c\"]\nresolver = \"2\"\n",
        );
        ws("L4/mid", "[workspace]\n");
        pkg(m, "L4/mid/c", "");
        row("L4 nested workspace, no exclude", "L4/mid/c", None);
        git_init(&m.join("L4b"));
        ws(
            "L4b",
            "[workspace]\nmembers = [\"mid/c\"]\nresolver = \"2\"\n",
        );
        ws("L4b/mid", "[workspace]\nexclude = [\"c\"]\n");
        pkg(m, "L4b/mid/c", "");
        row("L4b nested workspace excludes it", "L4b/mid/c", Some("L4b"));
        git_init(&m.join("L4c"));
        ws(
            "L4c",
            "[workspace]\nmembers = [\"mid/c\"]\nresolver = \"2\"\n",
        );
        ws(
            "L4c/mid",
            "[workspace]\nmembers = [\"c\"]\nresolver = \"2\"\n",
        );
        pkg(m, "L4c/mid/c", "");
        row(
            "L4c nested workspace lists it",
            "L4c/mid/c",
            Some("L4c/mid"),
        );
        git_init(&m.join("L5"));
        ws(
            "L5",
            "[workspace]\nmembers = [\"deep/p\"]\nresolver = \"2\"\n",
        );
        pkg(m, "L5/deep/p", "workspace = \"../..\"\n");
        row("L5 pointer up", "L5/deep/p", Some("L5"));
        git_init(&m.join("L6"));
        pkg(m, "L6", "");
        pkg(m, "L6/deep/p", "workspace = \"../..\"\n");
        row("L6 pointer to a package", "L6/deep/p", None);
        git_init(&m.join("L6b"));
        ws(
            "L6b",
            "[workspace]\nmembers = [\"other\"]\nresolver = \"2\"\n",
        );
        pkg(m, "L6b/other", "");
        pkg(m, "L6b/deep/p", "workspace = \"../..\"\n");
        row(
            "L6b pointer to a workspace not listing it",
            "L6b/deep/p",
            None,
        );
        git_init(&m.join("L7"));
        ws("L7", "[workspace]\nmembers = [\"a\"]\nresolver = \"2\"\n");
        pkg(m, "L7/a", "");
        row("L7 virtual root", "L7", Some("L7"));
        git_init(&m.join("L8"));
        ws(
            "L8",
            "[workspace]\nmembers = [\"group/leaf\"]\nresolver = \"2\"\n",
        );
        pkg(m, "L8/group", "");
        pkg(m, "L8/group/leaf", "");
        row("L8 member below a non-member", "L8/group/leaf", Some("L8"));
        ws(
            "L9",
            "[workspace]\nmembers = [\"repo\"]\nresolver = \"2\"\n",
        );
        git_init(&m.join("L9/repo"));
        pkg(m, "L9/repo", "");
        row("L9 workspace above the repository", "L9/repo", Some("L9"));
        git_init(&m.join("L9b"));
        ws(
            "L9b",
            "[workspace]\nmembers = [\"sub\"]\nresolver = \"2\"\n",
        );
        write(m, "L9b/sub/.git", "gitdir: ../.git/modules/sub\n");
        pkg(m, "L9b/sub", "");
        row("L9b submodule member", "L9b/sub", Some("L9b"));
        git_init(&m.join("L10"));
        ws(
            "L10/ws",
            "[workspace]\nmembers = [\"../ext\"]\nresolver = \"2\"\n",
        );
        pkg(m, "L10/ext", "");
        row(
            "L10 member outside the root, asked from it",
            "L10/ext",
            Some("L10/ext"),
        );
        row(
            "L10 member outside the root, asked from the root",
            "L10/ws",
            None,
        );
        git_init(&m.join("L11"));
        ws(
            "L11",
            "[workspace]\nmembers = [\"a\", \"b\"]\ndefault-members = [\"a\"]\nresolver = \"2\"\n",
        );
        pkg(m, "L11/a", "");
        pkg(m, "L11/b", "");
        row("L11 default-members", "L11/b", Some("L11"));
        #[cfg(unix)]
        {
            git_init(&m.join("L12"));
            ws(
                "L12",
                "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
            );
            pkg(m, "L12/real/a", "");
            std::fs::create_dir_all(m.join("L12/crates")).unwrap();
            std::os::unix::fs::symlink("../real/a", m.join("L12/crates/a")).unwrap();
            row("L12 symlinked glob member", "L12/crates/a", None);
            git_init(&m.join("L12b"));
            ws(
                "L12b",
                "[workspace]\nmembers = [\"crates/a\"]\nresolver = \"2\"\n",
            );
            pkg(m, "L12b/crates/a", "");
            std::os::unix::fs::symlink("crates/a", m.join("L12b/alias")).unwrap();
            row("L12b asked through a symlink", "L12b/alias", Some("L12b"));
        }
        git_init(&m.join("L13"));
        write(m, "L13/Cargo.toml", "[workspace\nbroken");
        pkg(m, "L13/n", "");
        row("L13 unparseable ancestor", "L13/n", None);
        git_init(&m.join("L14"));
        pkg(m, "L14", "");
        std::fs::create_dir_all(m.join("L14/sub")).unwrap();
        row(
            "L14 config directory below a package",
            "L14/sub",
            Some("L14"),
        );
        git_init(&m.join("L15"));
        ws(
            "L15",
            "[workspace]\nmembers = [\"crates/**\"]\nresolver = \"2\"\n",
        );
        pkg(m, "L15/crates/g/a", "");
        row(
            "L15 a ** glob reaching a directory with no manifest",
            "L15/crates/g/a",
            None,
        );
        git_init(&m.join("L16"));
        ws(
            "L16",
            "[workspace]\nmembers = [\"crates/a\"]\nresolver = \"2\"\n",
        );
        pkg(m, "L16/crates/a", "");
        pkg(m, "L16/crates/a/inner", "");
        row(
            "L16 unlisted package below a member",
            "L16/crates/a/inner",
            None,
        );
        git_init(&m.join("L17"));
        ws(
            "L17",
            "[workspace]\nmembers = [\"crates/a\", \"missing\"]\nresolver = \"2\"\n",
        );
        pkg(m, "L17/crates/a", "");
        pkg(m, "L17/crates/b", "");
        row("L17 a missing explicit member", "L17/crates/b", None);
        git_init(&m.join("L18"));
        ws(
            "L18",
            "[workspace]\nmembers = [\"crates/a\"]\nexclude = [\"crates\"]\nresolver = \"2\"\n",
        );
        pkg(m, "L18/crates/a", "");
        pkg(m, "L18/crates/b", "");
        row(
            "L18 a member under an excluded directory",
            "L18/crates/a",
            Some("L18"),
        );
        row(
            "L18 a package under an excluded directory",
            "L18/crates/b",
            Some("L18/crates/b"),
        );
        git_init(&m.join("L19"));
        pkg(m, "L19", "[workspace]\n");
        pkg(m, "L19/n", "");
        row(
            "L19 a root package whose workspace lists no member",
            "L19/n",
            None,
        );
        git_init(&m.join("L20"));
        pkg(
            m,
            "L20",
            "[workspace]\n[dependencies]\nn = { path = \"n\" }\n",
        );
        pkg(m, "L20/n", "");
        row(
            "L20 a path dependency of the root package",
            "L20/n",
            Some("L20"),
        );
        rows
    }

    /// Every layout of the matrix, asked of `cargo metadata` run in the
    /// directory: the resolver answers the same root or refuses where cargo
    /// refuses, and so does the hand reading used when no cargo is on `PATH`.
    #[test]
    fn the_resolver_agrees_with_cargo_metadata_over_the_layout_matrix() {
        let tmp = tempfile::tempdir().unwrap();
        let m = canon(tmp.path());
        let mut wrong = Vec::new();
        for (name, q, expected) in layout_matrix(&m) {
            let expected = expected.map(|p| canon(&p));
            let cargo = cargo_metadata_root(&q);
            if cargo != expected {
                wrong.push(format!(
                    "{name}: the fixture expects {expected:?}, cargo answers {cargo:?}"
                ));
            }
            let resolver = cargo_workspace(&q);
            let answered = resolver
                .as_ref()
                .ok()
                .map(|ws| ws.as_ref().unwrap().root.clone());
            if answered != cargo {
                wrong.push(format!(
                    "{name}: cargo answers {cargo:?}, the resolver {resolver:?}"
                ));
            }
            if let Err(e) = &resolver {
                let text = format!("{e:#}");
                if !text.contains(
                    "cargo metadata --no-deps --offline --format-version 1 --manifest-path",
                ) || !text.contains("error:")
                {
                    wrong.push(format!(
                        "{name}: the refusal names no command or no cargo message: {text}"
                    ));
                }
            }
            let by_hand = read_by_hand(&cargo_manifest_dir(&q).unwrap())
                .ok()
                .map(|ws| ws.root);
            if by_hand != cargo {
                wrong.push(format!(
                    "{name}: cargo answers {cargo:?}, the hand reading {by_hand:?}"
                ));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn a_refused_layout_is_an_error_with_cargos_own_message() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"other\"]\nresolver = \"2\"\n",
        );
        pkg(root, "other", "");
        pkg(root, "n", "");
        let err = cargo_workspace(&root.join("n")).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.starts_with("cargo cannot read the Cargo workspace of "),
            "{text}"
        );
        assert!(
            text.contains("believes it's in a workspace when it's not"),
            "{text}"
        );
        assert!(check_cargo_layout(&root.join("n")).is_err());
        assert_eq!(cargo_workspace_root(&root.join("n")), None);
        assert_eq!(cargo_lock_root(&root.join("n")), None);
    }

    #[test]
    fn a_package_listed_by_a_glob_belongs_to_the_ancestor_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
        );
        pkg(tmp.path(), "crates/a", "");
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
    fn a_package_alone_has_no_workspace_root_and_locks_beside_itself() {
        let tmp = tempfile::tempdir().unwrap();
        pkg(tmp.path(), "n", "");
        let n = tmp.path().join("n");
        assert_eq!(cargo_workspace_root(&n), None);
        assert_eq!(cargo_lock_root(&n), Some(canon(&n)));
        assert_eq!(cargo_workspace_members(&n).unwrap(), vec![canon(&n)]);
    }

    #[test]
    fn the_search_climbs_past_the_checkout_root() {
        let outer = tempfile::tempdir().unwrap();
        write(
            outer.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"n\"]\nresolver = \"2\"\n",
        );
        pkg(outer.path(), "n", "");
        git_init(&outer.path().join("n"));
        let n = outer.path().join("n");
        assert_eq!(cargo_workspace_root(&n), Some(canon(outer.path())));
        assert_eq!(checkout_root(&n), canon(&n));
    }

    #[test]
    fn a_glob_member_under_exclude_is_no_member() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"crates/x\"]\nresolver = \"2\"\n",
        );
        pkg(tmp.path(), "crates/a", "");
        pkg(tmp.path(), "crates/x", "");
        assert_eq!(
            cargo_workspace_members(tmp.path()).unwrap(),
            vec![canon(&tmp.path().join("crates/a"))]
        );
        assert_eq!(cargo_workspace_root(&tmp.path().join("crates/x")), None);
    }

    #[test]
    fn a_path_dependency_inside_the_root_is_a_member() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n[workspace.dependencies]\nshared = { path = \"libs/shared\" }\n",
        );
        pkg(
            tmp.path(),
            "app",
            "[dependencies]\nhelper = { path = \"../libs/helper\" }\nshared = { workspace = true }\n",
        );
        pkg(tmp.path(), "libs/helper", "");
        pkg(tmp.path(), "libs/shared", "");
        let expected = vec![
            canon(&tmp.path().join("app")),
            canon(&tmp.path().join("libs/helper")),
            canon(&tmp.path().join("libs/shared")),
        ];
        assert_eq!(cargo_workspace_members(tmp.path()).unwrap(), expected);
        assert_eq!(members_by_hand(&canon(tmp.path())).unwrap(), expected);
        assert_eq!(
            cargo_workspace_root(&tmp.path().join("libs/helper")),
            Some(canon(tmp.path()))
        );
    }

    #[test]
    fn a_broken_member_manifest_is_an_error_naming_it() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"a\"]\nresolver = \"2\"\n",
        );
        write(tmp.path(), "a/Cargo.toml", "[package\n");
        let err = cargo_workspace_members(tmp.path()).unwrap_err();
        let named = Path::new("a").join("Cargo.toml");
        assert!(
            format!("{err:#}").contains(&named.display().to_string()),
            "{err:#}"
        );
        let err = members_by_hand(&canon(tmp.path())).unwrap_err();
        assert!(format!("{err:#}").contains("failed to parse"), "{err:#}");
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
            let before = &rest[..at];
            let lead = &before[before.len().saturating_sub(24)..];
            let probes = [".is_some()", ".is_none()", ".is_some_and(", ".is_none_or("]
                .iter()
                .any(|probe| window.contains(probe));
            let receiver_start =
                lead.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_' || c == '.');
            if probes || lead.contains("matches!(") || receiver_start.ends_with("letSome(_)=") {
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
            "crates/core/src/config/workspace_deps.rs",
            "pub fn extract_workspace_deps(",
            "reads whether a dependency entry inherits `workspace = true`",
        ),
        (
            "crates/core/src/config/workspace_deps.rs",
            "fn extract_publishable_dev_deps(",
            "reads whether a dev-dependency entry inherits `workspace = true`",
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
            "fn a(doc: &Value) -> bool { doc.get(\"workspace\").is_some_and(Value::is_table) }",
            "fn a(doc: &Value) -> bool { doc.get(\"workspace\").is_none_or(|w| !w.is_table()) }",
            "fn a(doc: &Value) -> bool { matches!(doc.get(\"workspace\"), Some(Value::Table(_))) }",
            "fn a(doc: &Value) -> bool { if let Some(_) = doc.get(\"workspace\") { return true; } false }",
        ];
        for code in found {
            assert!(discovery_shape(code).is_some(), "not found: {code}");
        }
        let clean = [
            "fn a() { let m = cfg.members.len(); }",
            "fn a(p: &Path) -> PathBuf { p.join(\"Cargo.toml\").parent().unwrap().into() }",
            "fn a(doc: &Value) { let v = doc.get(\"workspace\"); let ok = other.is_some(); }",
            "fn a() { compile_filter_patterns(exclude, \"exclude\", log); }",
            "fn a(doc: &Value) -> bool { matches!(kind, Kind::A) && doc.get(\"package\").is_some() }",
            "fn a(doc: &Value) { if let Some(w) = doc.get(\"workspace\") { use_it(w); } }",
        ];
        for code in clean {
            assert_eq!(discovery_shape(code), None, "found in clean code: {code}");
        }
    }

    /// cargo runs in the manifest's directory, so a process directory that
    /// another thread moved into and removed does not fail the read.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(cwd)]
    fn the_read_does_not_depend_on_the_process_directory() {
        let tmp = tempfile::tempdir().unwrap();
        pkg(tmp.path(), "app", "");
        let gone = tempfile::tempdir().unwrap();
        let _cwd = crate::test_helpers::CwdGuard::new(gone.path()).unwrap();
        std::fs::remove_dir(gone.path()).unwrap();
        let ws = cargo_workspace(&tmp.path().join("app"))
            .unwrap_or_else(|e| panic!("{e:#}"))
            .unwrap();
        assert_eq!(ws.root, canon(&tmp.path().join("app")));
    }
}
