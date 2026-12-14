//! Repository actions run on the overview's scoped worker, even when another tab is active.

use std::time::Duration;

use ratatui_core::text::Line;

use super::{WorkspaceScreen, spinner_frame};
use crate::dashboard::history::{self, Cause, Failure};
use crate::dashboard::keys::ActionId;
use crate::dashboard::work::{Outcome, Work, WorkKind};
use crate::dashboard::{Notice, Session, Severity};

mod run;

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Fetch,
    Init,
    Pull,
    Merge,
}

impl Operation {
    pub(super) fn from_action(action: ActionId) -> Option<Self> {
        match action.0 {
            "workspace.ws_fetch_all" => Some(Self::Fetch),
            "workspace.ws_init_all" => Some(Self::Init),
            "workspace.ws_pull_all" => Some(Self::Pull),
            "workspace.ws_merge_all" => Some(Self::Merge),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Fetch => "ws fetch --all",
            Self::Init => "ws init --all",
            Self::Pull => "ws pull --all",
            Self::Merge => "ws merge '{main}' '*/*' --all",
        }
    }

    fn notify(self, session: &mut Session<'_>, severity: Severity, text: String) {
        session.notices.notify(
            session.clock.monotonic(),
            Notice {
                title: Some(self.label().into()),
                severity,
                text,
                hidden_on: None,
            },
            Duration::from_secs(6),
        );
    }
}

pub(super) struct Running {
    operation: Operation,
    since: Duration,
}

pub(super) enum OperationState {
    ConfirmMerge,
    Running(Running),
}

impl Running {
    pub(super) fn status(&self, now: Duration) -> Line<'static> {
        let elapsed = now.saturating_sub(self.since).as_secs();
        Line::from(format!(
            "{} {} · {elapsed}s",
            spinner_frame(self.since, now),
            self.operation.label()
        ))
    }
}

pub(crate) struct Report {
    operation: Operation,
    success: bool,
    processed: usize,
    missing: usize,
    failures: Vec<Failure>,
}

impl Report {
    fn issue(&mut self, repo: Option<&str>, cause: Cause) {
        self.failures.push(Failure {
            location: format!("WorkspaceScreen.{}", self.operation.label()),
            repository: repo.map(str::to_owned),
            title: self.operation.label(),
            cause,
        });
    }
}

impl WorkspaceScreen {
    pub(super) fn request_operation(
        &mut self,
        operation: Operation,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) {
        if matches!(operation, Operation::Merge) && self.operation.is_none() {
            self.operation = Some(OperationState::ConfirmMerge);
        } else if !self.confirming_merge() {
            self.start_operation(operation, session, work);
        }
    }

    pub(super) fn confirming_merge(&self) -> bool {
        matches!(self.operation, Some(OperationState::ConfirmMerge))
    }

    pub(super) fn resolve_merge(
        &mut self,
        confirmed: bool,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) {
        self.operation = None;
        if confirmed {
            self.start_operation(Operation::Merge, session, work);
        }
    }

    pub(super) fn start_operation(
        &mut self,
        operation: Operation,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) {
        let root = match operation {
            Operation::Fetch => "dashboard ws fetch --all",
            Operation::Init => "dashboard ws init --all",
            Operation::Pull => "dashboard ws pull --all",
            Operation::Merge => "dashboard ws merge {main} */* --all",
        };
        if self.operation.is_some() || session.init.is_running() || work.mutation_running() {
            operation.notify(
                session,
                Severity::Warning,
                "Wait for the current workspace operation to finish".into(),
            );
            return;
        }
        self.operation = Some(OperationState::Running(Running {
            operation,
            since: session.clock.monotonic(),
        }));
        work.start_mutating(
            self.id,
            WorkKind::Repository,
            root,
            move |ports, diagnostics| {
                Outcome::Repository(run::execute(operation, ports, diagnostics))
            },
        );
    }

    pub(super) fn finish_operation(
        &mut self,
        report: Report,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) {
        self.operation = None;
        if matches!(report.operation, Operation::Init) {
            session.init.reconciled();
        }
        let (severity, status) = if !report.success {
            (Severity::Error, "Failed")
        } else if report.missing > 0 || !report.failures.is_empty() {
            (Severity::Warning, "Completed with warnings")
        } else {
            (Severity::Information, "Complete")
        };
        let mut text = format!("{status} · {} targets processed", report.processed);
        if report.missing > 0 {
            text.push_str(&format!(" · {} missing", report.missing));
        }
        if !report.failures.is_empty() {
            text.push_str(" · See Diagnostics");
        }
        for failure in report.failures {
            history::record_notified(session, failure);
        }
        report.operation.notify(session, severity, text);
        self.refresh(session.clock.monotonic(), work);
    }
}
