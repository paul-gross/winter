//! The tmux service provider.

pub(crate) mod client;
pub(crate) mod declarations;
mod doctor;
mod launch;
mod logs;
mod processes;
mod restart;
mod runtime;
mod selection;
mod status;
mod stop;
mod up;

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use launch::{
    LaunchAction, LaunchLine, launch_line, preflight, runtime_environment, scope_environment,
};
pub use selection::{ScopeSelection, Selected, owned_scopes, select_patterns, select_target};
pub use status::{LogPattern, LogPatternError, log_pattern};

use super::provider::{
    Backend, Declared, DoctorCheck, Invocation, LogOptions, LogSink, ProviderFailure,
    RuntimeService, RuntimeUnavailable, ServiceProvider, StatusDocument, Target,
};
use crate::process::Interrupts;
use crate::programs::{Call, Finished, Group, RunPrograms};
use crate::scope_env::LaunchEnvironment;

pub use client::{
    Ownership, Pane, SessionName, SessionRow, TmuxClient, session_name, session_name_for,
};
pub use processes::{
    OsProcessTable, ProcessError, ProcessTable, Terminated, TerminationFailure, base_environment,
    terminate,
};

/// The socket of the tmux server every workspace of the user shares: `tmux -L winter`.
pub(crate) const SOCKET: &str = "winter";
/// The session option that holds the canonical root of the workspace.
pub(crate) const MARK_WORKSPACE: &str = "@winter-workspace";
/// The session option that holds the scope name.
pub(crate) const MARK_SCOPE: &str = "@winter-scope";
/// The width of a new session, in columns.
pub(crate) const WIDTH: u16 = 200;
/// The height of a new session, in rows.
pub(crate) const HEIGHT: u16 = 50;

/// Runs a read-only helper with no further start once an interrupt has been noted.
fn bounded_observation(
    programs: &dyn RunPrograms,
    call: &Call<'_>,
    interrupts: &Interrupts,
) -> io::Result<Finished> {
    if interrupts.pending() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let result = programs.run(&Call {
        timeout: Some(Duration::from_secs(5)),
        group: Group::Own,
        interrupts: Some(interrupts),
        ..*call
    });
    if interrupts.pending() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    result
}

/// The provider that runs services in tmux panes.
pub struct Tmux;

impl ServiceProvider for Tmux {
    fn backend(&self) -> Backend {
        Backend::Tmux
    }

    fn declared(&self, call: &mut Invocation<'_, '_>) -> Result<Vec<Declared>, ProviderFailure> {
        declarations::load(call.files, call.root, call.diagnostics)
            .map(|loaded| loaded.declared())
            .map_err(|error| error.failure(call.root))
    }

    fn up(
        &self,
        call: &mut Invocation<'_, '_>,
        target: &Target,
        launch: &LaunchEnvironment,
        budget: Duration,
    ) -> Result<(), ProviderFailure> {
        up::up(call, target, launch, budget)
    }

    fn down(
        &self,
        call: &mut Invocation<'_, '_>,
        target: &Target,
        _: &LaunchEnvironment,
    ) -> Result<(), ProviderFailure> {
        stop::down(call, target)
    }

    fn status(
        &self,
        call: &mut Invocation<'_, '_>,
        target: &Target,
        launch: &LaunchEnvironment,
    ) -> Result<StatusDocument, ProviderFailure> {
        status::status(call, target, launch)
    }

    fn inspect_runtime(
        &self,
        call: &mut Invocation<'_, '_>,
        scope: &str,
        port_base: Option<i64>,
    ) -> Result<Vec<RuntimeService>, RuntimeUnavailable> {
        runtime::inspect(call, scope, port_base)
    }

    fn restart(
        &self,
        call: &mut Invocation<'_, '_>,
        patterns: &[String],
    ) -> Result<(), ProviderFailure> {
        restart::run(call, patterns)
    }

    fn logs(
        &self,
        call: &mut Invocation<'_, '_>,
        patterns: &[String],
        options: &LogOptions,
        sink: &mut dyn LogSink,
    ) -> Result<(), ProviderFailure> {
        logs::run(call, patterns, options, sink)
    }

