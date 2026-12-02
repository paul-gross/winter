//! The resolved extension membership of declared repositories.

mod manifest;

use std::path::PathBuf;

use crate::config_model::{LoadMode, ProjectRepository, StandaloneRepository, Workspace};
use crate::files::ReadFiles;
use crate::workspace_files::standalone_location;

/// The declaration that supplies an extension's source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionKind {
    Standalone,
    Project,
}

/// How a repository participates in extension consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Membership {
    Adopted,
    ContextOnly,
    OptedOut,
}

/// A declared repository resolved for extension consumers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extension {
    pub name: String,
    pub kind: ExtensionKind,
    pub membership: Membership,
    pub manifest: bool,
    pub source: PathBuf,
    pub prefix: Option<String>,
    pub load: Option<LoadMode>,
    pub entry: Option<Vec<String>>,
    pub config_dir: PathBuf,
}

/// The ordered members of each membership class.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExtensionSet {
    pub extensions: Vec<Extension>,
    pub context_only: Vec<Extension>,
    pub opted_out: Vec<Extension>,
}

/// A repository's declarations and paths, before filesystem facts are obtained.
struct Declaration {
    name: String,
    kind: ExtensionKind,
    enabled: bool,
    source: PathBuf,
    config_dir: PathBuf,
    prefix: Option<String>,
    load: Option<LoadMode>,
    entry: Option<Vec<String>>,
}

/// First declaration fixes position and paths; the first specified override wins, and any opt-out wins.
fn declarations(workspace: &Workspace) -> Vec<Declaration> {
    let root = &workspace.root;
    let mut result: Vec<Declaration> = Vec::new();
    for standalone in &workspace.config.standalone_repositories {
        let common = &standalone.common;
        if let Some(existing) = result.iter_mut().find(|d| d.name == common.name) {
            merge_common(existing, common);
        } else {
            result.push(standalone_declaration(root, standalone));
        }
    }
    for project in &workspace.config.project_repositories {
        let common = &project.common;
        if let Some(existing) = result.iter_mut().find(|d| d.name == common.name) {
            merge_common(existing, common);
        } else {
            result.push(project_declaration(root, project));
        }
    }
    result
}

fn merge_common(declaration: &mut Declaration, common: &crate::config_model::RepositoryCommon) {
    declaration.enabled &= common.extension;
    declaration.load = declaration.load.or(common.load);
    if declaration.entry.is_none() {
        declaration.entry.clone_from(&common.entry);
    }
}

fn standalone_declaration(
    root: &std::path::Path,
    standalone: &StandaloneRepository,
) -> Declaration {
    let common = &standalone.common;
    Declaration {
        name: common.name.clone(),
        kind: ExtensionKind::Standalone,
        enabled: common.extension,
        source: standalone_location(root, &common.name, &standalone.path),
        config_dir: root.join(&standalone.config_dir),
        prefix: standalone.prefix.clone(),
        load: common.load,
        entry: common.entry.clone(),
    }
}

fn project_declaration(root: &std::path::Path, project: &ProjectRepository) -> Declaration {
    let common = &project.common;
    Declaration {
        name: common.name.clone(),
        kind: ExtensionKind::Project,
        enabled: common.extension,
        source: root.join("projects").join(&common.name),
        config_dir: root.join(".winter/config").join(&common.name),
        prefix: None,
        load: common.load,
        entry: common.entry.clone(),
    }
}

fn membership(declaration: &Declaration, manifest: bool) -> Option<Membership> {
    if !declaration.enabled {
        Some(Membership::OptedOut)
    } else if declaration.kind == ExtensionKind::Standalone || manifest {
        Some(Membership::Adopted)
    } else if declaration.load == Some(LoadMode::None)
        || (declaration.load.is_none() && declaration.entry.is_none())
    {
        None
    } else {
        Some(Membership::ContextOnly)
    }
}

/// Resolve a configuration snapshot, probing each distinct repository's source once.
pub fn resolve(files: &dyn ReadFiles, workspace: &Workspace) -> ExtensionSet {
    let mut set = ExtensionSet::default();
    for declaration in declarations(workspace) {
        let manifest = files.is_file(&declaration.source.join("winter-ext.toml"));
        let Some(membership) = membership(&declaration, manifest) else {
            continue;
        };
        let extension = Extension {
            name: declaration.name,
            kind: declaration.kind,
            membership,
            manifest,
            source: declaration.source,
            config_dir: files.resolve(&declaration.config_dir),
            prefix: declaration.prefix,
            load: declaration.load,
            entry: declaration.entry,
        };
        match membership {
            Membership::Adopted => set.extensions.push(extension),
            Membership::ContextOnly => set.context_only.push(extension),
            Membership::OptedOut => set.opted_out.push(extension),
        }
    }
    set
}

/// Refresh only the manifest flag after a checkout changes.
pub fn refresh_manifest(files: &dyn ReadFiles, extension: &mut Extension) {
    extension.manifest = files.is_file(&extension.source.join("winter-ext.toml"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn membership_is_a_pure_decision_over_declarations_and_manifest_presence() {
        let mut d = Declaration {
            name: "repo".into(),
            kind: ExtensionKind::Project,
            enabled: true,
            source: PathBuf::new(),
            config_dir: PathBuf::new(),
            prefix: None,
            load: None,
            entry: None,
        };
        assert_eq!(membership(&d, false), None);
        assert_eq!(membership(&d, true), Some(Membership::Adopted));
        d.load = Some(LoadMode::Lazy);
        assert_eq!(membership(&d, false), Some(Membership::ContextOnly));
        d.load = Some(LoadMode::None);
        assert_eq!(membership(&d, false), None);
        d.kind = ExtensionKind::Standalone;
        assert_eq!(membership(&d, false), Some(Membership::Adopted));
        d.enabled = false;
        assert_eq!(membership(&d, true), Some(Membership::OptedOut));
    }
}
