//! The teardown of one environment, in a fixed order: the directory and its confinement, the inventory of what
//! it holds, the refusal of uncommitted work, the removal of the worktrees and of an emptied directory, the
//! exclude block, and the index.
//!
//! Only git removes a worktree, and only an empty directory is removed here: whatever Winter did not create
//! stays. Every git call runs through [`OwnRepository`], because its answer permits a removal.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::bootstrap::{Action, InitEvent, InitSink, git_text};
use crate::config_model::{ProjectRepository, Workspace};
use crate::diagnostics::{self, Diagnostics};
use crate::git::{self, GitFailure, OwnRepository};
use crate::managed_block::{Markers, strip};
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::process::ProcessEnv;
use crate::state_registry;
use crate::termination::{RepoMessage, Termination, UnsafeReason};
use crate::workspace_exclude::{self, Located};
use crate::workspace_files::PROJECTS_DIR;

/// What the caller of [`destroy`] approved.
#[derive(Clone, Copy)]
pub struct Options {
    /// Dirty worktrees do not refuse the target, and git is given its own `--force`.
    pub force: bool,
}

/// What the environment directory holds that teardown may remove, read once before any effect.
pub struct Inventory {
    /// The projects whose `<root>/<env>/<name>` is a worktree of their source checkout, in merged order.
    pub declared: Vec<(ProjectRepository, PathBuf)>,
}

/// Tears down the environment `name` of `workspace`. The name is one the caller has already checked.
///
/// What happens is handed to `sink` between the start and the completion of the target `name`; every fault is
/// an event of the target, and a location that is skipped or kept is also warned of on stderr. Answers whether
/// the target succeeded, or the ending of a sink that could not write.
pub fn destroy(
    ports: &Ports<'_>,
    _env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    workspace: &Workspace,
    name: &str,
    options: Options,
    sink: &mut InitSink<'_>,
) -> RunEnd {
    let own = OwnRepository(ports.programs);
    let ports = Ports {
        files: ports.files,
        writer: ports.writer,
        programs: &own,
        tracer: ports.tracer,
    };
    let mut target = Target {
        ports,
        workspace,
        name,
        directory: workspace.root.join(name),
        diagnostics,
        sink,
        success: true,
    };
    match target.run(options) {
        Ok(()) => RunEnd::Completed {
            success: target.success,
        },
        Err(ending) => RunEnd::Stopped(ending),
    }
}

/// One environment under teardown. An `Err` of a method is the ending of a sink that could not write.
struct Target<'t, 'd, 's> {
    ports: Ports<'t>,
    workspace: &'t Workspace,
    name: &'t str,
    /// `<root>/<name>`.
    directory: PathBuf,
    diagnostics: &'t mut Diagnostics<'d>,
    sink: &'t mut InitSink<'s>,
    /// Whether no error was reported.
    success: bool,
}

