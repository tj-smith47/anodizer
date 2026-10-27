//! Anchors of configuration reference sections that no longer exist.
//!
//! The reference once gave every path to a struct a section of its own
//! (`defaults.archives`, `crates[].after.hooks`); it now documents each struct
//! once. A link someone saved to one of those sections keeps landing on the
//! struct's documentation through an `<a id>` placed above the section that
//! documents it now.

use super::{field_structs, section_anchor, struct_fields};
use serde_json::{Map, Value};
use std::collections::HashMap;

/// The section names the reference used to emit, one per line.
pub(super) const RETIRED_SECTIONS: &str = include_str!("retired_sections.txt");

/// The definition a section path documents: `crates[].publish.homebrew_cask`
/// read field by field from the root, `[]` and `.<key>` stepping into a
/// list's or map's value.
pub(super) fn def_at_path(
    root_props: &Map<String, Value>,
    defs: &Map<String, Value>,
    path: &str,
) -> Option<String> {
    let mut structs: Option<Vec<String>> = None;
    for segment in path.split('.') {
        if segment == "<key>" {
            continue;
        }
        let field = segment.trim_end_matches("[]");
        let schema = match &structs {
            None => root_props.get(field)?,
            Some(current) => current.iter().find_map(|def| {
                struct_fields(defs, def)
                    .into_iter()
                    .find(|(name, _)| name.as_str() == field)
                    .map(|(_, schema)| schema)
            })?,
        };
        structs = Some(field_structs(defs, schema));
    }
    structs?.into_iter().next()
}

/// The `<a id>` line to place above each section, keyed by section name:
/// every retired section's anchor, above the section that documents its
/// struct now. A retired path that no longer reaches a documented struct is
/// an error, so the list cannot hold a link to nothing.
pub(super) fn retired_anchor_lines(
    root_props: &Map<String, Value>,
    defs: &Map<String, Value>,
    home_of: &HashMap<String, String>,
) -> Result<HashMap<String, String>, String> {
    let mut lines: HashMap<String, Vec<String>> = HashMap::new();
    for retired in RETIRED_SECTIONS.lines().filter(|l| !l.trim().is_empty()) {
        let home = def_at_path(root_props, defs, retired)
            .and_then(|def| home_of.get(&def))
            .ok_or_else(|| {
                format!(
                    "retired section `{retired}` (gen_docs/retired_sections.txt) no longer \
                     reaches a documented struct; remove it or point it at one"
                )
            })?;
        lines
            .entry(home.clone())
            .or_default()
            .push(format!("<a id=\"{}\"></a>", section_anchor(retired)));
    }
    Ok(lines
        .into_iter()
        .map(|(home, ids)| (home, ids.join(" ")))
        .collect())
}
