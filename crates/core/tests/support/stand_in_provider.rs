//! A stand-in service provider for the component tests of `destroy`, and the log of what it was called with.
#![allow(dead_code, reason = "each test target uses part of the module")]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use winter_workspace_core::{
    Backend, DeclaredScope, DeclaredService, DoctorCheck, LaunchEnvironment, LogOptions, LogSink,
    ProviderFailure, ProviderInvocation, ServiceProvider, StatusDocument, Target,
};

/// The calls of the providers and the arguments of the programs, in the order they were made.
pub type Calls = Arc<Mutex<Vec<String>>>;

pub fn note(calls: &Calls, line: String) {
    calls.lock().expect("the calls").push(line);
}

/// A provider that declares one service of each of its scopes, and whose `down` answers what it was given.
pub struct StandIn {
    pub backend: Backend,
    pub declared: Vec<(&'static str, DeclaredScope)>,
    pub declared_failure: Option<ProviderFailure>,
    pub down: Result<(), ProviderFailure>,
    /// Whether `down` leaves an interrupt pending, as a program call that deferred one does.
    pub interrupting: bool,
    /// The state paths, relative to the environment directory, in place of the provider's own.
    pub state: Option<Vec<&'static str>>,
    pub calls: Calls,
}

impl StandIn {
    /// A provider of `backend` that declares the env service `service` and stops it.
    pub fn new(backend: Backend, service: &'static str, calls: &Calls) -> Self {
        Self {
            backend,
            declared: vec![(service, DeclaredScope::Env)],
            declared_failure: None,
            down: Ok(()),
            interrupting: false,
            state: None,
            calls: Arc::clone(calls),
        }
    }

    pub fn failing(mut self, message: &str) -> Self {
        self.down = Err(ProviderFailure {
            exit: 1,
            message: message.to_owned(),
        });
        self
    }
}

/// The name of the state directory of a provider.
fn state_name(backend: Backend) -> &'static str {
    match backend {
        Backend::Docker => "docker",
        Backend::ProcessCompose => "process-compose",
        Backend::Tmux => "tmux",
    }
}

impl ServiceProvider for StandIn {
    fn backend(&self) -> Backend {
        self.backend
    }

    fn declared(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
    ) -> Result<Vec<DeclaredService>, ProviderFailure> {
        if let Some(failure) = &self.declared_failure {
            return Err(failure.clone());
        }
        Ok(self
            .declared
            .iter()
            .map(|&(name, scope)| DeclaredService {
                name: name.to_owned(),
                scope,
            })
            .collect())
    }

    fn down(
        &self,
        call: &mut ProviderInvocation<'_, '_>,
        target: &Target,
        _: &LaunchEnvironment,
    ) -> Result<(), ProviderFailure> {
        let service = target.service.as_deref().unwrap_or("*");
        let name = state_name(self.backend);
        note(
            &self.calls,
            format!("down {name} {}/{service}", target.scope),
        );
        if self.interrupting {
            call.interrupts.note();
        }
        self.down.clone()
    }

    /// The state directory of the provider, and a second path nothing is ever at.
    fn env_state(&self, root: &Path, env: &str) -> Vec<PathBuf> {
        if let Some(state) = &self.state {
            let directory = root.join(env);
            return state.iter().map(|path| directory.join(path)).collect();
        }
        let holder = root.join(env).join(".winter");
        let name = state_name(self.backend);
        vec![holder.join(name), holder.join(format!("{name}-absent"))]
    }

    fn up(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
        _: &Target,
        _: &LaunchEnvironment,
        _: Duration,
    ) -> Result<(), ProviderFailure> {
        unimplemented!()
    }
    fn status(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
        _: &Target,
        _: &LaunchEnvironment,
    ) -> Result<StatusDocument, ProviderFailure> {
        unimplemented!()
    }
    fn restart(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
        _: &[String],
    ) -> Result<(), ProviderFailure> {
        unimplemented!()
    }
    fn logs(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
        _: &[String],
        _: &LogOptions,
        _: &mut dyn LogSink,
    ) -> Result<(), ProviderFailure> {
        unimplemented!()
    }
    fn doctor(&self, _: &mut ProviderInvocation<'_, '_>) -> Vec<DoctorCheck> {
        unimplemented!()
    }
}
