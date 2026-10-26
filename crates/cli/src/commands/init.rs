use anodizer_core::log::{StageLogger, Verbosity};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::Path;

// Data types for reading Cargo.toml files

#[derive(Debug, serde::Deserialize, Default)]
struct CargoToml {
    workspace: Option<CargoWorkspace>,
    package: Option<CargoPackage>,
    bin: Option<Vec<CargoBin>>,
}

#[derive(Debug, serde::Deserialize)]
struct CargoWorkspace {
    package: Option<CargoPackage>,
}

#[derive(Debug, serde::Deserialize, Clone)]
struct CargoPackage {
    name: Option<String>,
}

// Empty struct -- only used to detect presence of [[bin]] entries in Cargo.toml
#[derive(Debug, serde::Deserialize)]
struct CargoBin {}

// CrateInfo — intermediate representation

#[derive(Debug)]
struct CrateInfo {
    name: String,
    path: String,
    is_binary: bool,
    depends_on: Vec<String>, // workspace member deps
}

// Main run() implementation

/// Run `anodizer init`: scaffold an `.anodizer.yaml` from what the repository
/// already declares.
pub(crate) fn run() -> Result<()> {
    let log = StageLogger::new("init", Verbosity::default());

    let config_path = ".anodizer.yaml";
    if std::path::Path::new(config_path).exists() {
        anyhow::bail!("config file '{}' already exists", config_path);
    }

    let yaml = generate_config(".")?;
    std::fs::write(config_path, &yaml)
        .with_context(|| format!("failed to write {}", config_path))?;
    log.status(&format!("Created {}", config_path));

    // Update .gitignore to include dist/
    let gitignore_path = ".gitignore";
    let gitignore = std::fs::read_to_string(gitignore_path).unwrap_or_default();
    if let Some(addition) = append_dist_entry(&gitignore) {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(gitignore_path)
            .with_context(|| format!("failed to open {}", gitignore_path))?;
        use std::io::Write;
        f.write_all(addition.as_bytes())?;
        log.status(&format!("Added 'dist/' to {}", gitignore_path));
    }

    Ok(())
}

/// The bytes to append to a `.gitignore` whose current content is `existing`,
/// or `None` when it already ignores `dist/`.
///
/// A file that does not end in a newline needs one first, or the new pattern
/// joins the last line and both stop matching.
fn append_dist_entry(existing: &str) -> Option<String> {
    if gitignore_ignores_dist(existing) {
        return None;
    }
    let separator = if existing.is_empty() || existing.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    Some(format!("{separator}dist/\n"))
}

/// Whether a `.gitignore` text already carries a root `dist/` entry.
///
/// The comparison is against the whole line: `# dist/ is handled elsewhere`,
/// `sub/dist/` and `!dist/keep` all contain `dist/` without ignoring the
/// directory. `str::lines` drops a trailing `\r`, so a CRLF file compares the
/// same as an LF one, and no trimming is applied because a leading space makes
/// the line a different pattern in gitignore syntax.
fn gitignore_ignores_dist(gitignore: &str) -> bool {
    gitignore.lines().any(|l| l == "dist/")
}

/// Generate anodizer.yaml content from a directory root.
/// Exposed for testing.
pub fn generate_config(root: &str) -> Result<String> {
    let root_path = Path::new(root);
    let cargo_path = root_path.join("Cargo.toml");
    let cargo_content = std::fs::read_to_string(&cargo_path).with_context(|| {
        format!(
            "cannot read {}",
            anodizer_core::path_util::display_path(&cargo_path)
        )
    })?;
    let root_cargo: CargoToml = toml::from_str(&cargo_content).with_context(|| {
        format!(
            "cannot parse {}",
            anodizer_core::path_util::display_path(&cargo_path)
        )
    })?;

    let crates = if root_cargo.workspace.is_some() {
        discover_workspace_crates(root)?
    } else {
        // Single-crate project
        let name = root_cargo
            .package
            .as_ref()
            .and_then(|p| p.name.as_deref())
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                anodizer_core::path_util::canonicalize(root_path)
                    .ok()
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
                    .unwrap_or_else(|| "project".to_string())
            });
        let is_binary = root_cargo
            .bin
            .as_ref()
            .map(|b| !b.is_empty())
            .unwrap_or(false)
            || root_path.join("src/main.rs").exists();
        vec![CrateInfo {
            name: name.clone(),
            path: ".".to_string(),
            is_binary,
            depends_on: vec![],
        }]
    };

    let project_name = root_cargo
        .workspace
        .as_ref()
        .and_then(|ws| ws.package.as_ref())
        .and_then(|p| p.name.as_deref())
        .map(|s| s.to_string())
        .or_else(|| {
            root_cargo
                .package
                .as_ref()
                .and_then(|p| p.name.as_deref())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| {
            anodizer_core::path_util::canonicalize(root_path)
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
                .unwrap_or_else(|| "project".to_string())
        });

    // Build topological order for depends_on resolution
    let sorted = topological_sort(&crates);
    render_yaml(&project_name, &sorted)
}

