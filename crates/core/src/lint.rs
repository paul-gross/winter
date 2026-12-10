//! The entry of `winter lint`. Its children are `pub(crate)` submodules no command file names.

pub(crate) mod builtin;
pub(crate) mod ignore;
pub(crate) mod scopes;

use std::path::Path;

use crate::checks::{self, CheckStatus, LintCheckOutcome, LintFinding, LintScopeKind};
use crate::config_load;
use crate::diagnostics::Diagnostics;
use crate::extensions;
use crate::graph;
use crate::lint::builtin::{CORE, extractability, file_size, required_services};
use crate::lint::ignore::{Exemptions, IgnoreRule};
use crate::lint::scopes::{Resolution, Resolved, invocation_cwd, report_env, resolve};
use crate::pattern_match;
use crate::ports::Ports;
use crate::process::{Interrupts, ProcessEnv};
use crate::services::dispatch::DispatchPorts;
use crate::services::host::ProviderHost;
use crate::services::{self};
use crate::termination::{ConfigError, InternalError, LintScopeError, SelectionError, Termination};

pub use scopes::Request;

/// The counts of one scope's run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    pub contributors: usize,
    pub total: usize,
    pub fails: usize,
    pub warns: usize,
    pub ignored: usize,
}

/// What the sink is called with, once per event as it is reached.
pub enum LintEvent<'e> {
    Started(&'e Resolved),
    Finding(&'e LintFinding),
    Ignored(&'e LintFinding, &'e IgnoreRule),
    Finished(&'e Summary),
}

/// The command's sink. An `Err` ends the run with that ending.
pub type LintSink<'s> =
    dyn FnMut(&LintEvent<'_>, &mut Diagnostics<'_>) -> Result<(), Termination> + 's;

/// How a run ended.
#[derive(Debug)]
pub enum LintEnd {
    /// Every name was a glob and none matched, with the names as given.
    NoMatch(Vec<String>),
    Completed {
        failed: bool,
    },
    Stopped(Termination),
}

/// What `winter lint` refuses or cannot do.
#[derive(Debug, thiserror::Error)]
pub enum LintError {
    #[error(transparent)]
    Selection(SelectionError),
    #[error(transparent)]
    Scope(LintScopeError),
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    Internal(Box<InternalError>),
}

/// Runs the lint checks over the scopes `request` selects in the workspace found from `cwd`, sending each
/// event to `sink`.
///
/// The shape of every name is checked, then the workspace loaded, then every scope resolved, before the first
/// scope runs. A scope's extension set is resolved once for the run. Reads only: no lock is taken and no file
/// written. An `Err` of `sink` ends the run as [`LintEnd::Stopped`], and nothing more runs.
#[allow(
    clippy::too_many_arguments,
    reason = "the one call of a command: its ports, inputs, and the sink it owns"
)]
pub fn run(
    ports: &Ports<'_>,
    host: &dyn ProviderHost,
    interrupts: &Interrupts,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    cwd: &Path,
    request: &Request,
    sink: &mut LintSink<'_>,
) -> Result<LintEnd, LintError> {
    report_env(ports, diagnostics, cwd, &request.names);
    for name in &request.names {
        pattern_match::bare_name(name).map_err(LintError::Selection)?;
    }
    let workspace =
        config_load::load(ports.files, cwd).map_err(|e| LintError::Config(Box::new(e)))?;
    let resolved = match resolve(
        ports,
        diagnostics,
        &workspace,
        cwd,
        &invocation_cwd(env, cwd),
        request,
    )? {
        Resolution::Scopes(resolved) => resolved,
        Resolution::NoMatch => return Ok(LintEnd::NoMatch(request.names.clone())),
    };

    let set = extensions::resolve(ports.files, &workspace);
    let graph = graph::build(ports.files, &workspace, &set);
    let adjacency = graph.adjacency();
    let cli = host.executable();
    let providers = services::builtin();
    let dispatch = DispatchPorts {
        providers: &providers,
        workspace: &workspace,
        snapshot: env,
        files: ports.files,
        host,
        programs: ports.programs,
        interrupts,
    };
    let mut exemptions = Exemptions::new(ports.files, &workspace.root);

    let mut failed = false;
    for r in &resolved {
        let scope = &r.scope;
        if let Err(ending) = sink(&LintEvent::Started(r), diagnostics) {
            return Ok(LintEnd::Stopped(ending));
        }
        let mut summary = Summary::default();
        if !(scope.kind == LintScopeKind::Changed && scope.paths.is_empty()) {
            let mut outcomes = vec![
                LintCheckOutcome {
                    source: CORE.to_owned(),
                    findings: extractability(
                        ports.files,
                        &workspace.root,
                        &adjacency,
                        &scope.paths,
                    ),
                },
                LintCheckOutcome {
                    source: CORE.to_owned(),
                    findings: file_size(
                        ports.files,
                        ports.programs,
                        diagnostics,
                        &workspace.root,
                        &workspace.config.file_size_limits,
                        &scope.paths,
                    ),
                },
                LintCheckOutcome {
                    source: CORE.to_owned(),
                    findings: required_services(&dispatch, diagnostics),
                },
            ];
            outcomes.extend(checks::run_workspace_lint(ports, &workspace, cli, scope));
            outcomes.extend(checks::run_extension_lint(
                ports, &workspace, &set, cli, scope,
            ));
            summary.contributors = outcomes.len();
            let findings: Vec<LintFinding> = outcomes
                .into_iter()
                .flat_map(|outcome| outcome.findings)
                .collect();
            let out = exemptions.apply(findings, scope);
            summary.total = out.kept.len() + out.diagnostics.len();
            for finding in out.kept.iter().chain(&out.diagnostics) {
                match finding.status {
                    CheckStatus::Fail => summary.fails += 1,
                    CheckStatus::Warn => summary.warns += 1,
                    CheckStatus::Pass => {}
                }
                if let Err(ending) = sink(&LintEvent::Finding(finding), diagnostics) {
                    return Ok(LintEnd::Stopped(ending));
                }
            }
            summary.ignored = out.ignored.len();
            for (finding, rule) in &out.ignored {
                if let Err(ending) = sink(&LintEvent::Ignored(finding, rule), diagnostics) {
                    return Ok(LintEnd::Stopped(ending));
                }
            }
        }
        failed |= summary.fails > 0;
        if let Err(ending) = sink(&LintEvent::Finished(&summary), diagnostics) {
            return Ok(LintEnd::Stopped(ending));
        }
    }
    Ok(LintEnd::Completed { failed })
}
