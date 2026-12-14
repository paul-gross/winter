//! The same scope selection and provider observations as `service status`, without lifecycle calls.

use std::io;
use std::path::Path;
use std::time::Duration;

use super::{
    Problem, Row, Snapshot, Update,
    inventory::{ClientRoute, Selection},
};
use crate::config_load;
use crate::config_model::Workspace;
use crate::dashboard::work::{Outcome, WorkerPorts};
use crate::diagnostics::Diagnostics;
use crate::process::Interrupts;
use crate::programs::{Call, Finished, Program, RunPrograms, Stdin};
use crate::scope_env::{LaunchEnvironment, WORKSPACE_SCOPE};
use crate::services::declarations::{HealthKind, Part, parts};
use crate::services::dispatch::{CellResult, DispatchPorts, declared_scope};
use crate::services::observe::{Collected, collect_with};
use crate::services::provider::{Backend, Health, ServiceStatus, State};
use crate::services::{self, ReadDeclared, tmux};

/// Display only the numeric port of an explicit loopback probe. Never expand the
/// URL path, credentials, or query, and never fall back to ambient process variables.
fn probe_port(
    service: &tmux::declarations::ServiceDecl,
    launch: &LaunchEnvironment,
) -> Option<u16> {
    let probe = service
        .health
        .as_ref()
        .filter(|h| h.kind == HealthKind::Url)?;
    let (scheme, rest) = probe.target.split_once("://")?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let (host, port) = authority.rsplit_once(':')?;
    if !host.eq_ignore_ascii_case("localhost")
        && host != "[::1]"
        && !host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
    {
        return None;
    }
    // A service mapping shadows the scope. Follow only literal values or a
    // single reference to an earlier mapping, in declaration order.
    let mut value = port;
    let mut earlier = service.env.as_slice();
    while let [Part::Reference(name)] = parts(value).as_slice() {
        if let Some(i) = earlier.iter().rposition(|(key, _)| key == name) {
            value = &earlier[i].1;
            earlier = &earlier[..i];
        } else {
            value = &launch.env.iter().rev().find(|(key, _)| key == name)?.1;
            break;
        }
    }
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse::<u16>().ok().filter(|port| *port != 0)
}

/// Status normally permits arbitrary shell health checks. Never run those from an automatic poll.
struct ReadOnly<'a>(WorkerPorts<'a>);

impl RunPrograms for ReadOnly<'_> {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        let executable = call.args.first().and_then(|arg| Path::new(arg).file_name());
        if !matches!(call.program, Program::Argv)
            || !matches!(
                executable.and_then(|s| s.to_str()),
                Some("ps" | "pgrep" | "tmux" | "docker" | "process-compose")
            )
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if (self.0.cancelled)() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let limit = Duration::from_secs(4);
        self.0.programs.run(&Call {
            stdin: Stdin::Null,
            timeout: Some(call.timeout.unwrap_or(limit).min(limit)),
            ..*call
        })
    }
}

pub(super) fn status(worker: &WorkerPorts<'_>, _: &mut Diagnostics<'_>) -> Outcome {
    // Surface observation warnings in the tab instead of accumulating duplicate stderr on every poll.
    let mut warnings = Vec::new();
    let mut snapshot = Snapshot::default();
    let result = config_load::load(worker.files, worker.start)
        .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)
        .and_then(|workspace| read(worker, &workspace, &[], &mut warnings, &mut snapshot));
    if let Err(error) = result {
        snapshot.problems.push(Problem {
            message: error.to_string(),
            project: None,
        });
    } else if snapshot.problems.is_empty() {
        snapshot.warning = String::from_utf8_lossy(&warnings)
            .lines()
            .next()
            .map(str::to_owned);
    }
    snapshot.rows.sort_by(|a, b| a.key().cmp(&b.key()));
    Outcome::Services(Update::Status(snapshot))
}

#[derive(Debug, thiserror::Error)]
pub(super) enum VerificationError {
    #[error("Workspace, declaration or observed service changed; refresh and try again")]
    Changed,
    #[error("Could not verify the current service and its owner")]
    Unverified,
}

