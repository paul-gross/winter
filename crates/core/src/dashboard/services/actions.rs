//! Exactly one explicit, literal service target. No implicit workspace start.

use std::time::Duration;

use ratatui_core::style::{Color, Style};
use ratatui_core::text::Line;

use super::inventory::{ClientRoute, Selection};
use super::{Row, Session, Snapshot, State, Update, clean, collect};
use crate::dashboard::history;
use crate::dashboard::programs::NonInteractive;
use crate::dashboard::work::{Outcome, Work, WorkKind, WorkerPorts};
use crate::diagnostics::Diagnostics;
use crate::process::Interrupts;
use crate::scope_env::{Consumer, launch_environment};
use crate::services::dispatch::{
    CellResult, DispatchPorts, Dispatched, PerDispatch, ScopeEnvs, Verb, declared_scope, dispatch,
    dispatch_with,
};
use crate::services::restart::{Restarted, restart};
use crate::services::{self, ReadDeclared};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Start,
    Restart,
    Stop,
}

impl Action {
    pub fn available(snapshot: &Snapshot, row: &Row) -> Option<Self> {
        if !row.can_target()
            || snapshot
                .rows
                .iter()
                .filter(|other| row.scope == other.scope && row.status.name == other.status.name)
                .count()
                != 1
        {
            return None;
        }
        Self::for_row(row)
    }

    fn for_row(row: &Row) -> Option<Self> {
        if !row.uses_invocation_client() {
            return None;
        }
        match (row.backend, row.status.state) {
            (super::Backend::Docker, State::Stopped) if row.status.handle.is_some() => None,
            // Name-based lifecycle commands cannot pin a running Docker container or tmux workload.
            (super::Backend::Docker | super::Backend::Tmux, State::Running) => None,
            (_, State::Stopped) => Some(Self::Start),
            (_, State::Running) => Some(Self::Restart),
            (_, State::Unknown) => None,
        }
    }

    pub fn permits(self, requested: Self) -> bool {
        self == requested || (self == Self::Restart && requested == Self::Stop)
    }

    pub fn key(self) -> char {
        match self {
            Self::Start => 'u',
            Self::Restart => 'R',
            Self::Stop => 'd',
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Start => "Up",
            Self::Restart => "Restart",
            Self::Stop => "Down",
        }
    }

    pub fn start(self, id: u64, data: &Snapshot, row: &Row, work: &mut Work<'_, '_>) -> String {
        let request = Request {
            action: self,
            selection: Selection::new(data, row),
        };
        let target = request.selection.address.pattern();
        let verb = match self {
            Self::Start => "Starting",
            Self::Stop => "Stopping",
            Self::Restart => "Restarting",
        };
        let progress = format!(" {verb} {}…", clean(&target));
        work.start(
            id,
            WorkKind::ServiceAction,
            "dashboard service action",
            move |ports, _| {
                let result = request.execute(ports, &target);
                Outcome::Services(Update::Action(Completion {
                    action: self,
                    target,
                    result,
                }))
            },
        );
        progress
    }
}

struct Request {
    action: Action,
    selection: Selection,
}