/// Every member of the Cargo workspace rooted at `root`, as cargo lists them
/// ([`anodizer_core::config::cargo_workspace_members`]: globs, `exclude`, the
/// root package and path dependencies inside the root).
fn discover_workspace_crates(root: &str) -> Result<Vec<CrateInfo>> {
    let root_path = Path::new(root);
    let canonical_root = anodizer_core::path_util::canonicalize(root_path).with_context(|| {
        format!(
            "cannot resolve {}",
            anodizer_core::path_util::display_path(root_path)
        )
    })?;
    let mut members = Vec::new();
    for dir in anodizer_core::config::cargo_workspace_members(root_path)? {
        let cargo_path = dir.join("Cargo.toml");
        let content = std::fs::read_to_string(&cargo_path).with_context(|| {
            format!(
                "cannot read {}",
                anodizer_core::path_util::display_path(&cargo_path)
            )
        })?;
        let cargo: CargoToml = toml::from_str(&content).with_context(|| {
            format!(
                "cannot parse {}",
                anodizer_core::path_util::display_path(&cargo_path)
            )
        })?;
        let Some(name) = cargo.package.as_ref().and_then(|p| p.name.clone()) else {
            continue;
        };
        let relative = dir.strip_prefix(&canonical_root).unwrap_or(&dir);
        let path = if relative.as_os_str().is_empty() {
            ".".to_string()
        } else {
            relative.to_string_lossy().replace('\\', "/")
        };
        let is_binary =
            cargo.bin.as_ref().is_some_and(|b| !b.is_empty()) || dir.join("src/main.rs").exists();
        members.push((name, path, is_binary, dir));
    }

    let member_names: HashSet<String> = members.iter().map(|m| m.0.clone()).collect();
    Ok(members
        .into_iter()
        .map(|(name, path, is_binary, dir)| CrateInfo {
            depends_on: anodizer_core::config::derive_depends_on_from_cargo_toml(
                &dir,
                &member_names,
            ),
            name,
            path,
            is_binary,
        })
        .collect())
}

// Topological sort (Kahn's algorithm)

fn topological_sort(crates: &[CrateInfo]) -> Vec<&CrateInfo> {
    let items: Vec<(String, Vec<String>)> = crates
        .iter()
        .map(|c| (c.name.clone(), c.depends_on.clone()))
        .collect();
    let sorted_names = anodizer_core::util::topological_sort(&items);

    let name_to_crate: HashMap<&str, &CrateInfo> =
        crates.iter().map(|c| (c.name.as_str(), c)).collect();

    sorted_names
        .iter()
        .filter_map(|name| name_to_crate.get(name.as_str()).copied())
        .collect()
}

// YAML rendering

const COMMON_TARGETS: &[&str] = &[
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
];

fn render_yaml(project_name: &str, crates: &[&CrateInfo]) -> Result<String> {
    let mut out = String::new();

    out.push_str(&format!("project_name: {}\n", project_name));
    out.push_str("dist: ./dist\n\n");

    out.push_str("defaults:\n");
    out.push_str("  targets:\n");
    for t in COMMON_TARGETS {
        out.push_str(&format!("    - {}\n", t));
    }
    out.push_str("  cross: auto\n\n");

    out.push_str("crates:\n");
    for c in crates {
        out.push_str(&format!("  - name: {}\n", c.name));
        out.push_str(&format!("    path: {}\n", c.path));
        // The generated template must create tags in the same family the
        // no-template fallback scans, so compose it from the shared
        // fallback-prefix convention rather than restating `{name}-v`.
        out.push_str(&format!(
            "    tag_template: \"{}{{{{ .Version }}}}\"\n",
            anodizer_core::git::per_crate_tag_prefix(&c.name, "")
        ));

        if let Some(deps) = non_empty_deps(&c.depends_on) {
            out.push_str("    depends_on:\n");
            for d in deps {
                out.push_str(&format!("      - {}\n", d));
            }
        }

        if c.is_binary {
            out.push_str("    builds:\n");
            out.push_str(&format!("      - binary: {}\n", c.name));
            out.push_str("    archives:\n");
            out.push_str(&format!(
                "      - name_template: \"{}-{{{{ .Version }}}}-{{{{ .Os }}}}-{{{{ .Arch }}}}\"\n",
                c.name
            ));
            out.push_str("    release:\n");
            out.push_str("      github:\n");
            out.push_str("        owner: YOUR_GITHUB_OWNER\n");
            out.push_str(&format!("        name: {}\n", project_name));
            out.push_str("      draft: false\n");
            out.push_str("      prerelease: auto\n");
        } else {
            // Library crates opt in to crates.io publishing via `cargo: {}`.
            // Presence is the on-switch (no `enabled` field, no bool shorthand).
            out.push_str("    publish:\n");
            out.push_str("      cargo: {}\n");
        }
        out.push('\n');
    }

    Ok(out)
}

fn non_empty_deps(deps: &[String]) -> Option<&[String]> {
    if deps.is_empty() { None } else { Some(deps) }
}

// `init --version-files` — enrollment discovery + write-back

/// Repo-relative directory prefixes whose contents anodizer already version-syncs
/// or treats as build output, so enrolling them under `version_files` would
/// double-handle or churn on generated files.
const AUTO_EXCLUDED_PREFIXES: &[&str] = &["dist/", "target/", ".git/"];

/// Exact tracked paths anodizer already bumps (its `tag` command rewrites the
/// manifest and lockfile). The match is on the path's file name so a workspace
/// member's `crates/foo/Cargo.toml` is excluded as well as the root one.
const AUTO_EXCLUDED_FILENAMES: &[&str] = &["Cargo.toml", "Cargo.lock"];

