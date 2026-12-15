//! Read-only runtime observation of a literal scope, without launch variables.

use std::io;

use super::dispatch::{DispatchError, DispatchPorts};
use super::provider::RuntimeService;
use super::{active, builtin};
use crate::config_model::Workspace;
use crate::diagnostics::Diagnostics;
use crate::logging::Log;
use crate::ports::Ports;
use crate::process::{Interrupts, ProcessEnv};
use crate::scope_env::{Identity, Scope, WORKSPACE_SCOPE};
use crate::services::host::ProviderHost;

#[derive(Debug)]
pub(crate) enum Runtime {
    Unavailable(&'static str),
    Providers(Vec<ProviderStatus>),
}

#[derive(Debug)]
pub(crate) struct ProviderStatus {
    pub provider: &'static str,
    pub services: Result<Vec<RuntimeService>, &'static str>,
}

#[derive(Debug, thiserror::Error)]
#[error("interrupted")]
pub(crate) struct Interrupted;

pub(crate) fn read(
    ports: &Ports<'_>,
    host: &dyn ProviderHost,
    snapshot: &ProcessEnv,
    interrupts: &Interrupts,
    workspace: &Workspace,
    identity: &Identity,
    confined: bool,
) -> Result<Runtime, Interrupted> {
    let dispatch = DispatchPorts {
        providers: &builtin(),
        workspace,
        snapshot,
        files: ports.files,
        host,
        programs: ports.programs,
        interrupts,
    };
    if interrupts.pending() {
        return Err(Interrupted);
    }
    let providers = match active(&dispatch) {
        Ok(providers) if providers.is_empty() => {
            return Ok(Runtime::Unavailable("no service provider is configured"));
        }
        Ok(providers) => providers,
        Err(DispatchError::RemovedLayout { .. }) => {
            return Ok(Runtime::Unavailable(
                "a provider uses the removed configuration layout",
            ));
        }
        Err(_) => {
            return Ok(Runtime::Unavailable(
                "could not identify configured providers",
            ));
        }
    };
    if !confined {
        return Ok(Runtime::Unavailable(
            "the scope path resolves outside the workspace",
        ));
    }
    let (scope, port_base) = match &identity.scope {
        Scope::Workspace => (WORKSPACE_SCOPE, Some(identity.workspace_port_base)),
        Scope::Feature(name) => (
            name.as_str(),
            identity
                .port_base
                .filter(|_| identity.index_fault.is_none()),
        ),
    };
    let mut discard = io::sink();
    let mut diagnostics = Diagnostics {
        err: &mut discard,
        log: Log::DEFAULT,
    };
    let mut call = dispatch.invocation(&mut diagnostics);
    let mut observed = Vec::with_capacity(providers.len());
    for provider in providers {
        if interrupts.pending() {
            return Err(Interrupted);
        }
        let services = provider.inspect_runtime(&mut call, scope, port_base);
        if interrupts.pending() {
            return Err(Interrupted);
        }
        observed.push(ProviderStatus {
            provider: provider.backend().name(),
            services: services.map_err(|reason| reason.0),
        });
    }
    Ok(Runtime::Providers(observed))
}
