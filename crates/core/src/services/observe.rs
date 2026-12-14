//! Collecting `status` from the service providers: which cells the patterns select, the concurrent calls,
//! and the one document their answers make; and the wait that polls it until the selected services are ready.

use std::collections::BTreeSet;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::ProviderIndex;
use super::dispatch::{
    CellOutcome, CellResult, DispatchError, DispatchPorts, PatternParts, PerDispatch,
    declared_scope, scope_launch, selected_scopes, takes_part, targets,
};
use super::provider::{
    Backend, Health, ProviderFailure, ServiceProvider, State, StatusDocument, Target,
};
use crate::diagnostics::{self, Diagnostics};
use crate::logging::Log;
use crate::pattern_match::fnmatchcase;
use crate::scope_env::{Consumer, LaunchEnvironment, WORKSPACE_SCOPE};
use crate::state_registry;

/// The most `status` calls running at once.
const AT_ONCE: usize = 8;

/// The service filter of a call for every service of its scope.
const EVERY_SERVICE: &str = "*";

/// How long [`await_ready`] waits between one poll and the next.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// What [`collect_status`] came to.
#[derive(Debug)]
pub enum Collected {
    /// No provider is active.
    NoProvider,
    Ran {
        /// The answers of the calls, merged and narrowed to the patterns; a failed call adds nothing.
        document: StatusDocument,
        /// Every status call, in cell order, made or not.
        cells: Vec<CellOutcome>,
        /// Whether an interrupt was pending when the calls had returned; none was started after it.
        interrupted: bool,
    },
}

/// What [`await_ready`] asks of every selected service, beside that the document lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadyRule {
    /// Its health is not `unhealthy`.
    Health,
    /// Its health is not `unhealthy`, and its state is `running`.
    RunningAndHealth,
}

/// What [`await_ready`] came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    /// No provider is active.
    NoProvider,
    /// A poll passed the rule.
    Ready,
    /// No poll passed in time. The lists are of the last poll, each service as `<env>/<service>`.
    TimedOut {
        timeout: Duration,
        unhealthy: Vec<String>,
        /// Empty under [`ReadyRule::Health`].
        not_running: Vec<String>,
        /// The selected services the document does not list.
        absent: Vec<String>,
        /// The providers with a status call that did not succeed, in provider order.
        failed_status: Vec<Backend>,
    },
    /// An interrupt was pending after a poll, or after the wait for the next.
    Interrupted,
}

/// A service the patterns select from what the providers declare.
#[derive(PartialEq, Eq)]
struct Selected {
    scope: String,
    service: String,
}

/// What kept one poll from passing; all empty when it passed.
#[derive(Default)]
struct Shortfall {
    unhealthy: Vec<String>,
    not_running: Vec<String>,
    absent: Vec<String>,
    failed_status: Vec<Backend>,
}

/// One status call, before it is made.
struct Cell<'p> {
    provider: &'p dyn ServiceProvider,
    target: Target,
    /// Whether the call asks for more than the patterns name, so its answer is narrowed to them.
    narrow: bool,
    /// `Err` holds what the cell comes to when its call cannot be made.
    launch: Result<LaunchEnvironment, CellResult>,
}

/// What one call returned, and what it wrote to its diagnostics.
struct Answer {
    result: Result<StatusDocument, ProviderFailure>,
    written: Vec<u8>,
}

/// Calls `status` on the providers of `index` for each scope `patterns` select, and merges what they answer.
///
/// The patterns, the scopes they select, and the providers each scope is routed to are those of
/// [`dispatch_with`](super::dispatch::dispatch_with) for a `down`, except that no pattern selects every scope.
/// A provider gets one call for a scope: for the service the patterns name, when they name exactly one, and
/// else for every service of the scope, whose answer is then narrowed to the patterns when they name several.
/// An env of a narrowed answer that no provider is left with a service for is not in the document.
///
/// At most eight calls run at once, each on a thread of its own scope that is joined before this returns.
/// What the calls write is written to `diagnostics` after all have returned, each call's lines together, in
/// cell order. Every call is made whatever the others returned, except that none is started while an interrupt
/// is pending. This itself writes only the warnings of the variables of a scope; the failure of a call is the
/// caller's to report.
///
/// A name two providers declare is [`DispatchError::Collision`], answered before any call. With no provider in
/// `index`, nothing is read. Nothing is written to stdout.
///
/// Precondition: `index` is the one of the active providers of `ports`.
pub fn collect_status(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    index: &ProviderIndex<'_>,
    patterns: &[String],
) -> Result<Collected, DispatchError> {
    collect_with(ports, diagnostics, index, patterns, |_, _, _| {})
}

/// Observe each provider's answer before the CLI merge discards its origin.
pub(crate) fn collect_with(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    index: &ProviderIndex<'_>,
    patterns: &[String],
    mut observe: impl FnMut(Backend, &LaunchEnvironment, &StatusDocument),
) -> Result<Collected, DispatchError> {
    if index.entries.is_empty() {
        return Ok(Collected::NoProvider);
    }
    let registry = state_registry::read_in_order(ports.files, &ports.workspace.root)?;
    if let Some(refusal) = index.collision() {
        return Err(refusal);
    }
    let patterns = parts(patterns);
    let planned = plan(ports, diagnostics, index, &patterns, &registry)?;
    let answers = call(ports, diagnostics.log, &planned);

    let mut document = StatusDocument { envs: Vec::new() };
    let mut cells = Vec::with_capacity(planned.len());
    let mut narrowed = BTreeSet::new();
    for (cell, answer) in planned.into_iter().zip(answers) {
        let result = match (cell.launch, answer) {
            (Err(unmade), _) => unmade,
            // An interrupt was pending before the call was started.
            (Ok(_), None) => CellResult::NotMade,
            (Ok(launch), Some(answer)) => {
                diagnostics::replay(diagnostics.err, &answer.written);
                match answer.result {
                    Ok(mut answered) => {
                        if cell.narrow {
                            narrow(&mut answered, &patterns);
                            narrowed.extend(answered.envs.iter().map(|env| env.env.clone()));
                        }
                        observe(cell.provider.backend(), &launch, &answered);
                        merge(&mut document, answered);
                        CellResult::Ok
                    }
                    Err(failure) => CellResult::Failed(failure),
                }
            }
        };
        cells.push(CellOutcome {
            backend: cell.provider.backend(),
            target: cell.target,
            result,
        });
    }
    // Judged after the merge, so that an env one provider is left with nothing for still gives its session and
    // port base to the services of another.
    document
        .envs
        .retain(|env| !env.services.is_empty() || !narrowed.contains(&env.env));
    Ok(Collected::Ran {
        document,
        cells,
        interrupted: ports.interrupts.pending(),
    })
}

