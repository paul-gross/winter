//! Session-wide, explicit bare workspace reconciliation.
use std::time::Duration;

use crate::bootstrap::{self, InitEvent};
use crate::dashboard::history::{self, Cause, Failure};
use crate::dashboard::programs::NonInteractive;
use crate::dashboard::text::safe;
use crate::dashboard::work::{MutatingPorts, Outcome, SESSION, Work, WorkKind};
use crate::dashboard::{Notice, Session, Severity};
use crate::diagnostics::Diagnostics;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::trace::roots;

pub(crate) const SLOW_RUN: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct InitRun {
    running: Option<Running>,
    finished: u64,
}

struct Running {
    started: Duration,
    warned: bool,
}

impl InitRun {
    pub(crate) fn is_running(&self) -> bool {
        self.running.is_some()
    }
    pub(crate) fn finished(&self) -> u64 {
        self.finished
    }

    pub(crate) fn reconciled(&mut self) {
        self.finished += 1;
    }
}

pub(crate) enum InitEnd {
    Complete,
    Failed { message: String },
}

fn notify(session: &mut Session<'_>, severity: Severity, title: &str, text: &str, seconds: u64) {
    session.notices.notify(
        session.clock.monotonic(),
        Notice {
            severity,
            title: Some(title.to_owned()),
            text: text.to_owned(),
            hidden_on: None,
            batch: None,
        },
        Duration::from_secs(seconds),
    );
}

pub(super) fn start(session: &mut Session<'_>, work: &mut Work<'_, '_>) {
    if session.init.is_running() {
        notify(
            session,
            Severity::Warning,
            "setup",
            "winter-workspace setup is still running",
            5,
        );
        return;
    }
    if work.mutation_running() {
        notify(
            session,
            Severity::Warning,
            "setup",
            "Wait for the current workspace operation to finish",
            5,
        );
        return;
    }
    session.init.running = Some(Running {
        started: session.clock.monotonic(),
        warned: false,
    });
    notify(
        session,
        Severity::Information,
        "setup",
        "Running winter-workspace setup…",
        5,
    );
    work.start_mutating(SESSION, WorkKind::Init, roots::SETUP, run);
}

fn run(ports: &MutatingPorts<'_>, diagnostics: &mut Diagnostics<'_>) -> Outcome {
    let read = &ports.read;
    let run_ports = Ports {
        files: read.files,
        writer: ports.writer,
        programs: &NonInteractive(read.programs),
        tracer: read.tracer,
    };
    let mut errors = Vec::new();
    let end = bootstrap::reconcile(
        &run_ports,
        read.env,
        ports.homes,
        diagnostics,
        read.start,
        &mut |event, _| {
            match event {
                InitEvent::TargetCompleted {
                    target,
                    success: false,
                } => errors.push(format!("{target} failed")),
                InitEvent::RepoError { repo, error }
                | InitEvent::TargetError {
                    target: repo,
                    error,
                } => {
                    errors.push(format!("[{repo}] {error}"));
                }
                _ => {}
            }
            Ok(())
        },
    );
    Outcome::Init(match end {
        Ok(RunEnd::Completed { success: true }) => InitEnd::Complete,
        Ok(RunEnd::Completed { success: false }) if !errors.is_empty() => InitEnd::Failed {
            message: errors.join("; "),
        },
        Ok(_) => InitEnd::Failed {
            message: "winter-workspace setup failed".to_owned(),
        },
        Err(error) => InitEnd::Failed {
            message: error.to_string(),
        },
    })
}

pub(crate) fn tick(now: Duration, session: &mut Session<'_>) {
    if let Some(run) = &mut session.init.running
        && !run.warned
        && now.saturating_sub(run.started) >= SLOW_RUN
    {
        run.warned = true;
        notify(
            session,
            Severity::Warning,
            "setup",
            "winter-workspace setup is still running after 60s; continuing in the background",
            8,
        );
    }
}

pub(crate) fn finish(end: InitEnd, session: &mut Session<'_>) {
    session.init.running = None;
    session.init.reconciled();
    match end {
        InitEnd::Complete => notify(
            session,
            Severity::Information,
            "setup",
            "winter-workspace setup complete",
            5,
        ),
        InitEnd::Failed { message } => {
            let title = "setup failed";
            let text = format!("{}\nSee Diagnostics", safe(&message));
            history::record_notified(
                session,
                Failure {
                    location: "AgentMatrixScreen.setupinit".to_owned(),
                    repository: None,
                    cause: Cause::Other(message),
                    title,
                },
            );
            notify(session, Severity::Error, title, &text, 8);
        }
    }
}
