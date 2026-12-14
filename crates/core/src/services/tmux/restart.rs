//! `restart` of the tmux provider: terminates the pane of each selected service and sends it the line `up`
//! builds, only where this workspace owns the session. Every selected scope is checked before any signal.

use super::client::{Ownership, Pane, SessionName, TmuxClient, session_name};
use super::declarations::{self, Declarations, ServiceDecl};
use super::launch::{LaunchAction, LaunchLine, preflight, scope_environment};
use super::logs::prefix_of;
use super::processes::{OsProcessTable, ProcessTable, terminate};
use super::selection::{ScopeSelection, declared_in, owned_scopes, select_patterns};
use crate::diagnostics;
use crate::pattern_match::is_glob;
use crate::services::provider::{Invocation, ProviderFailure};

/// One selected scope that passed every check: its session, and its services with the pane and line of each.
struct Ready<'d> {
    scope: String,
    name: SessionName,
    services: Vec<(&'d ServiceDecl, Pane, LaunchLine)>,
}

/// Restarts the services `patterns` select.
pub(super) fn run(
    call: &mut Invocation<'_, '_>,
    patterns: &[String],
) -> Result<(), ProviderFailure> {
    let declarations = declarations::load(call.files, call.root, call.diagnostics)
        .map_err(|error| error.failure(call.root))?;
    let client = TmuxClient::new(call)?;
    let owned = if patterns.iter().any(|pattern| {
        is_glob(
            pattern
                .split_once('/')
                .map_or(pattern.as_str(), |(scope, _)| scope),
        )
    }) {
        let root = call.files.resolve(call.root).to_string_lossy().into_owned();
        let prefix = prefix_of(&declarations, call)?;
        owned_scopes(&client.sessions()?, &root, &prefix)
    } else {
        Vec::new()
    };
    let selected = select_patterns(&declarations, &owned, patterns, true)?;

    let mut ready = Vec::new();
    let mut refused = Vec::new();
    for selection in &selected {
        match check(call, &declarations, &client, selection) {
            Ok(scope) => ready.push(scope),
            Err(failure) => refused.push(failure.message),
        }
    }
    if !refused.is_empty() {
        return Err(ProviderFailure {
            kind: crate::services::provider::ProviderFailureKind::Other,
            exit: 1,
            message: refused.join("; "),
        });
    }

    let table = OsProcessTable::new(call.programs, call.root);
    let mut failed = Vec::new();
    for scope in &ready {
        relaunch(call, &client, &table, scope, &mut failed);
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

/// The checks of one scope, which signal nothing.
fn check<'d>(
    call: &Invocation<'_, '_>,
    declarations: &'d Declarations,
    client: &TmuxClient<'_>,
    selection: &ScopeSelection,
) -> Result<Ready<'d>, ProviderFailure> {
    let scope = selection.scope.as_str();
    let name = session_name(declarations, call, scope)?;
    match client.ownership(&name, scope)? {
        Ownership::Absent => {
            return Err(refusal(
                format!("no running session {}", name.as_str()),
                scope,
            ));
        }
        Ownership::Foreign { workspace } => {
            return Err(refusal(
                format!(
                    "session {} belongs to the workspace {workspace}, so nothing of this workspace runs under it",
                    name.as_str()
                ),
                scope,
            ));
        }
        Ownership::Unmarked => {
            return Err(refusal(
                format!(
                    "session {} carries no workspace mark, so its owner is unproven",
                    name.as_str()
                ),
                scope,
            ));
        }
        Ownership::Owned => {}
    }
    let declared = declared_in(declarations, scope);
    let services: Vec<&ServiceDecl> = selection
        .services
        .iter()
        .filter_map(|wanted| declared.iter().find(|decl| decl.name == *wanted))
        .collect();
    let s = scope_environment(call, scope, LaunchAction::Restart, &services)?;
    let lines = preflight(call, declarations, scope, &services, &s)?;
    let panes = client.panes(&name)?;
    let mut held = Vec::new();
    for (service, line) in services.into_iter().zip(lines) {
        let at = format!("{}.{}", service.target.window, service.target.pane);
        let Some(pane) = panes.iter().find(|pane| pane.target == at) else {
            return Err(refusal(
                format!(
                    "pane {at} of service {} is not present in session {}",
                    service.name,
                    name.as_str()
                ),
                scope,
            ));
        };
        held.push((service, pane.clone(), line));
    }
    Ok(Ready {
        scope: scope.to_owned(),
        name,
        services: held,
    })
}

