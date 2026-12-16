//! The dashboard's plugin registry: every plugin declaration found at launch, and why each source is or is not
//! enabled.
//!
//! Resolution reads declarations once and starts no program. A personal source is enabled by being installed under
//! the launch home. A workspace or extension source is enabled only by a grant whose literal workspace root, plugin
//! directory, and id equal what they resolve to. A trusted id claimed by more than one source disables every claimant.
//! The result is launch-only: nothing rescans, and [`PluginRegistry::recheck`] only confirms a registered source is
//! still where it was.

mod grants;
mod legacy;
#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::config_model::{AdoptExtensions, Workspace};
use crate::extensions::{self, Contribution, Extension, Membership};
use crate::files::ReadFiles;
use crate::process::Homes;
use crate::workspace_files::standalone_location;

use super::plugin_manifest::{self, Command, Decoded, Failure, Mode, Scope};

pub use grants::{GrantFault, GrantStatus, RecordProblem};
pub use legacy::{MIGRATION_GUIDE, PluginLegacy};

const DECLARATION: &str = "winter-plugin.toml";

/// Where a plugin source lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// `~/.config/winter/plugins/<id>`.
    Personal,
    /// `<root>/.winter/plugins/<id>`.
    Workspace,
    /// The source checkout of an extension.
    Extension,
}

/// Why a source's declaration cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unusable {
    Unreadable,
    NotUtf8,
    Declaration(Failure),
}

/// Why an extension's declaration is not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum AdoptionRefusal {
    #[error("adopt_extensions is none")]
    AdoptionOff,
    #[error("the extension is not adopted")]
    NotAdopted(Membership),
    #[error("the extension has no winter-ext.toml")]
    NoManifest,
}

/// Whether a source is enabled, and if not, why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceState {
    Enabled,
    /// A workspace or extension source with no matching grant.
    NotGranted,
    /// Another trusted source claims the same id; every claimant is disabled. `others` are their directories.
    Duplicate {
        others: Vec<PathBuf>,
    },
    Invalid(Unusable),
    /// An extension that adoption does not take a dashboard contribution from.
    Refused(AdoptionRefusal),
}

/// An action of an enabled plugin, as declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginAction {
    pub id: String,
    pub title: String,
    pub key: String,
    /// The scopes it applies to, as declared.
    pub scopes: Vec<Scope>,
    /// The observation it requires, if any.
    pub requires: Option<String>,
    pub(crate) mode: Mode,
    pub(crate) command: Command,
}

/// An observer of an enabled plugin, as declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginObservation {
    pub id: String,
    /// The subjects it observes: environment headers, worktrees, or both.
    pub scopes: Vec<Scope>,
    pub(crate) command: Command,
}

/// One declaration found at launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSource {
    pub kind: SourceKind,
    /// The extension's name, for an extension source.
    pub owner: Option<String>,
    /// The plugin directory where it was found, before any link was followed.
    pub declared: PathBuf,
    /// The plugin directory with every link followed.
    pub directory: PathBuf,
    /// The id the source claims: its directory's name for a personal or workspace source, otherwise the declared id.
    pub id: Option<String>,
    pub state: SourceState,
    /// The actions of an enabled source; empty otherwise.
    pub actions: Vec<PluginAction>,
    /// The observers of an enabled source, in declaration order; empty otherwise.
    pub observations: Vec<PluginObservation>,
}

impl PluginSource {
    pub fn is_enabled(&self) -> bool {
        self.state == SourceState::Enabled
    }
}

/// Why a registered source can no longer be launched without a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RestartReason {
    #[error("the plugin directory now leads somewhere else")]
    Moved,
    #[error("the plugin's declaration is gone")]
    Removed,
    #[error("the workspace root now leads somewhere else")]
    WorkspaceMoved,
}

/// The answer of [`PluginRegistry::recheck`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recheck {
    /// The source is where it was registered.
    Current,
    /// The source is not where it was registered: refuse, and ask the person to restart the dashboard.
    Restart(RestartReason),
}

/// What was found at launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginRegistry {
    launch_root: PathBuf,
    root: PathBuf,
    sources: Vec<PluginSource>,
    grants: GrantStatus,
    legacy: Vec<PluginLegacy>,
}

