//! The domain entries of `service status`, `service catalog`, and `service down`, and what they write: each
//! refusal and failed cell as a diagnostic on stderr, and the status and catalog documents on stdout. The
//! diagnostics `service restart` and `service logs` write too are rendered here.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use super::dispatch::{
    CellOutcome, CellResult, DispatchError, DispatchPorts, Dispatched, PatternParts, Verb, dispatch,
};
use super::observe::{Collected, Readiness, ReadyRule, await_ready, collect_status};
use super::provider::{
    Backend, DeclaredScope, Health, ProviderFailure, ServiceStatus, State, StatusDocument, Target,
};
use super::{ProviderIndex, ReadDeclared, active, declared_index};
use crate::diagnostics::{self, Diagnostics};
use crate::output;
use crate::scope_env::WORKSPACE_SCOPE;
use crate::termination::{Termination, repr};
use crate::workspace_files::provider_configs;

/// How a `service` command's domain entry ended. Whatever there is to say about it is already written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceEnd {
    Success,
    /// Refused before a result, or a result that could not be written; one diagnostic is written.
    Refused,
    /// The first failure's code in cell order, 1 for a scope whose variables could not be computed; 1 for a
    /// timed-out wait.
    Failed(u8),
    /// An interrupt was noted during an `up` or `down` dispatch; the failures of the calls made are written.
    Aborted,
    /// An interrupt was noted during the collection of `status`, or during the wait of `up`; nothing is
    /// written to stdout.
    Interrupted,
    /// The reader closed stdout while the result was written.
    BrokenPipe,
}

/// The one mapping of a `service` command's answer to how its invocation ends.
impl From<ServiceEnd> for Termination {
    fn from(end: ServiceEnd) -> Self {
        match end {
            ServiceEnd::Success => Self::Success,
            ServiceEnd::Refused => Self::Reported,
            ServiceEnd::Failed(code) => Self::Provider(code),
            ServiceEnd::Aborted => Self::Aborted { interrupted: true },
            ServiceEnd::Interrupted => Self::Interrupted,
            ServiceEnd::BrokenPipe => Self::BrokenPipe,
        }
    }
}

/// Starts the services `patterns` select, and with `wait` then polls until they are ready. `timeout` is the
/// budget of each `up` call and the time the wait is given. Nothing is written to stdout.
///
/// No active provider, a removed layout, and a name two providers declare are refused before any call. When no
/// pattern names the workspace, it is started first, by a dispatch of its own; both dispatches are made
/// whatever the first came to, and the answer is that of the first that did not succeed. Each dispatch writes
/// one diagnostic for each failed cell and, when a failure left calls unmade, one naming them. Nothing started
/// is stopped again.
///
/// The wait runs only when every dispatch succeeded, over `patterns` alone, and asks of each selected service
/// that the document lists it as not unhealthy.
///
/// The interrupt is deferred around each dispatch and around the wait. One noted by the end of a dispatch is
/// [`ServiceEnd::Aborted`], with no later dispatch and no wait; one noted by the end of the wait is
/// [`ServiceEnd::Interrupted`].
pub fn service_up(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    patterns: &[String],
    wait: bool,
    timeout: Duration,
) -> ServiceEnd {
    let providers = match active(ports) {
        Ok(providers) => providers,
        Err(error) => return refused(diagnostics, &error),
    };
    if providers.is_empty() {
        return no_provider(diagnostics, &ports.workspace.root);
    }
    let read = if wait {
        ReadDeclared::Always
    } else {
        ReadDeclared::WhenSeveral
    };
    let index = declared_index(ports, diagnostics, &providers, read);
    if let Some(refusal) = index.collision() {
        return refused(diagnostics, &refusal);
    }

    let mut workspace = ServiceEnd::Success;
    let names_workspace = patterns
        .iter()
        .any(|pattern| PatternParts::of(pattern).matches(WORKSPACE_SCOPE));
    let up = Verb::Up { budget: timeout };
    if !names_workspace {
        let implicit = [WORKSPACE_SCOPE.to_owned()];
        workspace = dispatched(ports, diagnostics, &index, up, &implicit);
        if workspace == ServiceEnd::Aborted {
            return workspace;
        }
    }
    let given = dispatched(ports, diagnostics, &index, up, patterns);
    if given == ServiceEnd::Aborted {
        return given;
    }
    if workspace != ServiceEnd::Success {
        return workspace;
    }
    if given != ServiceEnd::Success || !wait {
        return given;
    }
    waited(ports, diagnostics, &index, patterns, timeout)
}

/// Waits for the services `patterns` select to be ready, and writes the diagnostic of a wait that did not pass
/// and was not interrupted.
fn waited(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    index: &ProviderIndex<'_>,
    patterns: &[String],
    timeout: Duration,
) -> ServiceEnd {
    ports.interrupts.defer();
    let readiness = await_ready(
        ports,
        diagnostics,
        index,
        patterns,
        ReadyRule::Health,
        timeout,
    );
    ports.interrupts.release();
    if ports.interrupts.pending() {
        return ServiceEnd::Interrupted;
    }

    match readiness {
        Ok(Readiness::Ready) => ServiceEnd::Success,
        Ok(Readiness::Interrupted) => ServiceEnd::Interrupted,
        // `not_running` is empty under the health rule.
        Ok(Readiness::TimedOut {
            timeout,
            unhealthy,
            not_running: _,
            absent,
            failed_status,
        }) => {
            let failed: Vec<&str> = failed_status.iter().map(|backend| backend.name()).collect();
            let mut line = format!(
                "error: timed out after {}s waiting for {} to be ready",
                timeout.as_secs_f64(),
                quoted(patterns)
            );
            let short = [
                ("unhealthy", unhealthy.join(", ")),
                ("absent", absent.join(", ")),
                ("status failed", failed.join(", ")),
            ];
            for (what, which) in short.iter().filter(|(_, which)| !which.is_empty()) {
                line.push_str(&format!("; {what}: {which}"));
            }
            diagnostics::notice(diagnostics.err, &line);
            ServiceEnd::Failed(1)
        }
        Ok(Readiness::NoProvider) => no_provider(diagnostics, &ports.workspace.root),
        Err(error) => refused(diagnostics, &error),
    }
}

/// Stops the services `patterns` select, making every call whatever the earlier ones returned, then writes
/// one diagnostic for each failed cell. Nothing is written to stdout.
///
/// The interrupt is deferred while the calls run, so that the running one returns and no later one is made;
/// one noted by then is [`ServiceEnd::Aborted`].
pub fn service_down(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    patterns: &[String],
) -> ServiceEnd {
    let providers = match active(ports) {
        Ok(providers) => providers,
        Err(error) => return refused(diagnostics, &error),
    };
    if providers.is_empty() {
        return no_provider(diagnostics, &ports.workspace.root);
    }
    let index = declared_index(ports, diagnostics, &providers, ReadDeclared::WhenSeveral);

    dispatched(ports, diagnostics, &index, Verb::Down, patterns)
}

/// One dispatch of `verb` over `patterns`, the interrupt deferred around it, with its diagnostics written: one
/// for each failed cell and, for an `up` that no interrupt ended, one naming the calls not made.
/// [`ServiceEnd::Aborted`] when an interrupt was noted by its end.
fn dispatched(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    index: &ProviderIndex<'_>,
    verb: Verb,
    patterns: &[String],
) -> ServiceEnd {
    ports.interrupts.defer();
    let dispatched = dispatch(ports, diagnostics, index, verb, patterns);
    ports.interrupts.release();
    let mut aborted = ports.interrupts.pending();

    let end = match dispatched {
        Ok(Dispatched::Ran { cells, interrupted }) => {
            aborted |= interrupted;
            let end = failed_cells(diagnostics, &cells);
            if matches!(verb, Verb::Up { .. }) && !aborted {
                not_made(diagnostics, &cells);
            }
            end
        }
        Ok(Dispatched::NoCell) => no_cell(diagnostics, patterns),
        Ok(Dispatched::NoProvider) => no_provider(diagnostics, &ports.workspace.root),
        Err(error) => refused(diagnostics, &error),
    };
    if aborted { ServiceEnd::Aborted } else { end }
}

