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

use super::declarations::DeclScope;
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

    fn declared(&self, call: &mut Invocation<'_, '_>) -> Result<Vec<Declared>, ProviderFailure> {
        let declarations = declarations::load(call.files, call.root, call.diagnostics)
            .map_err(|error| error.failure(call.root))?;
        let of = |services: &[declarations::PcService], scope: DeclScope| {
            let declare = move |service: &declarations::PcService| Declared {
                name: service.name.clone(),
                scope: scope.into(),
            };
            services.iter().map(declare).collect::<Vec<_>>()
        };
        let mut declared = of(&declarations.workspace_services, DeclScope::Workspace);
        declared.extend(of(&declarations.services, DeclScope::Project));
        Ok(declared)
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
        vec![root.join(env).join(instance::STATE_DIR)]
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
    use crate::files::MemoryFiles;
    use crate::services::provider::*;
    use crate::services::testing::{
        Unread, assert_unbuilt, calling, calling_over, environment, target,
    };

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

    fn declaring(text: &str) -> Result<Vec<Declared>, ProviderFailure> {
        let files = MemoryFiles::default().with(
            "/ws/.winter/config/service-process-compose/config.toml",
            text.as_bytes(),
        );
        calling_over(&ProcessCompose, files, |provider, call| {
            provider.declared(call)
        })
    }

    #[test]
    fn declared_lists_workspace_services_and_then_project_services_in_declaration_order() {
        let service = |name: &str, scope: &str| {
            format!("[[service]]\nname = \"{name}\"\ncmd = \"run\"\nscope = \"{scope}\"\n")
        };
        let text = [
            service("a", "project"),
            service("w1", "workspace"),
            service("b", "project"),
            service("w2", "workspace"),
        ]
        .concat();
        let declared = |name: &str, scope| Declared {
            name: name.to_owned(),
            scope,
        };
        assert_eq!(
            declaring(&text).expect("declares"),
            [
                declared("w1", DeclaredScope::Workspace),
                declared("w2", DeclaredScope::Workspace),
                declared("a", DeclaredScope::Env),
                declared("b", DeclaredScope::Env),
            ]
        );
    }

    #[test]
    fn declared_fails_with_exit_1_for_a_file_with_only_a_violation() {
        let failure = declaring("[[service]]\nname = \"a\"\ncmd = \"run\"\nport = 0\n")
            .expect_err("a violation");
        assert_eq!(failure.exit, 1);
        assert!(failure.message.contains("'a'"), "{}", failure.message);
    }

    #[test]
    fn declared_fails_with_exit_1_for_a_missing_file() {
        let failure = calling(&ProcessCompose, |provider, call| provider.declared(call))
            .expect_err("no file");
        assert_eq!(failure.exit, 1);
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