/// Discover repo files that embed the current version and enroll the user's
/// selection into `version_files` in an existing `.anodizer.yaml`.
///
/// `exclude` are discovery-only globs dropped from the candidate set; `yes`
/// auto-selects every candidate (no prompt). The config write preserves the
/// file's existing comments and key order and is idempotent: already-enrolled
/// paths are never re-added.
///
/// `config_override` is the `--config` path; without it the config is
/// `.anodizer.yaml` in the current directory. The files are scanned in the
/// repository holding the config, whichever directory the command was
/// started from.
pub fn enroll_version_files(
    config_override: Option<&Path>,
    exclude: Vec<String>,
    yes: bool,
    verbose: bool,
    debug: bool,
    quiet: bool,
) -> Result<()> {
    let log = StageLogger::new("init", Verbosity::from_flags(quiet, verbose, debug));

    let config_file = config_override.unwrap_or(Path::new(".anodizer.yaml"));
    let config_path = anodizer_core::path_util::display_path(config_file);
    if !config_file.exists() {
        anyhow::bail!(
            "no '{config_path}' found — run `anodizer init` to scaffold one before enrolling version files"
        );
    }
    let root = crate::commands::helpers::config_root(config_file);
    let config_text = std::fs::read_to_string(config_file)
        .with_context(|| format!("failed to read {config_path}"))?;

    let already_enrolled = existing_version_files(config_file, &config_text)?;
    let versions = scan_versions(&root)?;
    if versions.is_empty() {
        anyhow::bail!(
            "could not determine the current version to scan for (no readable [package].version or [workspace.package].version)"
        );
    }
    log.verbose(&format!(
        "scanning for {}: {}",
        anodizer_core::text::count_noun(versions.len(), "version", "versions"),
        versions.join(", ")
    ));

    let tracked = anodizer_core::git::list_tracked_files_in(&root)
        .context("listing tracked files via `git ls-files`")?;

    let exclude_globs = compile_globs(&exclude)?;
    let candidates = discover_candidates(
        &root,
        &tracked,
        &versions,
        &already_enrolled,
        &exclude_globs,
    );

    if candidates.is_empty() {
        log.status("no un-enrolled files contain the current version — nothing to enroll");
        return Ok(());
    }

    let selected = if yes {
        candidates
    } else {
        select_interactive(&candidates)?
    };

    if selected.is_empty() {
        log.status("no files selected — nothing to enroll");
        return Ok(());
    }

    let (new_text, added) = add_version_files(&config_text, &already_enrolled, &selected)?;
    if added.is_empty() {
        log.status("all selected files were already enrolled — nothing to do");
        return Ok(());
    }

    // Post-write guard: deserialize the rewritten text through the typed config
    // before touching disk, and confirm every newly enrolled path is present
    // under `version_files`. Any line-editor edge case that produced invalid or
    // wrong YAML fails here as a clean error rather than a corrupted config.
    validate_enrolled_yaml(config_file, &new_text, &added).with_context(|| {
        format!("refusing to write {config_path}: the enrolled config did not validate")
    })?;

    std::fs::write(config_file, &new_text)
        .with_context(|| format!("failed to write {config_path}"))?;

    log.status(&format!(
        "enrolled {} under version_files in {config_path}",
        anodizer_core::text::count_noun(added.len(), "file", "files")
    ));
    for path in &added {
        log.status(&format!("  + {path}"));
    }
    Ok(())
}

/// Collect the version strings to scan candidate files for, covering every
/// config mode: the shared `[workspace.package].version` (lockstep) plus each
/// member's own literal `[package].version` (per-crate), and the single-crate
/// root manifest as a fallback. De-duplicated; the engine matcher handles both
/// the bare and `v`-prefixed spelling of each.
fn scan_versions(root: &Path) -> Result<Vec<String>> {
    use crate::commands::bump::cargo_edit::load_workspace;
    use anodizer_stage_build::version_sync::read_cargo_version;

    let mut versions: Vec<String> = Vec::new();
    let mut push = |v: String| {
        // "0.0.0" is `read_cargo_version`'s sentinel for an inherited
        // (non-literal) version; the real value comes from the workspace entry.
        if v != "0.0.0" && !versions.contains(&v) {
            versions.push(v);
        }
    };

    if let Ok(Some(ws)) = load_workspace(root) {
        if let Some(v) = ws.workspace_package_version.clone() {
            push(v);
        }
        for member in &ws.members {
            if let Some(v) = member.own_version.clone() {
                push(v);
            }
        }
    }

    // Single-crate / rootless layout: the root manifest's own version.
    if let Ok(v) = read_cargo_version(root, ".") {
        push(v);
    }

    Ok(versions)
}

/// Named in the error when the enrolment scan cannot load the config: the load
/// runs the includes merge and every validator, so a rejection is not only a
/// parse failure.
const NOT_A_CONFIG: &str =
    ".anodizer.yaml is not a valid anodizer config; fix it before enrolling version files";

/// Extract the paths already listed under the top-level `version_files:` key,
/// so discovery can drop them (idempotency). Reads the text through the CLI's
/// own config loader, so both spellings (block and flow), both entry forms (a
/// bare path and a `path` + `match` mapping) and an entry an `includes:` file
/// declares all resolve to the same path set — a line-scan cannot see past an
/// anchored entry's continuation line, and a raw parse cannot see an include
/// at all, so its entries were offered for enrolment a second time.
fn existing_version_files(config_path: &Path, config_text: &str) -> Result<HashSet<String>> {
    let config =
        crate::pipeline::load_config_from_str(config_path, config_text).context(NOT_A_CONFIG)?;
    Ok(config
        .version_files
        .unwrap_or_default()
        .iter()
        .map(|e| e.path().to_string())
        .collect())
}

