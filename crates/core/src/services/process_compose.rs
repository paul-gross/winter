//! The process-compose service provider.

pub(crate) mod config;
pub(crate) mod declarations;
pub(crate) mod doctor;
pub(crate) mod instance;
pub(crate) mod lifecycle;
pub(crate) mod logs;
pub(crate) mod status;

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::provider::{
    Backend, Declared, DoctorCheck, Invocation, LogOptions, LogSink, ProviderFailure,
    ServiceProvider, StatusDocument, Target,
};
use crate::scope_env::LaunchEnvironment;

/// The provider that runs services under one process-compose daemon per scope.
#[derive(Default)]
pub struct ProcessCompose;

impl ServiceProvider for ProcessCompose {
    fn backend(&self) -> Backend {
        Backend::ProcessCompose
    }

    fn declared(&self, _: &mut Invocation<'_, '_>) -> Result<Vec<Declared>, ProviderFailure> {
        unbuilt("declared")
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

    /// Never the fallback socket directory, which every scope of the user shares.
    fn env_state(&self, root: &Path, env: &str) -> Vec<PathBuf> {
        vec![root.join(env).join(".winter/process-compose")]
    }
}

/// The failure of an action the provider does not perform yet.
fn unbuilt<T>(action: &str) -> Result<T, ProviderFailure> {
    Err(ProviderFailure {
        exit: 1,
        message: format!("the process-compose provider does not support `{action}` yet"),
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use super::ProcessCompose;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::scope_env::LaunchEnvironment;
    use crate::services::host::MemoryHost;
    use crate::services::provider::*;
    use crate::services::testing::Lookup;

    struct Unread;

    impl LogSink for Unread {
        fn record(&mut self, record: LogRecord) -> Result<(), Closed> {
            panic!("no record is expected: {record:?}")
        }
    }

    /// Runs `act` with an invocation over in-memory ports, and checks that it started no program and wrote
    /// no diagnostic.
    fn calling<T>(act: impl FnOnce(&dyn ServiceProvider, &mut Invocation<'_, '_>) -> T) -> T {
        let files = MemoryFiles::default();
        let host = MemoryHost::default();
        let programs = Lookup::default();
        let snapshot = ProcessEnv::from_vars([]);
        let interrupts = Interrupts::new();
        let mut err = Vec::new();
        let answer = {
            let mut diagnostics = Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            };
            let mut call = Invocation {
                root: Path::new("/ws"),
                service_prefix: "acme",
                ports_per_env: 10,
                snapshot: &snapshot,
                files: &files,
                host: &host,
                programs: &programs,
                interrupts: &interrupts,
                diagnostics: &mut diagnostics,
            };
            act(&ProcessCompose, &mut call)
        };
        assert_eq!(programs.count(), 0);
        assert_eq!(err, b"");
        answer
    }

    fn assert_unbuilt<T: std::fmt::Debug>(answer: Result<T, ProviderFailure>, action: &str) {
        let failure = answer.expect_err(action);
        assert_eq!(failure.exit, 1, "{action}");
        assert!(
            failure.message.contains(&format!("`{action}`")),
            "{}",
            failure.message
        );
    }

    fn target() -> Target {
        Target {
            scope: "alpha".to_owned(),
            service: None,
        }
    }

    fn environment() -> LaunchEnvironment {
        LaunchEnvironment {
            remove: Vec::new(),
            env: Vec::new(),
        }
    }

    #[test]
    fn backend_is_process_compose() {
        let provider: &dyn ServiceProvider = &ProcessCompose;
        assert_eq!(provider.backend(), Backend::ProcessCompose);
    }

    #[test]
    fn env_state_is_the_provider_directory_of_the_environment_alone() {
        let provider: &dyn ServiceProvider = &ProcessCompose;
        assert_eq!(
            provider.env_state(Path::new("/ws"), "alpha"),
            [PathBuf::from("/ws/alpha/.winter/process-compose")]
        );
    }

    #[test]
    fn declared_fails_naming_the_action() {
        assert_unbuilt(
            calling(|provider, call| provider.declared(call)),
            "declared",
        );
    }

    #[test]
    fn up_fails_naming_the_action() {
        let answer = calling(|provider, call| {
            provider.up(call, &target(), &environment(), Duration::from_secs(1))
        });
        assert_unbuilt(answer, "up");
    }

    #[test]
    fn down_fails_naming_the_action() {
        let answer = calling(|provider, call| provider.down(call, &target(), &environment()));
        assert_unbuilt(answer, "down");
    }

    #[test]
    fn status_fails_naming_the_action() {
        let answer = calling(|provider, call| provider.status(call, &target(), &environment()));
        assert_unbuilt(answer, "status");
    }

    #[test]
    fn restart_fails_naming_the_action() {
        let answer = calling(|provider, call| provider.restart(call, &["alpha/api".to_owned()]));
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
        let answer = calling(|provider, call| {
            provider.logs(call, &["alpha/api".to_owned()], &options, &mut Unread)
        });
        assert_unbuilt(answer, "logs");
    }

    #[test]
    fn doctor_answers_no_check() {
        assert_eq!(calling(|provider, call| provider.doctor(call)), []);
    }
}
