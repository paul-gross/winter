//! What a focused area of the dashboard names: a logical identity with an ordered scope chain, the selection and
//! context a snapshot projects it into, and the pre-launch check that confirms a captured selection against disk.
//!
//! An identity is a name, never a row or column offset. A selection holds only what the one snapshot it was
//! projected from read, under the configuration that snapshot was read under. An unavailable or stale target is
//! refused; it never resolves to a less specific scope or to another checkout.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::collect::{EnvState, Environment as EnvironmentRead, Read};
use super::detail::TableTarget;
use super::plugin_manifest::Scope;
use crate::config_load;
use crate::config_model::Workspace as Loaded;
use crate::fan_out::{Group, STATUS_PROBES, fan_out};
use crate::files::ReadFiles;
use crate::programs::RunPrograms;
use crate::status::{self, HeadIdentity, Probed};
use crate::targets;
use crate::trace::CommandTracer;
use crate::workspace_files::standalone_location;

#[cfg(test)]
#[path = "selection_tests.rs"]
mod tests;

/// The accepted snapshot a screen's focus was read from: the configuration it was read under and the environment
/// reads it holds. A request is projected from this, never from disk.
pub(crate) struct Snapshot<'a> {
    pub workspace: &'a Loaded,
    pub environments: &'a [EnvironmentRead],
}

/// What a focused area of a screen names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FocusIdentity {
    /// Loading without a snapshot, or a screen that names nothing.
    None,
    /// A repository-only label: the workspace and no more.
    Workspace,
    /// An environment label.
    Environment { environment: String },
    /// A worktree cell, present or absent, or a row of the worktree detail.
    Worktree {
        environment: String,
        repository: String,
    },
    /// A row of the workspace table, or the detail of one.
    Table { name: String, kind: TableTarget },
}

impl FocusIdentity {
    /// The scopes this focus applies to, most specific first. `worktree_present` is whether the worktree a
    /// [`FocusIdentity::Worktree`] names exists: an absent one applies at its environment.
    pub fn scopes(&self, worktree_present: bool) -> Vec<Scope> {
        match self {
            Self::None => Vec::new(),
            Self::Workspace
            | Self::Table {
                kind: TableTarget::Root | TableTarget::Implicit,
                ..
            } => vec![Scope::Workspace],
            Self::Environment { .. } => vec![Scope::Environment, Scope::Workspace],
            Self::Worktree { .. } if worktree_present => {
                vec![Scope::Worktree, Scope::Environment, Scope::Workspace]
            }
            Self::Worktree { .. } => vec![Scope::Environment, Scope::Workspace],
            Self::Table {
                kind: TableTarget::Standalone,
                ..
            } => vec![Scope::Standalone, Scope::Workspace],
        }
    }
}

/// The most specific scope of `chain` that `declared` holds, or `None` when it holds none of them.
pub fn resolve_scope(declared: &[Scope], chain: &[Scope]) -> Option<Scope> {
    chain.iter().copied().find(|scope| declared.contains(scope))
}

/// The workspace of a selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceInfo {
    pub root: String,
    pub main_branch: String,
}

/// A repository of a selection; `main_branch` is `None` for an empty one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    pub name: String,
    pub path: String,
    pub main_branch: Option<String>,
}

/// A worktree of a selection; a `None` branch is a detached head, a `None` upstream is none set, and a `None`
/// head is a branch with no commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub repository: Repository,
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub head: Option<String>,
}

/// An environment of a selection with its present worktrees in configuration order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentInfo {
    pub name: String,
    pub path: String,
    pub worktrees: Vec<Worktree>,
}

/// What a selection holds, by scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    Workspace,
    Environment(EnvironmentInfo),
    Worktree {
        environment: EnvironmentInfo,
        repository: Worktree,
    },
    Standalone(Repository),
}

/// The context of an action: the workspace and the selection, `version` 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    pub workspace: WorkspaceInfo,
    pub selection: Selection,
}

impl Context {
    /// The JSON of the domain: no path or name is ever lossy, since every one was checked as UTF-8 on the way in.
    pub fn to_json(&self) -> Value {
        let selection = match &self.selection {
            Selection::Workspace => json!({"scope": "workspace"}),
            Selection::Environment(environment) => {
                json!({"scope": "environment", "environment": environment_json(environment)})
            }
            Selection::Worktree {
                environment,
                repository,
            } => json!({
                "scope": "worktree",
                "environment": environment_json(environment),
                "repository": worktree_json(repository),
            }),
            Selection::Standalone(repository) => {
                json!({"scope": "standalone", "repository": repository_json(repository)})
            }
        };
        json!({
            "version": 1,
            "workspace": workspace_json(&self.workspace),
            "selection": selection,
        })
    }
}

