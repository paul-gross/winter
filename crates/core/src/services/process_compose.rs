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
    use crate::services::provider::*;
    use crate::services::testing::{Unread, assert_unbuilt, calling, environment, target};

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
            calling(&ProcessCompose, |provider, call| provider.declared(call)),
            "declared",
        );
    }

    #[test]
    fn up_fails_naming_the_action() {
        let answer = calling(&ProcessCompose, |provider, call| {
            provider.up(call, &target(), &environment(), Duration::from_secs(1))
        });
        assert_unbuilt(answer, "up");
    }

    #[test]
    fn down_fails_naming_the_action() {
        let answer = calling(&ProcessCompose, |provider, call| {
            provider.down(call, &target(), &environment())
        });
        assert_unbuilt(answer, "down");
    }

    #[test]
    fn status_fails_naming_the_action() {
        let answer = calling(&ProcessCompose, |provider, call| {
            provider.status(call, &target(), &environment())
        });
        assert_unbuilt(answer, "status");
    }

    #[test]
    fn restart_fails_naming_the_action() {
        let answer = calling(&ProcessCompose, |provider, call| {
            provider.restart(call, &["alpha/api".to_owned()])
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
        let answer = calling(&ProcessCompose, |provider, call| {
            provider.logs(call, &["alpha/api".to_owned()], &options, &mut Unread)
        });
        assert_unbuilt(answer, "logs");
    }

    #[test]
    fn doctor_answers_no_check() {
        assert_eq!(
            calling(&ProcessCompose, |provider, call| provider.doctor(call)),
            []
        );
    }
}