/// Whether the top-level `version_files:` value is written FLOW style (an inline
/// `[...]` sequence) rather than a block list. The format-preserving block
/// writer can only safely append `- item` lines under a block key, so a flow
/// list is detected and rejected with an actionable error instead of corrupting
/// the file. Returns `false` when there is no top-level `version_files:` key, or
/// it is the empty-value block-style header.
fn version_files_is_flow_style(config_text: &str) -> bool {
    config_text.lines().any(|line| {
        line.strip_prefix("version_files:")
            .map(|rest| rest.trim().starts_with('['))
            .unwrap_or(false)
    })
}

/// Strip a single layer of matching surrounding `"` or `'` quotes from a YAML
/// scalar, returning the inner text; an unquoted scalar is returned as-is.
fn unquote_scalar(val: &str) -> String {
    val.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| val.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(val)
        .to_string()
}

/// Parse a YAML sequence item line (`- value` / `  - "value"`), returning the
/// unquoted scalar, or `None` if the line is not a list item.
fn parse_list_item(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix("- ")?;
    Some(unquote_scalar(rest.trim()))
}

/// Render a repo-relative path as a YAML scalar, double-quoting (and escaping)
/// it when it is not a plain scalar. A path with a space, a YAML indicator
/// (`:`, `#`, `[`, `{`, `*`, `&`, `!`, `|`, `>`, `@`, `` ` ``, `%`, `,`, quotes)
/// or a leading dash/question-mark would otherwise be mis-parsed or invalidate
/// the document; quoting keeps the enrolled string byte-identical to the path
/// the rewrite pass reads back. `parse_list_item` strips the quotes on
/// re-discovery, so a quoted entry still round-trips for idempotency.
fn yaml_scalar(path: &str) -> String {
    if is_plain_yaml_scalar(path) {
        path.to_string()
    } else {
        let escaped = path.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    }
}

/// Whether `s` is safe to emit as an unquoted (plain) YAML scalar in flow/block
/// context. Conservative: any whitespace, leading indicator, or in-line
/// indicator that YAML treats specially forces quoting.
fn is_plain_yaml_scalar(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    // Leading indicators that start a non-scalar node or are otherwise unsafe
    // at the head of a plain scalar.
    let first = s.chars().next().unwrap_or(' ');
    if "-?:,[]{}#&*!|>'\"%@`".contains(first) {
        return false;
    }
    // Any whitespace, or a `:`/`#` that YAML would read as a mapping / comment
    // indicator mid-token, forces quoting.
    !s.chars()
        .any(|c| c.is_whitespace() || c == ':' || c == '#' || c == '\t')
}

/// Match options for `--exclude` globs: `require_literal_separator` scopes a
/// single `*` to one path segment (so `*.md` does NOT cross `/`, matching
/// gitignore / shell intuition); `**` remains the cross-`/` wildcard.
const EXCLUDE_MATCH_OPTIONS: glob::MatchOptions = glob::MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: false,
};

/// Compile the user-supplied `--exclude` globs once.
fn compile_globs(patterns: &[String]) -> Result<Vec<glob::Pattern>> {
    patterns
        .iter()
        .map(|p| {
            glob::Pattern::new(p).with_context(|| format!("invalid --exclude glob pattern {p:?}"))
        })
        .collect()
}

/// Filter tracked files down to enrollment candidates: a UTF-8 text file that
/// contains one of `versions`, is not auto-excluded (manifest/lockfile, build
/// output), is not already enrolled, and survives the `--exclude` globs.
/// Binary / unreadable files are skipped silently. Results are sorted for a
/// stable prompt and deterministic tests.
fn discover_candidates(
    root: &Path,
    tracked: &[String],
    versions: &[String],
    already_enrolled: &HashSet<String>,
    exclude_globs: &[glob::Pattern],
) -> Vec<String> {
    let mut out: Vec<String> = tracked
        .iter()
        .filter(|p| !is_auto_excluded(p))
        .filter(|p| !already_enrolled.contains(*p))
        .filter(|p| {
            !exclude_globs
                .iter()
                .any(|g| g.matches_with(p, EXCLUDE_MATCH_OPTIONS))
        })
        .filter(|p| file_contains_any_version(&root.join(p), versions))
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Whether a repo-relative path is auto-excluded from discovery (anodizer
/// already handles it, or it is build output).
fn is_auto_excluded(path: &str) -> bool {
    if AUTO_EXCLUDED_PREFIXES.iter().any(|p| path.starts_with(p)) {
        return true;
    }
    let name = Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    AUTO_EXCLUDED_FILENAMES.contains(&name.as_str())
}

/// Read a file as UTF-8 and report whether it contains any of `versions`.
/// Non-UTF-8 / unreadable files (binaries) return `false` rather than erroring,
/// so one binary asset never fails the whole discovery run.
fn file_contains_any_version(path: &Path, versions: &[String]) -> bool {
    let content = match std::fs::read(path) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => return false,
        },
        Err(_) => return false,
    };
    versions
        .iter()
        .any(|v| anodizer_core::version_files::contains_version(&content, v).unwrap_or(false))
}

/// Present a multi-select prompt (all candidates pre-checked) and return the
/// chosen subset. An Esc / cancel returns an empty selection. Status output
/// routes through the logger; the prompt itself is the interactive exception.
fn select_interactive(candidates: &[String]) -> Result<Vec<String>> {
    let defaults: Vec<bool> = vec![true; candidates.len()];
    let chosen = dialoguer::MultiSelect::new()
        .with_prompt("Select files to enroll under version_files (space toggles, enter confirms)")
        .items(candidates)
        .defaults(&defaults)
        .interact_opt()
        .context("version-files selection prompt failed")?;
    Ok(match chosen {
        Some(indices) => indices
            .into_iter()
            .filter_map(|i| candidates.get(i).cloned())
            .collect(),
        None => Vec::new(),
    })
}

