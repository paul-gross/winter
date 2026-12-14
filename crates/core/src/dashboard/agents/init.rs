//! Session-wide, explicit bare workspace reconciliation.
use std::ffi::OsStr;
use std::io;
use std::time::Duration;

use crate::bootstrap::{self, InitEvent};
use crate::dashboard::history::{self, Cause, Failure};
use crate::dashboard::text::safe;
use crate::dashboard::work::{MutatingPorts, Outcome, SESSION, Work, WorkKind};
use crate::dashboard::{Notice, Session, Severity};
use crate::diagnostics::Diagnostics;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::programs::{Call, Ended, Exit, Finished, Pacing, RunPrograms, Stdin, StreamError};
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

/// Deny terminal input even to setup commands that normally inherit stdin.
pub(crate) struct NonInteractive<'p>(pub &'p dyn RunPrograms);

fn isolated<T>(call: &Call<'_>, forward: impl FnOnce(&Call<'_>) -> T) -> T {
    // The program port applies removals first, then overlays in order.
    let mut env = call.env.to_vec();
    env.push((OsStr::new("GIT_TERMINAL_PROMPT"), OsStr::new("0")));
    forward(&Call {
        stdin: Stdin::Null,
        env: &env,
        ..*call
    })
}

impl RunPrograms for NonInteractive<'_> {
    fn pacing(&self) -> Pacing {
        self.0.pacing()
    }
    fn has_controlling_terminal(&self) -> bool {
        self.0.has_controlling_terminal()
    }
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        isolated(call, |c| self.0.run(c))
    }
    fn stream(&self, call: &Call<'_>, line: &mut dyn FnMut(&[u8])) -> Result<Exit, StreamError> {
        isolated(call, |c| self.0.stream(c, line))
    }
    fn stream_until(
        &self,
        call: &Call<'_>,
        stop: &(dyn Fn() -> bool + Sync),
        line: &mut dyn FnMut(&[u8]),
    ) -> io::Result<Ended> {
        isolated(call, |c| self.0.stream_until(c, stop, line))
    }
}

fn notify(session: &mut Session<'_>, severity: Severity, title: &str, text: &str, seconds: u64) {
    session.notices.notify(
        session.clock.monotonic(),
        Notice {
            severity,
            title: Some(title.to_owned()),
            text: text.to_owned(),
            hidden_on: None,
        },
        Duration::from_secs(seconds),
    );
}

pub(super) fn start(session: &mut Session<'_>, work: &mut Work<'_, '_>) {
    if session.init.is_running() {
        notify(
            session,
            Severity::Warning,
            "ws init",
            "winter ws init is still running",
            5,
        );
        return;
    }
    if work.mutation_running() {
        notify(
            session,
            Severity::Warning,
            "ws init",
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
        "ws init",
        "Running winter ws init…",
        5,
    );
    work.start_mutating(SESSION, WorkKind::Init, roots::WS_INIT, run);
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
                InitEvent::RepoError { repo, error } => errors.push(format!("[{repo}] {error}")),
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
            message: "winter ws init failed".to_owned(),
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
            "ws init",
            "winter ws init is still running after 60s; continuing in the background",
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
            "ws init",
            "winter ws init complete",
            5,
        ),
        InitEnd::Failed { message } => {
            let title = "ws init failed";
            let text = format!("{}\nSee the Log tab", safe(&message));
            history::record_notified(
                session,
                Failure {
                    location: "AgentMatrixScreen.ws_init".to_owned(),
                    repository: None,
                    cause: Cause::Other(message),
                    title,
                },
            );
            notify(session, Severity::Error, title, &text, 8);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::Interrupts;
    use crate::programs::{Group, Program};
    use std::path::Path;
    use std::sync::Mutex;

    struct Recorder<'a> {
        original: Call<'a>,
        methods: Mutex<Vec<&'static str>>,
    }
    impl Recorder<'_> {
        fn check(&self, method: &'static str, call: &Call<'_>) {
            let original = &self.original;
            assert_eq!(call.stdin, Stdin::Null);
            let mut env = original.env.to_vec();
            env.push((OsStr::new("GIT_TERMINAL_PROMPT"), OsStr::new("0")));
            assert_eq!(call.env, env);
            assert_eq!(call.remove, original.remove);
            assert_eq!(call.timeout, original.timeout);
            assert_eq!(call.group, original.group);
            assert!(std::ptr::eq(
                call.interrupts.unwrap(),
                original.interrupts.unwrap()
            ));
            assert_eq!(call.program, original.program);
            assert_eq!(call.args, original.args);
            assert_eq!(call.cwd, original.cwd);
            self.methods.lock().unwrap().push(method);
        }
    }
    impl RunPrograms for Recorder<'_> {
        fn pacing(&self) -> Pacing {
            Pacing {
                sleep: |d| assert_eq!(d, Duration::ZERO),
                draw: || 0.75,
            }
        }
        fn has_controlling_terminal(&self) -> bool {
            true
        }
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            self.check("run", call);
            Ok(Finished {
                exit: Exit::Code(3),
                stdout: vec![],
                stderr: vec![],
            })
        }
        fn stream(
            &self,
            call: &Call<'_>,
            line: &mut dyn FnMut(&[u8]),
        ) -> Result<Exit, StreamError> {
            self.check("stream", call);
            line(b"one");
            Ok(Exit::Code(4))
        }
        fn stream_until(
            &self,
            call: &Call<'_>,
            stop: &(dyn Fn() -> bool + Sync),
            line: &mut dyn FnMut(&[u8]),
        ) -> io::Result<Ended> {
            self.check("until", call);
            assert!(stop());
            line(b"two");
            Ok(Ended::Stopped)
        }
    }
    #[test]
    fn every_child_denies_input_and_overrides_prompts_last() {
        let prompt = OsStr::new("GIT_TERMINAL_PROMPT");
        let interrupts = Interrupts::new();
        let original = Call {
            program: Program::Git,
            args: &[OsStr::new("status")],
            cwd: Path::new("/ws"),
            timeout: Some(Duration::from_secs(9)),
            env: &[
                (prompt, OsStr::new("1")),
                (OsStr::new("OTHER"), OsStr::new("value")),
            ],
            remove: &[prompt],
            stdin: Stdin::Inherit,
            group: Group::Own,
            interrupts: Some(&interrupts),
        };
        let inner = Recorder {
            original,
            methods: Mutex::default(),
        };
        let port = NonInteractive(&inner);
        assert!(port.has_controlling_terminal());
        assert_eq!((port.pacing().draw)(), 0.75);
        (port.pacing().sleep)(Duration::ZERO);
        assert_eq!(port.run(&original).unwrap().exit, Exit::Code(3));
        let mut lines = Vec::new();
        let mut line = |bytes: &[u8]| lines.extend_from_slice(bytes);
        assert_eq!(port.stream(&original, &mut line).unwrap(), Exit::Code(4));
        assert!(matches!(
            port.stream_until(&original, &|| true, &mut line),
            Ok(Ended::Stopped)
        ));
        assert_eq!(lines, b"onetwo");
        assert_eq!(*inner.methods.lock().unwrap(), ["run", "stream", "until"]);
    }
}
