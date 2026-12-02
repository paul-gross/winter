//! The tmux service provider.

mod client;
pub(crate) mod declarations;
mod doctor;
mod launch;
mod logs;
mod processes;
mod restart;
mod selection;
mod status;
mod stop;
mod up;

use std::path::{Path, PathBuf};
use std::time::Duration;

pub use selection::{ScopeSelection, Selected, owned_scopes, select_patterns, select_target};
pub use status::{LogPattern, LogPatternError, log_pattern};

use super::provider::{
    Backend, Declared, DoctorCheck, Invocation, LogOptions, LogSink, ProviderFailure,
    ServiceProvider, StatusDocument, Target,
};
use crate::scope_env::LaunchEnvironment;

pub use client::{Ownership, Pane, SessionName, SessionRow, TmuxClient, session_name};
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
        _: &mut Invocation<'_, '_>,
        _: &Target,
        _: &LaunchEnvironment,
        _: Duration,
    ) -> Result<(), ProviderFailure> {
        unbuilt("up")
    }

    fn down(
        &self,
        _: &mut Invocation<'_, '_>,
        _: &Target,
        _: &LaunchEnvironment,
    ) -> Result<(), ProviderFailure> {
        unbuilt("down")
    }

    fn status(
        &self,
        _: &mut Invocation<'_, '_>,
        _: &Target,
        _: &LaunchEnvironment,
    ) -> Result<StatusDocument, ProviderFailure> {
        unbuilt("status")
    }

    fn restart(&self, _: &mut Invocation<'_, '_>, _: &[String]) -> Result<(), ProviderFailure> {
        unbuilt("restart")
    }

    fn logs(
        &self,
        _: &mut Invocation<'_, '_>,
        _: &[String],
        _: &LogOptions,
        _: &mut dyn LogSink,
    ) -> Result<(), ProviderFailure> {
        unbuilt("logs")
    }

    fn doctor(&self, _: &mut Invocation<'_, '_>) -> Vec<DoctorCheck> {
        Vec::new()
    }

    fn env_state(&self, root: &Path, env: &str) -> Vec<PathBuf> {
        vec![root.join(env).join(".winter").join("logs")]
    }
}

/// The failure of an action the provider does not perform yet.
fn unbuilt<T>(action: &str) -> Result<T, ProviderFailure> {
    Err(ProviderFailure {
        exit: 1,
        message: format!("the tmux provider does not support `{action}` yet"),
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use super::Tmux;
    use crate::files::MemoryFiles;
    use crate::services::provider::*;
    use crate::services::testing::{
        Unread, assert_unbuilt, calling, calling_over, environment, target,
    };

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

    #[test]
    fn up_fails_naming_the_action() {
        let answer = calling(&Tmux, |tmux, call| {
            tmux.up(call, &target(), &environment(), Duration::from_secs(1))
        });
        assert_unbuilt(answer, "up");
    }

    #[test]
    fn down_fails_naming_the_action() {
        let answer = calling(&Tmux, |tmux, call| {
            tmux.down(call, &target(), &environment())
        });
        assert_unbuilt(answer, "down");
    }

    #[test]
    fn status_fails_naming_the_action() {
        let answer = calling(&Tmux, |tmux, call| {
            tmux.status(call, &target(), &environment())
        });
        assert_unbuilt(answer, "status");
    }

    #[test]
    fn restart_fails_naming_the_action() {
        let answer = calling(&Tmux, |tmux, call| {
            tmux.restart(call, &["alpha/api".to_owned()])
        });
        assert_unbuilt(answer, "restart");
    }

    #[test]
    fn logs_fails_naming_the_action() {
        let options = LogOptions {
            tail: Tail::All,
            since: None,
            until: None,
            follow: false,
            timestamps: false,
        };
        let answer = calling(&Tmux, |tmux, call| {
            tmux.logs(call, &["alpha/api".to_owned()], &options, &mut Unread)
        });
        assert_unbuilt(answer, "logs");
    }

    #[test]
    fn doctor_answers_no_check() {
        assert_eq!(calling(&Tmux, |tmux, call| tmux.doctor(call)), []);
    }
}
