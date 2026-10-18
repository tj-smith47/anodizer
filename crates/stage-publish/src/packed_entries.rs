//! The repository-level entries that pack the run's artifacts (an npm
//! package, a PyPI project, a homebrew-core formula, a top-level cask, an
//! Iru library item), each with the rule for what it packs, so every reader
//! of an entry's owner reads the same list and the same rule.

use anodizer_core::config::Config;
use anodizer_core::context::Context;
use anodizer_core::crate_scope::EntryPacks;
use std::collections::BTreeMap;

/// One repository-level entry that packs the run's artifacts.
#[derive(Debug, Clone)]
pub struct PackedEntry {
    /// The publisher that publishes it (`npm`, `pypi`, `homebrew-core`,
    /// `homebrew`, `iru`).
    pub publisher: &'static str,
    /// The entry's config key (`npms[0]`, `iru`), the key its run record
    /// names its owner under.
    pub key: String,
    /// The key with the entry's `name:` when it sets one (`npms[0]
    /// (demo-cli)`), for a message.
    pub label: String,
    /// The entry's `ids:`.
    pub ids: Option<Vec<String>>,
    /// What it packs.
    pub packs: EntryPacks,
}

/// Every repository-level entry of `config` that packs the run's artifacts,
/// in config order.
pub fn packed_entries(config: &Config) -> Vec<PackedEntry> {
    let mut out = Vec::new();
    let mut add = |publisher: &'static str,
                   kind: &str,
                   i: Option<usize>,
                   name: Option<&str>,
                   ids: Option<&Vec<String>>,
                   packs: EntryPacks| {
        let key = match i {
            Some(i) => format!("{kind}[{i}]"),
            None => kind.to_string(),
        };
        let label = match name {
            Some(n) if !n.is_empty() => format!("{key} ({n})"),
            _ => key.clone(),
        };
        out.push(PackedEntry {
            publisher,
            key,
            label,
            ids: ids.cloned(),
            packs,
        });
    };
    for (i, e) in config.npms.iter().flatten().enumerate() {
        add(
            crate::npm::NpmPublisher::PUBLISHER_NAME,
            "npms",
            Some(i),
            e.name.as_deref(),
            e.ids.as_ref(),
            crate::npm::PACKS,
        );
    }
    for (i, e) in config.pypis.iter().flatten().enumerate() {
        add(
            crate::pypi::PypiPublisher::PUBLISHER_NAME,
            "pypis",
            Some(i),
            e.name.as_deref(),
            e.ids.as_ref(),
            crate::pypi::PACKS,
        );
    }
    for (i, e) in config.homebrew_cores.iter().flatten().enumerate() {
        add(
            crate::homebrew_core::publisher::HomebrewCorePublisher::PUBLISHER_NAME,
            "homebrew_cores",
            Some(i),
            e.name.as_deref(),
            e.ids.as_ref(),
            crate::homebrew_core::PACKS,
        );
    }
    for (i, e) in config.homebrew_casks.iter().flatten().enumerate() {
        add(
            crate::homebrew::publisher::HomebrewPublisher::PUBLISHER_NAME,
            "homebrew_casks",
            Some(i),
            e.name.as_deref(),
            e.ids.as_ref(),
            crate::homebrew::TOP_LEVEL_CASK_PACKS,
        );
    }
    if !config.iru.creates() && !config.iru.url.as_deref().unwrap_or("").trim().is_empty() {
        add(
            crate::iru::IruPublisher::PUBLISHER_NAME,
            "iru",
            None,
            None,
            config.iru.ids.as_ref(),
            crate::iru::PACKS,
        );
    }
    out
}

/// One line per entry no run can own
/// ([`anodizer_core::crate_scope::unownable_entry_error`]). `check config`
/// reports each as an error, and `release` and `preflight` refuse to start
/// with the same lines, before any publisher runs.
pub fn unownable_entry_errors(config: &Config) -> Vec<String> {
    packed_entries(config)
        .iter()
        .filter_map(|e| {
            anodizer_core::crate_scope::unownable_entry_error(
                config,
                &e.label,
                e.ids.as_deref(),
                &e.packs,
            )
        })
        .collect()
}

/// The owner this run gives each of `publisher`'s packed entries, keyed by
/// the entry's config key, for its run record row
/// ([`anodizer_core::publish_report::PublisherResult::entry_owners`]).
/// Read through the function the publisher reads
/// ([`anodizer_core::crate_scope::packing_entry_owner`]) over the same
/// context, so the record names the crate the run published under. Empty
/// for a publisher with no packed entry.
pub fn entry_owner_record(ctx: &Context, publisher: &str) -> BTreeMap<String, String> {
    packed_entries(&ctx.config)
        .into_iter()
        .filter(|e| e.publisher == publisher)
        .map(|e| {
            let owner =
                anodizer_core::crate_scope::packing_entry_owner(ctx, e.ids.as_deref(), &e.packs);
            (e.key, owner)
        })
        .collect()
}

/// Refuse a config with an entry no run can own
/// ([`unownable_entry_errors`]), one line per entry, the lines `check
/// config` prints. `release` and `preflight` call it before any stage runs,
/// so such a config fails at the start of the run, not at its publisher.
pub fn refuse_unownable_entries(config: &Config) -> anyhow::Result<()> {
    let errors = unownable_entry_errors(config);
    if errors.is_empty() {
        return Ok(());
    }
    anyhow::bail!("{}", errors.join("\n"))
}
