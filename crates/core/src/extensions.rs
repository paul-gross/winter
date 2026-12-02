//! The resolved extension membership of declared repositories.

mod manifest;

use std::path::PathBuf;

use crate::config_model::{LoadMode, Workspace};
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

/// Resolve a configuration snapshot, probing each distinct repository's source once.
pub fn resolve(files: &dyn ReadFiles, workspace: &Workspace) -> ExtensionSet {
    let mut set = ExtensionSet::default();
    let root = &workspace.root;
    let projects = &workspace.config.project_repositories;
    let standalones = &workspace.config.standalone_repositories;

    for standalone in standalones {
        let common = &standalone.common;
        let project = projects.iter().find(|p| p.common.name == common.name);
        let source = standalone_location(root, &common.name, &standalone.path);
        let membership = if common.extension && project.is_none_or(|p| p.common.extension) {
            Membership::Adopted
        } else {
            Membership::OptedOut
        };
        let extension = Extension {
            name: common.name.clone(),
            kind: ExtensionKind::Standalone,
            membership,
            manifest: files.is_file(&source.join("winter-ext.toml")),
            source,
            prefix: standalone.prefix.clone(),
            load: common.load.or_else(|| project.and_then(|p| p.common.load)),
            entry: common
                .entry
                .clone()
                .or_else(|| project.and_then(|p| p.common.entry.clone())),
            config_dir: files.resolve(&root.join(&standalone.config_dir)),
        };
        match membership {
            Membership::Adopted => set.extensions.push(extension),
            Membership::OptedOut => set.opted_out.push(extension),
            Membership::ContextOnly => unreachable!(),
        }
    }

    for project in projects {
        let common = &project.common;
        if standalones.iter().any(|s| s.common.name == common.name) {
            continue;
        }
        let source = root.join("projects").join(&common.name);
        let manifest = files.is_file(&source.join("winter-ext.toml"));
        let membership = if !common.extension {
            Membership::OptedOut
        } else if manifest {
            Membership::Adopted
        } else if common.load == Some(LoadMode::None)
            || (common.load.is_none() && common.entry.is_none())
        {
            continue;
        } else {
            Membership::ContextOnly
        };
        let extension = Extension {
            name: common.name.clone(),
            kind: ExtensionKind::Project,
            membership,
            manifest,
            source,
            prefix: None,
            load: common.load,
            entry: common.entry.clone(),
            config_dir: files.resolve(&root.join(".winter/config").join(&common.name)),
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