    fn doctor(&self, call: &mut Invocation<'_, '_>) -> Vec<DoctorCheck> {
        doctor::checks(call)
    }

    fn env_state(&self, root: &Path, env: &str) -> Vec<PathBuf> {
        vec![root.join(env).join(".winter").join("logs")]
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::Tmux;
    use crate::files::MemoryFiles;
    use crate::services::provider::*;
    use crate::services::testing::calling_over;

    #[test]
    fn backend_is_tmux() {
        let provider: &dyn ServiceProvider = &Tmux;
        assert_eq!(provider.backend(), Backend::Tmux);
    }

    #[test]
    fn env_state_is_the_log_directory_of_the_environment_alone() {
        let provider: &dyn ServiceProvider = &Tmux;
        let state = provider.env_state(Path::new("/ws"), "alpha");
        assert_eq!(state, [PathBuf::from("/ws/alpha/.winter/logs")]);
        assert!(!state.contains(&PathBuf::from("/ws/.winter/logs")));
    }

    /// The programs the provider starts across the actions of one scope, and the words of every call.
    mod started {
        use std::collections::BTreeSet;
        use std::io;
        use std::path::Path;
        use std::sync::Mutex;
        use std::time::Duration;

        use crate::diagnostics::Diagnostics;
        use crate::files::MemoryFiles;
        use crate::logging::Log;
        use crate::process::{Interrupts, ProcessEnv};
        use crate::programs::{Call, Exit, Finished, Program, RunPrograms};
        use crate::scope_env::LaunchEnvironment;
        use crate::services::host::{MemoryHost, ProviderHost};
        use crate::services::provider::*;
        use crate::services::tmux::Tmux;

        const CONFIG: &str = "/ws/.winter/config/service-tmux/config.toml";
        const HOOK: &str = "/ws/.winter/config/service-tmux/layout.sh";
        const OWNED: &str = "winter-alpha\t/ws\talpha\n";

        /// A program that answers each call from its subcommand, and records what it was asked to start.
        #[derive(Default)]
        struct Recording {
            sessions: Mutex<&'static str>,
            started: Mutex<BTreeSet<String>>,
            words: Mutex<Vec<String>>,
        }

        fn finished(stdout: &str) -> Finished {
            Finished {
                exit: Exit::Code(0),
                stdout: stdout.as_bytes().to_vec(),
                stderr: Vec::new(),
            }
        }

        impl RunPrograms for Recording {
            fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
                let words: Vec<String> = call
                    .args
                    .iter()
                    .map(|word| word.to_string_lossy().into_owned())
                    .collect();
                let name = match (call.program, words.first()) {
                    (Program::Argv, Some(first)) => first.clone(),
                    (program, _) => program.name().to_owned(),
                };
                self.started.lock().unwrap().insert(name);
                self.words.lock().unwrap().extend(words.clone());
                let line = words.join(" ");
                Ok(if line.contains("list-sessions") {
                    finished(*self.sessions.lock().unwrap())
                } else if line.contains("list-panes") {
                    finished("0.0 101\n0.1 102\n")
                } else if line.contains("display-message") {
                    finished("/tmp/tmux-1/winter,4242,$7\n")
                } else if line.contains("service status") {
                    finished(
                        r#"{"envs":[{"env":"alpha","services":[{"name":"db","state":"running","health":"healthy"}]}]}"#,
                    )
                } else if call.program == Program::Argv
                    && words.first().is_some_and(|w| w == "pgrep")
                {
                    Finished {
                        exit: Exit::Code(1),
                        ..finished("")
                    }
                } else {
                    finished("")
                })
            }
        }

        struct Sink;
        impl LogSink for Sink {
            fn record(&mut self, _: LogRecord) -> Result<(), Closed> {
                Ok(())
            }
        }

        #[test]
        fn an_up_status_restart_logs_and_down_of_one_scope_start_no_python() {
            let config = "layout_hook = \"layout.sh\"\n\
                [[service]]\nname = \"db\"\ntarget = \"0.0\"\nscope = \"project\"\ncmd = \"run db\"\n\
                [[service]]\nname = \"api\"\ntarget = \"0.1\"\nscope = \"project\"\ncmd = \"run api\"\n\
                depends_on = [\"db\"]\nlog = \"pane\"\n";
            let files = MemoryFiles::default().with(CONFIG, config.as_bytes());
            let host = MemoryHost::default();
            host.create_dir_all(Path::new("/ws/.winter/config/service-tmux"), 0o755)
                .expect("dir");
            host.replace(Path::new(HOOK), b"#!/bin/sh\n").expect("hook");
            {
                let mut state = host.state.lock().unwrap();
                state.executable.insert("/usr/bin/tmux".into());
                state.executable.insert(HOOK.into());
            }
            let programs = Recording::default();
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
                programs: &programs,
                interrupts: &interrupts,
                diagnostics: &mut diagnostics,
            };
            let target = Target {
                scope: "alpha".to_owned(),
                service: None,
            };
            let launch = LaunchEnvironment {
                remove: Vec::new(),
                env: Vec::new(),
            };
            let options = LogOptions {
                tail: Tail::All,
                since: None,
                until: None,
                follow: false,
                timestamps: false,
            };
            let provider: &dyn ServiceProvider = &Tmux;

            *programs.sessions.lock().unwrap() = "";
            provider
                .up(&mut call, &target, &launch, Duration::from_secs(1))
                .expect("up");
            *programs.sessions.lock().unwrap() = OWNED;
            provider
                .status(&mut call, &target, &launch)
                .expect("status");
            provider
                .restart(&mut call, &["alpha".to_owned()])
                .expect("restart");
            provider
                .logs(&mut call, &["alpha".to_owned()], &options, &mut Sink)
                .expect("logs");
            provider.down(&mut call, &target, &launch).expect("down");

            let started = programs.started.lock().unwrap().clone();
            let allowed = ["tmux", "/bin/sh", HOOK, "pgrep", "ps", "winter-workspace"];
            for program in &started {
                assert!(
                    allowed.iter().any(|name| program.ends_with(name)),
                    "{program} is none of {allowed:?}"
                );
            }
            for program in ["tmux", "pgrep", "winter-workspace", HOOK] {
                assert!(
                    started.iter().any(|held| held.ends_with(program)),
                    "{program} was not started: {started:?}"
                );
            }
            let words = programs.words.lock().unwrap().join(" ");
            assert!(!words.to_lowercase().contains("python"), "{words}");
        }
    }

    fn declaring(text: &str) -> Result<Vec<Declared>, ProviderFailure> {
        let files = MemoryFiles::default().with(
            "/ws/.winter/config/service-tmux/config.toml",
            text.as_bytes(),
        );
        calling_over(&Tmux, files, |tmux, call| tmux.declared(call))
    }

    #[test]
    fn declared_lists_workspace_services_and_then_project_services_in_declaration_order() {
        let service = |name: &str, scope: &str| {
            format!("[[service]]\nname = \"{name}\"\ntarget = \"0.0\"\nscope = \"{scope}\"\n")
        };
        let text = [
            service("web", "project"),
            service("proxy", "workspace"),
            service("api", "project"),
            service("db", "workspace"),
        ]
        .concat();

        let declared = declaring(&text).expect("loads");

        let listed: Vec<_> = declared
            .iter()
            .map(|service| (service.name.as_str(), service.scope))
            .collect();
        assert_eq!(
            listed,
            [
                ("proxy", DeclaredScope::Workspace),
                ("db", DeclaredScope::Workspace),
                ("web", DeclaredScope::Env),
                ("api", DeclaredScope::Env),
            ]
        );
    }

    #[test]
    fn declared_fails_with_a_declaration_error() {
        let failure = declaring("service = 1").expect_err("a fault");

        assert_eq!(failure.exit, 1);
        assert!(failure.message.contains("`service`"), "{}", failure.message);
    }
}