impl PluginRegistry {
    /// A registry that found nothing, for tests that draw a session.
    #[cfg(test)]
    pub(crate) fn empty() -> Self {
        Self {
            launch_root: PathBuf::from("/"),
            root: PathBuf::from("/"),
            sources: Vec::new(),
            grants: GrantStatus::Absent,
            legacy: Vec::new(),
        }
    }

    /// Every declaration found: personal, then workspace, then extension sources, each in name order.
    pub fn sources(&self) -> &[PluginSource] {
        &self.sources
    }

    pub fn grants(&self) -> &GrantStatus {
        &self.grants
    }

    /// The legacy files, then the unresolved bindings.
    pub fn legacy(&self) -> &[PluginLegacy] {
        &self.legacy
    }

    /// Whether `source` is still where it was registered. It reads no declaration and registers nothing.
    pub fn recheck(&self, files: &dyn ReadFiles, source: &PluginSource) -> Recheck {
        if files.resolve(&source.declared) != source.directory {
            return Recheck::Restart(RestartReason::Moved);
        }
        if !files.is_file(&source.directory.join(DECLARATION)) {
            return Recheck::Restart(RestartReason::Removed);
        }
        if source.kind != SourceKind::Personal && files.resolve(&self.launch_root) != self.root {
            return Recheck::Restart(RestartReason::WorkspaceMoved);
        }
        Recheck::Current
    }
}

/// A source before duplicates are settled.
struct Pending {
    source: PluginSource,
    trusted: bool,
}

/// Finds every plugin declaration of the launch workspace and decides which are enabled.
pub fn resolve_plugins(
    files: &dyn ReadFiles,
    homes: &Homes,
    workspace: &Workspace,
) -> PluginRegistry {
    let config_dir = homes.own.as_ref().map(|home| home.join(".config/winter"));
    let root = files.resolve(&workspace.root);
    let (grants, status) = grants::read(
        files,
        config_dir
            .as_ref()
            .map(|dir| dir.join("dashboard.toml"))
            .as_deref(),
    );
    let trusts =
        |source: &PluginSource| match (&source.id, root.to_str(), source.directory.to_str()) {
            (Some(id), Some(root), Some(directory)) => grants.iter().any(|grant| {
                grant.workspace == root && grant.directory == directory && grant.id == *id
            }),
            _ => false,
        };

    let set = extensions::resolve(files, workspace);
    let mode = workspace.config.adopt_extensions;
    let personal = config_dir.map(|dir| dir.join("plugins"));
    let workspace_plugins = workspace.root.join(".winter/plugins");

    let mut pending = Vec::new();
    for (kind, parent) in [
        (SourceKind::Personal, personal.as_deref()),
        (SourceKind::Workspace, Some(workspace_plugins.as_path())),
    ] {
        let Some(parent) = parent else { continue };
        for (name, directory) in plugin_directories(files, parent) {
            if files.is_file(&directory.join(DECLARATION)) {
                pending.push(examine(
                    files,
                    kind,
                    None,
                    directory,
                    Some(&name),
                    None,
                    &trusts,
                ));
            }
        }
    }
    let members = [&set.extensions, &set.context_only, &set.opted_out];
    for extension in members.into_iter().flatten() {
        if files.is_file(&extension.source.join(DECLARATION)) {
            let refusal = (!extensions::adopts(mode, extension, Contribution::Dashboard))
                .then(|| refusal(mode, extension));
            pending.push(examine(
                files,
                SourceKind::Extension,
                Some(extension.name.clone()),
                extension.source.clone(),
                None,
                refusal,
                &trusts,
            ));
        }
    }

    settle_duplicates(&mut pending);
    let sources: Vec<PluginSource> = pending.into_iter().map(|pending| pending.source).collect();

    let mut legacy_directories: Vec<PathBuf> =
        [personal.as_deref(), Some(workspace_plugins.as_path())]
            .into_iter()
            .flatten()
            .flat_map(|parent| plugin_directories(files, parent))
            .map(|(_, directory)| directory)
            .collect();
    legacy_directories.extend(
        workspace
            .config
            .standalone_repositories
            .iter()
            .map(|repository| {
                standalone_location(&workspace.root, &repository.common.name, &repository.path)
            }),
    );
    legacy_directories.extend(
        set.extensions
            .iter()
            .map(|extension| extension.source.clone()),
    );
    let mut legacy = legacy::files(files, &legacy_directories);
    legacy.extend(legacy::unresolved(&workspace.config.keybindings, &sources));

    PluginRegistry {
        launch_root: workspace.root.clone(),
        root,
        sources,
        grants: status,
        legacy,
    }
}

