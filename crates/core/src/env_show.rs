//! Read-side composition for one registered environment or the workspace scope.

use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::config_load;
use crate::config_model::Workspace;
use crate::env_name::{self, Reserved};
use crate::git::{self, GitFailure};
use crate::ports::Ports;
use crate::process::{Interrupts, ProcessEnv};
use crate::programs::{Call, Finished, Group, RunPrograms};
use crate::scope_env::{self, Identity, Scope};
use crate::services::host::ProviderHost;
use crate::state_registry;
use crate::termination::{ConfigError, EnvError, FileCause, GitOperation};
use crate::workspace_files::{CONFIG_FILE, PROJECTS_DIR};
use crate::workspace_root;

use crate::services::runtime;
pub(crate) use crate::services::runtime::{ProviderStatus, Runtime};

#[derive(Debug)]
pub(crate) struct Shown {
    pub identity: Identity,
    pub workspace_path: PathBuf,
    pub path: PathBuf,
    pub present: bool,
    pub ports_per_env: i64,
    pub envs_per_workspace: i64,
    pub worktrees: Vec<Worktree>,
    pub runtime: Runtime,
}

#[derive(Debug)]
pub(crate) struct Worktree {
    pub repo: String,
    pub path: PathBuf,
    pub pinned: bool,
    pub tracking: Result<Tracking, &'static str>,
}

#[derive(Debug)]
pub(crate) struct Tracking {
    pub branch: Option<String>,
    pub upstream: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ShowError {
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    Env(Box<EnvError>),
    #[error("interrupted")]
    Interrupted,
}

/// Inspects a scope without computing its environment bands or changing its index, files, or services.
pub(crate) fn show(
    ports: &Ports<'_>,
    host: &dyn ProviderHost,
    snapshot: &ProcessEnv,
    interrupts: &Interrupts,
    start: &Path,
    scope: &str,
) -> Result<Shown, ShowError> {
    if interrupts.pending() {
        return Err(ShowError::Interrupted);
    }
    let workspace = config_load::load(ports.files, start)
        .map_err(|error| config_failure(ports, start, error))?;
    let registry = state_registry::read(ports.files, &workspace.root)
        .map_err(|error| config_failure(ports, &workspace.root, error))?;
    let identity = scope_env::identity(&workspace, &registry, scope)
        .map_err(|e| ShowError::Env(Box::new(e)))?;
    let path = match &identity.scope {
        Scope::Workspace => workspace.root.clone(),
        Scope::Feature(name) => {
            // A manually edited registry is not authority to probe arbitrary paths or patterns.
            if env_name::check(name, &Reserved::of(&workspace.config)).is_err() {
                return Err(ShowError::Env(Box::new(EnvError::UnknownScope {
                    scope: name.clone(),
                })));
            }
            workspace.root.join(name)
        }
    };
    let present = ports.files.is_dir(&path);
    let confined = ports
        .files
        .resolve(&path)
        .starts_with(ports.files.resolve(&workspace.root));
    let git_ports = Ports {
        programs: &GitQueries {
            programs: ports.programs,
            interrupts,
        },
        ..*ports
    };
    let worktrees = git_ports.in_own_repository(|ports| {
        worktrees(ports, &workspace, &identity.scope, &path, interrupts)
    })?;
    let runtime = runtime::read(
        ports, host, snapshot, interrupts, &workspace, &identity, confined,
    )
    .map_err(|_| ShowError::Interrupted)?;
    if interrupts.pending() {
        return Err(ShowError::Interrupted);
    }
    Ok(Shown {
        identity,
        workspace_path: workspace.root,
        path,
        present,
        ports_per_env: workspace.config.ports.ports_per_env,
        envs_per_workspace: workspace.config.ports.envs_per_workspace,
        worktrees,
        runtime,
    })
}

/// Parser excerpts and some semantic config errors include user-supplied values.
fn config_failure(ports: &Ports<'_>, start: &Path, error: ConfigError) -> ShowError {
    let path = match error {
        ConfigError::RootNotFound { .. } => return ShowError::Config(Box::new(error)),
        ConfigError::FileRead { path, .. } => path,
        _ => workspace_root::find(ports.files, start)
            .unwrap_or_else(|_| start.to_path_buf())
            .join(CONFIG_FILE),
    };
    ShowError::Config(Box::new(ConfigError::FileRead {
        path,
        cause: FileCause::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            "unreadable or invalid workspace configuration or state",
        )),
    }))
}