pub(super) fn workspace_json(workspace: &WorkspaceInfo) -> Value {
    json!({
        "root": workspace.root,
        "main_branch": workspace.main_branch,
    })
}

fn repository_json(repository: &Repository) -> Value {
    json!({
        "name": repository.name,
        "path": repository.path,
        "main_branch": repository.main_branch,
    })
}

pub(super) fn worktree_json(worktree: &Worktree) -> Value {
    let mut value = repository_json(&worktree.repository);
    value["branch"] = json!(worktree.branch);
    value["upstream"] = json!(worktree.upstream);
    value["head"] = json!(worktree.head);
    value
}

pub(super) fn environment_json(environment: &EnvironmentInfo) -> Value {
    json!({
        "name": environment.name,
        "path": environment.path,
        "worktrees": environment.worktrees.iter().map(worktree_json).collect::<Vec<_>>(),
    })
}

/// Why a selection cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// The target is not on disk, or is no longer named by the configuration.
    #[error("{target} is missing")]
    Missing { target: String },
    /// The target or the configuration could not be read.
    #[error("{target} could not be read")]
    Unreadable { target: String },
    /// The target read differently than it did when it was selected.
    #[error("{what} changed since it was selected")]
    Changed { what: String },
    /// The membership of an environment, or the identity of a member, could not be read.
    #[error("the worktrees of environment {environment} could not all be read")]
    IncompleteInventory { environment: String },
    /// A value cannot be given without loss, or the scope does not apply to the focus.
    #[error("{what} is unavailable")]
    Unavailable { what: String },
}

pub(super) fn utf8(path: &Path) -> Result<String, Refusal> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Refusal::Unavailable {
            what: format!("the path {}", path.display()),
        })
}

fn text(bytes: &Option<Vec<u8>>, what: &str) -> Result<Option<String>, Refusal> {
    bytes
        .as_ref()
        .map(|bytes| {
            String::from_utf8(bytes.clone()).map_err(|_| Refusal::Unavailable {
                what: format!("a {what} that is not UTF-8"),
            })
        })
        .transpose()
}

fn repository(workspace: &Loaded, name: &str, path: &Path) -> Result<Repository, Refusal> {
    let main = workspace
        .config
        .project_repositories
        .iter()
        .find(|entry| entry.common.name == name)
        .map(|entry| entry.common.main_branch.as_str())
        .or_else(|| {
            workspace
                .config
                .standalone_repositories
                .iter()
                .find(|entry| entry.common.name == name)
                .map(|entry| entry.common.main_branch.as_str())
        })
        .unwrap_or_default();
    Ok(Repository {
        name: name.to_owned(),
        path: utf8(path)?,
        main_branch: (!main.is_empty()).then(|| main.to_owned()),
    })
}

pub(super) fn worktree(
    workspace: &Loaded,
    environment: &str,
    name: &str,
    identity: &HeadIdentity,
) -> Result<Worktree, Refusal> {
    let path = workspace.root.join(environment).join(name);
    Ok(Worktree {
        repository: repository(workspace, name, &path)?,
        branch: text(&identity.branch, "branch")?,
        upstream: text(&identity.upstream, "upstream")?,
        head: text(&identity.head, "head")?,
    })
}

/// The cell of each configured project in `read`, in configuration order, or
/// [`Refusal::IncompleteInventory`] when the environment's cells do not cover them.
pub(super) fn inventory<'a>(
    workspace: &'a Loaded,
    read: &'a EnvironmentRead,
) -> Result<impl Iterator<Item = (&'a str, &'a Read<Probed>)>, Refusal> {
    let entries = &workspace.config.project_repositories;
    match &read.state {
        EnvState::Read { cells, .. } if cells.len() == entries.len() => Ok(entries
            .iter()
            .map(|entry| entry.common.name.as_str())
            .zip(cells)),
        _ => Err(Refusal::IncompleteInventory {
            environment: read.name.clone(),
        }),
    }
}

/// The environment of `read`, listing every present worktree in configuration order.
pub(super) fn environment(
    workspace: &Loaded,
    read: &EnvironmentRead,
) -> Result<EnvironmentInfo, Refusal> {
    let mut worktrees = Vec::new();
    for (name, cell) in inventory(workspace, read)? {
        match cell {
            Read::Ok(probed) => {
                worktrees.push(worktree(workspace, &read.name, name, &probed.identity)?);
            }
            Read::Absent => {}
            Read::Unreadable => {
                return Err(Refusal::IncompleteInventory {
                    environment: read.name.clone(),
                });
            }
        }
    }
    Ok(EnvironmentInfo {
        name: read.name.clone(),
        path: utf8(&workspace.root.join(&read.name))?,
        worktrees,
    })
}