/// Default sequence-item indent for a freshly written `version_files:` block.
const DEFAULT_BLOCK_INDENT: &str = "  ";

/// Where new items go and at what indent, when a top-level block already exists.
struct BlockInsertion {
    /// Line index immediately after the block's last list item.
    insert_at: usize,
    /// Leading-whitespace string of the existing items, matched on new items.
    indent: String,
}

/// Insert `selected` paths under the top-level `version_files:` block in
/// `config_text`, preserving all existing content. If the key is absent, a
/// well-formatted top-level block is appended; if a block exists, only the
/// not-yet-listed items are inserted under it at the block's own indent. Items
/// are emitted as YAML scalars (quoted when special) so a path with a space or
/// indicator can never invalidate the document.
///
/// `existing` is the enrolment the config already resolves to, including what
/// its `includes:` declare — the caller has it from the discovery scan, and
/// loading the config a second time here would repeat every deprecation
/// warning the loader emits.
///
/// Returns the rewritten text and the paths actually added (empty when every
/// selection was already enrolled). Bails when the existing `version_files:`
/// value is FLOW style (`[...]`), which the block writer cannot extend without
/// corrupting the document.
fn add_version_files(
    config_text: &str,
    existing: &HashSet<String>,
    selected: &[String],
) -> Result<(String, Vec<String>)> {
    if version_files_is_flow_style(config_text) {
        anyhow::bail!(
            "`version_files` is written as an inline (flow) list in .anodizer.yaml; \
             rewrite it as a block list (one `- path` per line under `version_files:`) \
             to enroll automatically"
        );
    }

    let mut to_add: Vec<String> = Vec::new();
    for path in selected {
        if !existing.contains(path) && !to_add.contains(path) {
            to_add.push(path.clone());
        }
    }
    if to_add.is_empty() {
        return Ok((config_text.to_string(), to_add));
    }

    let new_text = match find_version_files_block(config_text) {
        Some(BlockInsertion { insert_at, indent }) => {
            let mut lines: Vec<String> = config_text.lines().map(str::to_string).collect();
            let block = to_add
                .iter()
                .map(|p| format!("{indent}- {}", yaml_scalar(p)));
            // Insert directly after the existing list so new items join the block.
            let tail = lines.split_off(insert_at);
            lines.extend(block);
            lines.extend(tail);
            let trailing_newline = config_text.ends_with('\n');
            let mut joined = lines.join("\n");
            if trailing_newline {
                joined.push('\n');
            }
            joined
        }
        None => {
            let mut out = config_text.to_string();
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            // Separate the appended block from preceding content with a blank line.
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("version_files:\n");
            for path in &to_add {
                out.push_str(&format!("{DEFAULT_BLOCK_INDENT}- {}\n", yaml_scalar(path)));
            }
            out
        }
    };

    Ok((new_text, to_add))
}

/// Locate the insertion point (and item indent) of an existing top-level
/// `version_files:` block. Returns `None` when no top-level block exists. The
/// indent is taken from the block's first list item so new items align with the
/// existing ones (handling a 4-space block as readily as a 2-space one); it
/// falls back to the default when the block header has no items yet.
fn find_version_files_block(config_text: &str) -> Option<BlockInsertion> {
    let lines: Vec<&str> = config_text.lines().collect();
    let mut start: Option<usize> = None;
    for (idx, line) in lines.iter().enumerate() {
        // A top-level (unindented) `version_files:` key with no inline value.
        if let Some(rest) = line.strip_prefix("version_files:")
            && rest.trim().is_empty()
        {
            start = Some(idx);
            break;
        }
    }
    let start = start?;
    // Skip past the list items belonging to the block, capturing the first
    // item's indent. A line indented DEEPER than that is a continuation of the
    // item above it (an anchored `- path:` item's `match:` line), so the scan
    // must swallow it — stopping there would insert new items inside a mapping.
    let mut last_item = start;
    let mut indent: Option<String> = None;
    for (offset, line) in lines.iter().enumerate().skip(start + 1) {
        let lead = line.chars().take_while(|c| c.is_whitespace()).count();
        if parse_list_item(line).is_some() {
            last_item = offset;
            if indent.is_none() {
                indent = Some(line.chars().take_while(|c| c.is_whitespace()).collect());
            }
        } else if line.trim().is_empty() {
            continue;
        } else if indent.as_ref().is_some_and(|i| lead > i.chars().count()) {
            last_item = offset;
        } else {
            break;
        }
    }
    Some(BlockInsertion {
        insert_at: last_item + 1,
        indent: indent.unwrap_or_else(|| DEFAULT_BLOCK_INDENT.to_string()),
    })
}

