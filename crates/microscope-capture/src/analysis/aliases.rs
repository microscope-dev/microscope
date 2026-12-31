//! Shared-code symbol alias groups (e.g. LLVM ICF or ELF weak/strong aliases
//! pointing at identical machine-code ranges).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::capture::Capture;

pub const SETTING_KEY: &str = "symbol aliases";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolAliasGroup {
    pub primary: String,
    pub aliases: Vec<String>,
    pub module: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_build_id: Option<String>,
    pub start: u64,
    pub end: u64,
}

#[must_use]
pub fn parse_symbol_aliases(capture: &Capture) -> Vec<SymbolAliasGroup> {
    let Some(raw) = capture.setting(SETTING_KEY) else {
        return Vec::new();
    };
    parse_symbol_aliases_str(raw)
}

#[must_use]
pub fn parse_symbol_aliases_str(raw: &str) -> Vec<SymbolAliasGroup> {
    serde_json::from_str::<Vec<SymbolAliasGroup>>(raw).unwrap_or_default()
}

/// Merges two sets of alias groups, deduplicating by `(module, start, end, primary)`.
#[must_use]
pub fn merge_symbol_aliases(existing: Option<&str>, extra: &[SymbolAliasGroup]) -> Option<String> {
    let mut groups: BTreeMap<(String, u64, u64, String), SymbolAliasGroup> = BTreeMap::new();
    let mut insert = |group: SymbolAliasGroup| {
        let key = (
            group.module.clone(),
            group.start,
            group.end,
            group.primary.clone(),
        );
        groups
            .entry(key)
            .and_modify(|entry| {
                for alias in &group.aliases {
                    if alias != &entry.primary && !entry.aliases.contains(alias) {
                        entry.aliases.push(alias.clone());
                    }
                }
                entry.aliases.sort_unstable();
                if entry.module_build_id.is_none() {
                    entry.module_build_id.clone_from(&group.module_build_id);
                }
            })
            .or_insert_with(|| {
                let mut g = group;
                g.aliases.retain(|a| a != &g.primary);
                g.aliases.sort_unstable();
                g.aliases.dedup();
                g
            });
    };
    if let Some(raw) = existing {
        for group in parse_symbol_aliases_str(raw) {
            insert(group);
        }
    }
    for group in extra {
        insert(group.clone());
    }
    let merged: Vec<SymbolAliasGroup> = groups
        .into_values()
        .filter(|g| !g.aliases.is_empty())
        .collect();
    if merged.is_empty() {
        return None;
    }
    serde_json::to_string(&merged).ok()
}
