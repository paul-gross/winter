//! Exactly one explicit, literal service target. No implicit workspace start.

use std::time::Duration;

use ratatui_core::style::{Color, Style};
use ratatui_core::text::Line;

use super::inventory::Selection;
use super::{Row, Session, Snapshot, State, Update, clean, collect};
use crate::dashboard::history;
use crate::dashboard::programs::NonInteractive;
use crate::dashboard::work::{Outcome, Work, WorkKind, WorkerPorts};
use crate::diagnostics::Diagnostics;
use crate::process::Interrupts;
use crate::services::dispatch::{
    CellResult, DispatchPorts, Dispatched, Verb, declared_scope, dispatch,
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
        Self::for_state(row.status.state)
    }

    fn for_state(state: State) -> Option<Self> {
        match state {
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
    #[error("The provider reported no matching instance to act on")]
    NoInstance,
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
        if !Action::for_state(row.status.state).is_some_and(|a| a.permits(self.action)) {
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
        if String::from_utf8_lossy(&output).lines().any(|line| {
            line.starts_with("nothing to start in session ")
                || line.starts_with("nothing to stop in session ")
                || line.starts_with("no running session ")
                || line.ends_with("nothing was stopped")
                || line.ends_with("nothing stopped")
                || line.ends_with(", nothing restarted")
                || line.ends_with(", nothing started")
                || (address.backend == super::Backend::Tmux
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
