//! Collecting `status` from the service providers: which cells the patterns select, the concurrent calls,
//! and the one document their answers make.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::ProviderIndex;
use super::dispatch::{
    CellOutcome, CellResult, DispatchError, DispatchPorts, PatternParts, PerDispatch, scope_launch,
    selected_scopes, takes_part, targets,
};
use super::provider::{ProviderFailure, ServiceProvider, StatusDocument, Target};
use crate::diagnostics::{self, Diagnostics};
use crate::logging::Log;
use crate::pattern_match::fnmatchcase;
use crate::scope_env::{Consumer, LaunchEnvironment, WORKSPACE_SCOPE};
use crate::state_registry;

/// The most `status` calls running at once.
const AT_ONCE: usize = 8;

/// The service filter of a call for every service of its scope.
const EVERY_SERVICE: &str = "*";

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
    if index.entries.is_empty() {
        return Ok(Collected::NoProvider);
    }
    let registry = state_registry::read_in_order(ports.files, &ports.workspace.root)?;
    if let Some(refusal) = index.collision() {
        return Err(refusal);
    }
    let patterns: Vec<PatternParts<'_>> = if patterns.is_empty() {
        // A glob never matches the workspace, so it is named beside the glob.
        [EVERY_SERVICE, WORKSPACE_SCOPE]
            .map(PatternParts::of)
            .into()
    } else {
        patterns.iter().map(|p| PatternParts::of(p)).collect()
    };
    let planned = plan(ports, diagnostics, index, &patterns, &registry)?;
    let answers = call(ports, diagnostics.log, &planned);

    let mut document = StatusDocument { envs: Vec::new() };
    let mut cells = Vec::with_capacity(planned.len());
    for (cell, answer) in planned.into_iter().zip(answers) {
        let result = match (cell.launch, answer) {
            (Err(unmade), _) => unmade,
            // An interrupt was pending before the call was started.
            (Ok(_), None) => CellResult::NotMade,
            (Ok(_), Some(answer)) => {
                diagnostics::replay(diagnostics.err, &answer.written);
                match answer.result {
                    Ok(mut answered) => {
                        if cell.narrow {
                            narrow(&mut answered, &patterns);
                        }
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
    Ok(Collected::Ran {
        document,
        cells,
        interrupted: ports.interrupts.pending(),
    })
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
        env.services.retain(|service| {
            patterns.iter().any(|pattern| {
                pattern.matches(scope)
                    && pattern
                        .service
                        .is_none_or(|glob| fnmatchcase(&service.name, glob))
            })
        });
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
    use std::sync::{Arc, Barrier, Condvar, Mutex};
    use std::time::Duration;

    use super::super::provider::{Backend, EnvStatus, Health, ServiceStatus, State};
    use super::super::testing::{
        Fixture, LOOKUP, Lookup, Pair, Recorded, STATE, Script, StatusHook, declaring, env_service,
        failure, owned, shown, workspace_service,
    };
    use super::super::{IndexEntry, ProviderIndex};
    use super::*;
    use crate::logging::Level;
    use crate::programs::RunPrograms;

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
            env: env.to_owned(),
            session: session.map(str::to_owned),
            port_base,
            services: services
                .iter()
                .map(|&name| ServiceStatus {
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

    /// How many calls have been entered, are running, and may return.
    #[derive(Default)]
    struct Gate {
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
        let gate = Arc::new((Mutex::new(Gate::default()), Condvar::new()));
        let hooked = Arc::clone(&gate);
        let hook: StatusHook = Box::new(move |_, _| {
            let (state, changed) = &*hooked;
            let mut state = state.lock().unwrap();
            state.entered += 1;
            state.running += 1;
            state.most = state.most.max(state.running);
            changed.notify_all();
            let mut state = changed
                .wait_while(state, |state| state.permits == 0)
                .unwrap();
            state.permits -= 1;
            state.running -= 1;
        });
        fixture.provider.status_hook = Some(hook);

        let answer = std::thread::scope(|threads| {
            threads.spawn(|| {
                let (state, changed) = &*gate;
                for released in 0..12 {
                    let started = 12.min(AT_ONCE + released);
                    let mut held = changed
                        .wait_while(state.lock().unwrap(), |state| state.entered < started)
                        .unwrap();
                    if released == 0 {
                        // Gives a ninth call, were one started, the time to arrive.
                        held = changed
                            .wait_timeout_while(held, Duration::from_millis(100), |state| {
                                state.entered == AT_ONCE
                            })
                            .unwrap()
                            .0;
                    }
                    held.permits += 1;
                    changed.notify_all();
                }
            });
            collect(&fixture, &fixture.index(), &Lookup::default(), &["e*"]).0
        });

        assert_eq!(outcomes(&ran(answer).1), tmux(&targets));
        assert_eq!(status_calls(&fixture.script), targets);
        assert_eq!(gate.0.lock().unwrap().most, 8);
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
        let turn = (Mutex::new(0), Condvar::new());
        fixture.provider.status_hook = Some(Box::new(move |call, target| {
            assert_eq!(call.diagnostics.log, log);
            let rank = match target.scope.as_str() {
                "workspace" => 0,
                "beta" => 1,
                _ => 2,
            };
            diagnostics::notice(call.diagnostics.err, &format!("{} starts", target.scope));
            let (finished, changed) = &turn;
            let mut finished = changed
                .wait_while(finished.lock().unwrap(), |finished| *finished < rank)
                .unwrap();
            diagnostics::notice(call.diagnostics.err, &format!("{} ends", target.scope));
            *finished += 1;
            changed.notify_all();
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
        let first = Barrier::new(AT_ONCE);
        fixture.provider.status_hook = Some(Box::new(move |call, _| {
            // Every one of the first eight is running before the interrupt, and none returns before it.
            first.wait();
            call.interrupts.note();
            first.wait();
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
}