/// The workspace every request names.
pub(crate) fn workspace_info(workspace: &Loaded) -> Result<WorkspaceInfo, Refusal> {
    Ok(WorkspaceInfo {
        root: utf8(&workspace.root)?,
        main_branch: workspace.config.main_branch.clone(),
    })
}

/// The context of `focus` at `scope`, from one snapshot: the configuration `workspace` it was read under and,
/// for an environment or worktree scope, the environment read of it.
///
/// A scope outside the focus's chain, a target the snapshot shows absent, and a target that is unreadable each
/// refuse, as does any member of a member list that is unreadable.
pub(crate) fn project(
    workspace: &Loaded,
    read: Option<&EnvironmentRead>,
    focus: &FocusIdentity,
    scope: Scope,
) -> Result<Context, Refusal> {
    let present = match (focus, read) {
        (
            FocusIdentity::Worktree {
                repository: name, ..
            },
            Some(read),
        ) => matches!(
            member(workspace, read, name),
            Some(Read::Ok(_) | Read::Unreadable)
        ),
        _ => false,
    };
    if let (
        Scope::Worktree,
        FocusIdentity::Worktree {
            environment,
            repository,
        },
        false,
    ) = (scope, focus, present)
    {
        return Err(Refusal::Missing {
            target: format!("{environment}/{repository}"),
        });
    }
    if !focus.scopes(present).contains(&scope) {
        return Err(Refusal::Unavailable {
            what: format!("the {scope:?} scope of this focus"),
        });
    }
    let context = |selection| {
        Ok(Context {
            workspace: workspace_info(workspace)?,
            selection,
        })
    };
    match (scope, focus) {
        (Scope::Workspace, _) => context(Selection::Workspace),
        (Scope::Standalone, FocusIdentity::Table { name, .. }) => {
            let entry = workspace
                .config
                .standalone_repositories
                .iter()
                .find(|entry| &entry.common.name == name)
                .ok_or_else(|| Refusal::Missing {
                    target: name.clone(),
                })?;
            let path = standalone_location(&workspace.root, name, &entry.path);
            context(Selection::Standalone(repository(workspace, name, &path)?))
        }
        (Scope::Environment | Scope::Worktree, _) => {
            let (name, repository) = match focus {
                FocusIdentity::Environment { environment } => (environment, None),
                FocusIdentity::Worktree {
                    environment,
                    repository,
                } => (environment, Some(repository)),
                _ => return unreachable_scope(scope),
            };
            let read = read
                .filter(|read| &read.name == name)
                .ok_or_else(|| Refusal::Changed {
                    what: format!("environment {name}"),
                })?;
            if let (Scope::Worktree, Some(repository)) = (scope, repository) {
                match member(workspace, read, repository) {
                    Some(Read::Ok(_)) => {}
                    Some(Read::Unreadable) => {
                        return Err(Refusal::Unreadable {
                            target: format!("{name}/{repository}"),
                        });
                    }
                    Some(Read::Absent) | None => {
                        return Err(Refusal::Missing {
                            target: format!("{name}/{repository}"),
                        });
                    }
                }
            }
            let environment = environment(workspace, read)?;
            match (scope, repository) {
                (Scope::Worktree, Some(repository)) => {
                    let selected = environment
                        .worktrees
                        .iter()
                        .find(|member| &member.repository.name == repository)
                        .cloned()
                        .ok_or_else(|| Refusal::Missing {
                            target: format!("{name}/{repository}"),
                        })?;
                    context(Selection::Worktree {
                        environment,
                        repository: selected,
                    })
                }
                _ => context(Selection::Environment(environment)),
            }
        }
        _ => unreachable_scope(scope),
    }
}

fn unreachable_scope<T>(scope: Scope) -> Result<T, Refusal> {
    Err(Refusal::Unavailable {
        what: format!("the {scope:?} scope of this focus"),
    })
}

/// The cell of `read` for the project `name`.
fn member<'r>(
    workspace: &Loaded,
    read: &'r EnvironmentRead,
    name: &str,
) -> Option<&'r Read<Probed>> {
    let EnvState::Read { cells, .. } = &read.state else {
        return None;
    };
    let index = workspace
        .config
        .project_repositories
        .iter()
        .position(|entry| entry.common.name == name)?;
    cells.get(index)
}

/// A selection as it was read, to be confirmed just before an action starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    pub focus: FocusIdentity,
    pub scope: Scope,
    pub context: Context,
}

