//! Bounded runtime observation of existing, owned tmux panes, with no workload environment or probes.

use super::client::{ExistingClient, session_name};
use super::declarations;
use super::processes::{OsProcessTable, ProcessTable};
use super::selection::declared_in;
use super::status::ports;
use crate::services::provider::{Health, Invocation, RuntimeService, RuntimeUnavailable, State};

const INTERRUPTED: RuntimeUnavailable = RuntimeUnavailable("interrupted");

pub(super) fn inspect(
    call: &mut Invocation<'_, '_>,
    scope: &str,
    port_base: Option<i64>,
) -> Result<Vec<RuntimeService>, RuntimeUnavailable> {
    if call.interrupts.pending() {
        return Err(INTERRUPTED);
    }
    let declarations = declarations::load(call.files, call.root, call.diagnostics)
        .map_err(|_| RuntimeUnavailable("could not read tmux declarations"))?;
    let name = session_name(&declarations, call, scope)
        .map_err(|_| RuntimeUnavailable("could not determine the tmux session name"))?;
    let client = ExistingClient::new(call)?;
    let panes = client.owned_panes(&name, scope)?;
    let table = OsProcessTable::for_observation(call.programs, call.root, call.interrupts);
    let declared = declared_in(&declarations, scope);
    let mut services = Vec::with_capacity(declared.len());
    for service in declared {
        if call.interrupts.pending() {
            return Err(INTERRUPTED);
        }
        let target = format!("{}.{}", service.target.window, service.target.pane);
        let state = match panes.iter().find(|pane| pane.target == target) {
            None => State::Stopped,
            Some(pane) => match table.children(pane.pid) {
                Ok(children) if children.is_empty() => State::Stopped,
                Ok(_) => State::Running,
                Err(_) => State::Unknown,
            },
        };
        if call.interrupts.pending() {
            return Err(INTERRUPTED);
        }
        services.push(RuntimeService {
            name: service.name.clone(),
            state,
            health: Health::Unknown,
            ports: ports(service, port_base),
        });
    }
    Ok(services)
}
