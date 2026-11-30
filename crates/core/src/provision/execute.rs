//! The outcomes of a provision run: how each handler and each phase ended, and why a phase ended before its
//! plan did.

use std::path::PathBuf;

use crate::provision::plan::PhaseScope;
use crate::provision::{Action, HandlerScope, Stage};
use crate::termination::EnvError;

/// How a phase ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Aborted,
    Error,
}

/// How one phase of a run ended.
#[derive(Debug)]
pub struct PhaseOutcome {
    pub scope: PhaseScope,
    pub status: Status,
    /// `Some` exactly when `status` is [`Status::Aborted`].
    pub aborted_at: Option<Stage>,
    /// Why the phase ended before its plan did.
    pub stop: Option<Stop>,
    /// The acting steps that never started a command, in plan order.
    pub not_attempted: Vec<StepRef>,
}

/// One handler of a plan, as an outcome names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRef {
    pub stage: Stage,
    pub label: String,
    pub name: Option<String>,
}

/// Why a phase ended before its plan did.
#[derive(Debug)]
pub enum Stop {
    Precondition(Precondition),
    Interrupted,
    NotAttempted(NotAttempted),
}

/// Something a phase needs that is not there.
#[derive(Debug)]
pub enum Precondition {
    /// `path`, `<root>/<env>`, is not a directory.
    EnvMissing { env: String, path: PathBuf },
    /// `path`, the worktree a handler's `project` names, is not a directory.
    ProjectWorktreeMissing {
        label: String,
        name: Option<String>,
        project: String,
        path: PathBuf,
    },
    /// The variables of the scope could not be computed. An interrupted computation is no precondition.
    Scope { scope: String, error: Box<EnvError> },
}

/// Why a phase was not attempted at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotAttempted {
    /// The Workspace phase did not end [`Status::Ok`].
    WorkspacePhase,
    /// An earlier phase, that of `scope`, stopped on a precondition.
    EarlierPrecondition {
        scope: String,
    },
    Interrupted,
}

/// How one leg of a handler ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandlerOutcome {
    pub stage: Stage,
    pub scope: HandlerScope,
    pub label: String,
    pub name: Option<String>,
    /// The leg.
    pub action: Action,
    /// The summary of the service check made for the leg's stage.
    pub service_check: Option<String>,
    /// One per working directory that ran, in order.
    pub runs: Vec<CwdRun>,
    /// A command that could not start.
    pub error: Option<String>,
}

/// How the commands of one working directory exited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CwdRun {
    pub cwd: PathBuf,
    /// Negative when a signal ended the command.
    pub exit: i32,
}

impl HandlerOutcome {
    /// No command failed to start, and every working directory that ran exited 0.
    pub fn ok(&self) -> bool {
        self.error.is_none() && self.runs.iter().all(|run| run.exit == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(exits: &[i32], error: Option<&str>) -> HandlerOutcome {
        HandlerOutcome {
            stage: Stage::Dependency,
            scope: HandlerScope::Environment,
            label: "project/dependency[feature-environment]".to_owned(),
            name: None,
            action: Action::Apply,
            service_check: None,
            runs: exits
                .iter()
                .map(|&exit| CwdRun {
                    cwd: PathBuf::from("/ws/alpha"),
                    exit,
                })
                .collect(),
            error: error.map(str::to_owned),
        }
    }

    #[test]
    fn a_handler_is_ok_when_every_run_exits_zero() {
        assert!(outcome(&[0, 0], None).ok());
    }

    #[test]
    fn a_handler_with_an_error_is_not_ok() {
        assert!(!outcome(&[0], Some("cannot start")).ok());
    }

    #[test]
    fn a_handler_with_a_run_that_does_not_exit_zero_is_not_ok() {
        assert!(!outcome(&[0, 1], None).ok());
        assert!(!outcome(&[-2], None).ok());
    }
}
