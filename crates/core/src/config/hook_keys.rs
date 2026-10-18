//! The config path of every hook list.
//!
//! A hook killed at its time limit names the key that raises the limit, and
//! that key is the one the config check names for the same entry when its
//! `timeout` is refused at load (`before.hooks[1].timeout`,
//! `crates[0].builds[0].hooks.pre[1].timeout`,
//! `defaults.publish.on_error[0].timeout`). Both read the path from here.

use std::collections::BTreeMap;

use super::{ArchivesConfig, BuildHooksConfig, Config, CrateConfig, HookEntry, HooksConfig};

/// The config path of one hook list, which names each entry's keys.
///
/// The path is the list as it was loaded, so an entry the `defaults:` block
/// appended is named under `defaults.`, where it was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookListKey {
    path: String,
    from_defaults: Option<(usize, String)>,
}

impl HookListKey {
    /// The key of a list written at `path` (`before.hooks`,
    /// `tag.tag_pre_hooks`).
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            from_defaults: None,
        }
    }

    /// The path of the list.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The path of the entry at `index` (`before.hooks[1]`).
    pub fn entry(&self, index: usize) -> String {
        match &self.from_defaults {
            Some((start, defaults_path)) if index >= *start => {
                format!("{defaults_path}[{}]", index - start)
            }
            _ => format!("{}[{index}]", self.path),
        }
    }

    /// The key that raises the time limit of the entry at `index`
    /// (`before.hooks[1].timeout`).
    pub fn timeout_key(&self, index: usize) -> String {
        format!("{}.timeout", self.entry(index))
    }
}

/// One hook list of a crate: its path below the crate, the `defaults:` path
/// that can fill it, and its entries.
#[derive(Debug)]
pub struct CrateHookList<'a> {
    /// The path below the crate (`builds[0].hooks.pre`).
    pub path: String,
    /// The `defaults:` list that fills or extends it, when there is one.
    pub defaults_path: Option<&'static str>,
    /// The entries.
    pub hooks: &'a [HookEntry],
}

/// Where each hook list of a loaded config was written. Filled when the
/// config loads ([`crate::defaults_merge::apply_defaults`]) and by a
/// workspace overlay, read by [`Config::hook_list_key`] and
/// [`Config::crate_hook_list_key`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookKeyRecord {
    crate_paths: BTreeMap<String, String>,
    top_level: BTreeMap<String, String>,
    from_defaults: BTreeMap<String, (usize, String)>,
}

impl HookKeyRecord {
    /// Record the path the crate named `name` was written at in the crate
    /// list the run reads (`crates[0]`, or `workspaces[1].crates[0]` once a
    /// workspace overlay made that list the run's), replacing any earlier
    /// record of the name.
    pub fn record_crate(&mut self, name: &str, path: String) {
        self.crate_paths.insert(name.to_string(), path);
    }

    /// Record that the entries of `list_path` from `start` on came from
    /// `defaults_path`.
    pub fn record_defaults(&mut self, list_path: String, start: usize, defaults_path: &str) {
        self.from_defaults
            .insert(list_path, (start, defaults_path.to_string()));
    }

    /// Record that the top-level block `field` (`before`) holds the block a
    /// workspace wrote at `path` (`workspaces[1].before`).
    pub fn record_top_level(&mut self, field: &str, path: String) {
        self.top_level.insert(field.to_string(), path);
    }
}

impl HooksConfig {
    /// The name the block's list was written under: `hooks`, or the older
    /// `post` the block was loaded from.
    pub fn list_name(&self) -> &'static str {
        if self.from_post { "post" } else { "hooks" }
    }
}

fn block_list<'a>(out: &mut Vec<CrateHookList<'a>>, block: &str, cfg: Option<&'a HooksConfig>) {
    if let Some(cfg) = cfg {
        out.push(CrateHookList {
            path: format!("{block}.{}", cfg.list_name()),
            defaults_path: None,
            hooks: cfg.hooks.as_deref().unwrap_or_default(),
        });
    }
}

fn build_lists<'a>(
    out: &mut Vec<CrateHookList<'a>>,
    entry: &str,
    hooks: Option<&'a BuildHooksConfig>,
    defaults: Option<[&'static str; 2]>,
) {
    let Some(hooks) = hooks else {
        return;
    };
    for (i, (name, list)) in [("pre", &hooks.pre), ("post", &hooks.post)]
        .into_iter()
        .enumerate()
    {
        if let Some(list) = list {
            out.push(CrateHookList {
                path: format!("{entry}.hooks.{name}"),
                defaults_path: defaults.map(|d| d[i]),
                hooks: list,
            });
        }
    }
}

