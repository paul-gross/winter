//! `down` of the tmux provider: stops the services of one scope, or the whole session, only where this workspace
//! owns the session. No suffix of an environment name, and no session of another workspace, authorizes a stop.

use super::client::{Ownership, SessionName, TmuxClient, session_name};
use super::declarations;
use super::processes::{OsProcessTable, ProcessTable, Terminated, TerminationFailure, terminate};
use super::selection::{Selected, declared_in, select_target};
use crate::diagnostics;
use crate::services::provider::{Invocation, ProviderFailure, Target};

/// Stops what `target` selects in its scope.
///
/// `Absent` is a notice, `Foreign` a warning, `Unmarked` a failure; only an `Owned` session is touched.
pub(super) fn down(call: &mut Invocation<'_, '_>, target: &Target) -> Result<(), ProviderFailure> {
    let declarations = declarations::load(call.files, call.root, call.diagnostics)
        .map_err(|error| error.failure(call.root))?;
    let scope = target.scope.as_str();
    let selected = select_target(
        scope,
        declared_in(&declarations, scope),
        target.service.as_deref(),
        false,
    )?;
    let name = session_name(&declarations, call, scope)?;
    let client = TmuxClient::new(call)?;
    match client.ownership(&name, scope)? {
        Ownership::Absent => {
            let note = format!("no running session {}", name.as_str());
            diagnostics::notice(call.diagnostics.err, &note);
            Ok(())
        }
        Ownership::Foreign { workspace } => {
            let note = format!(
                "warning: session {} belongs to the workspace {workspace}, so nothing of this workspace runs under it; \
                 nothing was stopped",
                name.as_str()
            );
            diagnostics::notice(call.diagnostics.err, &note);
            Ok(())
        }
        Ownership::Unmarked => Err(ProviderFailure {
            kind: crate::services::provider::ProviderFailureKind::Other,
            exit: 1,
            message: format!(
                "{0}: a session of that name carries no workspace mark, so its owner is unproven and nothing was \
                 stopped; once you have confirmed it is this workspace's, run \
                 `tmux -L winter kill-session -t '={0}:'` and then `winter service up`",
                name.as_str()
            ),
        }),
        Ownership::Owned => {
            let table = OsProcessTable::new(call.programs, call.root);
            match selected {
                Selected::Whole => whole(call, &client, &table, &name, scope),
                Selected::Names(names) => {
                    let declared = declared_in(&declarations, scope);
                    let services: Vec<_> = declared
                        .iter()
                        .filter(|decl| names.contains(&decl.name))
                        .map(|decl| (decl.name.as_str(), decl.target))
                        .collect();
                    services_only(call, &client, &table, &name, &services)
                }
            }
        }
    }
}

/// Terminates every pane's descendants, then kills the session.
fn whole(
    call: &mut Invocation<'_, '_>,
    client: &TmuxClient<'_>,
    table: &dyn ProcessTable,
    name: &SessionName,
    scope: &str,
) -> Result<(), ProviderFailure> {
    let pids: Vec<u32> = client.panes(name)?.iter().map(|pane| pane.pid).collect();
    let ended = terminate(table, call.host, &pids);
    match ended {
        // Nothing was signalled: the session stays, so nothing is half done.
        Err(failure @ TerminationFailure::Unsupported(_)) => Err(unsupported(name, &failure)),
        // The session is killed first, so tmux's SIGHUP reaches the pane shells.
        Err(failure @ TerminationFailure::Inspection(_)) => {
            let killed = client.kill(name);
            let mut message = format!(
                "{scope}: services were not confirmed stopped in session {}: {failure}",
                name.as_str()
            );
            if let Err(kill) = killed {
                message = format!("{message}; {}", kill.message);
            }
            Err(ProviderFailure::new(1, message))
        }
        Ok(terminated) => {
            warn(call, &terminated);
            client.kill(name)?;
            let note = format!("stopped services of {scope} (session {})", name.as_str());
            diagnostics::notice(call.diagnostics.err, &note);
            Ok(())
        }
    }
}

