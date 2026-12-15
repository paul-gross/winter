//! Detection of what the old plugin mechanism left behind.
//!
//! A legacy plugin is a `plugin.py` beside, or instead of, a `winter-plugin.toml`; a legacy binding is a
//! `plugin.` key binding that names no enabled action. Detection looks at a path with `is_file` and at binding
//! text: it never reads, imports, or runs a plugin.

use std::path::{Path, PathBuf};

use crate::config_model::Keybindings;
use crate::files::ReadFiles;

use super::PluginSource;

/// The topic that says how to replace each legacy case.
pub const MIGRATION_GUIDE: &str = "winter-workspace context dashboard";

const LEGACY_FILE: &str = "plugin.py";
const PREFIX: &str = "plugin.";

/// Something of the old mechanism that no longer runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginLegacy {
    /// A `plugin.py` that is never read.
    File {
        path: PathBuf,
        /// Its directory also holds a `winter-plugin.toml`, which is handled as usual.
        beside_replacement: bool,
    },
    /// A binding whose id starts with `plugin.` and names no enabled plugin's action, with its value as written.
    UnresolvedBinding { id: String, key: String },
}

impl PluginLegacy {
    /// The topic that explains this row.
    pub fn guide(&self) -> &'static str {
        MIGRATION_GUIDE
    }
}

/// A `plugin.py` in each of `directories`, once per directory.
pub(super) fn files(files: &dyn ReadFiles, directories: &[PathBuf]) -> Vec<PluginLegacy> {
    let mut seen: Vec<&Path> = Vec::new();
    let mut found = Vec::new();
    for directory in directories {
        if seen.contains(&directory.as_path()) {
            continue;
        }
        seen.push(directory);
        let path = directory.join(LEGACY_FILE);
        if files.is_file(&path) {
            found.push(PluginLegacy::File {
                path,
                beside_replacement: files.is_file(&directory.join("winter-plugin.toml")),
            });
        }
    }
    found
}

/// The `plugin.` bindings that name no action of an enabled plugin of `sources`.
pub(super) fn unresolved(keybindings: &Keybindings, sources: &[PluginSource]) -> Vec<PluginLegacy> {
    let resolves = |id: &str| {
        sources
            .iter()
            .filter(|source| source.is_enabled())
            .any(|source| {
                let Some(plugin) = &source.id else {
                    return false;
                };
                source
                    .actions
                    .iter()
                    .any(|action| id == format!("{PREFIX}{plugin}.{}", action.id))
            })
    };
    keybindings
        .bindings
        .iter()
        .filter(|(id, _)| id.starts_with(PREFIX) && !resolves(id))
        .map(|(id, value)| PluginLegacy::UnresolvedBinding {
            id: id.clone(),
            key: value.text.clone(),
        })
        .collect()
}