/// Re-read configuration and status for exactly one selection before acting or following.
pub(super) fn verify(
    worker: &WorkerPorts<'_>,
    selection: &Selection,
) -> Result<(Workspace, Row), VerificationError> {
    let workspace =
        config_load::load(worker.files, worker.start).map_err(|_| VerificationError::Unverified)?;
    if workspace.root != selection.root || (worker.cancelled)() {
        return Err(VerificationError::Changed);
    }
    let mut fresh = Snapshot::default();
    read(
        worker,
        &workspace,
        &[selection.address.pattern()],
        &mut Vec::new(),
        &mut fresh,
    )
    .map_err(|_| VerificationError::Unverified)?;
    if (worker.cancelled)() || selection.verify(&fresh).is_none() {
        return Err(VerificationError::Changed);
    }
    match fresh.rows.pop() {
        Some(row) => Ok((workspace, row)),
        None => Err(VerificationError::Unverified),
    }
}

pub(super) fn read(
    worker: &WorkerPorts<'_>,
    workspace: &Workspace,
    patterns: &[String],
    warnings: &mut Vec<u8>,
    snapshot: &mut Snapshot,
) -> Result<(), Box<dyn std::error::Error>> {
    let diagnostics = &mut Diagnostics {
        err: warnings,
        log: worker.log,
    };
    snapshot.root = workspace.root.clone();
    let ports = DispatchPorts {
        providers: &services::builtin(),
        workspace,
        snapshot: worker.env,
        files: worker.files,
        host: worker.host,
        programs: &ReadOnly(*worker),
        interrupts: &Interrupts::new(),
    };
    let active = services::active(&ports)?;
    let index = services::declared_index(&ports, diagnostics, &active, ReadDeclared::Always);
    let declarations = services::configured(worker.files, &workspace.root, Backend::Tmux)
        .then(|| tmux::declarations::load(worker.files, &workspace.root, diagnostics).ok())
        .flatten();
    let processes = services::configured(worker.files, &workspace.root, Backend::ProcessCompose)
        .then(|| {
            services::process_compose::declarations::load(
                worker.files,
                &workspace.root,
                diagnostics,
            )
            .ok()
        })
        .flatten();
    let utility = |backend, scope: &str, name: &str| {
        backend == Backend::Tmux
            && declarations.as_ref().is_some_and(|decl| {
                let list = if scope == WORKSPACE_SCOPE {
                    &decl.workspace_services
                } else {
                    &decl.services
                };
                list.iter()
                    .any(|s| s.name == name && s.cmd.trim().is_empty())
            })
    };
    let mut inferred = Vec::new();
    let collected = collect_with(
        &ports,
        diagnostics,
        &index,
        patterns,
        |backend, launch, doc| {
            // A batch on the default client must never resolve names against another daemon.
            let local_client = !launch.env.iter().any(|(key, _)| {
                key.starts_with("DOCKER_") || matches!(key.as_str(), "PATH" | "HOME")
            });
            for scope in &doc.envs {
                for service in &scope.services {
                    let mut status = service.clone();
                    let mut config = None;
                    if backend == Backend::Tmux {
                        let declaration = declarations.as_ref().and_then(|decl| {
                            let services = if scope.env == WORKSPACE_SCOPE {
                                &decl.workspace_services
                            } else {
                                &decl.services
                            };
                            services.iter().find(|s| s.name == status.name)
                        });
                        let health = declaration.and_then(|s| s.health.as_ref());
                        config = declaration.map(|s| {
                            super::detail::Config::new(
                                s.cwd.as_deref(),
                                &s.cmd,
                                health.map(|h| h.kind),
                            )
                        });
                        if status.state == State::Running
                            && health.is_none_or(|probe| probe.kind == HealthKind::Cmd)
                        {
                            status.health = Health::Unknown;
                        }
                        if status.ports.is_empty()
                            && status.state != State::Unknown
                            && let Some(declaration) = declaration
                            && declaration.port.is_none()
                            && let Some(port) = probe_port(declaration, launch)
                        {
                            inferred.push((snapshot.rows.len(), port));
                        }
                    } else if backend == Backend::ProcessCompose
                        && let Some(decl) = &processes
                    {
                        let list = if scope.env == WORKSPACE_SCOPE {
                            &decl.workspace_services
                        } else {
                            &decl.services
                        };
                        config = list.iter().find(|s| s.name == status.name).map(|s| {
                            super::detail::Config::new(
                                s.cwd.as_deref(),
                                &s.cmd,
                                s.health.as_ref().map(|h| h.kind),
                            )
                        });
                    }
                    snapshot.rows.push(Row {
                        config,
                        sample_at: None,
                        pid: None,
                        scope: scope.env.clone(),
                        backend,
                        utility: utility(backend, &scope.env, &status.name),
                        declared: index
                            .entries
                            .iter()
                            .find(|entry| entry.provider.backend() == backend)
                            .and_then(|entry| entry.declared.as_ref()?.as_ref().ok())
                            .is_some_and(|declared| {
                                declared.iter().any(|d| {
                                    d.scope == declared_scope(&scope.env) && d.name == status.name
                                })
                            }),
                        foreign: false,
                        status,
                        unavailable: None,
                        session: scope.session.clone(),
                        client: if backend == Backend::Docker && !local_client {
                            ClientRoute::ScopedDocker
                        } else {
                            ClientRoute::Invocation
                        },
                        sampling_suspended: false,
                        usage: None,
                    });
                }
            }
        },
    )?;
    let notices = String::from_utf8_lossy(warnings);
    for row in &mut snapshot.rows {
        if row.backend == Backend::Tmux
            && let Some(name) = &row.session
        {
            let prefix = format!("warning: session {name} belongs to the workspace ");
            row.foreign = notices.lines().any(|line| line.starts_with(&prefix));
        }
    }
    for (index, port) in inferred {
        let row = &mut snapshot.rows[index];
        if !row.foreign {
            row.status.ports.push(port);
        }
    }
    if let Collected::Ran { cells, .. } = collected {
        for cell in cells {
            let message = match &cell.result {
                CellResult::Ok => continue,
                CellResult::Failed(error) => error.message.clone(),
                CellResult::Scope(error) => error.to_string(),
                CellResult::NotMade => "not observed".to_owned(),
            };
            // Provider failures carry prose only. Recognize this specific wording for display;
            // retain the entire original diagnostic, including both Compose paths.
            let project = if cell.backend == Backend::Docker {
                message
                    .strip_prefix("compose project ")
                    .and_then(|text| text.split_once(" holds a container created from `"))
                    .filter(|(_, paths)| paths.contains("`, not from `"))
                    .map(|(name, _)| name.to_owned())
            } else {
                None
            };
            let declared = index
                .entries
                .iter()
                .find(|entry| entry.provider.backend() == cell.backend)
                .and_then(|entry| entry.declared.as_ref()?.as_ref().ok());
            let kind = declared_scope(&cell.target.scope);
            for declaration in declared.into_iter().flatten().filter(|d| {
                d.scope == kind
                    && cell
                        .target
                        .service
                        .as_deref()
                        .is_none_or(|s| s == "*" || s == d.name)
            }) {
                let reason = match &project {
                    Some(name) => format!("{name} uses a different Compose file"),
                    None => message.clone(),
                };
                snapshot.rows.push(Row {
                    config: None,
                    sample_at: None,
                    pid: None,
                    scope: cell.target.scope.clone(),
                    backend: cell.backend,
                    utility: utility(cell.backend, &cell.target.scope, &declaration.name),
                    declared: true,
                    foreign: false,
                    status: ServiceStatus {
                        name: declaration.name.clone(),
                        state: State::Unknown,
                        health: Health::Unknown,
                        ports: Vec::new(),
                        handle: None,
                        log_path: None,
                        since: None,
                    },
                    unavailable: Some(reason),
                    session: None,
                    client: ClientRoute::Invocation,
                    sampling_suspended: false,
                    usage: None,
                });
            }
            snapshot.problems.push(Problem {
                message: format!("{} · {}: {message}", cell.target.scope, cell.backend.name()),
                project,
            });
        }
    }
    Ok(())
}