/// Reports the status of the services `patterns` select, every one when there is none: the document on `out`,
/// as JSON when `json` is set and as text otherwise, then one diagnostic for each failed cell.
///
/// The interrupt is deferred while the status calls run, so that each running call returns; one noted by then
/// is [`ServiceEnd::Interrupted`]: nothing is written to `out`, and what the collection wrote to its
/// diagnostics is dropped.
pub fn service_status(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    patterns: &[String],
    json: bool,
    out: &mut dyn Write,
) -> ServiceEnd {
    let providers = match active(ports) {
        Ok(providers) => providers,
        Err(error) => return refused(diagnostics, &error),
    };
    if providers.is_empty() {
        return no_provider(diagnostics, &ports.workspace.root);
    }
    let index = declared_index(ports, diagnostics, &providers, ReadDeclared::WhenSeveral);

    // Held back until the interrupt is read, since an interrupted run writes nothing.
    let mut written = Vec::new();
    ports.interrupts.defer();
    let collected = collect_status(
        ports,
        &mut Diagnostics {
            err: &mut written,
            log: diagnostics.log,
        },
        &index,
        patterns,
    );
    ports.interrupts.release();
    if ports.interrupts.pending() {
        return ServiceEnd::Interrupted;
    }
    diagnostics::replay(diagnostics.err, &written);

    let (document, cells) = match collected {
        Ok(Collected::Ran {
            document, cells, ..
        }) => (document, cells),
        Ok(Collected::NoProvider) => return no_provider(diagnostics, &ports.workspace.root),
        Err(error) => return refused(diagnostics, &error),
    };
    let written = if json {
        output::document(out, &as_json(&document))
    } else {
        output::text(out, &as_text(&document))
    };
    match ended(diagnostics, written) {
        ServiceEnd::Success => failed_cells(diagnostics, &cells),
        end => end,
    }
}

/// Lists on `out`, as one JSON document, the services the active providers declare: `workspace/<name>` for a
/// workspace service and `*/<name>` for an env service, the workspace names first, each group sorted and each
/// name once. Only `declared` is called; a provider whose call fails is warned about and left out.
///
/// With no active provider the document holds no service and says so under `error`, and the entry succeeds.
pub fn service_catalog(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    out: &mut dyn Write,
) -> ServiceEnd {
    let providers = match active(ports) {
        Ok(providers) => providers,
        Err(error) => return refused(diagnostics, &error),
    };
    let document = if providers.is_empty() {
        json!({ "services": [], "error": no_provider_message(&ports.workspace.root) })
    } else {
        let index = declared_index(ports, diagnostics, &providers, ReadDeclared::Always);
        json!({ "services": catalog(&index) })
    };
    let written = output::document(out, &document);
    ended(diagnostics, written)
}

/// The scope-qualified names of what `index` holds as declared.
fn catalog(index: &ProviderIndex<'_>) -> Vec<String> {
    let mut workspace = BTreeSet::new();
    let mut env = BTreeSet::new();
    let declared = index
        .entries
        .iter()
        .filter_map(|entry| entry.declared.as_ref()?.as_ref().ok())
        .flatten();
    for service in declared {
        match service.scope {
            DeclaredScope::Workspace => workspace.insert(&service.name),
            DeclaredScope::Env => env.insert(&service.name),
        };
    }
    let workspace = workspace.iter().map(|name| format!("workspace/{name}"));
    workspace
        .chain(env.iter().map(|name| format!("*/{name}")))
        .collect()
}

/// How an entry ends on the write of its result: success, a closed stdout, or the diagnostic of a failed write.
pub(super) fn ended(diagnostics: &mut Diagnostics<'_>, written: Termination) -> ServiceEnd {
    match written {
        Termination::Success => ServiceEnd::Success,
        Termination::BrokenPipe => ServiceEnd::BrokenPipe,
        failed => {
            if let Some(line) = failed.diagnostic() {
                diagnostics::notice(diagnostics.err, &line);
            }
            ServiceEnd::Refused
        }
    }
}

/// Writes the diagnostic of a refused dispatch, collection, restart, or backlog.
pub(super) fn refused(diagnostics: &mut Diagnostics<'_>, error: &DispatchError) -> ServiceEnd {
    diagnostics::notice(diagnostics.err, &format!("error: {error}"));
    ServiceEnd::Refused
}

/// Writes the diagnostic of `error` as [`refused`] does and hands it back, for an entry that fails with it.
pub(super) fn reported(diagnostics: &mut Diagnostics<'_>, error: DispatchError) -> DispatchError {
    refused(diagnostics, &error);
    error
}

/// Writes the diagnostic of a workspace with no active provider.
pub(super) fn no_provider(diagnostics: &mut Diagnostics<'_>, root: &Path) -> ServiceEnd {
    let line = format!("error: {}", no_provider_message(root));
    diagnostics::notice(diagnostics.err, &line);
    ServiceEnd::Refused
}

/// That no provider is active, naming where each would be configured.
fn no_provider_message(root: &Path) -> String {
    let paths = Backend::ALL.map(|backend| {
        let [current, _] = provider_configs(root, backend.name());
        current.display().to_string()
    });
    format!(
        "no service provider is active; to activate one, create its configuration: {}",
        paths.join(", ")
    )
}

/// Writes the diagnostic of patterns that select no cell, naming each.
fn no_cell(diagnostics: &mut Diagnostics<'_>, patterns: &[String]) -> ServiceEnd {
    let line = format!(
        "error: the patterns select no service: {}",
        quoted(patterns)
    );
    diagnostics::notice(diagnostics.err, &line);
    ServiceEnd::Refused
}

/// `patterns`, each quoted, as a diagnostic names them.
fn quoted(patterns: &[String]) -> String {
    let quoted: Vec<String> = patterns.iter().map(|pattern| repr(pattern)).collect();
    quoted.join(", ")
}

/// Writes one diagnostic naming every cell whose call was not made, each as `<provider> <target>`; nothing when
/// every call was made.
fn not_made(diagnostics: &mut Diagnostics<'_>, cells: &[CellOutcome]) {
    let unmade: Vec<String> = cells
        .iter()
        .filter(|cell| matches!(cell.result, CellResult::NotMade))
        .map(|cell| format!("{} {}", cell.backend.name(), shown(&cell.target)))
        .collect();
    if !unmade.is_empty() {
        let line = format!("error: not attempted: {}", unmade.join(", "));
        diagnostics::notice(diagnostics.err, &line);
    }
}

/// Writes one diagnostic for each cell that failed, in cell order, and answers the ending of the first;
/// success when none failed. A cell that was not made says nothing.
fn failed_cells(diagnostics: &mut Diagnostics<'_>, cells: &[CellOutcome]) -> ServiceEnd {
    let mut first = None;
    for cell in cells {
        if let Some((line, code)) = failure(cell) {
            diagnostics::notice(diagnostics.err, &line);
            first.get_or_insert(code);
        }
    }
    first.map_or(ServiceEnd::Success, ServiceEnd::Failed)
}