/// Reads the selection of `focus` at `scope` fresh from the workspace at `start`, as one snapshot under one
/// loaded configuration. The members of an environment are read through `fan_out` with the same header reader the
/// dashboard's snapshot uses.
pub fn capture(
    files: &dyn ReadFiles,
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    start: &Path,
    focus: &FocusIdentity,
    scope: Scope,
) -> Result<Captured, Refusal> {
    let workspace = config_load::load(files, start).map_err(|_| Refusal::Unreadable {
        target: "the workspace configuration".to_owned(),
    })?;
    let environment = match focus {
        FocusIdentity::Environment { environment }
        | FocusIdentity::Worktree { environment, .. }
            if matches!(scope, Scope::Environment | Scope::Worktree) =>
        {
            Some(read_environment(
                files,
                programs,
                tracer,
                &workspace,
                environment,
            )?)
        }
        FocusIdentity::Table {
            name,
            kind: TableTarget::Standalone,
        } if scope == Scope::Standalone => {
            let entry = workspace
                .config
                .standalone_repositories
                .iter()
                .find(|entry| &entry.common.name == name);
            if let Some(entry) = entry
                && targets::absence(
                    files,
                    &standalone_location(&workspace.root, name, &entry.path),
                )
                .is_some()
            {
                return Err(Refusal::Missing {
                    target: name.clone(),
                });
            }
            None
        }
        _ => None,
    };
    let context = project(&workspace, environment.as_ref(), focus, scope)?;
    Ok(Captured {
        focus: focus.clone(),
        scope,
        context,
    })
}

fn read_environment(
    files: &dyn ReadFiles,
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    workspace: &Loaded,
    name: &str,
) -> Result<EnvironmentRead, Refusal> {
    let directory: PathBuf = workspace.root.join(name);
    if !files.is_dir(&directory) {
        return Err(Refusal::Missing {
            target: name.to_owned(),
        });
    }
    if files.entries(&directory).is_err() {
        return Ok(EnvironmentRead {
            name: name.to_owned(),
            state: EnvState::Unreadable,
        });
    }
    let groups = workspace
        .config
        .project_repositories
        .iter()
        .map(|entry| Group {
            key: workspace
                .root
                .join(name)
                .join(&entry.common.name)
                .display()
                .to_string(),
            tasks: vec![entry],
        })
        .collect();
    let work = |entry: &&crate::config_model::ProjectRepository, _: &mut crate::Diagnostics<'_>| {
        let path = directory.join(&entry.common.name);
        if targets::absence(files, &path).is_some() {
            return Read::Absent;
        }
        match status::probe_with(
            programs,
            tracer,
            &entry.common.name,
            &path,
            &entry.common.main_branch,
            entry.pinned,
        ) {
            Ok(probed) => Read::Ok(probed),
            Err(_) => Read::Unreadable,
        }
    };
    let cells = fan_out(STATUS_PROBES, groups, &work, &mut |_| Ok(())).map_err(|_| {
        Refusal::Unreadable {
            target: name.to_owned(),
        }
    })?;
    Ok(EnvironmentRead {
        name: name.to_owned(),
        state: EnvState::Read {
            cells,
            following: super::collect::Following {
                branch: None,
                others: 0,
            },
        },
    })
}

/// Confirms `captured` against what is on disk now, just before an action starts: reloads the configuration,
/// re-reads the target and, for a scope that carries a member list, every member, and compares. Any difference
/// refuses with its reason; the current checkout is never returned in place of the captured one.
pub fn confirm(
    files: &dyn ReadFiles,
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    start: &Path,
    captured: &Captured,
) -> Result<(), Refusal> {
    let now = capture(
        files,
        programs,
        tracer,
        start,
        &captured.focus,
        captured.scope,
    )?;
    if now.context == captured.context {
        Ok(())
    } else {
        Err(Refusal::Changed {
            what: difference(&captured.context, &now.context),
        })
    }
}

fn difference(then: &Context, now: &Context) -> String {
    if then.workspace != now.workspace {
        return "the workspace".to_owned();
    }
    match (&then.selection, &now.selection) {
        (
            Selection::Worktree {
                repository: before, ..
            },
            Selection::Worktree {
                repository: after, ..
            },
        ) if before != after => format!("worktree {}", before.repository.name),
        (Selection::Worktree { environment, .. } | Selection::Environment(environment), _) => {
            format!("the worktrees of environment {}", environment.name)
        }
        (Selection::Standalone(repository), _) => format!("standalone {}", repository.name),
        (Selection::Workspace, _) => "the workspace".to_owned(),
    }
}