/// Terminates and relaunches each service of `scope`, recording what fails.
fn relaunch(
    call: &mut Invocation<'_, '_>,
    client: &TmuxClient<'_>,
    table: &dyn ProcessTable,
    scope: &Ready<'_>,
    failed: &mut Vec<String>,
) {
    for (service, pane, launch) in &scope.services {
        let label = format!("{}/{}", scope.scope, service.name);
        match terminate(table, call.host, &[pane.pid]) {
            Ok(terminated) => {
                for line in terminated.warnings() {
                    diagnostics::notice(call.diagnostics.err, &line);
                }
                match client.send(&scope.name, &pane.target, &launch.line) {
                    Ok(()) => {
                        let note = format!(
                            "restarted {} in {}:{}",
                            service.name,
                            scope.name.as_str(),
                            pane.target
                        );
                        diagnostics::notice(call.diagnostics.err, &note);
                    }
                    Err(failure) => failed.push(format!("{label}: {}", failure.message)),
                }
            }
            Err(failure) => failed.push(format!("{label}: {failure}")),
        }
    }
}

fn refusal(message: String, scope: &str) -> ProviderFailure {
    ProviderFailure {
        kind: crate::services::provider::ProviderFailureKind::Other,
        exit: 1,
        message: format!("{scope}: {message}"),
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::programs::{Call, Exit, Finished, RunPrograms};
    use crate::services::host::{MemoryHost, Signal};
    use crate::services::provider::{ProviderFailure, ServiceProvider};
    use crate::services::tmux::Tmux;

    const CONFIG: &str = "/ws/.winter/config/service-tmux/config.toml";
    const DECLARED: &str = "[[service]]\nname = \"db\"\ntarget = \"0.0\"\nscope = \"workspace\"\ncmd = \"run-db\"\n\n\
                            [[service]]\nname = \"api\"\ntarget = \"0.0\"\nscope = \"project\"\ncmd = \"run-api\"\n\n\
                            [[service]]\nname = \"web\"\ntarget = \"0.1\"\nscope = \"project\"\ncmd = \"run-web\"\n";
    const ENVIRONED: &str = "[[service]]\nname = \"api\"\ntarget = \"0.0\"\nscope = \"project\"\ncmd = \"run-api\"\n\
                             [service.env]\nPORT = \"80\"\n";

    /// A program port that records each call line and answers the first scripted answer whose pattern it holds.
    struct Script {
        answers: Vec<(&'static str, Finished)>,
        lines: Mutex<Vec<String>>,
        on_send: Option<Box<dyn Fn() + Send + Sync>>,
    }

    impl Script {
        fn new(sessions: &str, panes: &str) -> Self {
            let mut script = Self {
                answers: Vec::new(),
                lines: Mutex::new(Vec::new()),
                on_send: None,
            };
            script.answer("list-sessions", sessions);
            script.answer("=winter-workspace: -F", "0.0 111\n");
            script.answer("list-panes", panes);
            script.answer("pgrep -P 101", "201\n");
            script.answer("pgrep -P 102", "202\n");
            script.answer("pgrep -P 111", "211\n");
            script
        }

        fn answer(&mut self, pattern: &'static str, stdout: &str) {
            self.answers.push((
                pattern,
                Finished {
                    exit: Exit::Code(0),
                    stdout: stdout.as_bytes().to_vec(),
                    stderr: Vec::new(),
                },
            ));
        }

        fn lines(&self) -> Vec<String> {
            self.lines.lock().expect("lines").clone()
        }

        fn sent(&self) -> Vec<String> {
            self.lines()
                .into_iter()
                .filter(|line| line.contains("send-keys"))
                .collect()
        }

        fn sources(&self) -> usize {
            self.lines()
                .iter()
                .filter(|line| line.contains("winter-service-tmux-env"))
                .count()
        }
    }

    impl RunPrograms for Script {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let line = call
                .args
                .iter()
                .map(|word| word.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ");
            self.lines.lock().expect("lines").push(line.clone());
            if line.contains("send-keys")
                && let Some(hook) = &self.on_send
            {
                hook();
            }
            for (pattern, answer) in &self.answers {
                if line.contains(pattern) {
                    return Ok(answer.clone());
                }
            }
            Ok(Finished {
                exit: Exit::Code(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }
    }

    const BOTH: &str = "winter-workspace\t/ws\tworkspace\nwinter-alpha\t/ws\talpha\n";

    struct Restarted {
        answer: Result<(), ProviderFailure>,
        err: String,
        host: Arc<MemoryHost>,
    }

    impl Restarted {
        fn signals(&self) -> Vec<(u32, Signal)> {
            self.host.state.lock().expect("state").signals.clone()
        }

        fn failure(&self) -> &str {
            &self.answer.as_ref().expect_err("a failure").message
        }
    }

    fn host() -> Arc<MemoryHost> {
        let host = MemoryHost::default();
        {
            let mut state = host.state.lock().expect("state");
            state.executable.insert("/usr/bin/tmux".into());
            state.executable.insert("/usr/bin/env".into());
        }
        Arc::new(host)
    }

    fn restart(
        host: Arc<MemoryHost>,
        programs: &Script,
        declared: &str,
        patterns: &[&str],
    ) -> Restarted {
        let files = MemoryFiles::default().with(CONFIG, declared.as_bytes());
        let snapshot = ProcessEnv::from_vars([("PATH".into(), "/usr/bin".into())]);
        let interrupts = Interrupts::new();
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let mut call = super::Invocation {
            root: Path::new("/ws"),
            service_prefix: "winter",
            ports_per_env: 10,
            snapshot: &snapshot,
            files: &files,
            host: &*host,
            programs,
            interrupts: &interrupts,
            diagnostics: &mut diagnostics,
        };
        let patterns: Vec<String> = patterns
            .iter()
            .map(|pattern| (*pattern).to_owned())
            .collect();
        let provider: &dyn ServiceProvider = &Tmux;
        let answer = provider.restart(&mut call, &patterns);
        Restarted {
            answer,
            err: String::from_utf8(err).expect("utf-8"),
            host,
        }
    }

    #[test]
    fn selected_services_are_terminated_and_sent_their_line_workspace_first() {
        let programs = Script::new(BOTH, "0.0 101\n0.1 102\n");
        let done = restart(host(), &programs, DECLARED, &["alpha/api", "workspace/db"]);
        assert_eq!(done.answer, Ok(()));
        assert_eq!(
            done.signals(),
            [
                (211, Signal::Term),
                (211, Signal::Kill),
                (201, Signal::Term),
                (201, Signal::Kill)
            ]
        );
        let sent = programs.sent();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(sent[0].contains("=winter-workspace:0.0") && sent[0].contains("run-db"));
        assert!(sent[1].contains("=winter-alpha:0.0") && sent[1].contains("run-api"));
        assert!(sent[1].contains("=== api ===") && sent[1].ends_with("Enter"));
        assert_eq!(
            done.err,
            "restarted db in winter-workspace:0.0\nrestarted api in winter-alpha:0.0\n"
        );
    }

    #[test]
    fn a_scope_that_is_not_owned_fails_every_scope_before_any_signal() {
        let programs = Script::new("winter-workspace\t/ws\tworkspace\n", "0.0 101\n");
        let done = restart(host(), &programs, DECLARED, &["workspace/db", "alpha/api"]);
        assert!(done.failure().contains("alpha"), "{}", done.failure());
        assert!(done.failure().contains("no running session winter-alpha"));
        assert!(done.signals().is_empty());
        assert!(programs.sent().is_empty());
    }

    #[test]
    fn a_missing_pane_names_the_pane_the_service_and_the_session_before_any_signal() {
        let programs = Script::new(BOTH, "0.0 101\n");
        let done = restart(host(), &programs, DECLARED, &["workspace/db", "alpha/web"]);
        let message = done.failure();
        assert!(
            message.contains("0.1") && message.contains("web"),
            "{message}"
        );
        assert!(message.contains("winter-alpha"), "{message}");
        assert!(done.signals().is_empty());
        assert!(programs.sent().is_empty());
    }

    #[test]
    fn the_scope_source_runs_once_per_scope_only_for_a_service_with_env() {
        let programs = Script::new(BOTH, "0.0 101\n0.1 102\n");
        let done = restart(host(), &programs, ENVIRONED, &["alpha/api"]);
        assert_eq!(done.answer, Ok(()), "{}", done.err);
        assert_eq!(programs.sources(), 1);

        let programs = Script::new(BOTH, "0.0 101\n0.1 102\n");
        let done = restart(host(), &programs, DECLARED, &["alpha"]);
        assert_eq!(done.answer, Ok(()));
        assert_eq!(programs.sources(), 0);
    }

    #[test]
    fn an_unsupported_service_is_recorded_while_the_others_are_restarted() {
        let host = host();
        let mut programs = Script::new(BOTH, "0.0 101\n0.1 102\n");
        let flipped = host.clone();
        programs.on_send = Some(Box::new(move || {
            flipped.state.lock().expect("state").os = "macos";
        }));
        let done = restart(host, &programs, DECLARED, &["alpha"]);
        let message = done.failure();
        assert!(
            message.contains("alpha/web") && message.contains("macos"),
            "{message}"
        );
        assert_eq!(programs.sent().len(), 1);
        assert_eq!(done.err, "restarted api in winter-alpha:0.0\n");
    }

    #[test]
    fn a_pattern_selecting_nothing_fails_and_restarts_nothing() {
        let programs = Script::new(BOTH, "0.0 101\n");
        let done = restart(host(), &programs, DECLARED, &["alpha/nope"]);
        assert!(done.failure().contains("matched no services"));
        assert!(done.signals().is_empty());
        assert!(programs.sent().is_empty());
    }
}