#[derive(Debug, thiserror::Error)]
enum Failure {
    #[error(transparent)]
    Verification(#[from] collect::VerificationError),
    #[error("Workspace, declaration or observed service changed; refresh and try again")]
    Changed,
    #[error("Could not verify the current service and its owner")]
    Unverified,
    #[error("The provider refused the target or made no call")]
    Refused,
    #[error("The service launch selects a scoped Docker client")]
    ScopedDocker,
    #[error("{0} failed (exit {1})")]
    Provider(&'static str, u8),
    #[error("Could not resolve the service environment")]
    Environment,
}

impl Request {
    fn execute(&self, worker: &WorkerPorts<'_>, target: &str) -> Result<(), Failure> {
        let address = &self.selection.address;
        let (workspace, row) = collect::verify(worker, &self.selection)?;
        let patterns = [target.to_owned()];
        if !Action::for_row(&row).is_some_and(|a| a.permits(self.action)) {
            return Err(Failure::Changed);
        }

        // Limit even a provider re-resolution inside restart to the captured backend.
        let providers: Vec<_> = services::builtin()
            .into_iter()
            .filter(|provider| provider.backend() == address.backend)
            .collect();
        let ports = DispatchPorts {
            providers: &providers,
            workspace: &workspace,
            snapshot: worker.env,
            files: worker.files,
            programs: &NonInteractive(worker.programs),
            host: worker.host,
            interrupts: &Interrupts::new(),
        };
        // Provider output can contain launch configuration; never replay it into the terminal.
        let diag = &mut Diagnostics {
            err: &mut std::io::sink(),
            log: worker.log,
        };
        let active = services::active(&ports).map_err(|_| Failure::Unverified)?;
        let index = services::declared_index(&ports, diag, &active, ReadDeclared::Always);
        let Some(Ok(declared)) = index
            .entries
            .first()
            .and_then(|entry| entry.declared.as_ref())
        else {
            return Err(Failure::Unverified);
        };
        if declared
            .iter()
            .filter(|d| d.scope == declared_scope(&address.scope) && d.name == address.name)
            .count()
            != 1
            || (worker.cancelled)()
        {
            return Err(Failure::Changed);
        }
        match self.action {
            Action::Start | Action::Stop => {
                let verb = if self.action == Action::Stop {
                    Verb::Down
                } else {
                    Verb::Up {
                        budget: Duration::from_secs(120),
                    }
                };
                let dispatched = if address.backend == super::Backend::Docker {
                    let registry =
                        crate::state_registry::read_in_order(ports.files, &workspace.root)
                            .map_err(|_| Failure::Environment)?;
                    let mut scopes = PerDispatch::new(registry.into_iter().collect());
                    let launch = scopes
                        .get(&ports, diag, &address.scope, Consumer::Launch)
                        .as_ref()
                        .map_err(|_| Failure::Environment)?;
                    if ClientRoute::observed(address.backend, &launch_environment(launch))
                        != ClientRoute::Invocation
                    {
                        return Err(Failure::ScopedDocker);
                    }
                    if (worker.cancelled)() {
                        return Err(Failure::Changed);
                    }
                    dispatch_with(&ports, diag, &index, verb, &patterns, &mut scopes)
                } else {
                    dispatch(&ports, diag, &index, verb, &patterns)
                };
                let Dispatched::Ran {
                    cells,
                    interrupted: false,
                } = dispatched.map_err(|_| Failure::Refused)?
                else {
                    return Err(Failure::Refused);
                };
                let [cell] = cells.as_slice() else {
                    return Err(Failure::Refused);
                };
                if cell.backend != address.backend
                    || cell.target.scope != address.scope
                    || cell.target.service.as_deref() != Some(&address.name)
                {
                    return Err(Failure::Refused);
                }
                match &cell.result {
                    CellResult::Ok => {}
                    CellResult::NotMade => return Err(Failure::Refused),
                    CellResult::Scope(_) => return Err(Failure::Environment),
                    CellResult::Failed(error) => {
                        return Err(Failure::Provider(address.backend.name(), error.exit));
                    }
                }
            }
            Action::Restart => {
                let Restarted::Ran {
                    calls,
                    interrupted: false,
                } = restart(&ports, diag, &patterns).map_err(|_| Failure::Refused)?
                else {
                    return Err(Failure::Refused);
                };
                let [call] = calls.as_slice() else {
                    return Err(Failure::Refused);
                };
                if call.backend != address.backend || call.patterns != patterns {
                    return Err(Failure::Refused);
                }
                if let Err(error) = &call.result {
                    return Err(Failure::Provider(address.backend.name(), error.exit));
                }
            }
        }
        Ok(())
    }
}

pub(crate) struct Completion {
    action: Action,
    target: String,
    result: Result<(), Failure>,
}

impl Completion {
    pub(super) fn report(self, session: &mut Session<'_>) -> Line<'static> {
        let summary = format!("{} {}", self.action.label(), clean(&self.target));
        match self.result {
            Ok(()) => Line::styled(
                format!(" {summary} · request accepted; refreshing status"),
                Style::new().fg(Color::Green),
            ),
            Err(error) => {
                history::service_problem(session, &format!("{summary}: {error}"));
                Line::styled(
                    format!(" {summary} failed · 4 Diagnostics · {error}"),
                    Style::new().fg(Color::LightRed),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::ProcessEnv;
    use crate::programs::{Call, Exit, Finished, RunPrograms};
    use crate::services::host::{MemoryHost, ProviderHost};
    use crate::trace::NoTrace;

    const FILE: &str = "/ws/.winter/config/service-docker/env.yml";

    #[derive(Default)]
    struct Docker {
        calls: AtomicUsize,
        lookup: bool,
    }

    impl RunPrograms for Docker {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            assert_eq!(
                call.env.iter().any(|(key, _)| *key == "DOCKER_HOST"),
                !self.lookup,
            );
            self.calls.fetch_add(1, Ordering::Relaxed);
            let stdout = match call.args {
                [lookup] if *lookup == "fixture-settings" && self.lookup => {
                    "DOCKER_HOST=unix:///fixture-docker.sock\n".to_owned()
                }
                [docker, ps, ..] if *docker == "docker" && *ps == "ps" => format!("\"{FILE}\"\n"),
                [docker, compose, args @ ..]
                    if *docker == "docker"
                        && *compose == "compose"
                        && args.contains(&"ps".as_ref()) =>
                {
                    if self.lookup {
                        String::new()
                    } else {
                        "{\"Service\":\"api\",\"ID\":\"container\",\"State\":\"running\"}\n"
                            .to_owned()
                    }
                }
                args => panic!("unexpected provider call: {args:?}"),
            };
            Ok(Finished {
                exit: Exit::Code(0),
                stdout: stdout.into_bytes(),
                stderr: Vec::new(),
            })
        }
    }

    fn request(
        declaration: &str,
        programs: &Docker,
        action: Action,
        expected_state: State,
    ) -> Result<(), Failure> {
        let config = format!("[env.alpha.vars]\n{declaration}\n");
        let files = MemoryFiles::default()
            .with("/ws/.winter/config.toml", config.as_bytes())
            .with("/ws/.winter/state.toml", b"[env_index]\nalpha = 1\n")
            .with("/ws/.winter/config/service-docker/config.toml", b"environment_compose_file = 'env.yml'\n[[service]]\nname = 'api'\nscope = 'project'\n");
        let host = MemoryHost::at("/ws");
        let file = Path::new(FILE);
        host.create_dir_all(file.parent().unwrap(), 0o755).unwrap();
        host.replace(file, b"").unwrap();
        let worker = WorkerPorts {
            files: &files,
            programs,
            tracer: &NoTrace,
            host: &host,
            cancelled: &|| false,
            start: Path::new("/ws"),
            env: &ProcessEnv::from_vars([]),
            log: Log::DEFAULT,
        };
        let mut diagnostics = Diagnostics {
            err: &mut Vec::new(),
            log: Log::DEFAULT,
        };
        let Outcome::Services(Update::Status(snapshot)) =
            collect::status(&worker, &mut diagnostics)
        else {
            panic!("expected service observation");
        };
        let [row] = snapshot.rows.as_slice() else {
            panic!("expected one observed service");
        };
        assert_eq!(row.status.state, expected_state);
        Request {
            action,
            selection: Selection::new(&snapshot, row),
        }
        .execute(&worker, "alpha/api")
    }

    #[test]
    fn restart_does_not_dispatch_after_observing_a_scoped_docker_client() {
        let programs = Docker::default();
        assert!(matches!(
            request(
                "DOCKER_HOST = 'unix:///fixture-docker.sock'",
                &programs,
                Action::Restart,
                State::Running
            ),
            Err(Failure::Changed)
        ));
        assert_eq!(programs.calls.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn start_checks_the_client_after_resolving_command_imports() {
        let programs = Docker {
            lookup: true,
            ..Docker::default()
        };
        let result = request(
            "SETTINGS = { command = 'fixture-settings', format = 'dotenv' }",
            &programs,
            Action::Start,
            State::Stopped,
        );
        assert!(matches!(result, Err(Failure::ScopedDocker)), "{result:?}");
        assert_eq!(programs.calls.load(Ordering::Relaxed), 5);
    }
}