/// The diagnostic of a cell that failed and the code it ends with, which is never 0.
fn failure(cell: &CellOutcome) -> Option<(String, u8)> {
    match &cell.result {
        CellResult::Failed(failure) => {
            let line = failure_line(cell.backend, &shown(&cell.target), failure);
            Some((line, failure.exit.max(1)))
        }
        CellResult::Scope(error) => {
            let line = format!("error: scope {}: {}", cell.target.scope, error.detailed());
            Some((line, 1))
        }
        CellResult::Ok | CellResult::NotMade => None,
    }
}

/// The diagnostic of a call to the provider of `backend` that failed; `target` is what the call was given.
pub(super) fn failure_line(backend: Backend, target: &str, failure: &ProviderFailure) -> String {
    format!(
        "error: {} service provider — {target}: exit {}: {}",
        backend.name(),
        failure.exit,
        failure.message
    )
}

fn shown(target: &Target) -> String {
    match &target.service {
        Some(service) => format!("{}/{service}", target.scope),
        None => target.scope.clone(),
    }
}

/// The document of `service status --json`: every field of every env and service, an unknown one `null` or
/// empty.
fn as_json(document: &StatusDocument) -> Value {
    let envs: Vec<Value> = document
        .envs
        .iter()
        .map(|env| {
            let services: Vec<Value> = env.services.iter().map(service_json).collect();
            json!({
                "env": env.env,
                "session": env.session,
                "port_base": env.port_base,
                "services": services,
            })
        })
        .collect();
    json!({ "envs": envs })
}

fn service_json(service: &ServiceStatus) -> Value {
    json!({
        "name": service.name,
        "state": state(service.state),
        "health": health(service.health),
        "ports": service.ports,
        "handle": service.handle,
        "log_path": service.log_path,
        "since": service.since,
    })
}

/// The document as text: each env's header line and a table of its services, a blank line between envs.
fn as_text(document: &StatusDocument) -> String {
    if document.envs.is_empty() {
        return "no services\n".to_owned();
    }
    let or_dash = |value: &Option<String>| value.clone().unwrap_or_else(|| "-".to_owned());
    let blocks: Vec<String> = document
        .envs
        .iter()
        .map(|env| {
            let port_base = env
                .port_base
                .map_or_else(|| "-".to_owned(), |base| base.to_string());
            let mut rows = vec![
                ["SERVICE", "STATE", "HEALTH", "PORTS", "SINCE", "HANDLE"]
                    .map(str::to_owned)
                    .to_vec(),
            ];
            rows.extend(env.services.iter().map(|service| {
                let ports: Vec<String> = service.ports.iter().map(u16::to_string).collect();
                vec![
                    service.name.clone(),
                    state(service.state).to_owned(),
                    health(service.health).to_owned(),
                    if ports.is_empty() {
                        "-".to_owned()
                    } else {
                        ports.join(", ")
                    },
                    or_dash(&service.since),
                    or_dash(&service.handle),
                ]
            }));
            format!(
                "{}  session={}  port_base={port_base}\n{}",
                env.env,
                or_dash(&env.session),
                output::table(&rows)
            )
        })
        .collect();
    blocks.join("\n")
}

fn state(state: State) -> &'static str {
    match state {
        State::Running => "running",
        State::Stopped => "stopped",
        State::Unknown => "unknown",
    }
}