impl CrateConfig {
    /// Every hook list this crate carries, by its path below the crate.
    pub fn hook_lists(&self) -> Vec<CrateHookList<'_>> {
        let mut out = Vec::new();
        block_list(&mut out, "before", self.before.as_ref());
        block_list(&mut out, "after", self.after.as_ref());
        block_list(&mut out, "before_publish", self.before_publish.as_ref());
        for (i, b) in self.builds.iter().flatten().enumerate() {
            build_lists(
                &mut out,
                &format!("builds[{i}]"),
                b.hooks.as_ref(),
                Some(["defaults.builds.hooks.pre", "defaults.builds.hooks.post"]),
            );
        }
        for (i, u) in self.universal_binaries.iter().flatten().enumerate() {
            build_lists(
                &mut out,
                &format!("universal_binaries[{i}]"),
                u.hooks.as_ref(),
                None,
            );
        }
        if let ArchivesConfig::Configs(list) = &self.archives {
            for (i, a) in list.iter().enumerate() {
                let Some(hooks) = &a.hooks else { continue };
                for (name, list, defaults) in [
                    ("before", &hooks.before, "defaults.archives.hooks.before"),
                    ("after", &hooks.after, "defaults.archives.hooks.after"),
                ] {
                    if let Some(list) = list {
                        out.push(CrateHookList {
                            path: format!("archives[{i}].hooks.{name}"),
                            defaults_path: Some(defaults),
                            hooks: list,
                        });
                    }
                }
            }
        }
        for (i, m) in self.msis.iter().flatten().enumerate() {
            build_lists(
                &mut out,
                &format!("msis[{i}]"),
                m.hooks.as_ref(),
                Some(["defaults.msis.hooks.pre", "defaults.msis.hooks.post"]),
            );
        }
        for (i, d) in self.dockers_v2.iter().flatten().enumerate() {
            build_lists(
                &mut out,
                &format!("dockers_v2[{i}]"),
                d.hooks.as_ref(),
                Some([
                    "defaults.dockers_v2.hooks.pre",
                    "defaults.dockers_v2.hooks.post",
                ]),
            );
        }
        if let Some(publish) = &self.publish {
            for (name, list, defaults) in [
                ("on_error", &publish.on_error, "defaults.publish.on_error"),
                (
                    "on_rollback",
                    &publish.on_rollback,
                    "defaults.publish.on_rollback",
                ),
            ] {
                if let Some(list) = list {
                    out.push(CrateHookList {
                        path: format!("publish.{name}"),
                        defaults_path: Some(defaults),
                        hooks: list,
                    });
                }
            }
        }
        out
    }
}

impl Config {
    /// The key of a top-level hook list written at `path` (`before.hooks`,
    /// `tag.tag_pre_hooks`). A block a workspace overlay put in place is
    /// named under the workspace (`workspaces[1].before.hooks`).
    pub fn hook_list_key(&self, path: &str) -> HookListKey {
        let (field, rest) = path.split_once('.').unwrap_or((path, ""));
        match self.hook_keys.top_level.get(field) {
            Some(written) if rest.is_empty() => HookListKey::new(written.clone()),
            Some(written) => HookListKey::new(format!("{written}.{rest}")),
            None => HookListKey::new(path),
        }
    }

    /// The key of a top-level block's list (`before.hooks`, or
    /// `before.post` for a block written with the older key).
    pub fn block_hook_key(&self, block: &str, cfg: &HooksConfig) -> HookListKey {
        self.hook_list_key(&format!("{block}.{}", cfg.list_name()))
    }

    /// The path `crate_name` was loaded at (`crates[0]`,
    /// `workspaces[1].crates[0]`), or its position in `crates` when the
    /// config was not loaded from a file.
    pub fn crate_config_path(&self, crate_name: &str) -> String {
        if let Some(path) = self.hook_keys.crate_paths.get(crate_name) {
            return path.clone();
        }
        let index = self
            .crates
            .iter()
            .position(|c| c.name == crate_name)
            .unwrap_or_default();
        format!("crates[{index}]")
    }

    /// The key of the hook list at `list` below `crate_name`
    /// (`builds[0].hooks.pre`, `publish.on_error`).
    pub fn crate_hook_list_key(&self, crate_name: &str, list: &str) -> HookListKey {
        let path = format!("{}.{list}", self.crate_config_path(crate_name));
        let from_defaults = self.hook_keys.from_defaults.get(&path).cloned();
        HookListKey {
            path,
            from_defaults,
        }
    }

    /// The key of a crate's block list (`before.hooks`).
    pub fn crate_block_hook_key(
        &self,
        crate_name: &str,
        block: &str,
        cfg: &HooksConfig,
    ) -> HookListKey {
        self.crate_hook_list_key(crate_name, &format!("{block}.{}", cfg.list_name()))
    }
}

#[cfg(test)]
mod tests;