/// Polls [`collect_status`] until a poll passes `rule`, or `timeout` has elapsed since the first poll began;
/// at least one poll runs, and one second passes between a poll and the next.
///
/// The selected services are those the declarations of `index` name that `patterns` select, each half of a
/// pattern matched on its own, however many providers are active; no pattern selects every one. A poll passes
/// when every status call succeeded, the document lists every selected service, and none of them falls short
/// of `rule`. An entry of `index` whose declarations are unread or failed selects nothing; no poll reads them
/// again.
///
/// An interrupt pending after a poll or a wait is [`Readiness::Interrupted`], and no later poll is made. The
/// time is that of the host of `ports`. Each poll writes what [`collect_status`] writes; the shortfall of a
/// wait is the caller's to report. Errors are those of [`collect_status`].
///
/// Precondition: `index` is the one of the active providers of `ports`, read with
/// [`ReadDeclared::Always`](super::ReadDeclared::Always): an unread entry selects nothing, so a successful
/// status of its services would pass with none of them looked at.
pub fn await_ready(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    index: &ProviderIndex<'_>,
    patterns: &[String],
    rule: ReadyRule,
    timeout: Duration,
) -> Result<Readiness, DispatchError> {
    if index.entries.is_empty() {
        return Ok(Readiness::NoProvider);
    }
    let selected = selected_services(ports, index, &parts(patterns))?;
    let began = ports.host.monotonic();
    loop {
        let Collected::Ran {
            document, cells, ..
        } = collect_status(ports, diagnostics, index, patterns)?
        else {
            return Ok(Readiness::NoProvider);
        };
        if ports.interrupts.pending() {
            return Ok(Readiness::Interrupted);
        }
        let Shortfall {
            unhealthy,
            not_running,
            absent,
            failed_status,
        } = shortfall(&selected, &document, &cells, rule);
        if unhealthy.is_empty()
            && not_running.is_empty()
            && absent.is_empty()
            && failed_status.is_empty()
        {
            return Ok(Readiness::Ready);
        }
        if ports.host.monotonic().saturating_sub(began) >= timeout {
            return Ok(Readiness::TimedOut {
                timeout,
                unhealthy,
                not_running,
                absent,
                failed_status,
            });
        }
        ports.host.sleep(POLL_INTERVAL);
        if ports.interrupts.pending() {
            return Ok(Readiness::Interrupted);
        }
    }
}

/// `patterns` split into their halves; none stands for every service of every scope.
fn parts(patterns: &[String]) -> Vec<PatternParts<'_>> {
    if patterns.is_empty() {
        // A glob never matches the workspace, so it is named beside the glob.
        [EVERY_SERVICE, WORKSPACE_SCOPE]
            .map(PatternParts::of)
            .into()
    } else {
        patterns.iter().map(|p| PatternParts::of(p)).collect()
    }
}