fn health(health: Health) -> &'static str {
    match health {
        Health::Healthy => "healthy",
        Health::Unhealthy => "unhealthy",
        Health::Unknown => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use super::super::provider::{Declared, EnvStatus};
    use super::super::testing::{
        Fixture, LOOKUP, Lookup, NoLookup, Recorded, RecordingProvider, STATE, Script, declaring,
        env_service, failure, owned, shown, succeeding, workspace_service,
    };
    use super::*;
    use crate::logging::Log;
    use crate::termination::EnvError;

    /// A fixture with a tmux provider active, answering `status` for each target of `status`.
    fn active_fixture(status: Vec<(Target, Result<StatusDocument, ProviderFailure>)>) -> Fixture {
        Fixture::new(LOOKUP, STATE, Script::default()).activating(RecordingProvider::new(
            Backend::Tmux,
            Script {
                status,
                ..Script::default()
            },
        ))
    }

    fn target(scope: &str) -> Target {
        Target {
            scope: scope.to_owned(),
            service: Some("*".to_owned()),
        }
    }

    fn one_service(env: &str) -> StatusDocument {
        StatusDocument {
            envs: vec![EnvStatus {
                env: env.to_owned(),
                session: None,
                port_base: None,
                services: vec![bare_service("api")],
            }],
        }
    }

    fn bare_service(name: &str) -> ServiceStatus {
        ServiceStatus {
            name: name.to_owned(),
            state: State::Unknown,
            health: Health::Unknown,
            ports: Vec::new(),
            handle: None,
            log_path: None,
            since: None,
        }
    }

    const LONG: Duration = Duration::from_secs(120);

    /// The ending and stderr of one `service up` over `fixture`.
    fn up(
        fixture: &Fixture,
        patterns: &[&str],
        wait: bool,
        timeout: Duration,
    ) -> (ServiceEnd, String) {
        let mut err = Vec::new();
        let end = service_up(
            &fixture.ports(&Lookup::default()),
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &owned(patterns),
            wait,
            timeout,
        );
        (end, String::from_utf8(err).expect("UTF-8"))
    }

    /// Each `up` and `status` call as its verb and target, in call order.
    fn made(script: &Mutex<Script>) -> Vec<String> {
        let script = script.lock().expect("script");
        script
            .calls
            .iter()
            .filter_map(|call| match call {
                Recorded::Up(_, target, ..) => Some(format!("up {}", shown(target))),
                Recorded::Status(_, target, _) => Some(format!("status {}", shown(target))),
                _ => None,
            })
            .collect()
    }

    fn up_failing(exit: u8) -> Result<(), ProviderFailure> {
        Err(ProviderFailure {
            exit,
            message: format!("code {exit}"),
        })
    }

    /// A script whose `up` calls answer `up`, declaring `declared`, with `status` answering for `alpha`.
    fn starting(
        up: Vec<Result<(), ProviderFailure>>,
        declared: Vec<Declared>,
        status: Vec<Result<StatusDocument, ProviderFailure>>,
    ) -> Script {
        Script {
            up: up.into(),
            declared: [Ok(declared)].into(),
            status: status
                .into_iter()
                .map(|answer| (target("alpha"), answer))
                .collect(),
            ..Script::default()
        }
    }

    /// The document of `alpha` whose one service `api` has `health`.
    fn alpha_api(health: Health) -> StatusDocument {
        let mut document = one_service("alpha");
        document.envs[0].services[0].health = health;
        document
    }

    #[test]
    fn the_workspace_is_started_before_the_given_patterns() {
        let (fixture, script) = running(succeeding());

        let (end, err) = up(&fixture, &["alpha"], false, LONG);

        assert_eq!(end, ServiceEnd::Success);
        assert_eq!(err, "");
        assert_eq!(made(&script), ["up workspace", "up alpha"]);
    }

    #[test]
    fn a_pattern_that_names_the_workspace_starts_it_by_no_dispatch_of_its_own() {
        for pattern in ["workspace", "workspace/db"] {
            let (fixture, script) = running(succeeding());

            let (end, _) = up(&fixture, &[pattern, "alpha"], false, LONG);

            assert_eq!(end, ServiceEnd::Success);
            assert_eq!(
                made(&script),
                ["up alpha".to_owned(), format!("up {pattern}")],
            );
        }
        let (fixture, script) = running(succeeding());

        up(&fixture, &["workspace/db"], false, LONG);

        assert_eq!(made(&script), ["up workspace/db"]);
    }

    #[test]
    fn a_name_that_only_begins_as_the_workspaces_does_not_name_it() {
        let (fixture, script) = running(succeeding());

        up(&fixture, &["workspace-x"], false, LONG);

        assert_eq!(made(&script), ["up workspace"]);
    }

    #[test]
    fn every_start_call_is_given_the_timeout_as_its_budget() {
        for wait in [false, true] {
            let timeout = Duration::from_secs(7);
            let (fixture, script) = running(starting(
                vec![Ok(()), Ok(())],
                vec![env_service("api")],
                vec![Ok(alpha_api(Health::Healthy))],
            ));

            up(&fixture, &["alpha"], wait, timeout);

            let script = script.lock().expect("script");
            let budgets: Vec<Duration> = script
                .calls
                .iter()
                .filter_map(|call| match call {
                    Recorded::Up(.., budget) => Some(*budget),
                    _ => None,
                })
                .collect();
            assert_eq!(budgets, [timeout, timeout]);
        }
    }

    #[test]
    fn a_failing_workspace_start_still_starts_the_patterns_and_gives_the_code() {
        for given in [Ok(()), up_failing(2)] {
            let both_failed = given.is_err();
            let (fixture, script) = running(Script {
                up: [up_failing(7), given].into(),
                ..Script::default()
            });

            let (end, err) = up(&fixture, &["alpha"], false, LONG);

            assert_eq!(end, ServiceEnd::Failed(7));
            assert_eq!(made(&script), ["up workspace", "up alpha"]);
            assert_eq!(err.lines().count(), 1 + usize::from(both_failed), "{err}");
        }
    }

    #[test]
    fn a_failure_with_calls_left_is_followed_by_one_line_naming_them() {
        let (fixture, script) = running(Script {
            up: [up_failing(3)].into(),
            ..Script::default()
        });

        let (end, err) = up(&fixture, &["alpha", "beta", "workspace"], false, LONG);

        assert_eq!(end, ServiceEnd::Failed(3));
        assert_eq!(
            err,
            "error: tmux service provider — alpha: exit 3: code 3\n\
             error: not attempted: tmux beta, tmux workspace\n"
        );
        assert_eq!(made(&script), ["up alpha"]);
    }

    #[test]
    fn a_failure_of_the_last_call_names_no_call_as_unmade() {
        let (fixture, _) = running(Script {
            up: [Ok(()), Ok(()), up_failing(3)].into(),
            ..Script::default()
        });

        let (end, err) = up(&fixture, &["alpha", "beta", "workspace"], false, LONG);

        assert_eq!(end, ServiceEnd::Failed(3));
        assert_eq!(
            err,
            "error: tmux service provider — workspace: exit 3: code 3\n"
        );
    }

    #[test]
    fn patterns_that_select_nothing_are_refused_after_the_workspace_start() {
        let (fixture, script) = running(succeeding());

        let (end, err) = up(&fixture, &["ghost"], false, LONG);

        assert_eq!(end, ServiceEnd::Refused);
        assert_eq!(err, "error: the patterns select no service: 'ghost'\n");
        assert_eq!(made(&script), ["up workspace"]);
    }

    #[test]
    fn an_implicit_start_that_selects_nothing_names_the_workspace() {
        let docker = RecordingProvider::new(Backend::Docker, declaring(Ok(vec![])));
        let tmux = RecordingProvider::new(Backend::Tmux, declaring(Ok(vec![env_service("api")])));
        let script = Arc::clone(&tmux.script);
        let fixture = Fixture::new(LOOKUP, STATE, Script::default())
            .activating(docker)
            .activating(tmux);

        let (end, err) = up(&fixture, &["alpha"], false, LONG);

        assert_eq!(end, ServiceEnd::Refused);
        assert_eq!(err, "error: the patterns select no service: 'workspace'\n");
        assert_eq!(made(&script), ["up alpha"]);
    }

    #[test]
    fn an_up_with_no_active_provider_is_refused_with_one_diagnostic() {
        let fixture = Fixture::new(LOOKUP, STATE, Script::default());

        let (end, err) = up(&fixture, &["alpha"], true, LONG);

        assert_eq!(end, ServiceEnd::Refused);
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(err.contains("no service provider is active"), "{err}");
    }

    #[test]
    fn an_up_over_a_name_two_providers_declare_is_refused_once_with_no_call() {
        let declares_api = || declaring(Ok(vec![env_service("api")]));
        let docker = RecordingProvider::new(Backend::Docker, declares_api());
        let tmux = RecordingProvider::new(Backend::Tmux, declares_api());
        let scripts = [Arc::clone(&docker.script), Arc::clone(&tmux.script)];
        let fixture = Fixture::new(LOOKUP, STATE, Script::default())
            .activating(docker)
            .activating(tmux);

        let (end, err) = up(&fixture, &["alpha"], false, LONG);

        assert_eq!(end, ServiceEnd::Refused);
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(
            err.starts_with("error: the service 'api' is declared"),
            "{err}"
        );
        for script in &scripts {
            assert_eq!(made(script), [""; 0]);
        }
    }

    #[test]
    fn a_failed_start_runs_no_poll() {
        let (fixture, script) = running(starting(
            vec![Ok(()), up_failing(4)],
            vec![env_service("api")],
            vec![],
        ));

        let (end, _) = up(&fixture, &["alpha"], true, LONG);

        assert_eq!(end, ServiceEnd::Failed(4));
        assert_eq!(made(&script), ["up workspace", "up alpha"]);
    }

    #[test]
    fn a_failed_workspace_start_runs_no_poll() {
        let (fixture, script) = running(starting(
            vec![up_failing(7), Ok(())],
            vec![env_service("api")],
            vec![],
        ));

        let (end, _) = up(&fixture, &["alpha"], true, LONG);

        assert_eq!(end, ServiceEnd::Failed(7));
        assert_eq!(made(&script), ["up workspace", "up alpha"]);
    }

    #[test]
    fn an_interrupt_noted_by_the_end_of_a_start_outranks_what_the_start_came_to() {
        let docker = RecordingProvider::new(Backend::Docker, declaring(Ok(vec![])));
        let tmux = RecordingProvider::new(Backend::Tmux, declaring(Ok(vec![env_service("api")])));
        let script = Arc::clone(&tmux.script);
        let fixture = Fixture::new(LOOKUP, STATE, Script::default())
            .activating(docker)
            .activating(tmux);
        fixture.interrupts.defer();
        fixture.interrupts.note();

        // Named, so the one dispatch selects nothing and has no later one to see the interrupt.
        let (end, _) = up(&fixture, &["workspace"], false, LONG);

        assert_eq!(end, ServiceEnd::Aborted);
        assert_eq!(made(&script), [""; 0]);
    }

    #[test]
    fn an_interrupt_noted_by_the_end_of_a_wait_outranks_what_the_wait_came_to() {
        let fixture = Fixture::new(LOOKUP, STATE, Script::default());
        fixture.interrupts.defer();
        fixture.interrupts.note();
        let index = ProviderIndex {
            entries: Vec::new(),
        };
        let mut err = Vec::new();

        let end = waited(
            &fixture.ports(&NoLookup),
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &index,
            &owned(&["alpha"]),
            LONG,
        );

        assert_eq!(end, ServiceEnd::Interrupted);
        assert_eq!(err, b"");
    }

    #[test]
    fn without_wait_nothing_is_polled() {
        let (fixture, script) = running(succeeding());

        up(&fixture, &["alpha"], false, LONG);

        assert_eq!(made(&script), ["up workspace", "up alpha"]);
    }

    #[test]
    fn a_wait_polls_the_given_patterns_until_they_are_ready() {
        let (fixture, script) = running(starting(
            vec![Ok(()), Ok(())],
            vec![env_service("api"), workspace_service("vault")],
            vec![
                Ok(alpha_api(Health::Unhealthy)),
                Ok(alpha_api(Health::Healthy)),
            ],
        ));

        let (end, err) = up(&fixture, &["alpha"], true, LONG);

        assert_eq!(end, ServiceEnd::Success);
        assert_eq!(err, "");
        assert_eq!(
            made(&script),
            [
                "up workspace",
                "up alpha",
                "status alpha/*",
                "status alpha/*"
            ]
        );
    }

    #[test]
    fn a_timed_out_wait_names_the_timeout_the_patterns_and_each_service_short() {
        let (fixture, _) = running(starting(
            vec![Ok(()), Ok(())],
            vec![
                env_service("api"),
                env_service("db"),
                workspace_service("vault"),
            ],
            vec![
                Ok(alpha_api(Health::Unhealthy)),
                Ok(alpha_api(Health::Unhealthy)),
            ],
        ));

        let (end, err) = up(&fixture, &["alpha"], true, Duration::from_secs(1));

        assert_eq!(end, ServiceEnd::Failed(1));
        assert_eq!(
            err,
            "error: timed out after 1s waiting for 'alpha' to be ready; unhealthy: alpha/api; \
             absent: alpha/db\n"
        );
    }

    #[test]
    fn a_timed_out_wait_names_a_provider_whose_status_failed() {
        let (fixture, _) = running(starting(
            vec![Ok(()), Ok(())],
            vec![env_service("api")],
            vec![Err(failure())],
        ));

        let (end, err) = up(&fixture, &["alpha"], true, Duration::ZERO);

        assert_eq!(end, ServiceEnd::Failed(1));
        assert_eq!(
            err,
            "error: timed out after 0s waiting for 'alpha' to be ready; absent: alpha/api; \
             status failed: tmux\n"
        );
    }

    #[test]
    fn an_interrupted_wait_ends_as_130_with_no_diagnostic_of_the_wait() {
        let deferred = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&deferred);
        let mut provider = RecordingProvider::new(
            Backend::Tmux,
            starting(
                vec![Ok(()), Ok(())],
                vec![env_service("api")],
                vec![Ok(alpha_api(Health::Unhealthy))],
            ),
        );
        provider.status_hook = Some(Box::new(move |call, _| {
            *seen.lock().expect("seen") = Some(call.interrupts.is_deferred());
            call.interrupts.note();
        }));
        let fixture = Fixture::new(LOOKUP, STATE, Script::default()).activating(provider);

        let (end, err) = up(&fixture, &["alpha"], true, Duration::ZERO);

        assert_eq!(end, ServiceEnd::Interrupted);
        assert_eq!(Termination::from(end).exit_code(), 130);
        assert_eq!(err, "");
        assert_eq!(*deferred.lock().expect("seen"), Some(true));
        assert!(!fixture.interrupts.is_deferred());
    }

    #[test]
    fn an_interrupted_implicit_start_is_aborted_with_no_later_call() {
        let (fixture, script) = running(Script {
            interrupting: true,
            ..starting(vec![Ok(())], vec![env_service("api")], vec![])
        });

        let (end, err) = up(&fixture, &["alpha"], true, LONG);

        assert_eq!(end, ServiceEnd::Aborted);
        assert_eq!(err, "");
        assert_eq!(made(&script), ["up workspace"]);
        assert!(!fixture.interrupts.is_deferred());
    }

    #[test]
    fn an_interrupted_start_writes_its_failures_and_names_no_call_as_unmade() {
        let (fixture, script) = running(Script {
            interrupting: true,
            up: [up_failing(3)].into(),
            ..Script::default()
        });

        let (end, err) = up(&fixture, &["workspace", "alpha"], false, LONG);

        assert_eq!(end, ServiceEnd::Aborted);
        assert_eq!(
            err,
            "error: tmux service provider — alpha: exit 3: code 3\n"
        );
        assert_eq!(made(&script), ["up alpha"]);
    }

    #[test]
    fn a_failed_declared_is_warned_about_once_across_the_starts_and_the_polls() {
        let (fixture, script) = running(Script {
            declared: [Err(failure())].into(),
            ..starting(
                vec![Ok(()), Ok(())],
                vec![],
                vec![Err(failure()), Ok(alpha_api(Health::Healthy))],
            )
        });

        let (end, err) = up(&fixture, &["alpha"], true, LONG);

        assert_eq!(end, ServiceEnd::Success);
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(err.starts_with("warning: "), "{err}");
        assert!(err.contains("tmux"), "{err}");
        assert_eq!(made(&script).len(), 4);
    }

    /// The ending, stdout, and stderr of one `service status` over `fixture`.
    fn run(fixture: &Fixture, patterns: &[&str], json: bool) -> (ServiceEnd, String, String) {
        let mut out = Vec::new();
        let (end, err) = run_to(fixture, patterns, json, &mut out);
        (end, String::from_utf8(out).expect("UTF-8"), err)
    }

    fn run_to(
        fixture: &Fixture,
        patterns: &[&str],
        json: bool,
        out: &mut dyn Write,
    ) -> (ServiceEnd, String) {
        let mut err = Vec::new();
        let end = service_status(
            &fixture.ports(&NoLookup),
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &owned(patterns),
            json,
            out,
        );
        (end, String::from_utf8(err).expect("UTF-8"))
    }

    /// A fixture with docker and tmux active, their `declared` answering `docker` and `tmux`.
    fn declaring_pair(
        docker: Result<Vec<Declared>, ProviderFailure>,
        tmux: Result<Vec<Declared>, ProviderFailure>,
    ) -> Fixture {
        Fixture::new(LOOKUP, STATE, Script::default())
            .activating(RecordingProvider::new(Backend::Docker, declaring(docker)))
            .activating(RecordingProvider::new(Backend::Tmux, declaring(tmux)))
    }

    /// The ending, stdout, and stderr of one `service catalog` over `fixture`.
    fn run_catalog(fixture: &Fixture) -> (ServiceEnd, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let end = service_catalog(
            &fixture.ports(&NoLookup),
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &mut out,
        );
        let text = |bytes| String::from_utf8(bytes).expect("UTF-8");
        (end, text(out), text(err))
    }

    fn listed(out: &str) -> Value {
        serde_json::from_str(out).expect("a JSON document")
    }

    #[test]
    fn the_catalog_lists_the_workspace_names_first_and_each_group_sorted() {
        let fixture = declaring_pair(
            Ok(vec![workspace_service("db"), workspace_service("cache")]),
            Ok(vec![env_service("web"), env_service("api")]),
        );

        let (end, out, err) = run_catalog(&fixture);

        assert_eq!(end, ServiceEnd::Success);
        assert_eq!(
            listed(&out),
            json!({ "services": ["workspace/cache", "workspace/db", "*/api", "*/web"] })
        );
        assert_eq!(err, "");
    }

    #[test]
    fn a_provider_whose_declared_fails_is_left_out_of_the_catalog_with_one_warning() {
        let fixture = declaring_pair(
            Ok(vec![workspace_service("db"), workspace_service("cache")]),
            Err(failure()),
        );

        let (end, out, err) = run_catalog(&fixture);

        assert_eq!(end, ServiceEnd::Success);
        assert_eq!(
            listed(&out),
            json!({ "services": ["workspace/cache", "workspace/db"] })
        );
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(
            err.starts_with("warning: tmux service provider — "),
            "{err}"
        );
    }

    #[test]
    fn the_names_of_several_providers_are_sorted_together_within_a_scope() {
        let fixture = declaring_pair(
            Ok(vec![
                workspace_service("db"),
                workspace_service("queue"),
                env_service("api"),
                env_service("web"),
            ]),
            Ok(vec![
                workspace_service("cache"),
                workspace_service("mail"),
                env_service("jobs"),
                env_service("worker"),
            ]),
        );

        let (_, out, _) = run_catalog(&fixture);

        assert_eq!(
            listed(&out),
            json!({ "services": [
                "workspace/cache",
                "workspace/db",
                "workspace/mail",
                "workspace/queue",
                "*/api",
                "*/jobs",
                "*/web",
                "*/worker",
            ] })
        );
    }

    /// The ending and stderr of one `service catalog` whose stdout refuses every write with `kind`.
    fn catalog_to_failing(kind: io::ErrorKind) -> (ServiceEnd, String) {
        let fixture = declaring_pair(Ok(Vec::new()), Ok(vec![env_service("api")]));
        let mut err = Vec::new();
        let end = service_catalog(
            &fixture.ports(&NoLookup),
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &mut Failing(kind),
        );
        (end, String::from_utf8(err).expect("UTF-8"))
    }

    #[test]
    fn a_catalog_to_a_closed_stdout_is_a_broken_pipe_and_says_nothing() {
        let (end, err) = catalog_to_failing(io::ErrorKind::BrokenPipe);

        assert_eq!(end, ServiceEnd::BrokenPipe);
        assert_eq!(err, "");
    }

    #[test]
    fn a_catalog_that_cannot_be_written_is_refused_with_the_internal_failures_line() {
        let (end, err) = catalog_to_failing(io::ErrorKind::Other);

        assert_eq!(end, ServiceEnd::Refused);
        assert!(err.starts_with("error: "), "{err}");
        assert!(err.contains("the handle refuses the write"), "{err}");
    }

    #[test]
    fn one_active_provider_is_read_for_the_catalog() {
        let fixture = Fixture::new(LOOKUP, STATE, Script::default()).activating(
            RecordingProvider::new(Backend::Tmux, declaring(Ok(vec![env_service("api")]))),
        );

        let (end, out, err) = run_catalog(&fixture);

        assert_eq!(end, ServiceEnd::Success);
        assert_eq!(listed(&out), json!({ "services": ["*/api"] }));
        assert_eq!(err, "");
    }

    #[test]
    fn a_name_two_providers_declare_is_listed_once_with_no_diagnostic() {
        let fixture = declaring_pair(Ok(vec![env_service("api")]), Ok(vec![env_service("api")]));

        let (end, out, err) = run_catalog(&fixture);

        assert_eq!(end, ServiceEnd::Success);
        assert_eq!(listed(&out), json!({ "services": ["*/api"] }));
        assert_eq!(err, "");
    }

    #[test]
    fn the_catalog_calls_no_provider_action() {
        let docker = RecordingProvider::new(
            Backend::Docker,
            declaring(Ok(vec![workspace_service("db")])),
        );
        let tmux = RecordingProvider::new(Backend::Tmux, declaring(Ok(vec![env_service("api")])));
        let scripts = [Arc::clone(&docker.script), Arc::clone(&tmux.script)];
        let fixture = Fixture::new(LOOKUP, STATE, Script::default())
            .activating(docker)
            .activating(tmux);

        let (end, _, _) = run_catalog(&fixture);

        assert_eq!(end, ServiceEnd::Success);
        for script in scripts {
            let script = script.lock().unwrap();
            let actions: Vec<&Recorded> = script
                .calls
                .iter()
                .filter(|call| !matches!(call, Recorded::Backend))
                .collect();
            assert!(
                matches!(actions[..], [Recorded::Declared(_)]),
                "{actions:?}"
            );
        }
    }

    #[test]
    fn a_collection_that_succeeds_writes_the_document_alone() {
        let fixture = active_fixture(vec![(target("alpha"), Ok(one_service("alpha")))]);

        let (end, out, err) = run(&fixture, &["alpha"], true);

        assert_eq!(end, ServiceEnd::Success);
        let written: Value = serde_json::from_str(&out).expect("a JSON document");
        assert_eq!(written, as_json(&one_service("alpha")));
        assert_eq!(err, "");
    }

    #[test]
    fn a_failing_cell_answers_its_code_after_the_document_with_one_diagnostic() {
        let fixture = active_fixture(vec![
            (target("alpha"), Err(failure())),
            (target("beta"), Ok(one_service("beta"))),
        ]);

        let (end, out, err) = run(&fixture, &["alpha", "beta"], false);

        assert_eq!(end, ServiceEnd::Failed(3));
        assert_eq!(out, as_text(&one_service("beta")));
        assert_eq!(
            err,
            "error: tmux service provider — alpha/*: exit 3: it failed\n"
        );
    }

    #[test]
    fn the_first_failure_in_cell_order_gives_the_code_and_each_failure_its_line() {
        let failed = |exit| {
            Err(ProviderFailure {
                exit,
                message: format!("code {exit}"),
            })
        };
        let fixture = active_fixture(vec![
            (target("alpha"), failed(7)),
            (target("beta"), failed(2)),
        ]);

        let (end, _, err) = run(&fixture, &["beta", "alpha"], false);

        assert_eq!(end, ServiceEnd::Failed(7));
        assert_eq!(
            err,
            "error: tmux service provider — alpha/*: exit 7: code 7\n\
             error: tmux service provider — beta/*: exit 2: code 2\n"
        );
    }

    #[test]
    fn a_failure_that_carries_exit_0_still_ends_non_zero() {
        let fixture = active_fixture(vec![(
            target("alpha"),
            Err(ProviderFailure {
                exit: 0,
                message: "it failed".to_owned(),
            }),
        )]);

        let (end, _, _) = run(&fixture, &["alpha"], false);

        assert_eq!(end, ServiceEnd::Failed(1));
    }

    #[test]
    fn a_scope_cell_names_the_scope_and_the_env_error_and_ends_as_1() {
        let mut err = Vec::new();
        let cells = [
            CellOutcome {
                backend: Backend::Tmux,
                target: target("alpha"),
                result: CellResult::Scope(EnvError::UnknownScope {
                    scope: "alpha".to_owned(),
                }),
            },
            CellOutcome {
                backend: Backend::Docker,
                target: target("alpha"),
                result: CellResult::NotMade,
            },
            CellOutcome {
                backend: Backend::Tmux,
                target: target("beta"),
                result: CellResult::Failed(failure()),
            },
        ];

        let end = failed_cells(
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &cells,
        );

        assert_eq!(end, ServiceEnd::Failed(1));
        assert_eq!(
            String::from_utf8(err).expect("UTF-8"),
            "error: scope alpha: unknown scope 'alpha': no env by that name is registered\n\
             error: tmux service provider — beta/*: exit 3: it failed\n"
        );
    }

    #[test]
    fn no_active_provider_is_refused_with_one_diagnostic_naming_each_configuration() {
        let fixture = Fixture::new(LOOKUP, STATE, Script::default());

        let (end, out, err) = run(&fixture, &[], false);

        assert_eq!(end, ServiceEnd::Refused);
        assert_eq!(out, "");
        assert_eq!(err.lines().count(), 1, "{err}");
        for backend in ["docker", "process-compose", "tmux"] {
            let path = format!("/ws/.winter/config/service-{backend}/config.toml");
            assert!(err.contains(&path), "{err}");
        }
    }

    #[test]
    fn a_removed_layout_is_refused_with_one_diagnostic() {
        let mut fixture = Fixture::new(LOOKUP, STATE, Script::default());
        fixture.files = std::mem::take(&mut fixture.files)
            .with("/ws/.winter/config/winter-service-tmux/config.toml", b"");

        let (end, out, err) = run(&fixture, &[], false);

        assert_eq!(end, ServiceEnd::Refused);
        assert_eq!(out, "");
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(err.starts_with("error: "), "{err}");
        for path in [
            "/ws/.winter/config/winter-service-tmux/config.toml",
            "/ws/.winter/config/service-tmux/config.toml",
        ] {
            assert!(err.contains(path), "{err}");
        }
    }

    #[test]
    fn an_interrupted_collection_writes_nothing_and_releases_the_interrupt() {
        let deferred = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&deferred);
        let mut provider = RecordingProvider::new(
            Backend::Tmux,
            Script {
                status: vec![(target("gamma"), Err(failure()))],
                ..Script::default()
            },
        );
        provider.status_hook = Some(Box::new(move |call, _| {
            *seen.lock().expect("seen") = Some(call.interrupts.is_deferred());
            diagnostics::notice(call.diagnostics.err, "warning: said by the provider");
            call.interrupts.note();
        }));
        let fixture = Fixture::new(LOOKUP, STATE, Script::default()).activating(provider);

        // `gamma` has no recorded index, so planning its call warns too.
        let (end, out, err) = run(&fixture, &["gamma"], true);

        assert_eq!(end, ServiceEnd::Interrupted);
        assert_eq!(out, "");
        assert_eq!(err, "");
        assert_eq!(*deferred.lock().expect("seen"), Some(true));
        assert!(!fixture.interrupts.is_deferred());
    }

    #[test]
    fn what_the_collection_writes_reaches_stderr_before_the_failure_lines() {
        let mut provider = RecordingProvider::new(
            Backend::Tmux,
            Script {
                status: vec![(target("gamma"), Err(failure()))],
                ..Script::default()
            },
        );
        provider.status_hook = Some(Box::new(|call, _| {
            diagnostics::notice(call.diagnostics.err, "warning: said by the provider");
        }));
        let fixture = Fixture::new(LOOKUP, STATE, Script::default()).activating(provider);

        let (_, _, err) = run(&fixture, &["gamma"], true);

        let lines: Vec<&str> = err.lines().collect();
        assert_eq!(lines.len(), 3, "{err}");
        assert!(
            lines[0].starts_with("warning: unknown scope 'gamma'"),
            "{err}"
        );
        assert_eq!(lines[1], "warning: said by the provider");
        assert!(
            lines[2].starts_with("error: tmux service provider"),
            "{err}"
        );
    }

    #[test]
    fn each_answer_of_an_entry_is_its_ending() {
        let ending = Termination::from;
        assert!(matches!(ending(ServiceEnd::Success), Termination::Success));
        assert!(matches!(ending(ServiceEnd::Refused), Termination::Reported));
        assert!(matches!(
            ending(ServiceEnd::Failed(3)),
            Termination::Provider(3)
        ));
        assert!(matches!(
            ending(ServiceEnd::Aborted),
            Termination::Aborted { interrupted: true }
        ));
        assert!(matches!(
            ending(ServiceEnd::Interrupted),
            Termination::Interrupted
        ));
        assert!(matches!(
            ending(ServiceEnd::BrokenPipe),
            Termination::BrokenPipe
        ));
    }

    /// A handle whose every write fails with an error of one kind.
    struct Failing(io::ErrorKind);

    impl Write for Failing {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(self.0, "the handle refuses the write"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_closed_stdout_is_a_broken_pipe_and_says_nothing() {
        let fixture = active_fixture(vec![(target("alpha"), Err(failure()))]);

        let (end, err) = run_to(
            &fixture,
            &["alpha"],
            false,
            &mut Failing(io::ErrorKind::BrokenPipe),
        );

        assert_eq!(end, ServiceEnd::BrokenPipe);
        assert_eq!(err, "");
    }

    #[test]
    fn another_failed_write_is_refused_with_the_internal_failures_line() {
        let fixture = active_fixture(vec![(target("alpha"), Ok(one_service("alpha")))]);

        let (end, err) = run_to(
            &fixture,
            &["alpha"],
            false,
            &mut Failing(io::ErrorKind::Other),
        );

        assert_eq!(end, ServiceEnd::Refused);
        assert!(err.starts_with("error: "), "{err}");
        assert!(err.contains("the handle refuses the write"), "{err}");
    }

    #[test]
    fn a_name_two_providers_declare_is_refused_with_one_diagnostic() {
        let declaring = || Script {
            declared: [Ok(vec![env_service("api")])].into(),
            ..Script::default()
        };
        let fixture = Fixture::new(LOOKUP, STATE, Script::default())
            .activating(RecordingProvider::new(Backend::Docker, declaring()))
            .activating(RecordingProvider::new(Backend::Tmux, declaring()));

        let (end, out, err) = run(&fixture, &[], false);

        assert_eq!(end, ServiceEnd::Refused);
        assert_eq!(out, "");
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(
            err.starts_with("error: the service 'api' is declared"),
            "{err}"
        );
    }

    /// A fixture with a tmux provider active, running `script`.
    fn running(script: Script) -> (Fixture, Arc<Mutex<Script>>) {
        let provider = RecordingProvider::new(Backend::Tmux, script);
        let script = Arc::clone(&provider.script);
        let fixture = Fixture::new(LOOKUP, STATE, Script::default()).activating(provider);
        (fixture, script)
    }

    /// The ending and stderr of one `service down` over `fixture`.
    fn down(fixture: &Fixture, patterns: &[&str]) -> (ServiceEnd, String) {
        let mut err = Vec::new();
        let end = service_down(
            &fixture.ports(&NoLookup),
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &owned(patterns),
        );
        (end, String::from_utf8(err).expect("UTF-8"))
    }

    /// The target of each `down` call, in call order.
    fn stopped(script: &Mutex<Script>) -> Vec<String> {
        let script = script.lock().expect("script");
        script
            .calls
            .iter()
            .filter_map(|call| match call {
                Recorded::Down(_, target, _) => Some(shown(target)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_down_that_succeeds_writes_nothing() {
        let (fixture, script) = running(succeeding());

        let (end, err) = down(&fixture, &["alpha"]);

        assert_eq!(end, ServiceEnd::Success);
        assert_eq!(err, "");
        assert_eq!(stopped(&script), ["alpha"]);
    }

    #[test]
    fn every_down_call_is_made_and_each_failure_written_in_cell_order_with_the_firsts_code() {
        let failed = |exit| {
            Err(ProviderFailure {
                exit,
                message: format!("code {exit}"),
            })
        };
        let (fixture, script) = running(Script {
            down: [failed(7), failed(2), Ok(())].into(),
            ..Script::default()
        });

        let (end, err) = down(&fixture, &["workspace", "beta", "alpha"]);

        assert_eq!(end, ServiceEnd::Failed(7));
        assert_eq!(
            err,
            "error: tmux service provider — alpha: exit 7: code 7\n\
             error: tmux service provider — beta: exit 2: code 2\n"
        );
        assert_eq!(stopped(&script), ["alpha", "beta", "workspace"]);
    }

    #[test]
    fn patterns_that_select_no_cell_are_refused_naming_each_with_no_call() {
        let (fixture, script) = running(succeeding());

        let (end, err) = down(&fixture, &["ghost"]);

        assert_eq!(end, ServiceEnd::Refused);
        assert_eq!(err, "error: the patterns select no service: 'ghost'\n");
        assert_eq!(stopped(&script), [""; 0]);
    }

    #[test]
    fn the_no_cell_diagnostic_names_every_pattern() {
        let mut err = Vec::new();

        let end = no_cell(
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &owned(&["ghost", "x/y"]),
        );

        assert_eq!(end, ServiceEnd::Refused);
        assert_eq!(
            String::from_utf8(err).expect("UTF-8"),
            "error: the patterns select no service: 'ghost', 'x/y'\n"
        );
    }

    #[test]
    fn a_glob_never_stops_the_workspace() {
        let (fixture, script) = running(succeeding());

        let (end, _) = down(&fixture, &["*"]);

        assert_eq!(end, ServiceEnd::Success);
        assert_eq!(stopped(&script), ["alpha", "beta"]);
    }

    #[test]
    fn an_env_that_is_only_a_directory_is_stopped_after_one_warning() {
        let (fixture, script) = running(succeeding());

        let (end, err) = down(&fixture, &["gamma"]);

        assert_eq!(end, ServiceEnd::Success);
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(err.starts_with("warning: "), "{err}");
        assert!(err.contains("'gamma'"), "{err}");
        assert_eq!(stopped(&script), ["gamma"]);
    }

    #[test]
    fn an_interrupted_down_is_aborted_after_the_failures_of_the_calls_made() {
        let deferred = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&deferred);
        let mut provider = RecordingProvider::new(
            Backend::Tmux,
            Script {
                down: [Err(failure())].into(),
                ..Script::default()
            },
        );
        provider.down_hook = Some(Box::new(move |call, _| {
            *seen.lock().expect("seen") = Some(call.interrupts.is_deferred());
            call.interrupts.note();
        }));
        let script = Arc::clone(&provider.script);
        let fixture = Fixture::new(LOOKUP, STATE, Script::default()).activating(provider);

        let (end, err) = down(&fixture, &["alpha", "beta"]);

        assert_eq!(end, ServiceEnd::Aborted);
        assert_eq!(
            err,
            "error: tmux service provider — alpha: exit 3: it failed\n"
        );
        assert_eq!(stopped(&script), ["alpha"]);
        assert_eq!(*deferred.lock().expect("seen"), Some(true));
        assert!(!fixture.interrupts.is_deferred());
    }

    #[test]
    fn a_down_over_a_removed_layout_is_refused_with_no_call() {
        let (mut fixture, script) = running(succeeding());
        fixture.files = std::mem::take(&mut fixture.files)
            .with("/ws/.winter/config/winter-service-docker/config.toml", b"");

        let (end, err) = down(&fixture, &["alpha"]);

        assert_eq!(end, ServiceEnd::Refused);
        assert_eq!(err.lines().count(), 1, "{err}");
        for name in ["winter-service-docker", "service-docker"] {
            let path = format!("/ws/.winter/config/{name}/config.toml");
            assert!(err.contains(&path), "{err}");
        }
        assert_eq!(stopped(&script), [""; 0]);
    }

    #[test]
    fn a_down_with_no_active_provider_is_refused_with_one_diagnostic() {
        let fixture = Fixture::new(LOOKUP, STATE, Script::default());

        let (end, err) = down(&fixture, &["alpha"]);

        assert_eq!(end, ServiceEnd::Refused);
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(err.contains("no service provider is active"), "{err}");
    }

    #[test]
    fn a_down_over_a_name_two_providers_declare_is_refused_with_no_call() {
        let declaring = || Script {
            declared: [Ok(vec![env_service("api")])].into(),
            ..succeeding()
        };
        let docker = RecordingProvider::new(Backend::Docker, declaring());
        let tmux = RecordingProvider::new(Backend::Tmux, declaring());
        let scripts = [Arc::clone(&docker.script), Arc::clone(&tmux.script)];
        let fixture = Fixture::new(LOOKUP, STATE, Script::default())
            .activating(docker)
            .activating(tmux);

        let (end, err) = down(&fixture, &["alpha"]);

        assert_eq!(end, ServiceEnd::Refused);
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(
            err.starts_with("error: the service 'api' is declared"),
            "{err}"
        );
        for script in &scripts {
            assert_eq!(stopped(script), [""; 0]);
        }
    }

    /// The example document of the provider contract.
    fn example() -> StatusDocument {
        StatusDocument {
            envs: vec![EnvStatus {
                env: "alpha".to_owned(),
                session: Some("winter-alpha".to_owned()),
                port_base: Some(4020),
                services: vec![ServiceStatus {
                    name: "api".to_owned(),
                    state: State::Running,
                    health: Health::Healthy,
                    ports: vec![4021],
                    handle: Some("winter-alpha:api".to_owned()),
                    log_path: Some(PathBuf::from("/abs/api.log").display().to_string()),
                    since: Some("2026-01-01T00:00:00Z".to_owned()),
                }],
            }],
        }
    }

    #[test]
    fn the_json_of_the_example_document_is_that_document() {
        let expected: Value = serde_json::from_str(
            r#"{"envs": [{"env": "alpha", "session": "winter-alpha", "port_base": 4020,
                "services": [{"name": "api", "state": "running", "health": "healthy", "ports": [4021],
                "handle": "winter-alpha:api", "log_path": "/abs/api.log",
                "since": "2026-01-01T00:00:00Z"}]}]}"#,
        )
        .expect("JSON");

        assert_eq!(as_json(&example()), expected);
    }

    #[test]
    fn a_service_with_nothing_known_renders_empty_ports_and_nulls() {
        let document = one_service("alpha");

        assert_eq!(
            as_json(&document),
            json!({"envs": [{"env": "alpha", "session": null, "port_base": null, "services": [{
                "name": "api", "state": "unknown", "health": "unknown", "ports": [],
                "handle": null, "log_path": null, "since": null,
            }]}]})
        );
    }

    #[test]
    fn every_state_and_health_is_its_lowercase_name() {
        assert_eq!(
            [State::Running, State::Stopped, State::Unknown].map(state),
            ["running", "stopped", "unknown"]
        );
        assert_eq!(
            [Health::Healthy, Health::Unhealthy, Health::Unknown].map(health),
            ["healthy", "unhealthy", "unknown"]
        );
    }

    #[test]
    fn the_text_of_two_envs_is_two_headers_and_tables_with_a_blank_line_between() {
        let mut document = example();
        let mut second = one_service("beta").envs.remove(0);
        second.services[0].ports = Vec::new();
        let mut stopped = bare_service("database");
        stopped.state = State::Stopped;
        stopped.ports = vec![5432, 5433];
        second.services.push(stopped);
        document.envs.push(second);

        assert_eq!(
            as_text(&document),
            "alpha  session=winter-alpha  port_base=4020\n\
             SERVICE  STATE    HEALTH   PORTS  SINCE                 HANDLE\n\
             api      running  healthy  4021   2026-01-01T00:00:00Z  winter-alpha:api\n\
             \n\
             beta  session=-  port_base=-\n\
             SERVICE   STATE    HEALTH   PORTS       SINCE  HANDLE\n\
             api       unknown  unknown  -           -      -\n\
             database  stopped  unknown  5432, 5433  -      -\n"
        );
    }

    #[test]
    fn an_empty_document_is_no_services() {
        assert_eq!(
            as_text(&StatusDocument { envs: Vec::new() }),
            "no services\n"
        );
        assert_eq!(
            as_json(&StatusDocument { envs: Vec::new() }),
            json!({"envs": []})
        );
    }
}
