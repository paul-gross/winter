//! Repository actions run on the overview's scoped worker, even when another tab is active.

use std::time::Duration;

use ratatui_core::text::Line;

use super::{WorkspaceScreen, spinner_frame};
use crate::dashboard::history::{self, Cause, Failure};
use crate::dashboard::keys::ActionId;
use crate::dashboard::work::{Outcome, Work, WorkKind};
use crate::dashboard::{BatchNotice, Notice, Session, Severity};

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
                batch: None,
            },
            Duration::from_secs(6),
        );
    }
}

pub(super) struct Running {
    operation: Operation,
    since: Duration,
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
    blocked: usize,
    errors: usize,
    exceptions: Vec<(bool, String)>,
    failures: Vec<Failure>,
}

impl Report {
    fn batch(&self) -> BatchNotice {
        let (_, text) = self.summary();
        let status = text.lines().next().unwrap_or_default().to_owned();
        let mut exceptions: Vec<_> = self.exceptions.iter().collect();
        exceptions.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        BatchNotice {
            status,
            rows: exceptions.into_iter().map(|(_, row)| row.clone()).collect(),
            processed: self.processed,
        }
    }

    fn exception(&mut self, target: &str, reason: &str, error: bool) {
        if error {
            self.errors += 1;
        } else {
            self.blocked += 1;
        }
        let clean = |value: &str| value.split_whitespace().collect::<Vec<_>>().join(" ");
        self.exceptions
            .push((error, format!("{}: {}", clean(target), clean(reason))));
    }

    fn summary(&self) -> (Severity, String) {
        let (severity, status) = if !self.success {
            (Severity::Error, "Failed")
        } else if !self.failures.is_empty() || !self.exceptions.is_empty() {
            (Severity::Warning, "Completed with warnings")
        } else {
            (Severity::Information, "Complete")
        };
        let mut text = format!("{status}\n\n");
        let mut exceptions: Vec<_> = self.exceptions.iter().collect();
        exceptions.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for (_, row) in exceptions.into_iter().take(10) {
            text.push_str(row);
            text.push('\n');
        }
        if !self.exceptions.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!("{} processed", self.processed));
        let remaining = self.exceptions.len().saturating_sub(10);
        if remaining > 0 {
            text.push_str(&format!(" · {remaining} additional exceptions"));
        }
        (severity, text)
    }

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
        self.operation = Some(Running {
            operation,
            since: session.clock.monotonic(),
        });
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
        let (severity, text) = report.summary();
        let batch = report.batch();
        for failure in report.failures {
            history::record_notified(session, failure);
        }
        session.notices.notify(
            session.clock.monotonic(),
            Notice {
                title: None,
                severity,
                text,
                hidden_on: None,
                batch: Some(batch),
            },
            Duration::from_secs(6),
        );
        self.refresh(session.clock.monotonic(), work);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::{MergeEvent, MergeResult};

    fn report() -> Report {
        Report {
            operation: Operation::Merge,
            success: true,
            processed: 0,
            blocked: 0,
            errors: 0,
            exceptions: Vec::new(),
            failures: Vec::new(),
        }
    }

    #[test]
    fn summaries_bound_and_sanitize_exceptions() {
        let mut report = report();
        for i in 0..13 {
            report.exception(&format!("alpha/r{i}\nother"), "diverged: +1/-2", false);
        }
        let (_, text) = report.summary();
        let mut rows = (0..13)
            .map(|i| format!("alpha/r{i} other: diverged: +1/-2"))
            .collect::<Vec<_>>();
        rows.sort();
        let rows = rows[..10].join("\n");
        assert_eq!(
            text,
            format!("Completed with warnings\n\n{rows}\n\n0 processed · 3 additional exceptions")
        );
        report.success = false;
        assert!(report.summary().1.starts_with("Failed"));
    }

    #[test]
    fn late_errors_precede_warnings_in_the_bounded_list() {
        let mut report = report();
        report.processed = 14;
        for i in 0..13 {
            report.exception(&format!("alpha/r{i:02}"), "diverged", false);
        }
        report.exception("alpha/z", "merge failed", true);
        report.success = false;
        let text = report.summary().1;
        assert!(text.starts_with("Failed\n\nalpha/z: merge failed\nalpha/r00: diverged"));
        assert!(!text.contains("alpha/r09: diverged"));
        assert!(text.ends_with("14 processed · 4 additional exceptions"));
    }

    #[test]
    fn completion_without_exceptions_has_only_status_and_footer() {
        let mut report = report();
        report.processed = 55;
        assert_eq!(report.summary().1, "Complete\n\n55 processed");
        report.success = false;
        assert_eq!(report.summary().1, "Failed\n\n55 processed");
    }

    #[test]
    fn merge_results_distinguish_blockers_from_errors() {
        let mut report = report();
        for result in [
            MergeResult::Diverged,
            MergeResult::DirtyBlocked,
            MergeResult::MissingRef,
        ] {
            report.merge(&MergeEvent::Merged {
                scope: "alpha".into(),
                repo: "api".into(),
                result,
                ahead: 2,
                behind: 3,
            });
        }
        assert_eq!((report.blocked, report.errors), (3, 0));
        assert!(report.summary().1.contains("alpha/api: diverged: +2/-3"));
    }
}