fn worktrees(
    ports: &Ports<'_>,
    workspace: &Workspace,
    scope: &Scope,
    path: &Path,
    interrupts: &Interrupts,
) -> Result<Vec<Worktree>, ShowError> {
    let mut worktrees = Vec::new();
    let project_root = match scope {
        Scope::Workspace => {
            if ports.files.exists(&path.join(".git")) {
                worktrees.push(worktree(
                    ports,
                    path,
                    scope_env::WORKSPACE_SCOPE,
                    path.into(),
                    false,
                ));
            }
            path.join(PROJECTS_DIR)
        }
        Scope::Feature(_) => path.to_path_buf(),
    };
    for project in &workspace.config.project_repositories {
        if interrupts.pending() {
            return Err(ShowError::Interrupted);
        }
        let name = &project.common.name;
        let mut components = Path::new(name).components();
        if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
            continue;
        }
        worktrees.push(worktree(
            ports,
            &workspace.root,
            name,
            project_root.join(name),
            project.pinned,
        ));
    }
    if interrupts.pending() {
        return Err(ShowError::Interrupted);
    }
    Ok(worktrees)
}

fn worktree(ports: &Ports<'_>, root: &Path, repo: &str, path: PathBuf, pinned: bool) -> Worktree {
    let resolved_root = ports.files.resolve(root);
    let resolved_path = ports.files.resolve(&path);
    let tracking = if !resolved_path.starts_with(&resolved_root) {
        Err("checkout path resolves outside the workspace")
    } else if !ports.files.exists(&path.join(".git")) {
        Err("no Git checkout at this path")
    } else {
        read_tracking(ports, repo, &path).map_err(|_| "could not read Git tracking")
    };
    Worktree {
        repo: repo.to_owned(),
        path,
        pinned,
        tracking,
    }
}

fn read_tracking(ports: &Ports<'_>, repo: &str, path: &Path) -> Result<Tracking, GitFailure> {
    let operation = GitOperation::Tracking;
    let branch = git::symbolic_head(ports.programs, ports.tracer, repo, path, operation)?;
    let upstream = match &branch {
        Some(head) => {
            git::configured_upstream(ports.programs, ports.tracer, repo, path, operation, head)?
        }
        None => None,
    };
    // A hand-edited branch.remote may contain a URL rather than the name of a remote.
    let upstream = upstream
        .as_deref()
        .and_then(|value| value.to_str())
        .filter(|value| {
            env_name::feature_branch_fault(value.strip_prefix("./").unwrap_or(value)).is_none()
        })
        .map(str::to_owned);
    Ok(Tracking {
        branch: branch.map(|branch| branch.to_string_lossy().into_owned()),
        upstream,
    })
}

/// Applies command interruption to each Git call, including the individual `config` reads of one upstream.
struct GitQueries<'a> {
    programs: &'a dyn RunPrograms,
    interrupts: &'a Interrupts,
}