/// Deserialize `new_text` through the typed `Config` and confirm every path in
/// `added` is present in the top-level `version_files`. This is the safety net
/// behind the line-based writer: if the edit produced YAML that does not parse
/// (or parses but dropped an enrolled path), this errors so the caller can bail
/// WITHOUT writing — an invalid `.anodizer.yaml` can never ship.
fn validate_enrolled_yaml(config_path: &Path, new_text: &str, added: &[String]) -> Result<()> {
    let config = crate::pipeline::load_config_from_str(config_path, new_text)
        .context("rewritten config is not valid YAML / config schema")?;
    let enrolled = config.version_files.unwrap_or_default();
    for path in added {
        if !enrolled.iter().any(|e| e.path() == path) {
            anyhow::bail!(
                "enrolled path {} is missing from version_files after the edit",
                anodizer_core::path_util::display_path(Path::new(path))
            );
        }
    }
    Ok(())
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write_file(dir: &Path, rel: &str, content: &str) {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn test_single_crate_binary() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "Cargo.toml",
            r#"
[package]
name = "myapp"
version = "0.1.0"
edition = "2024"

[[bin]]
name = "myapp"
path = "src/main.rs"
"#,
        );

        let yaml = generate_config(tmp.path().to_str().unwrap()).unwrap();
        assert!(yaml.contains("project_name: myapp"));
        assert!(yaml.contains("builds:"));
        assert!(yaml.contains("binary: myapp"));
        assert!(yaml.contains("archives:"));
        assert!(yaml.contains("release:"));
        // Should not have publish.cargo since it's a binary
        assert!(!yaml.contains("cargo: {}"));
    }

    #[test]
    fn test_single_crate_library() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "Cargo.toml",
            r#"
[package]
name = "mylib"
version = "0.1.0"
edition = "2024"
"#,
        );

        let yaml = generate_config(tmp.path().to_str().unwrap()).unwrap();
        assert!(yaml.contains("project_name: mylib"));
        assert!(yaml.contains("cargo: {}"));
        // Library crates should not have builds
        assert!(!yaml.contains("builds:"));
    }

    #[test]
    fn test_workspace_with_mixed_crates() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "Cargo.toml",
            r#"
[workspace]
resolver = "2"
members = ["crates/mylib", "crates/mybin"]

[workspace.package]
name = "myproject"
version = "0.1.0"
edition = "2024"
"#,
        );
        write_file(
            tmp.path(),
            "crates/mylib/Cargo.toml",
            r#"
[package]
name = "mylib"
version = "0.1.0"
edition = "2024"
"#,
        );
        write_file(
            tmp.path(),
            "crates/mybin/Cargo.toml",
            r#"
[package]
name = "mybin"
version = "0.1.0"
edition = "2024"

[[bin]]
name = "mybin"
path = "src/main.rs"

[dependencies]
mylib = { path = "../mylib" }
"#,
        );

        write_file(tmp.path(), "crates/mybin/src/main.rs", "fn main() {}\n");
        anodizer_core::test_helpers::cargo_fixture::give_every_package_a_target(tmp.path());

        let yaml = generate_config(tmp.path().to_str().unwrap()).unwrap();
        assert!(yaml.contains("project_name: myproject"));
        // mylib is a library: should have publish.cargo
        assert!(yaml.contains("cargo: {}"));
        // mybin is a binary: should have builds
        assert!(yaml.contains("builds:"));
        assert!(yaml.contains("binary: mybin"));
        // mybin depends on mylib
        assert!(yaml.contains("depends_on:"));
        assert!(yaml.contains("- mylib"));
        // mylib should come before mybin (topological order)
        let mylib_pos = yaml.find("name: mylib").unwrap();
        let mybin_pos = yaml.find("name: mybin").unwrap();
        assert!(mylib_pos < mybin_pos, "mylib should appear before mybin");
    }

    #[test]
    fn test_workspace_depends_on_includes_build_dependency_only_member() {
        // A workspace member reachable ONLY via [build-dependencies] is an
        // equally hard publish-order requirement (cargo resolves build-deps
        // for `cargo publish` verification too) — init's scaffolded
        // depends_on must not silently drop it, matching config-load's
        // derive_depends_on_from_cargo_toml (the complete [dependencies] +
        // [build-dependencies] + [target.*.dependencies] union).
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "Cargo.toml",
            r#"
[workspace]
resolver = "2"
members = ["crates/build-helper", "crates/mybin"]

[workspace.package]
name = "myproject"
version = "0.1.0"
edition = "2024"
"#,
        );
        write_file(
            tmp.path(),
            "crates/build-helper/Cargo.toml",
            r#"
[package]
name = "build-helper"
version = "0.1.0"
edition = "2024"
"#,
        );
        write_file(
            tmp.path(),
            "crates/mybin/Cargo.toml",
            r#"
[package]
name = "mybin"
version = "0.1.0"
edition = "2024"

[[bin]]
name = "mybin"
path = "src/main.rs"

[build-dependencies]
build-helper = { path = "../build-helper" }
"#,
        );

        write_file(tmp.path(), "crates/mybin/src/main.rs", "fn main() {}\n");
        anodizer_core::test_helpers::cargo_fixture::give_every_package_a_target(tmp.path());

        let yaml = generate_config(tmp.path().to_str().unwrap()).unwrap();
        assert!(yaml.contains("depends_on:"));
        assert!(yaml.contains("- build-helper"));
        let helper_pos = yaml.find("name: build-helper").unwrap();
        let mybin_pos = yaml.find("name: mybin").unwrap();
        assert!(
            helper_pos < mybin_pos,
            "build-helper should appear before mybin (topological order)"
        );
    }

    #[test]
    fn test_workspace_glob_expansion() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "Cargo.toml",
            r#"