/// Terminates the panes of `services`, in the order given, and leaves the session and every other pane.
fn services_only(
    call: &mut Invocation<'_, '_>,
    client: &TmuxClient<'_>,
    table: &dyn ProcessTable,
    name: &SessionName,
    services: &[(&str, super::declarations::PaneTarget)],
) -> Result<(), ProviderFailure> {
    let panes = client.panes(name)?;
    let mut stopped: Vec<&str> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    for (service, pane) in services {
        let at = format!("{}.{}", pane.window, pane.pane);
        let Some(pane) = panes.iter().find(|held| held.target == at) else {
            continue;
        };
        match terminate(table, call.host, &[pane.pid]) {
            Ok(terminated) => {
                warn(call, &terminated);
                stopped.push(service);
            }
            Err(failure @ TerminationFailure::Unsupported(_)) => {
                failed.push(format!(
                    "{service}: {}",
                    unsupported(name, &failure).message
                ));
            }
            Err(failure) => failed.push(format!("{service}: {failure}")),
        }
    }
    if !stopped.is_empty() {
        stopped.sort_unstable();
        let note = format!(
            "stopped {} in {}; session still running",
            stopped.join(", "),
            name.as_str()
        );
        diagnostics::notice(call.diagnostics.err, &note);
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(ProviderFailure {
            kind: crate::services::provider::ProviderFailureKind::Other,
            exit: 1,
            message: failed.join("; "),
        })
    }
}

/// One warning for each signal that could not be sent.
fn warn(call: &mut Invocation<'_, '_>, terminated: &Terminated) {
    for line in terminated.warnings() {
        diagnostics::notice(call.diagnostics.err, &line);
    }
}