impl RunPrograms for GitQueries<'_> {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        if self.interrupts.pending() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        // `git config --get` would otherwise read the file named by the caller instead of this checkout.
        let remove: Vec<_> = call
            .remove
            .iter()
            .copied()
            .chain([OsStr::new("GIT_CONFIG")])
            .collect();
        let result = self.programs.run(&Call {
            remove: &remove,
            group: Group::Own,
            interrupts: Some(self.interrupts),
            ..*call
        });
        if self.interrupts.pending() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::{MemoryFiles, OsFiles};
    use crate::services::host::MemoryHost;
    use crate::services::testing::{Scripted, ended};
    use crate::trace::NoTrace;

    struct InterruptOn<'a> {
        word: &'a str,
        scripted: Scripted,
    }

    impl RunPrograms for InterruptOn<'_> {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let answer = self.scripted.run(call);
            if call.args.iter().any(|word| *word == self.word) {
                call.interrupts.expect("interruptible query").note();
            }
            answer
        }
    }

    #[test]
    fn an_interrupt_during_tracking_skips_the_next_config_read_and_worktree() {
        let files = MemoryFiles::default()
            .with(
                "/ws/.winter/config.toml",
                br#"
[[project_repository]]
name = "first"
[[project_repository]]
name = "second"
"#,
            )
            .with("/ws/.winter/state.toml", b"[env_index]\nalpha = 1\n")
            .dir("/ws/alpha/first/.git")
            .dir("/ws/alpha/second/.git");
        let programs = InterruptOn {
            word: "branch.alpha.remote",
            scripted: Scripted::answering([
                ended(0, "refs/heads/alpha\n", ""),
                ended(0, "origin\n", ""),
            ]),
        };
        let ports = Ports {
            files: &files,
            writer: &OsFiles,
            programs: &programs,
            tracer: &NoTrace,
        };
        let result = show(
            &ports,
            &MemoryHost::at("/ws"),
            &ProcessEnv::from_vars([]),
            &Interrupts::new(),
            Path::new("/ws"),
            "alpha",
        );
        assert!(matches!(result, Err(ShowError::Interrupted)));
        let calls = programs.scripted.made();
        assert_eq!(calls.len(), 2);
        for call in calls {
            assert_eq!(call.cwd, Path::new("/ws/alpha/first"));
            assert!(call.interruptible);
            assert!(call.remove.iter().any(|name| name == "GIT_DIR"));
        }
    }

    #[test]
    fn an_interrupt_during_the_first_pane_query_skips_later_panes() {
        let files = MemoryFiles::default()
            .with("/ws/.winter/config.toml", b"service_prefix = 'acme'\n")
            .with("/ws/.winter/state.toml", b"[env_index]\nalpha = 1\n")
            .with("/tmp/tmux-1000/winter", b"")
            .with(
                "/ws/.winter/config/service-tmux/config.toml",
                br#"
[[service]]
name = "first"
target = "0.0"
cmd = "run-first"
[[service]]
name = "second"
target = "0.1"
cmd = "run-second"
"#,
            );
        let host = MemoryHost::at("/ws");
        host.state
            .lock()
            .expect("host state")
            .executable
            .insert("/bin/tmux".into());
        let programs = InterruptOn {
            word: "pgrep",
            scripted: Scripted::answering([
                ended(0, "acme-alpha\t$2\t/ws\talpha\t42\n", ""),
                ended(
                    0,
                    "acme-alpha\t$2\t/ws\talpha\t42\t0.0\t1234\nacme-alpha\t$2\t/ws\talpha\t42\t0.1\t5678\n",
                    "",
                ),
                ended(0, "1235\n", ""),
            ]),
        };
        let ports = Ports {
            files: &files,
            writer: &OsFiles,
            programs: &programs,
            tracer: &NoTrace,
        };
        let result = show(
            &ports,
            &host,
            &ProcessEnv::from_vars([("PATH".into(), "/bin".into())]),
            &Interrupts::new(),
            Path::new("/ws"),
            "alpha",
        );
        assert!(matches!(result, Err(ShowError::Interrupted)), "{result:?}");
        let calls = programs.scripted.made();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            &calls[0].words()[1..5],
            ["-N", "-S", "/tmp/tmux-1000/winter", "list-sessions"]
        );
        assert_eq!(
            &calls[1].words()[1..5],
            ["-N", "-S", "/tmp/tmux-1000/winter", "list-panes"]
        );
        assert_eq!(calls[2].words(), ["pgrep", "-P", "1234"]);
        for call in calls {
            assert!(call.interruptible);
            assert_eq!(call.group, Group::Own);
            assert_eq!(call.timeout, Some(std::time::Duration::from_secs(5)));
        }
    }
}