impl Target<'_, '_, '_> {
    fn run(&mut self, options: Options) -> Result<(), Termination> {
        let target = self.name.to_owned();
        self.emit(InitEvent::TargetStarted { target })?;
        self.tear_down(options)?;
        let target = self.name.to_owned();
        let success = self.success;
        self.emit(InitEvent::TargetCompleted { target, success })
    }

    fn tear_down(&mut self, options: Options) -> Result<(), Termination> {
        if !self.ports.files.is_dir(&self.directory) {
            return self.release_missing();
        }
        let files = self.ports.files;
        let confined = files.resolve(&self.workspace.root).join(self.name);
        if files.resolve(&self.directory) != confined {
            let message = RepoMessage::UnsafeLocation {
                name: self.name.to_owned(),
                path: self.directory.clone(),
                reason: UnsafeReason::OutsideWorkspace,
            };
            return self.env_error(message.to_string());
        }
        let Some(inventory) = self.inventory()? else {
            return Ok(());
        };
        if !options.force && !self.all_clean(&inventory)? {
            return Ok(());
        }
        if !self.remove_worktrees(&inventory, options.force)? {
            return Ok(());
        }
        self.remove_directory()?;
        self.strip_exclude()?;
        self.release().map(drop)
    }

    /// The target whose directory is already gone: what the workspace records of it is dropped.
    fn release_missing(&mut self) -> Result<(), Termination> {
        let registry = state_registry::read(self.ports.files, &self.workspace.root);
        let index = match registry {
            Ok(registry) => registry.get(self.name).copied(),
            Err(cause) => return self.env_error(cause.to_string()),
        };
        let Some(index) = index else {
            let message = RepoMessage::EnvDirectoryMissing {
                name: self.name.to_owned(),
                path: self.directory.clone(),
            };
            return self.env_error(message.to_string());
        };
        self.strip_exclude()?;
        if self.release()? {
            let detail = format!("index {index} released");
            self.env_action(Action::EnvMissing, detail)?;
        }
        Ok(())
    }

    /// What the environment directory holds; `None` when it, or a source checkout, cannot be read.
    fn inventory(&mut self) -> Result<Option<Inventory>, Termination> {
        if let Err(cause) = self.ports.files.entries(&self.directory) {
            let message = RepoMessage::InventoryUnreadable {
                env: self.name.to_owned(),
                path: self.directory.clone(),
                cause: cause.to_string(),
            };
            self.env_error(message.to_string())?;
            return Ok(None);
        }
        let workspace = self.workspace;
        let mut declared = Vec::new();
        for project in &workspace.config.project_repositories {
            let name = &project.common.name;
            let location = self.directory.join(name);
            let files = self.ports.files;
            if files.missing(&location) && matches!(files.read_link(&location), Ok(None)) {
                self.warn(&format!(
                    "warning: {} — missing on disk",
                    location.display()
                ));
                continue;
            }
            match self.owned(name, &location) {
                Ok(true) => declared.push((project.clone(), location)),
                Ok(false) => {
                    let source = self.source(name);
                    self.warn(&format!(
                        "warning: {} is not a worktree of {}: kept",
                        location.display(),
                        source.display()
                    ));
                }
                Err(cause) => {
                    self.error(name, git_text(cause))?;
                    return Ok(None);
                }
            }
        }
        Ok(Some(Inventory { declared }))
    }

    /// `<root>/projects/<project>`.
    fn source(&self, project: &str) -> PathBuf {
        self.workspace.root.join(PROJECTS_DIR).join(project)
    }

    /// Whether `location` is a worktree of the source checkout of `project`, where it stands in the
    /// environment directory: no link is followed to it. An error is that of a source checkout that cannot be
    /// asked; a location that cannot be asked is not owned.
    fn owned(&self, project: &str, location: &Path) -> Result<bool, GitFailure> {
        let Ports {
            files,
            programs,
            tracer,
            ..
        } = self.ports;
        if !matches!(files.read_link(location), Ok(None)) {
            return Ok(false);
        }
        // A directory above the location that became a link would put a removal elsewhere.
        let resolved = files.resolve(location);
        let root = files.resolve(&self.workspace.root);
        if resolved != root.join(self.name).join(project) {
            return Ok(false);
        }
        let source = self.source(project);
        if !files.is_dir(&source) {
            return Ok(false);
        }
        let common = git::common_dir(files, programs, tracer, project, &source)?;
        let worktrees = git::worktree_list(programs, tracer, project, &source)?;
        let shared = git::common_dir(files, programs, tracer, project, location)
            .is_ok_and(|found| found == common);
        Ok(shared && worktrees.iter().any(|path| files.resolve(path) == resolved))
    }

    /// Whether no worktree holds uncommitted work. One that cannot be asked counts as holding some.
    fn all_clean(&mut self, inventory: &Inventory) -> Result<bool, Termination> {
        let mut entries = Vec::new();
        for (project, location) in &inventory.declared {
            let name = &project.common.name;
            match git::clean(self.ports.programs, self.ports.tracer, name, location) {
                Ok(true) => {}
                Ok(false) => entries.push(name.clone()),
                Err(cause) => {
                    self.error(name, git_text(cause))?;
                    return Ok(false);
                }
            }
        }
        if entries.is_empty() {
            return Ok(true);
        }
        let message = RepoMessage::Dirty {
            env: self.name.to_owned(),
            entries,
        };
        self.env_error(message.to_string())?;
        Ok(false)
    }

    /// Removes each worktree of `inventory`, and answers whether every one went.
    fn remove_worktrees(
        &mut self,
        inventory: &Inventory,
        force: bool,
    ) -> Result<bool, Termination> {
        let mut failed = Vec::new();
        for (project, location) in &inventory.declared {
            let name = &project.common.name;
            // Asked again right before git removes, so that what was put there since is left alone.
            let removed = match self.owned(name, location) {
                Ok(true) => git::worktree_remove(
                    self.ports.programs,
                    self.ports.tracer,
                    name,
                    &self.source(name),
                    location,
                    force,
                )
                .map_err(git_text),
                Ok(false) => Err(RepoMessage::NotAWorktreeOf {
                    name: name.clone(),
                    path: location.clone(),
                }
                .to_string()),
                Err(cause) => Err(git_text(cause)),
            };
            match removed {
                Ok(()) => self.action(name, location, Action::WorktreeRemoved, String::new())?,
                Err(cause) => {
                    failed.push(name.clone());
                    self.error(name, cause)?;
                }
            }
        }
        if failed.is_empty() {
            return Ok(true);
        }
        let message = RepoMessage::WorktreesKept {
            env: self.name.to_owned(),
            path: self.directory.clone(),
            failed,
        };
        self.env_error(message.to_string())?;
        Ok(false)
    }

    /// Removes the environment directory when it holds nothing, and reports what keeps it otherwise.
    fn remove_directory(&mut self) -> Result<(), Termination> {
        let failure = |cause| format!("removing env directory — {cause}");
        let mut names: Vec<OsString> = match self.ports.files.entries(&self.directory) {
            Ok(names) => names,
            Err(cause) => return self.env_error(failure(cause)),
        };
        if !names.is_empty() {
            names.sort();
            let names: Vec<_> = names.iter().map(|name| name.to_string_lossy()).collect();
            return self.env_action(Action::EnvKept, names.join(", "));
        }
        match self.ports.writer.remove_empty_dir(&self.directory) {
            Ok(()) => self.env_action(Action::EnvRemoved, String::new()),
            Err(cause) => self.env_error(failure(cause)),
        }
    }

    /// Drops the block of the environment from the workspace exclude file, where there is one.
    fn strip_exclude(&mut self) -> Result<(), Termination> {
        let Ports {
            files,
            writer,
            programs,
            tracer,
        } = self.ports;
        let file = match workspace_exclude::locate(programs, tracer, files, &self.workspace.root) {
            Ok(Located::File(file)) => file,
            Ok(Located::NotARepository) => return Ok(()),
            Err(cause) => {
                return self.env_error(format!("workspace exclude — {}", git_text(cause)));
            }
        };
        // An update would make the directory of a file that is not there.
        if files.missing(&file) {
            return Ok(());
        }
        let markers = Markers::exclude(&format!("winter-dir/{}", self.name));
        let mut unreadable = false;
        let written = writer.update(&file, &mut |current| {
            let Ok(content) = std::str::from_utf8(current?) else {
                unreadable = true;
                return None;
            };
            let next = strip(content, &markers);
            (next != content).then(|| next.into_bytes())
        });
        let path = file.display();
        match written {
            Err(cause) => self.env_error(format!("{path} — {cause}")),
            Ok(_) if unreadable => {
                self.env_error(format!("{path} — the exclude file {path} is not UTF-8"))
            }
            Ok(false) => Ok(()),
            Ok(true) => {
                let name = self.name;
                let detail = format!("removed /{name}/");
                self.action(name, &file, Action::WorkspaceExcludesUpdated, detail)
            }
        }
    }

    /// Releases the index of the environment, and answers whether the registry could be written.
    fn release(&mut self) -> Result<bool, Termination> {
        match state_registry::release(self.ports.writer, &self.workspace.root, self.name) {
            Ok(_) => Ok(true),
            Err(cause) => {
                self.env_error(cause.to_string())?;
                Ok(false)
            }
        }
    }

    fn emit(&mut self, event: InitEvent) -> Result<(), Termination> {
        (self.sink)(&event, self.diagnostics)
    }

    fn warn(&mut self, line: &str) {
        diagnostics::notice(self.diagnostics.err, line);
    }

    fn error(&mut self, repo: &str, error: String) -> Result<(), Termination> {
        self.success = false;
        let repo = repo.to_owned();
        self.emit(InitEvent::RepoError { repo, error })
    }

    /// [`error`](Self::error), of the environment as a whole.
    fn env_error(&mut self, error: String) -> Result<(), Termination> {
        let name = self.name;
        self.error(name, error)
    }

    fn action(
        &mut self,
        repo: &str,
        location: &Path,
        action: Action,
        detail: String,
    ) -> Result<(), Termination> {
        self.emit(InitEvent::RepoAction {
            repo: repo.to_owned(),
            location: location.display().to_string(),
            action,
            detail,
        })
    }

    /// [`action`](Self::action), on the environment directory.
    fn env_action(&mut self, action: Action, detail: String) -> Result<(), Termination> {
        let (name, directory) = (self.name, self.directory.clone());
        self.action(name, &directory, action, detail)
    }
}
