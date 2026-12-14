//! Exactly one explicit, literal service target. No implicit workspace start.

use std::path::PathBuf;
use std::time::Duration;

use ratatui_core::style::{Color, Style};
use ratatui_core::text::Line;

use super::{Row, Session, Snapshot, State, Update, clean, collect};
use crate::config_load;
use crate::dashboard::agents::init::NonInteractive;
use crate::dashboard::history;
use crate::dashboard::work::{Outcome, Work, WorkKind, WorkerPorts};
use crate::diagnostics::Diagnostics;
use crate::pattern_match::is_glob;
use crate::process::Interrupts;
use crate::services::dispatch::{
    CellResult, DispatchPorts, Dispatched, Verb, declared_scope, dispatch,
};
use crate::services::provider::Backend;
use crate::services::restart::{Restarted, restart};
use crate::services::{self, ReadDeclared};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Start,
    Restart,
    Stop,
}

pub(super) fn literal(value: &str) -> bool {
    !value.is_empty()
        && !is_glob(value)
        && value.trim() == value
        && !matches!(value, "." | "..")
        && !value.starts_with('-')
        && !value.contains(['/', '\\', ']'])
        && !value.chars().any(char::is_control)
}

impl Action {
    pub fn available(snapshot: &Snapshot, row: &Row) -> Option<Self> {
        if !row.declared
            || row.foreign
            || row.utility
            || row.unavailable.is_some()
            || !literal(&row.scope)
            || !literal(&row.status.name)
            || snapshot
                .rows
                .iter()
                .filter(|other| row.scope == other.scope && row.status.name == other.status.name)
                .count()
                != 1
        {
            return None;
        }
        match row.status.state {
            State::Stopped => Some(Self::Start),
            State::Running => Some(Self::Restart),
            State::Unknown => None,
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
            root: data.root.clone(),
            backend: row.backend,
            scope: row.scope.clone(),
            name: row.status.name.clone(),
            handle: row.status.handle.clone(),
            since: row.status.since.clone(),
            session: row.session.clone(),
        };
        let target = format!("{}/{}", request.scope, request.name);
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
    root: PathBuf,
    backend: Backend,
    scope: String,
    name: String,
    handle: Option<String>,
    since: Option<String>,
    session: Option<String>,
}

#[derive(Debug, thiserror::Error)]
enum Failure {
    #[error("Workspace, declaration or observed service changed; refresh and try again")]
    Changed,
    #[error("Could not verify the current service and its owner")]
    Unverified,
    #[error("The provider refused the target or made no call")]
    Refused,
    #[error("The provider reported no matching instance to act on")]
    NoInstance,
    #[error("{0} failed (exit {1})")]
    Provider(&'static str, u8),
    #[error("Could not resolve the service environment")]
    Environment,
}

impl Request {
    fn execute(&self, worker: &WorkerPorts<'_>, target: &str) -> Result<(), Failure> {
        let workspace =
            config_load::load(worker.files, worker.start).map_err(|_| Failure::Unverified)?;
        if workspace.root != self.root || (worker.cancelled)() {
            return Err(Failure::Changed);
        }
        let patterns = [target.to_owned()];
        let mut fresh = Snapshot::default();
        collect::read(worker, &workspace, &patterns, &mut Vec::new(), &mut fresh)
            .map_err(|_| Failure::Unverified)?;
        let [row] = fresh.rows.as_slice() else {
            return Err(Failure::Changed);
        };
        if !fresh.problems.is_empty()
            || row.backend != self.backend
            || row.scope != self.scope
            || row.status.name != self.name
            || row.status.handle != self.handle
            || row.status.since != self.since
            || row.session != self.session
            || !Action::available(&fresh, row).is_some_and(|a| a.permits(self.action))
        {
            return Err(Failure::Changed);
        }

        // Limit even a provider re-resolution inside restart to the captured backend.
        let providers: Vec<_> = services::builtin()
            .into_iter()
            .filter(|provider| provider.backend() == self.backend)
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
        let mut output = Vec::new();
        let diag = &mut Diagnostics {
            err: &mut output,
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
            .filter(|d| d.scope == declared_scope(&self.scope) && d.name == self.name)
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
                    Verb::Up { budget: Duration::from_secs(120) }
                };
                let Dispatched::Ran {
                    cells,
                    interrupted: false,
                } = dispatch(&ports, diag, &index, verb, &patterns)
                    .map_err(|_| Failure::Refused)?
                else {
                    return Err(Failure::Refused);
                };
                let [cell] = cells.as_slice() else {
                    return Err(Failure::Refused);
                };
                if cell.backend != self.backend
                    || cell.target.scope != self.scope
                    || cell.target.service.as_deref() != Some(&self.name)
                {
                    return Err(Failure::Refused);
                }
                match &cell.result {
                    CellResult::Ok => {}
                    CellResult::NotMade => return Err(Failure::Refused),
                    CellResult::Scope(_) => return Err(Failure::Environment),
                    CellResult::Failed(error) => {
                        return Err(Failure::Provider(self.backend.name(), error.exit));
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
                if call.backend != self.backend || call.patterns != patterns {
                    return Err(Failure::Refused);
                }
                if let Err(error) = &call.result {
                    return Err(Failure::Provider(self.backend.name(), error.exit));
                }
            }
        }
        if String::from_utf8_lossy(&output).lines().any(|line| {
            line.starts_with("nothing to start in session ")
                || line.starts_with("nothing to stop in session ")
                || line.starts_with("no running session ")
                || line.ends_with("nothing was stopped")
                || line.ends_with("nothing stopped")
                || line.ends_with(", nothing restarted")
                || line.ends_with(", nothing started")
                || (self.backend == Backend::Tmux
                    && line.starts_with("session ")
                    && line.contains(" is already running"))
        }) {
            return Err(Failure::NoInstance);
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
                format!(" {summary} · request completed"),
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