fn refusal(mode: AdoptExtensions, extension: &Extension) -> AdoptionRefusal {
    if mode == AdoptExtensions::None {
        AdoptionRefusal::AdoptionOff
    } else if extension.membership != Membership::Adopted {
        AdoptionRefusal::NotAdopted(extension.membership)
    } else {
        AdoptionRefusal::NoManifest
    }
}

/// The directories directly under `parent`, by name.
fn plugin_directories(files: &dyn ReadFiles, parent: &Path) -> Vec<(String, PathBuf)> {
    let mut names: Vec<OsString> = files.entries(parent).unwrap_or_default();
    names.sort();
    names
        .into_iter()
        .map(|name| (name.to_string_lossy().into_owned(), parent.join(name)))
        .filter(|(_, directory)| files.is_dir(directory))
        .collect()
}

/// Decodes one source and decides whether it is trusted. `basename` is the directory name a personal or workspace
/// plugin's id must equal.
fn examine(
    files: &dyn ReadFiles,
    kind: SourceKind,
    owner: Option<String>,
    declared: PathBuf,
    basename: Option<&str>,
    refusal: Option<AdoptionRefusal>,
    trusts: &dyn Fn(&PluginSource) -> bool,
) -> Pending {
    let directory = files.resolve(&declared);
    let mut source = PluginSource {
        kind,
        owner,
        declared,
        directory,
        id: basename.map(str::to_owned),
        state: SourceState::NotGranted,
        actions: Vec::new(),
        observations: Vec::new(),
    };
    if let Some(refusal) = refusal {
        source.state = SourceState::Refused(refusal);
        return Pending {
            source,
            trusted: false,
        };
    }
    let declaration = read(files, &source.declared.join(DECLARATION), basename);
    let mut decoded = None;
    let mut unusable = None;
    match declaration {
        Ok(found) => {
            source.id = Some(found.manifest.id.clone());
            decoded = Some(found);
        }
        Err(problem) => {
            if let Unusable::Declaration(failure) = &problem {
                source.id = basename.map(str::to_owned).or_else(|| failure.id.clone());
            }
            unusable = Some(problem);
        }
    }
    let trusted = kind == SourceKind::Personal || trusts(&source);
    source.state = match (trusted, unusable) {
        (false, _) => SourceState::NotGranted,
        (true, Some(problem)) => SourceState::Invalid(problem),
        (true, None) => SourceState::Enabled,
    };
    if source.is_enabled()
        && let Some(Decoded { manifest, .. }) = decoded
    {
        source.actions = manifest
            .actions
            .into_iter()
            .map(|action| PluginAction {
                id: action.id,
                title: action.title,
                key: action.key,
                scopes: action.scopes,
                requires: action.requires,
                mode: action.mode,
                command: action.command,
            })
            .collect();
        source.observations = manifest
            .observations
            .into_iter()
            .map(|observation| PluginObservation {
                id: observation.id,
                scopes: observation.scopes,
                command: observation.command,
            })
            .collect();
    }
    Pending { source, trusted }
}

fn read(files: &dyn ReadFiles, file: &Path, basename: Option<&str>) -> Result<Decoded, Unusable> {
    let bytes = match files.read(file) {
        Ok(Some(bytes)) => bytes,
        _ => return Err(Unusable::Unreadable),
    };
    let text = String::from_utf8(bytes).map_err(|_| Unusable::NotUtf8)?;
    plugin_manifest::decode(&text, basename).map_err(Unusable::Declaration)
}

/// Disables every trusted source whose id another trusted source also claims. An untrusted source never counts.
fn settle_duplicates(pending: &mut [Pending]) {
    let claims: Vec<(usize, String, PathBuf)> = pending
        .iter()
        .enumerate()
        .filter(|(_, pending)| pending.trusted)
        .filter_map(|(index, pending)| {
            let id = pending.source.id.clone()?;
            Some((index, id, pending.source.directory.clone()))
        })
        .collect();
    for (index, id, _) in &claims {
        let others: Vec<PathBuf> = claims
            .iter()
            .filter(|(other, other_id, _)| other != index && other_id == id)
            .map(|(_, _, directory)| directory.clone())
            .collect();
        if !others.is_empty() {
            let source = &mut pending[*index].source;
            source.state = SourceState::Duplicate { others };
            source.actions.clear();
            source.observations.clear();
        }
    }
}
