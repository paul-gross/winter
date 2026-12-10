//! The module dependency graph: each adopted extension that declares a manifest, with its `requires`.
//!
//! The graph is read-only. [`build`] takes the read side of the file port and nothing else, and writes no
//! record; [`inspect`] adds the diagnostics handle and reports each extension it skipped.

use std::collections::BTreeMap;
use std::path::Path;

use crate::config_load;
use crate::config_model::Workspace;
use crate::diagnostics::{self, Diagnostics, Record};
use crate::extensions::{self, Contribution, ExtensionSet, ManifestError};
use crate::files::ReadFiles;
use crate::logging::Level;
use crate::termination::ConfigError;

const ORIGIN: &str = "graph";

/// One module of the graph and the module names its manifest declares it requires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleNode {
    pub name: String,
    /// As the manifest declares them: unsorted, with duplicates, and including names that match no node.
    pub requires: Vec<String>,
}

/// The nodes of the graph, sorted by name, and the extensions whose manifest did not load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Graph {
    pub nodes: Vec<ModuleNode>,
    /// Each skipped extension and the reason, in the order of the set.
    pub skipped: Vec<(String, ManifestError)>,
}

impl Graph {
    /// The `requires` of each node, by name.
    #[must_use]
    pub fn adjacency(&self) -> BTreeMap<&str, &[String]> {
        self.nodes
            .iter()
            .map(|node| (node.name.as_str(), node.requires.as_slice()))
            .collect()
    }
}

/// The graph of the extensions of `set` that the adoption gate lets contribute `requires`.
///
/// A manifest that does not load is skipped, not fatal. Nodes are sorted by name, bytewise.
pub fn build(files: &dyn ReadFiles, workspace: &Workspace, set: &ExtensionSet) -> Graph {
    let mut nodes = Vec::new();
    let mut skipped = Vec::new();
    for extension in &set.extensions {
        if !extensions::adopts(
            workspace.config.adopt_extensions,
            extension,
            Contribution::Requires,
        ) {
            continue;
        }
        match extensions::load_manifest(files, extension, extension.manifest) {
            Ok(manifest) => nodes.push(ModuleNode {
                name: extension.name.clone(),
                requires: manifest.requires,
            }),
            Err(error) => skipped.push((extension.name.clone(), error)),
        }
    }
    nodes.sort_by(|a, b| a.name.cmp(&b.name));
    Graph { nodes, skipped }
}

/// The graph of the workspace at `start`, with one warning for each skipped extension.
///
/// # Errors
///
/// The [`ConfigError`] of the load of the workspace, before anything is resolved or written.
pub fn inspect(
    files: &dyn ReadFiles,
    start: &Path,
    diagnostics: &mut Diagnostics<'_>,
) -> Result<Graph, ConfigError> {
    let workspace = config_load::load(files, start)?;
    let set = extensions::resolve(files, &workspace);
    let graph = build(files, &workspace, &set);
    for (name, error) in &graph.skipped {
        let message = format!("skipping {name} in dependency graph — {error}");
        diagnostics::record(
            diagnostics.err,
            diagnostics.log,
            &Record {
                level: Level::Warning,
                origin: ORIGIN,
                message: &message,
                only_when_switched: false,
            },
        );
    }
    Ok(graph)
}