/// Whether some pattern names the service `service` of the scope `scope`, each half matched on its own.
fn named(patterns: &[PatternParts<'_>], scope: &str, service: &str) -> bool {
    patterns.iter().any(|pattern| {
        pattern.matches(scope)
            && pattern
                .service
                .is_none_or(|glob| fnmatchcase(service, glob))
    })
}

/// The declared services of `index` that `patterns` name in the scopes they select, each once, in scope order.
fn selected_services(
    ports: &DispatchPorts<'_>,
    index: &ProviderIndex<'_>,
    patterns: &[PatternParts<'_>],
) -> Result<Vec<Selected>, DispatchError> {
    let registry = state_registry::read_in_order(ports.files, &ports.workspace.root)?;
    let mut selected = Vec::new();
    for scope in selected_scopes(ports, &registry, patterns)? {
        let kind = declared_scope(&scope);
        let declared = index
            .entries
            .iter()
            .filter_map(|entry| entry.declared.as_ref()?.as_ref().ok())
            .flatten();
        for service in declared {
            if service.scope != kind || !named(patterns, &scope, &service.name) {
                continue;
            }
            let held = Selected {
                scope: scope.clone(),
                service: service.name.clone(),
            };
            if !selected.contains(&held) {
                selected.push(held);
            }
        }
    }
    Ok(selected)
}

/// How the poll that answered `document` and `cells` falls short of `rule` for the `selected` services.
fn shortfall(
    selected: &[Selected],
    document: &StatusDocument,
    cells: &[CellOutcome],
    rule: ReadyRule,
) -> Shortfall {
    let failed: BTreeSet<Backend> = cells
        .iter()
        .filter(|cell| !matches!(cell.result, CellResult::Ok))
        .map(|cell| cell.backend)
        .collect();
    let mut short = Shortfall {
        failed_status: failed.into_iter().collect(),
        ..Shortfall::default()
    };
    for Selected { scope, service } in selected {
        // A document may list a service more than once, and every listing has to pass.
        let listed: Vec<_> = document
            .envs
            .iter()
            .filter(|env| env.env == *scope)
            .flat_map(|env| &env.services)
            .filter(|status| status.name == *service)
            .collect();
        let shown = || format!("{scope}/{service}");
        if listed.is_empty() {
            short.absent.push(shown());
            continue;
        }
        if listed
            .iter()
            .any(|status| status.health == Health::Unhealthy)
        {
            short.unhealthy.push(shown());
        }
        if rule == ReadyRule::RunningAndHealth
            && listed.iter().any(|status| status.state != State::Running)
        {
            short.not_running.push(shown());
        }
    }
    short
}

/// The cells `patterns` select, in cell order, with the variables of each scope computed once.
fn plan<'p>(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    index: &ProviderIndex<'p>,
    patterns: &[PatternParts<'_>],
    registry: &[(String, i64)],
) -> Result<Vec<Cell<'p>>, DispatchError> {
    let mut scopes = PerDispatch::new(registry.iter().cloned().collect());
    let sole = index.entries.len() == 1;
    let mut cells = Vec::new();
    for scope in selected_scopes(ports, registry, patterns)? {
        // Asked for once per scope: every ask of an unrecorded env warns again.
        let mut computed = None;
        let mut refused = false;
        for entry in &index.entries {
            if !sole && !takes_part(entry, &scope, patterns, Consumer::Observe) {
                continue;
            }
            let launch = match computed.get_or_insert_with(|| {
                scope_launch(ports, diagnostics, &mut scopes, &scope, Consumer::Observe)
            }) {
                Ok(env) => Ok(env.clone()),
                Err(_) if refused => Err(CellResult::NotMade),
                Err(error) => {
                    refused = true;
                    Err(CellResult::Scope(error.clone()))
                }
            };
            let (target, narrow) = status_target(&scope, patterns);
            cells.push(Cell {
                provider: entry.provider,
                target,
                narrow,
                launch,
            });
        }
    }
    Ok(cells)
}

/// The target of the one status call for the selected scope named `scope`, and whether its answer is narrowed.
fn status_target(scope: &str, patterns: &[PatternParts<'_>]) -> (Target, bool) {
    let filters = targets(scope, patterns);
    let (service, narrow) = match filters.as_slice() {
        [only] => (only.service.as_deref().unwrap_or(EVERY_SERVICE), false),
        _ => (EVERY_SERVICE, true),
    };
    let target = Target {
        scope: scope.to_owned(),
        service: Some(service.to_owned()),
    };
    (target, narrow)
}

/// Makes the calls of `cells`, at most [`AT_ONCE`] at once, and answers one entry for each cell, in order:
/// `None` where no call was made.
fn call(ports: &DispatchPorts<'_>, log: Log, cells: &[Cell<'_>]) -> Vec<Option<Answer>> {
    let answers: Vec<OnceLock<Answer>> = cells.iter().map(|_| OnceLock::new()).collect();
    let callable: Vec<_> = cells
        .iter()
        .zip(&answers)
        .filter_map(|(cell, answer)| Some((cell, cell.launch.as_ref().ok()?, answer)))
        .collect();
    let next = AtomicUsize::new(0);
    let work = || {
        while !ports.interrupts.pending() {
            let Some(&(cell, env, answer)) = callable.get(next.fetch_add(1, Ordering::SeqCst))
            else {
                break;
            };
            let mut written = Vec::new();
            let result = cell.provider.status(
                &mut ports.invocation(&mut Diagnostics {
                    err: &mut written,
                    log,
                }),
                &cell.target,
                env,
            );
            // Each index is taken once, so the slot is empty.
            let _ = answer.set(Answer { result, written });
        }
    };
    std::thread::scope(|threads| {
        for _ in 0..callable.len().min(AT_ONCE) {
            threads.spawn(work);
        }
    });
    answers.into_iter().map(OnceLock::into_inner).collect()
}

/// Drops the services of `document` that no pattern names, each half of a pattern matched on its own.
fn narrow(document: &mut StatusDocument, patterns: &[PatternParts<'_>]) {
    for env in &mut document.envs {
        let scope = &env.env;
        env.services
            .retain(|service| named(patterns, scope, &service.name));
    }
}

/// Adds `answered` to `document`: an env already held takes the services after its own, and the session and
/// port base it still lacks.
fn merge(document: &mut StatusDocument, answered: StatusDocument) {
    for env in answered.envs {
        match document.envs.iter_mut().find(|held| held.env == env.env) {
            Some(held) => {
                held.session = held.session.take().or(env.session);
                held.port_base = held.port_base.or(env.port_base);
                held.services.extend(env.services);
            }
            None => document.envs.push(env),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::super::host::ProviderHost;
    use super::super::provider::{Declared, EnvStatus, ServiceStatus};
    use super::super::testing::{
        CallHook, Fixture, Gate, LOOKUP, Lookup, Pair, Recorded, STATE, Script, declaring,
        env_service, failure, owned, shown, workspace_service,
    };
    use super::super::{IndexEntry, ProviderIndex};
    use super::*;
    use crate::logging::Level;
    use crate::process::Interrupts;
    use crate::programs::RunPrograms;
    use crate::termination::EnvError;

    /// Twelve recorded envs, so a status of every env has more cells than may run at once.
    const TWELVE: &str = "[env_index]\ne01 = 1\ne02 = 2\ne03 = 3\ne04 = 4\ne05 = 5\ne06 = 6\n\
        e07 = 7\ne08 = 8\ne09 = 9\ne10 = 10\ne11 = 11\ne12 = 12\n";

    fn parsed(target: &str) -> Target {
        let (scope, service) = target.split_once('/').expect("a scope and a service");
        Target {
            scope: scope.to_owned(),
            service: Some(service.to_owned()),
        }
    }

    fn nothing() -> StatusDocument {
        StatusDocument { envs: Vec::new() }
    }

    /// A script whose `status` call for each of `targets` answers an empty document.
    fn answering(targets: &[&str]) -> Script {
        Script {
            status: targets
                .iter()
                .map(|target| (parsed(target), Ok(nothing())))
                .collect(),
            ..Script::default()
        }
    }

    fn env_status(
        env: &str,
        session: Option<&str>,
        port_base: Option<i64>,
        services: &[&str],
    ) -> EnvStatus {
        EnvStatus {
            ownership: Default::default(),
            env: env.to_owned(),
            session: session.map(str::to_owned),
            port_base,
            services: services
                .iter()
                .map(|&name| ServiceStatus {
                    runtime_id: None,
                    name: name.to_owned(),
                    state: State::Running,
                    health: Health::Unknown,
                    ports: Vec::new(),
                    handle: None,
                    log_path: None,
                    since: None,
                })
                .collect(),
        }
    }

    fn document(envs: Vec<EnvStatus>) -> StatusDocument {
        StatusDocument { envs }
    }

    /// The answer of [`collect_status`], and what it wrote to stderr.
    fn collect(
        fixture: &Fixture,
        index: &ProviderIndex<'_>,
        programs: &dyn RunPrograms,
        patterns: &[&str],
    ) -> (Result<Collected, DispatchError>, String) {
        let mut err = Vec::new();
        let answer = collect_status(
            &fixture.ports(programs),
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            index,
            &owned(patterns),
        );
        (answer, String::from_utf8(err).expect("UTF-8"))
    }

    fn ran(answer: Result<Collected, DispatchError>) -> (StatusDocument, Vec<CellOutcome>, bool) {
        match answer.expect("a collection") {
            Collected::Ran {
                document,
                cells,
                interrupted,
            } => (document, cells, interrupted),
            Collected::NoProvider => panic!("no provider"),
        }
    }

    /// The provider, target, and kind of result of each cell.
    fn outcomes(cells: &[CellOutcome]) -> Vec<(Backend, String, &'static str)> {
        cells
            .iter()
            .map(|cell| {
                let result = match &cell.result {
                    CellResult::Ok => "ok",
                    CellResult::Failed(_) => "failed",
                    CellResult::Scope(_) => "scope",
                    CellResult::NotMade => "not made",
                };
                (cell.backend, shown(&cell.target), result)
            })
            .collect()
    }

    fn tmux(targets: &[&str]) -> Vec<(Backend, String, &'static str)> {
        targets
            .iter()
            .map(|&target| (Backend::Tmux, target.to_owned(), "ok"))
            .collect()
    }

    /// The target of each `status` call, sorted: concurrent calls arrive in no order.
    fn status_calls(script: &Mutex<Script>) -> Vec<String> {
        let script = script.lock().unwrap();
        let mut targets: Vec<String> = script
            .calls
            .iter()
            .filter_map(|call| match call {
                Recorded::Status(_, target, _) => Some(shown(target)),
                _ => None,
            })
            .collect();
        targets.sort();
        targets
    }

    #[test]
    fn no_pattern_is_every_service_of_every_env_and_the_workspace() {
        let all = ["alpha/*", "beta/*", "workspace/*"];
        let fixture = Fixture::new(LOOKUP, STATE, answering(&all));

        let (answer, err) = collect(&fixture, &fixture.index(), &Lookup::default(), &[]);

        let (_, cells, interrupted) = ran(answer);
        assert_eq!(outcomes(&cells), tmux(&all));
        assert_eq!(status_calls(&fixture.script), all);
        assert!(!interrupted);
        assert_eq!(err, "");
    }

    #[test]
    fn no_pattern_reaches_each_of_several_providers_for_the_kinds_it_declares() {
        let pair = Pair::new(
            Script {
                status: vec![(parsed("workspace/*"), Ok(nothing()))],
                ..declaring(Ok(vec![workspace_service("db")]))
            },
            Script {
                status: vec![
                    (parsed("alpha/*"), Ok(nothing())),
                    (parsed("beta/*"), Ok(nothing())),
                ],
                ..declaring(Ok(vec![env_service("api")]))
            },
        );

        let (answer, _) = collect(&pair.tmux, &pair.index().0, &Lookup::default(), &[]);

        assert_eq!(
            outcomes(&ran(answer).1),
            [
                (Backend::Tmux, "alpha/*".to_owned(), "ok"),
                (Backend::Tmux, "beta/*".to_owned(), "ok"),
                (Backend::Docker, "workspace/*".to_owned(), "ok"),
            ]
        );
    }

    #[test]
    fn one_filter_is_the_service_of_the_call_and_its_answer_is_not_narrowed() {
        let answered = document(vec![env_status(
            "alpha",
            None,
            None,
            &["api", "api-worker"],
        )]);
        let script = Script {
            status: vec![(parsed("alpha/api"), Ok(answered.clone()))],
            ..Script::default()
        };
        let fixture = Fixture::new(LOOKUP, STATE, script);

        let (answer, _) = collect(
            &fixture,
            &fixture.index(),
            &Lookup::default(),
            &["alpha/api"],
        );

        let (collected, cells, _) = ran(answer);
        assert_eq!(outcomes(&cells), tmux(&["alpha/api"]));
        assert_eq!(collected, answered);
    }

    #[test]
    fn several_filters_are_one_call_for_every_service_narrowed_to_the_patterns() {
        let script = Script {
            status: vec![(
                parsed("alpha/*"),
                Ok(document(vec![env_status(
                    "alpha",
                    None,
                    None,
                    &["api", "web", "db"],
                )])),
            )],
            ..Script::default()
        };
        let fixture = Fixture::new(LOOKUP, STATE, script);

        let (answer, _) = collect(
            &fixture,
            &fixture.index(),
            &Lookup::default(),
            &["alpha/api", "alpha/db"],
        );

        let (collected, cells, _) = ran(answer);
        assert_eq!(outcomes(&cells), tmux(&["alpha/*"]));
        assert_eq!(status_calls(&fixture.script), ["alpha/*"]);
        assert_eq!(
            collected,
            document(vec![env_status("alpha", None, None, &["api", "db"])])
        );
    }

    #[test]
    fn narrowing_matches_each_half_of_a_pattern_and_no_glob_matches_the_workspace() {
        let script = Script {
            status: vec![
                (parsed("alpha/api"), Ok(nothing())),
                (
                    parsed("workspace/*"),
                    Ok(document(vec![env_status(
                        "workspace",
                        None,
                        None,
                        &["api", "db", "web", "cache"],
                    )])),
                ),
            ],
            ..Script::default()
        };
        let fixture = Fixture::new(LOOKUP, STATE, script);

        let (answer, _) = collect(
            &fixture,
            &fixture.index(),
            &Lookup::default(),
            &["a*/api", "workspace/d?", "workspace/web"],
        );

        assert_eq!(
            ran(answer).0,
            document(vec![env_status("workspace", None, None, &["db", "web"])])
        );
    }

    #[test]
    fn an_env_the_narrowing_leaves_with_no_service_is_not_in_the_document() {
        let script = Script {
            status: vec![
                (
                    parsed("alpha/*"),
                    Ok(document(vec![env_status("alpha", None, None, &["web"])])),
                ),
                (
                    parsed("beta/api"),
                    Ok(document(vec![env_status("beta", None, None, &[])])),
                ),
            ],
            ..Script::default()
        };
        let fixture = Fixture::new(LOOKUP, STATE, script);

        let (answer, _) = collect(
            &fixture,
            &fixture.index(),
            &Lookup::default(),
            &["alpha/api", "alpha/db", "beta/api"],
        );

        // The answer for `beta` is not narrowed, so it stands as given.
        assert_eq!(
            ran(answer).0,
            document(vec![env_status("beta", None, None, &[])])
        );
    }

    #[test]
    fn a_provider_the_narrowing_leaves_with_nothing_still_gives_its_session_and_port_base() {
        let docker = document(vec![env_status(
            "alpha",
            Some("winter-alpha"),
            Some(2),
            &["cache"],
        )]);
        let tmux = document(vec![env_status("alpha", None, None, &["api"])]);
        let pair = Pair::new(
            Script {
                status: vec![(parsed("alpha/*"), Ok(docker))],
                ..declaring(Ok(vec![env_service("api")]))
            },
            Script {
                status: vec![(parsed("alpha/*"), Ok(tmux))],
                ..declaring(Ok(vec![env_service("db")]))
            },
        );

        let (answer, _) = collect(
            &pair.tmux,
            &pair.index().0,
            &Lookup::default(),
            &["alpha/api", "alpha/db"],
        );

        assert_eq!(
            ran(answer).0,
            document(vec![env_status(
                "alpha",
                Some("winter-alpha"),
                Some(2),
                &["api"],
            )])
        );
    }

    #[test]
    fn the_documents_of_a_scope_are_merged_in_cell_order() {
        let docker = document(vec![env_status("alpha", None, Some(1), &["db", "api"])]);
        let tmux = document(vec![env_status(
            "alpha",
            Some("winter-alpha"),
            Some(2),
            &["api"],
        )]);
        let pair = Pair::new(
            Script {
                status: vec![(parsed("alpha/*"), Ok(docker))],
                ..declaring(Ok(vec![env_service("db")]))
            },
            Script {
                status: vec![(parsed("alpha/*"), Ok(tmux))],
                ..declaring(Ok(vec![env_service("api")]))
            },
        );

        let (answer, _) = collect(&pair.tmux, &pair.index().0, &Lookup::default(), &["alpha"]);

        assert_eq!(
            ran(answer).0,
            document(vec![env_status(
                "alpha",
                Some("winter-alpha"),
                Some(1),
                &["db", "api", "api"],
            )])
        );
    }

    #[test]
    fn a_failed_call_adds_nothing_and_every_other_call_is_made() {
        let answered = document(vec![env_status("beta", None, None, &["api"])]);
        let script = Script {
            status: vec![
                (parsed("alpha/*"), Err(failure())),
                (parsed("beta/*"), Ok(answered.clone())),
            ],
            ..Script::default()
        };
        let fixture = Fixture::new(LOOKUP, STATE, script);

        let (answer, err) = collect(
            &fixture,
            &fixture.index(),
            &Lookup::default(),
            &["alpha", "beta"],
        );

        let (collected, cells, _) = ran(answer);
        assert_eq!(collected, answered);
        assert!(
            matches!(&cells[0].result, CellResult::Failed(failed) if *failed == failure()),
            "{cells:?}"
        );
        assert!(matches!(cells[1].result, CellResult::Ok), "{cells:?}");
        assert_eq!(err, "");
    }

    /// How long a call is held for one past the bound to arrive.
    const GRACE: Duration = Duration::from_millis(100);

    /// How many calls have been entered, are running, and may return.
    #[derive(Default)]
    struct Flight {
        entered: usize,
        running: usize,
        most: usize,
        permits: usize,
    }

    #[test]
    fn at_most_eight_calls_run_at_once_and_every_cell_is_called() {
        let targets: Vec<String> = (1..=12).map(|n| format!("e{n:02}/*")).collect();
        let targets: Vec<&str> = targets.iter().map(String::as_str).collect();
        let mut fixture = Fixture::new(LOOKUP, TWELVE, answering(&targets));
        let flight = Arc::new(Gate::<Flight>::default());
        let hooked = Arc::clone(&flight);
        let hook: CallHook = Box::new(move |_, _| {
            hooked.change(|flight| {
                flight.entered += 1;
                flight.running += 1;
                flight.most = flight.most.max(flight.running);
            });
            let mut flight = hooked.wait_until(|flight| flight.permits > 0);
            flight.permits -= 1;
            flight.running -= 1;
        });
        fixture.provider.status_hook = Some(hook);

        let answer = std::thread::scope(|threads| {
            threads.spawn(|| {
                for released in 0..12 {
                    let started = 12.min(AT_ONCE + released);
                    drop(flight.wait_until(|flight| flight.entered >= started));
                    if released == 0 {
                        flight.linger(GRACE, |flight| flight.entered > AT_ONCE);
                    }
                    flight.change(|flight| flight.permits += 1);
                }
            });
            collect(&fixture, &fixture.index(), &Lookup::default(), &["e*"]).0
        });

        assert_eq!(outcomes(&ran(answer).1), tmux(&targets));
        assert_eq!(status_calls(&fixture.script), targets);
        assert_eq!(flight.read().most, 8);
    }

    #[test]
    fn the_lines_of_each_call_stay_together_in_cell_order() {
        let all = ["alpha/*", "beta/*", "workspace/*"];
        let mut fixture = Fixture::new(LOOKUP, STATE, answering(&all));
        let log = Log {
            threshold: Level::Debug,
            switched: true,
        };
        // The calls finish last cell first.
        let turn = Gate::<usize>::default();
        fixture.provider.status_hook = Some(Box::new(move |call, target| {
            assert_eq!(call.diagnostics.log, log);
            let rank = match target.scope.as_str() {
                "workspace" => 0,
                "beta" => 1,
                _ => 2,
            };
            diagnostics::notice(call.diagnostics.err, &format!("{} starts", target.scope));
            drop(turn.wait_until(|finished| *finished >= rank));
            diagnostics::notice(call.diagnostics.err, &format!("{} ends", target.scope));
            turn.change(|finished| *finished += 1);
        }));
        let mut err = Vec::new();

        let answer = collect_status(
            &fixture.ports(&Lookup::default()),
            &mut Diagnostics { err: &mut err, log },
            &fixture.index(),
            &[],
        );

        answer.expect("a collection");
        assert_eq!(
            String::from_utf8(err).expect("UTF-8"),
            "alpha starts\nalpha ends\nbeta starts\nbeta ends\nworkspace starts\nworkspace ends\n"
        );
    }

    #[test]
    fn no_call_is_started_once_an_interrupt_is_pending() {
        let targets: Vec<String> = (1..=12).map(|n| format!("e{n:02}/*")).collect();
        let targets: Vec<&str> = targets.iter().map(String::as_str).collect();
        let mut fixture = Fixture::new(LOOKUP, TWELVE, answering(&targets));
        // Entered, then noted.
        let calls = Gate::<(usize, usize)>::default();
        fixture.provider.status_hook = Some(Box::new(move |call, _| {
            // Every one of the first eight is running before the interrupt, and none returns before it.
            calls.change(|calls| calls.0 += 1);
            drop(calls.wait_until(|calls| calls.0 >= AT_ONCE));
            call.interrupts.note();
            calls.change(|calls| calls.1 += 1);
            drop(calls.wait_until(|calls| calls.1 >= AT_ONCE));
        }));

        let (answer, _) = collect(&fixture, &fixture.index(), &Lookup::default(), &["e*"]);

        let (_, cells, interrupted) = ran(answer);
        assert!(interrupted);
        assert_eq!(status_calls(&fixture.script), targets[..AT_ONCE]);
        let results: Vec<&str> = outcomes(&cells).into_iter().map(|cell| cell.2).collect();
        assert_eq!(results[..AT_ONCE], ["ok"; 8]);
        assert_eq!(results[AT_ONCE..], ["not made"; 4]);
    }

    #[test]
    fn a_name_two_providers_declare_is_refused_before_any_call() {
        let pair = Pair::new(
            declaring(Ok(vec![env_service("api")])),
            declaring(Ok(vec![env_service("api")])),
        );

        let (answer, err) = collect(&pair.tmux, &pair.index().0, &Lookup::default(), &["alpha"]);

        assert!(
            matches!(&answer, Err(DispatchError::Collision { service, .. }) if service == "api"),
            "{answer:?}"
        );
        assert_eq!(err, "");
        assert_eq!(status_calls(&pair.docker.script), [""; 0]);
        assert_eq!(status_calls(&pair.tmux.script), [""; 0]);
    }

    #[test]
    fn a_provider_whose_declared_failed_gets_every_cell_and_is_warned_about_by_the_index_alone() {
        let pair = Pair::new(
            Script {
                status: vec![(parsed("alpha/*"), Ok(nothing()))],
                ..declaring(Ok(vec![env_service("db")]))
            },
            Script {
                status: vec![(parsed("alpha/*"), Err(failure()))],
                ..declaring(Err(failure()))
            },
        );
        let (index, warned) = pair.index();

        let (answer, err) = collect(&pair.tmux, &index, &Lookup::default(), &["alpha"]);

        assert_eq!(
            warned,
            "warning: tmux service provider \u{2014} it failed\n"
        );
        assert_eq!(err, "");
        assert_eq!(
            outcomes(&ran(answer).1),
            [
                (Backend::Docker, "alpha/*".to_owned(), "ok"),
                (Backend::Tmux, "alpha/*".to_owned(), "failed"),
            ]
        );
    }

    #[test]
    fn an_unrecorded_env_is_called_with_what_needs_no_index_and_warned_about_once() {
        let docker = answering(&["gamma/*"]);
        let tmux = answering(&["gamma/*"]);
        let pair = Pair::new(docker, tmux);
        let index = ProviderIndex {
            entries: [
                (&pair.docker, env_service("db")),
                (&pair.tmux.provider, env_service("api")),
            ]
            .map(|(provider, declared)| IndexEntry {
                provider,
                declared: Some(Ok(vec![declared])),
            })
            .into(),
        };

        let (answer, err) = collect(&pair.tmux, &index, &Lookup::default(), &["gamma"]);

        assert_eq!(ran(answer).1.len(), 2);
        assert_eq!(
            err,
            "warning: unknown scope 'gamma': no env by that name is registered; \
             the index and port base of 'gamma' are unknown\n"
        );
        for script in [&pair.docker.script, &pair.tmux.script] {
            let script = script.lock().unwrap();
            assert!(
                script.calls.iter().any(|call| matches!(
                    call,
                    Recorded::Status(_, _, env)
                        if env.env.contains(&("WINTER_ENV".to_owned(), "gamma".to_owned()))
                )),
                "{:?}",
                script.calls
            );
        }
    }

    #[test]
    fn a_collection_runs_no_command_entry() {
        let all = ["alpha/*", "beta/*", "workspace/*"];
        let fixture = Fixture::new(LOOKUP, STATE, answering(&all));
        let programs = Lookup::default();

        let (answer, _) = collect(&fixture, &fixture.index(), &programs, &[]);

        assert_eq!(ran(answer).1.len(), 3);
        assert_eq!(programs.count(), 0);
    }

    #[test]
    fn patterns_that_select_no_cell_are_an_empty_document() {
        let fixture = Fixture::new(LOOKUP, STATE, Script::default());

        let (answer, _) = collect(&fixture, &fixture.index(), &Lookup::default(), &["ghost"]);

        let (collected, cells, interrupted) = ran(answer);
        assert_eq!(collected, nothing());
        assert!(cells.is_empty(), "{cells:?}");
        assert!(!interrupted);
    }

    #[test]
    fn an_empty_index_is_no_provider() {
        let fixture = Fixture::new(LOOKUP, STATE, Script::default());
        let index = ProviderIndex {
            entries: Vec::new(),
        };

        let (answer, _) = collect(&fixture, &index, &Lookup::default(), &[]);

        assert!(matches!(answer, Ok(Collected::NoProvider)), "{answer:?}");
    }

    const MINUTE: Duration = Duration::from_secs(60);

    fn service_status(name: &str, state: State, health: Health) -> ServiceStatus {
        ServiceStatus {
            runtime_id: None,
            name: name.to_owned(),
            state,
            health,
            ports: Vec::new(),
            handle: None,
            log_path: None,
            since: None,
        }
    }

    /// The document of `alpha` whose one service `api` is in `state` with `health`.
    fn api(state: State, health: Health) -> StatusDocument {
        let mut env = env_status("alpha", None, None, &[]);
        env.services.push(service_status("api", state, health));
        document(vec![env])
    }

    fn healthy() -> StatusDocument {
        api(State::Running, Health::Healthy)
    }

    fn unhealthy() -> StatusDocument {
        api(State::Running, Health::Unhealthy)
    }

    /// A fixture whose successive `status` calls for `alpha/*` answer `answers`.
    fn polled(answers: Vec<Result<StatusDocument, ProviderFailure>>) -> Fixture {
        let script = Script {
            status: answers
                .into_iter()
                .map(|answer| (parsed("alpha/*"), answer))
                .collect(),
            ..Script::default()
        };
        Fixture::new(LOOKUP, STATE, script)
    }

    /// The index of the one provider of `fixture`, declaring `declared`.
    fn declared_as(fixture: &Fixture, declared: Vec<Declared>) -> ProviderIndex<'_> {
        ProviderIndex {
            entries: vec![IndexEntry {
                provider: &fixture.provider,
                declared: Some(Ok(declared)),
            }],
        }
    }

    fn wait_with(
        ports: &DispatchPorts<'_>,
        index: &ProviderIndex<'_>,
        patterns: &[&str],
        rule: ReadyRule,
        timeout: Duration,
    ) -> Result<Readiness, DispatchError> {
        let mut err = Vec::new();
        await_ready(
            ports,
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            index,
            &owned(patterns),
            rule,
            timeout,
        )
    }

    /// The wait for `alpha`, whose provider declares the env service `api`.
    fn wait(fixture: &Fixture, rule: ReadyRule, timeout: Duration) -> Readiness {
        wait_with(
            &fixture.ports(&Lookup::default()),
            &declared_as(fixture, vec![env_service("api")]),
            &["alpha"],
            rule,
            timeout,
        )
        .expect("a wait")
    }

    fn timed_out(
        timeout: Duration,
        unhealthy: &[&str],
        not_running: &[&str],
        absent: &[&str],
        failed_status: &[Backend],
    ) -> Readiness {
        Readiness::TimedOut {
            timeout,
            unhealthy: owned(unhealthy),
            not_running: owned(not_running),
            absent: owned(absent),
            failed_status: failed_status.to_vec(),
        }
    }

    #[test]
    fn a_first_poll_listing_every_selected_service_healthy_is_ready() {
        let fixture = polled(vec![Ok(healthy())]);

        assert_eq!(wait(&fixture, ReadyRule::Health, MINUTE), Readiness::Ready);

        assert_eq!(status_calls(&fixture.script), ["alpha/*"]);
        assert_eq!(fixture.host.monotonic(), Duration::ZERO);
    }

    #[test]
    fn unknown_health_is_ready() {
        let fixture = polled(vec![Ok(api(State::Unknown, Health::Unknown))]);

        assert_eq!(wait(&fixture, ReadyRule::Health, MINUTE), Readiness::Ready);
    }

    #[test]
    fn successive_polls_begin_a_second_apart_until_one_passes() {
        let mut fixture = polled(vec![Ok(unhealthy()), Ok(unhealthy()), Ok(healthy())]);
        let began = Arc::new(Mutex::new(Vec::new()));
        let hooked = Arc::clone(&began);
        fixture.provider.status_hook = Some(Box::new(move |call, _| {
            hooked.lock().unwrap().push(call.host.monotonic());
        }));

        assert_eq!(wait(&fixture, ReadyRule::Health, MINUTE), Readiness::Ready);

        assert_eq!(*began.lock().unwrap(), [0, 1, 2].map(Duration::from_secs));
    }

    #[test]
    fn a_service_still_unhealthy_when_the_timeout_has_elapsed_is_named() {
        let fixture = polled(vec![Ok(unhealthy()), Ok(unhealthy()), Ok(unhealthy())]);
        let timeout = Duration::from_secs(2);

        assert_eq!(
            wait(&fixture, ReadyRule::Health, timeout),
            timed_out(timeout, &["alpha/api"], &[], &[], &[])
        );
        assert_eq!(status_calls(&fixture.script).len(), 3);
    }

    #[test]
    fn a_selected_service_absent_from_every_answer_is_named() {
        let fixture = polled(vec![Ok(nothing()), Ok(nothing())]);
        let timeout = Duration::from_secs(1);

        assert_eq!(
            wait(&fixture, ReadyRule::Health, timeout),
            timed_out(timeout, &[], &[], &["alpha/api"], &[])
        );
    }

    #[test]
    fn a_failing_status_call_is_named_by_its_provider() {
        let fixture = polled(vec![Err(failure()), Err(failure())]);
        let timeout = Duration::from_secs(1);

        assert_eq!(
            wait(&fixture, ReadyRule::Health, timeout),
            timed_out(timeout, &[], &[], &["alpha/api"], &[Backend::Tmux])
        );
    }

    #[test]
    fn a_failed_call_keeps_a_wait_from_passing_though_every_selected_service_is_listed() {
        let pair = Pair::new(
            Script {
                status: vec![(parsed("alpha/*"), Err(failure()))],
                ..declaring(Err(failure()))
            },
            Script {
                status: vec![(parsed("alpha/*"), Ok(healthy()))],
                ..declaring(Ok(vec![env_service("api")]))
            },
        );
        let (index, _) = pair.index();

        let answer = wait_with(
            &pair.tmux.ports(&Lookup::default()),
            &index,
            &["alpha"],
            ReadyRule::Health,
            Duration::ZERO,
        );

        assert_eq!(
            answer.expect("a wait"),
            timed_out(Duration::ZERO, &[], &[], &[], &[Backend::Docker])
        );
    }

    #[test]
    fn a_zero_timeout_still_runs_one_poll() {
        let passing = polled(vec![Ok(healthy())]);
        let failing = polled(vec![Ok(unhealthy())]);

        assert_eq!(
            wait(&passing, ReadyRule::Health, Duration::ZERO),
            Readiness::Ready
        );
        assert_eq!(
            wait(&failing, ReadyRule::Health, Duration::ZERO),
            timed_out(Duration::ZERO, &["alpha/api"], &[], &[], &[])
        );
        assert_eq!(status_calls(&failing.script), ["alpha/*"]);
    }

    #[test]
    fn only_running_and_health_asks_for_the_state() {
        let stopped = || Ok(api(State::Stopped, Health::Healthy));

        assert_eq!(
            wait(
                &polled(vec![stopped()]),
                ReadyRule::RunningAndHealth,
                Duration::ZERO
            ),
            timed_out(Duration::ZERO, &[], &["alpha/api"], &[], &[])
        );
        assert_eq!(
            wait(&polled(vec![stopped()]), ReadyRule::Health, Duration::ZERO),
            Readiness::Ready
        );
    }

    #[test]
    fn running_and_health_passes_a_running_service_that_is_not_unhealthy() {
        for health in [Health::Healthy, Health::Unknown] {
            let fixture = polled(vec![Ok(api(State::Running, health))]);

            assert_eq!(
                wait(&fixture, ReadyRule::RunningAndHealth, Duration::ZERO),
                Readiness::Ready,
                "{health:?}"
            );
        }
    }

    #[test]
    fn running_and_health_still_asks_for_the_health() {
        assert_eq!(
            wait(
                &polled(vec![Ok(unhealthy())]),
                ReadyRule::RunningAndHealth,
                Duration::ZERO
            ),
            timed_out(Duration::ZERO, &["alpha/api"], &[], &[], &[])
        );
        assert_eq!(
            wait(
                &polled(vec![Ok(api(State::Stopped, Health::Unhealthy))]),
                ReadyRule::RunningAndHealth,
                Duration::ZERO
            ),
            timed_out(Duration::ZERO, &["alpha/api"], &["alpha/api"], &[], &[])
        );
    }

    #[test]
    fn the_timeout_counts_from_when_the_first_poll_began() {
        let mut fixture = polled(vec![Ok(unhealthy()), Ok(unhealthy())]);
        let second = Duration::from_secs(1);
        // Each poll takes a second of the host's time.
        fixture.provider.status_hook = Some(Box::new(move |call, _| call.host.sleep(second)));

        assert_eq!(
            wait(&fixture, ReadyRule::Health, second),
            timed_out(second, &["alpha/api"], &[], &[], &[])
        );
        assert_eq!(status_calls(&fixture.script), ["alpha/*"]);
    }

    #[test]
    fn a_timed_out_wait_names_what_the_last_poll_fell_short_of() {
        let fixture = polled(vec![Err(failure()), Ok(unhealthy())]);
        let timeout = Duration::from_secs(1);

        assert_eq!(
            wait(&fixture, ReadyRule::Health, timeout),
            timed_out(timeout, &["alpha/api"], &[], &[], &[])
        );
    }

    #[test]
    fn each_provider_with_a_failed_call_is_named_once_in_provider_order() {
        let pair = Pair::new(
            Script {
                status: vec![
                    (parsed("alpha/*"), Ok(nothing())),
                    (parsed("beta/*"), Err(failure())),
                ],
                ..declaring(Ok(vec![env_service("db")]))
            },
            Script {
                status: vec![
                    (parsed("alpha/*"), Err(failure())),
                    (parsed("beta/*"), Err(failure())),
                ],
                ..declaring(Ok(vec![env_service("api")]))
            },
        );
        let (index, _) = pair.index();

        let answer = wait_with(
            &pair.tmux.ports(&Lookup::default()),
            &index,
            &["alpha", "beta"],
            ReadyRule::Health,
            Duration::ZERO,
        );

        match answer.expect("a wait") {
            Readiness::TimedOut { failed_status, .. } => {
                assert_eq!(failed_status, [Backend::Docker, Backend::Tmux]);
            }
            other => panic!("not timed out: {other:?}"),
        }
    }

    #[test]
    fn a_cell_that_was_refused_or_not_made_counts_as_failed() {
        let cell = |backend, result| CellOutcome {
            backend,
            target: parsed("alpha/*"),
            result,
        };
        // A status computes a scope so as to refuse nearly nothing, so the cells are given rather than collected.
        let cells = [
            cell(Backend::Docker, CellResult::Scope(EnvError::Interrupted)),
            cell(Backend::Tmux, CellResult::NotMade),
        ];

        let short = shortfall(&[], &nothing(), &cells, ReadyRule::Health);

        assert_eq!(short.failed_status, [Backend::Docker, Backend::Tmux]);
    }

    #[test]
    fn every_listing_of_a_selected_service_has_to_pass() {
        let mut listed = healthy();
        merge(&mut listed, unhealthy());

        assert_eq!(
            wait(&polled(vec![Ok(listed)]), ReadyRule::Health, Duration::ZERO),
            timed_out(Duration::ZERO, &["alpha/api"], &[], &[], &[])
        );
    }

    #[test]
    fn the_selected_services_are_the_declared_ones_each_half_of_a_pattern_names() {
        let absent = |patterns: &[&str], targets: &[&str]| {
            let fixture = Fixture::new(LOOKUP, STATE, answering(targets));
            let index = declared_as(
                &fixture,
                vec![
                    env_service("api"),
                    env_service("web"),
                    env_service("api"),
                    workspace_service("db"),
                ],
            );
            let answer = wait_with(
                &fixture.ports(&Lookup::default()),
                &index,
                patterns,
                ReadyRule::Health,
                Duration::ZERO,
            );
            match answer.expect("a wait") {
                Readiness::TimedOut { absent, .. } => absent,
                other => panic!("not timed out: {other:?}"),
            }
        };

        assert_eq!(
            absent(&[], &["alpha/*", "beta/*", "workspace/*"]),
            [
                "alpha/api",
                "alpha/web",
                "beta/api",
                "beta/web",
                "workspace/db"
            ]
        );
        assert_eq!(absent(&["a*/a*"], &["alpha/a*"]), ["alpha/api"]);
        assert_eq!(
            absent(&["alpha/web", "workspace"], &["alpha/web", "workspace/*"]),
            ["alpha/web", "workspace/db"]
        );
    }

    #[test]
    fn a_wait_refuses_a_name_two_providers_declare_and_makes_no_poll() {
        let pair = Pair::new(
            declaring(Ok(vec![env_service("api")])),
            declaring(Ok(vec![env_service("api")])),
        );
        let (index, _) = pair.index();

        let answer = wait_with(
            &pair.tmux.ports(&Lookup::default()),
            &index,
            &["alpha"],
            ReadyRule::Health,
            MINUTE,
        );

        assert!(
            matches!(&answer, Err(DispatchError::Collision { service, .. }) if service == "api"),
            "{answer:?}"
        );
        assert_eq!(status_calls(&pair.docker.script), [""; 0]);
        assert_eq!(status_calls(&pair.tmux.script), [""; 0]);
    }

    #[test]
    fn an_interrupt_noted_during_a_poll_ends_the_wait() {
        let mut fixture = polled(vec![Ok(healthy())]);
        fixture.provider.status_hook = Some(Box::new(|call, _| call.interrupts.note()));

        assert_eq!(
            wait(&fixture, ReadyRule::Health, MINUTE),
            Readiness::Interrupted
        );
        assert_eq!(status_calls(&fixture.script), ["alpha/*"]);
        assert_eq!(fixture.host.monotonic(), Duration::ZERO);
    }

    #[test]
    fn an_interrupt_noted_during_the_wait_between_polls_ends_the_wait() {
        static INTERRUPTS: Interrupts = Interrupts::new();
        let fixture = polled(vec![Ok(unhealthy())]);
        fixture.host.state.lock().unwrap().on_sleep = Some(Arc::new(|| INTERRUPTS.note()));
        let programs = Lookup::default();
        let ports = DispatchPorts {
            interrupts: &INTERRUPTS,
            ..fixture.ports(&programs)
        };

        let answer = wait_with(
            &ports,
            &declared_as(&fixture, vec![env_service("api")]),
            &["alpha"],
            ReadyRule::Health,
            MINUTE,
        );

        assert_eq!(answer.expect("a wait"), Readiness::Interrupted);
        assert_eq!(status_calls(&fixture.script), ["alpha/*"]);
    }

    #[test]
    fn a_wait_over_an_empty_index_is_no_provider() {
        let fixture = Fixture::new(LOOKUP, STATE, Script::default());
        let index = ProviderIndex {
            entries: Vec::new(),
        };

        let answer = wait_with(
            &fixture.ports(&Lookup::default()),
            &index,
            &[],
            ReadyRule::Health,
            MINUTE,
        );

        assert_eq!(answer.expect("a wait"), Readiness::NoProvider);
    }
}
