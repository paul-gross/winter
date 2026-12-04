//! `destroy` in a workspace with no active service provider.

use winter_workspace_core::{
    Diagnostics, DispatchPorts, InitEvent, Interrupts, Options, PinPorts, ProcessEnv,
    ProviderIndex, RunEnd, Termination, Workspace, destroy,
};

#[path = "hosts.rs"]
mod hosts;

/// [`destroy`] with the providers of the run: none, and the index 1 for the hooks of `name`.
pub fn destroy_without_services(
    ports: &PinPorts<'_>,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    workspace: &Workspace,
    name: &str,
    options: Options,
    sink: &mut dyn FnMut(&InitEvent, &mut Diagnostics<'_>) -> Result<(), Termination>,
) -> RunEnd {
    let dispatch = DispatchPorts {
        providers: &[],
        workspace,
        snapshot: env,
        files: ports.files,
        host: &hosts::ScriptedHost::default(),
        programs: ports.programs,
        interrupts: &Interrupts::new(),
    };
    let index = Ok(ProviderIndex {
        entries: Vec::new(),
    });
    destroy(
        ports,
        env,
        diagnostics,
        workspace,
        name,
        1,
        options,
        &dispatch,
        &index,
        sink,
    )
}