/// The failure of a stop on a system that is not Linux: nothing was signalled and the session is left.
fn unsupported(name: &SessionName, failure: &TerminationFailure) -> ProviderFailure {
    ProviderFailure {
        kind: crate::services::provider::ProviderFailureKind::Other,
        exit: 1,
        message: format!(
            "{failure}; the session {0} was left as it is: stop the panes' processes by hand, then \
             `tmux -L winter kill-session -t '={0}:'`",
            name.as_str()
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::io;
    use std::path::Path;
    use std::sync::Mutex;

    use super::*;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::programs::{Call, Exit, Finished, RunPrograms};
    use crate::services::host::{MemoryHost, Signal, SignalError};
    use crate::services::provider::ServiceProvider;
    use crate::services::testing::environment;
    use crate::services::tmux::Tmux;

    const CONFIG: &str = "/ws/.winter/config/service-tmux/config.toml";
    const DECLARED: &str = "[[service]]\nname = \"api\"\ntarget = \"0.0\"\nscope = \"project\"\n\n\
                            [[service]]\nname = \"db\"\ntarget = \"0.1\"\nscope = \"project\"\n";

    /// A program port that records each call line and answers the first scripted answer whose pattern it holds.
    #[derive(Default)]
    struct Script {
        answers: Vec<(&'static str, io::Result<Finished>)>,
        lines: Mutex<Vec<String>>,
    }

    impl Script {
        fn answering(mut self, pattern: &'static str, finished: Finished) -> Self {
            self.answers.push((pattern, Ok(finished)));
            self
        }

        fn overriding(mut self, pattern: &'static str, finished: Finished) -> Self {
            self.answers.insert(0, (pattern, Ok(finished)));
            self
        }

        fn missing(mut self, pattern: &'static str) -> Self {
            self.answers
                .push((pattern, Err(io::Error::from(io::ErrorKind::NotFound))));
            self
        }

        fn lines(&self) -> Vec<String> {
            self.lines.lock().expect("lines").clone()
        }

        fn killed(&self) -> bool {
            self.lines()
                .iter()
                .any(|line| line.contains("kill-session"))
        }
    }

    impl RunPrograms for Script {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let text = |value: &OsStr| value.to_string_lossy().into_owned();
            let line = call
                .args
                .iter()
                .map(|word| text(word))
                .collect::<Vec<_>>()
                .join(" ");
            self.lines.lock().expect("lines").push(line.clone());
            for (pattern, answer) in &self.answers {
                if line.contains(pattern) {
                    return match answer {
                        Ok(finished) => Ok(finished.clone()),
                        Err(error) => Err(io::Error::new(error.kind(), error.to_string())),
                    };
                }
            }
            Ok(done(""))
        }
    }

    fn done(stdout: &str) -> Finished {
        Finished {
            exit: Exit::Code(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    fn ended(code: i32, stderr: &str) -> Finished {
        Finished {
            exit: Exit::Code(code),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    /// A winter server holding the session of `winter-alpha`, marked by `workspace` when given.
    fn serving(rows: &str) -> Script {
        Script::default()
            .answering("list-panes", done("0.0 101\n0.1 102\n"))
            .answering("list-sessions", done(rows))
            // A walk finds one child under the first pane, none under the second.
            .answering("pgrep -P 101", done("201\n"))
            .answering("pgrep -P 102", ended(1, ""))
    }

    const OWNED: &str = "winter-alpha\t/ws\talpha\n";

    struct Stopped {
        answer: Result<(), ProviderFailure>,
        err: String,
        host: MemoryHost,
    }

    impl Stopped {
        fn signals(&self) -> Vec<(u32, Signal)> {
            self.host.state.lock().expect("state").signals.clone()
        }
    }

    fn down(programs: &Script, scope: &str, service: Option<&str>, os: &'static str) -> Stopped {
        let host = MemoryHost::default();
        {
            let mut state = host.state.lock().expect("state");
            state.executable.insert("/usr/bin/tmux".into());
            state.os = os;
        }
        run_with(host, programs, scope, service)
    }

    fn failure(stopped: &Stopped) -> &str {
        &stopped.answer.as_ref().expect_err("a failure").message
    }

    #[test]
    fn an_absent_session_is_a_notice_and_nothing_else() {
        let programs = serving("");
        let stopped = down(&programs, "alpha", None, "linux");
        assert_eq!(stopped.answer, Ok(()));
        assert_eq!(stopped.err, "no running session winter-alpha\n");
        assert!(!programs.killed());
        assert!(stopped.signals().is_empty());
    }

    #[test]
    fn a_foreign_session_is_a_warning_naming_it_and_its_owner() {
        let programs = serving("winter-alpha\t/other\talpha\n");
        let stopped = down(&programs, "alpha", None, "linux");
        assert_eq!(stopped.answer, Ok(()));
        assert!(
            stopped
                .err
                .starts_with("warning: session winter-alpha belongs to the workspace /other")
        );
        assert!(!programs.killed());
        assert!(stopped.signals().is_empty());
    }

    #[test]
    fn an_unmarked_session_fails_with_the_kill_session_guidance() {
        let programs = serving("winter-alpha\t\t\n");
        let stopped = down(&programs, "alpha", None, "linux");
        let message = failure(&stopped);
        assert!(
            message.contains("tmux -L winter kill-session -t '=winter-alpha:'"),
            "{message}"
        );
        assert!(!programs.killed());
        assert!(stopped.signals().is_empty());
    }

    #[test]
    fn a_service_stop_terminates_only_its_pane_and_leaves_the_session() {
        let programs = serving(OWNED);
        let stopped = down(&programs, "alpha", Some("api"), "linux");
        assert_eq!(stopped.answer, Ok(()));
        assert_eq!(
            stopped.err,
            "stopped api in winter-alpha; session still running\n"
        );
        assert_eq!(
            stopped.signals(),
            [(201, Signal::Term), (201, Signal::Kill)]
        );
        assert!(
            !programs
                .lines()
                .iter()
                .any(|line| line.contains("pgrep -P 102"))
        );
        assert!(!programs.killed());
    }

    #[test]
    fn a_whole_stop_terminates_every_pane_and_then_kills_the_session() {
        let programs = serving(OWNED).answering("kill-session", done(""));
        let stopped = down(&programs, "alpha", None, "linux");
        assert_eq!(stopped.answer, Ok(()));
        assert_eq!(
            stopped.err,
            "stopped services of alpha (session winter-alpha)\n"
        );
        assert_eq!(
            stopped.signals(),
            [(201, Signal::Term), (201, Signal::Kill)]
        );
        let lines = programs.lines();
        assert!(lines.iter().any(|line| line.contains("pgrep -P 102")));
        assert!(lines.last().expect("a call").contains("kill-session"));
    }

    #[test]
    fn an_unsent_signal_is_one_warning_and_the_call_is_ok() {
        let programs = serving(OWNED);
        let stopped = down_refusing(&programs);
        assert_eq!(stopped.answer, Ok(()));
        let lines: Vec<_> = stopped.err.lines().collect();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].starts_with("warning: could not send TERM to process 201"));
        assert!(lines[1].starts_with("warning: could not send KILL to process 201"));
        assert_eq!(
            lines[2],
            "stopped api in winter-alpha; session still running"
        );
    }

    /// `down alpha/api` where the host refuses every signal.
    fn down_refusing(programs: &Script) -> Stopped {
        // The in-memory host takes its refusals before the call, so build it the way `down` does.
        let host = MemoryHost::default();
        {
            let mut state = host.state.lock().expect("state");
            state.executable.insert("/usr/bin/tmux".into());
            for signal in [Signal::Term, Signal::Kill] {
                state
                    .signal_results
                    .insert((201, signal), Box::new(|| Err(SignalError::NotPermitted)));
            }
        }
        run_with(host, programs, "alpha", Some("api"))
    }

    fn run_with(
        host: MemoryHost,
        programs: &Script,
        scope: &str,
        service: Option<&str>,
    ) -> Stopped {
        let files = MemoryFiles::default().with(CONFIG, DECLARED.as_bytes());
        let snapshot = ProcessEnv::from_vars([("PATH".into(), "/usr/bin".into())]);
        let interrupts = Interrupts::new();
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let mut call = Invocation {
            root: Path::new("/ws"),
            service_prefix: "winter",
            ports_per_env: 10,
            snapshot: &snapshot,
            files: &files,
            host: &host,
            programs,
            interrupts: &interrupts,
            diagnostics: &mut diagnostics,
        };
        let target = Target {
            scope: scope.to_owned(),
            service: service.map(str::to_owned),
        };
        let provider: &dyn ServiceProvider = &Tmux;
        let answer = provider.down(&mut call, &target, &environment());
        Stopped {
            answer,
            err: String::from_utf8(err).expect("utf-8"),
            host,
        }
    }

    #[test]
    fn an_unreadable_table_kills_a_whole_session_first_and_then_fails() {
        let programs = serving(OWNED).overriding("pgrep -P 101", ended(2, "bad option"));
        let stopped = down(&programs, "alpha", None, "linux");
        assert!(
            failure(&stopped).contains("could not read the process table"),
            "{}",
            failure(&stopped)
        );
        assert!(programs.killed());
        assert_eq!(stopped.err, "");
    }

    #[test]
    fn an_unsupported_system_leaves_the_session_and_names_the_system() {
        let programs = serving(OWNED);
        let stopped = down(&programs, "alpha", None, "macos");
        let message = failure(&stopped);
        assert!(message.contains("macos"), "{message}");
        assert!(message.contains("by hand"), "{message}");
        assert!(!programs.killed());
        assert!(stopped.signals().is_empty());
    }

    #[test]
    fn a_session_still_listed_after_the_kill_fails_naming_it() {
        let programs = serving(OWNED).overriding("kill-session", ended(1, "can't kill"));
        let stopped = down(&programs, "alpha", None, "linux");
        assert!(
            failure(&stopped).contains("winter-alpha"),
            "{}",
            failure(&stopped)
        );
    }

    #[test]
    fn no_tmux_fails_before_any_call() {
        let programs = serving(OWNED);
        let host = MemoryHost::default();
        let stopped = run_with(host, &programs, "alpha", None);
        assert!(
            failure(&stopped).contains("tmux not found"),
            "{}",
            failure(&stopped)
        );
        assert!(programs.lines().is_empty());
        assert!(stopped.signals().is_empty());
    }

    #[test]
    fn no_pgrep_fails_a_whole_stop_as_inspection_after_killing_the_session() {
        let programs = serving(OWNED).missing("pgrep");
        let stopped = down(&programs, "alpha", None, "linux");
        assert!(
            failure(&stopped).contains("pgrep not found on PATH"),
            "{}",
            failure(&stopped)
        );
        assert!(programs.killed());
        assert!(!stopped.err.contains("stopped"));
    }

    #[test]
    fn destroying_an_absent_session_writes_only_the_notice() {
        let programs = serving("");
        let stopped = down(&programs, "alpha", None, "linux");
        assert_eq!(stopped.answer, Ok(()));
        assert_eq!(stopped.err, "no running session winter-alpha\n");
    }
}