[workspace]
resolver = "2"
members = ["crates/*"]
"#,
        );
        write_file(
            tmp.path(),
            "crates/alpha/Cargo.toml",
            r#"
[package]
name = "alpha"
version = "0.1.0"
edition = "2024"
"#,
        );
        write_file(
            tmp.path(),
            "crates/beta/Cargo.toml",
            r#"
[package]
name = "beta"
version = "0.1.0"
edition = "2024"

[[bin]]
name = "beta"
path = "src/main.rs"
"#,
        );

        write_file(tmp.path(), "crates/beta/src/main.rs", "fn main() {}\n");
        anodizer_core::test_helpers::cargo_fixture::give_every_package_a_target(tmp.path());

        let yaml = generate_config(tmp.path().to_str().unwrap()).unwrap();
        assert!(yaml.contains("name: alpha"));
        assert!(yaml.contains("name: beta"));
        assert!(yaml.contains("binary: beta"));
    }

    // version_files enrollment write-back

    /// The config text under test is not on disk; the path only names the
    /// format and anchors a relative `includes:`.
    fn cfg_file() -> &'static Path {
        Path::new(".anodizer.yaml")
    }

    #[test]
    fn existing_version_files_parses_block_flow_and_anchored() {
        let block = "project_name: app\nversion_files:\n  - a.md\n  - \"b c.md\"\n";
        let got = existing_version_files(cfg_file(), block).unwrap();
        assert!(got.contains("a.md"));
        assert!(got.contains("b c.md"));

        let flow = "project_name: app\nversion_files: [a.md, \"b c.md\"]\n";
        let got = existing_version_files(cfg_file(), flow).unwrap();
        assert!(got.contains("a.md"), "flow members not parsed: {got:?}");
        assert!(got.contains("b c.md"), "flow members not parsed: {got:?}");

        // An anchored entry contributes its `path`, and a bare entry AFTER it
        // is still seen (a line scan breaks on the `match:` continuation line).
        let anchored = "project_name: app\nversion_files:\n  - path: chart/values.yaml\n    match: 'op:.*v{version}'\n  - after.md\n";
        let got = existing_version_files(cfg_file(), anchored).unwrap();
        assert!(got.contains("chart/values.yaml"), "got: {got:?}");
        assert!(
            got.contains("after.md"),
            "anchored entry hid the next: {got:?}"
        );
    }

    /// An entry an `includes:` file declares is already enrolled: re-offering
    /// it writes a duplicate the drift check then reports twice.
    #[test]
    fn existing_version_files_sees_an_included_enrollment() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "shared.yaml",
            "version_files:\n  - shared/values.yaml\n",
        );
        let config_path = tmp.path().join(".anodizer.yaml");
        let text = "project_name: app\nincludes:\n  - shared.yaml\nversion_files:\n  - own.md\n";
        let got = existing_version_files(&config_path, text).unwrap();
        assert!(got.contains("own.md"), "got: {got:?}");
        assert!(
            got.contains("shared/values.yaml"),
            "an included enrollment is already enrolled: {got:?}"
        );
    }

    /// The enrolment scan runs every config validator, so a config the rest of
    /// the CLI would refuse is refused before any enrolment is offered.
    #[test]
    fn existing_version_files_refuses_a_config_a_validator_rejects() {
        let err = existing_version_files(cfg_file(), "project_name: app\npartial:\n  by: cpu\n")
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("unsupported partial.by value"), "err: {text}");
    }

    #[test]
    fn existing_version_files_errors_on_an_unparseable_config() {
        let err = existing_version_files(cfg_file(), "project_name: [unclosed\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("is not a valid anodizer config"), "err: {err}");
    }

    #[test]
    fn add_version_files_bails_on_flow_style() {
        let cfg = "project_name: app\nversion_files: [a.md]\n";
        let err = add_version_files(
            cfg,
            &existing_version_files(cfg_file(), cfg).unwrap(),
            &["b.md".to_string()],
        )
        .unwrap_err();
        assert!(err.to_string().contains("inline"), "err: {err}");
        assert!(err.to_string().contains("block list"), "err: {err}");
    }

    #[test]
    fn add_version_files_matches_four_space_indent() {
        let cfg = "project_name: app\nversion_files:\n    - a.md\n";
        let (out, added) = add_version_files(
            cfg,
            &existing_version_files(cfg_file(), cfg).unwrap(),
            &["b.md".to_string()],
        )
        .unwrap();
        assert_eq!(added, vec!["b.md".to_string()]);
        assert!(out.contains("    - b.md"), "indent not matched:\n{out}");
        // Parses as valid YAML with both entries.
        let cfg: anodizer_core::config::Config = serde_yaml_ng::from_str(&out).unwrap();
        let vf: Vec<String> = cfg
            .version_files
            .unwrap()
            .iter()
            .map(|e| e.path().to_string())
            .collect();
        assert!(vf.contains(&"a.md".to_string()));
        assert!(vf.contains(&"b.md".to_string()));
    }

    #[test]
    fn add_version_files_appends_block_when_absent() {
        let cfg = "project_name: app\n";
        let (out, _) = add_version_files(
            cfg,
            &existing_version_files(cfg_file(), cfg).unwrap(),
            &["a.md".to_string()],
        )
        .unwrap();
        assert!(out.contains("version_files:\n  - a.md\n"), "out:\n{out}");
    }

    #[test]
    fn yaml_scalar_quotes_special_paths() {
        assert_eq!(yaml_scalar("plain/path.md"), "plain/path.md");
        assert_eq!(yaml_scalar("with space.md"), "\"with space.md\"");
        assert_eq!(yaml_scalar("a:b.md"), "\"a:b.md\"");
        assert_eq!(yaml_scalar("# leading.md"), "\"# leading.md\"");
        assert_eq!(yaml_scalar("[bracket].md"), "\"[bracket].md\"");
        // A quoted spaced path round-trips through parse_list_item unquoting.
        let line = format!("  - {}", yaml_scalar("with space.md"));
        assert_eq!(parse_list_item(&line).as_deref(), Some("with space.md"));
    }

    #[test]
    fn add_version_files_quotes_spaced_path_and_validates() {
        let cfg = "project_name: app\n";
        let (out, added) = add_version_files(
            cfg,
            &existing_version_files(cfg_file(), cfg).unwrap(),
            &["with space.md".to_string()],
        )
        .unwrap();
        assert!(out.contains("- \"with space.md\""), "not quoted:\n{out}");
        validate_enrolled_yaml(cfg_file(), &out, &added).unwrap();
    }

    /// One `init --version-files` loads the on-disk config once (the enrolment
    /// scan) and the rewritten text once (the pre-write guard), so a deprecated
    /// key warns exactly twice; a third load anywhere in the run shows up here.
    #[test]
    #[serial_test::serial(cwd, tracing)]
    fn enroll_version_files_loads_the_config_once_per_text() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        );
        write_file(tmp.path(), "README.md", "app 0.1.0\n");
        write_file(
            tmp.path(),
            ".anodizer.yaml",
            "project_name: app\nsnapshot:\n  name_template: x\n",
        );
        anodizer_core::test_helpers::init_git_repo(tmp.path());

        let _cwd = anodizer_core::test_helpers::CwdGuard::new(tmp.path()).unwrap();
        let captured =
            anodizer_core::test_helpers::tracing_capture::capture_tracing_warnings(|| {
                enroll_version_files(None, vec![], true, false, false, true).unwrap();
            });

        let warnings = captured
            .matches("snapshot.name_template is deprecated")
            .count();
        assert_eq!(warnings, 2, "captured:\n{captured}");
        let written = fs::read_to_string(".anodizer.yaml").unwrap();
        assert!(written.contains("- README.md"), "written:\n{written}");
    }

    /// `--config` names the repository the files are scanned in: started from
    /// inside another repository, the enrollment reads and writes the
    /// config's repository and leaves the current one alone.
    #[test]
    #[serial_test::serial(cwd)]
    fn enroll_version_files_scans_the_repository_holding_the_config() {
        let project = TempDir::new().unwrap();
        write_file(
            project.path(),
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        );
        write_file(project.path(), "README.md", "app 0.1.0\n");
        write_file(project.path(), ".anodizer.yaml", "project_name: app\n");
        anodizer_core::test_helpers::init_git_repo(project.path());

        let other = TempDir::new().unwrap();
        write_file(
            other.path(),
            "Cargo.toml",
            "[package]\nname = \"other\"\nversion = \"9.9.9\"\n",
        );
        write_file(other.path(), "NOTES.md", "other 9.9.9\n");
        write_file(other.path(), ".anodizer.yaml", "project_name: other\n");
        anodizer_core::test_helpers::init_git_repo(other.path());

        let config = project.path().join(".anodizer.yaml");
        let _cwd = anodizer_core::test_helpers::CwdGuard::new(other.path()).unwrap();
        enroll_version_files(Some(&config), vec![], true, false, false, true).unwrap();

        let written = fs::read_to_string(&config).unwrap();
        assert!(written.contains("- README.md"), "written:\n{written}");
        assert!(!written.contains("NOTES.md"), "written:\n{written}");
        let untouched = fs::read_to_string(other.path().join(".anodizer.yaml")).unwrap();
        assert_eq!(untouched, "project_name: other\n");
    }

    #[test]
    fn validate_enrolled_yaml_rejects_invalid() {
        // A bogus top-level key under deny_unknown_fields fails to deserialize.
        let bad = "project_name: app\nnot_a_real_key: true\n";
        assert!(validate_enrolled_yaml(cfg_file(), bad, &[]).is_err());
    }

    // .gitignore dist/ entry detection

    #[test]
    fn gitignore_append_ignores_a_commented_mention_of_dist() {
        assert!(!gitignore_ignores_dist("# dist/ is handled by the build\n"));
    }

    #[test]
    fn gitignore_append_ignores_a_nested_dist_path() {
        assert!(!gitignore_ignores_dist("packages/sub/dist/\n!dist/keep\n"));
    }

    #[test]
    fn gitignore_append_is_idempotent_for_an_exact_entry() {
        assert!(gitignore_ignores_dist("target/\ndist/\n"));
    }

    #[test]
    fn gitignore_append_matches_a_crlf_entry() {
        assert!(gitignore_ignores_dist("target/\r\ndist/\r\n"));
    }

    #[test]
    fn gitignore_append_does_not_match_an_indented_entry() {
        // A leading space is part of the pattern in gitignore syntax, so the
        // indented line does not ignore the root `dist/`.
        assert!(!gitignore_ignores_dist("target/\n  dist/\n"));
    }

    #[test]
    fn gitignore_append_separates_an_unterminated_last_line() {
        // Without the separator the pattern becomes `target/dist/` and neither
        // the old line nor the new one matches anything.
        assert_eq!(
            append_dist_entry("target/").as_deref(),
            Some("\ndist/\n"),
            "a file with no trailing newline needs one before the entry"
        );
        assert_eq!(
            append_dist_entry("target/\n").as_deref(),
            Some("dist/\n"),
            "a terminated file gets the entry alone"
        );
        assert_eq!(
            append_dist_entry("").as_deref(),
            Some("dist/\n"),
            "an empty or missing .gitignore starts with the entry"
        );
        assert_eq!(
            append_dist_entry("dist/\n"),
            None,
            "an entry already present is not appended again"
        );
    }
}
