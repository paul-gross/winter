//! The check of the services a stage requires: what is running, the start of what is not, and the wait for
//! all of them, every provider call through the service dispatch.

use std::time::Duration;

use crate::diagnostics::Diagnostics;
use crate::provision::execute::Scopes;
use crate::provision::plan::{ServiceToken, token};
use crate::services::dispatch::{
    CellOutcome, CellResult, DispatchError, DispatchPorts, Dispatched, Verb, declared_scope,
    dispatch_with,
};
use crate::services::observe::{Collected, Readiness, ReadyRule, await_ready, collect_status};
use crate::services::provider::{Backend, State, StatusDocument};
use crate::services::{IndexEntry, ProviderIndex, ReadDeclared, active, declared_index};
use crate::termination::EnvError;

/// The budget of each start, and how long the wait for readiness lasts: those of `service up --wait`.
const TIMEOUT: Duration = Duration::from_secs(120);

/// What a check came to. Every service it started stays running, whatever the outcome.
#[derive(Debug)]
pub struct CheckOutcome {
    /// Running before the check, and not found short of ready by it.
    pub satisfied: Vec<ServiceToken>,
    /// Started by the check, in start order.
    pub started: Vec<Started>,
    /// `None` when the check passed.
    pub failure: Option<CheckFailure>,
}

/// A service the check started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub token: ServiceToken,
    pub provider: Backend,
}

/// Why a check did not pass.
#[derive(Debug)]
pub enum CheckFailure {
    /// No service provider is active.
    NoProvider,
    /// A refusal made before any provider acted.
    Dispatch(DispatchError),
    /// No active provider declares these.
    Unknown {
        tokens: Vec<ServiceToken>,
    },
    /// The variables of the scope could not be computed.
    Scope {
        scope: String,
        error: Box<EnvError>,
    },
    /// A start failed; `not_made` holds the calls that were then not made.
    Start {
        provider: Backend,
        target: String,
        exit: u8,
        message: String,
        not_made: Vec<(Backend, String)>,
    },
    /// No poll passed in time. The lists are of the last poll.
    NotReady {
        timeout: Duration,
        unhealthy: Vec<ServiceToken>,
        not_running: Vec<ServiceToken>,
        /// The services the status answers do not list.
        absent: Vec<ServiceToken>,
        /// The providers with a status call that did not succeed.
        failed_status: Vec<Backend>,
    },
    Interrupted,
}

/// Checks the services of `required`: each is running and not unhealthy, or is started and then waited for.
///
/// The active providers of `dispatch` are asked what they declare, once; a name two of them declare, or a
/// token none of them declares, fails the check before anything is observed or started. Only the services not
/// running are started, each by its own `<scope>/<service>` pattern, with the variables `scopes` answers.
/// Every service of `required` is then waited for, for 120 seconds. Nothing is stopped and nothing recorded.
///
/// The interrupt of `dispatch` is read after each call into the service dispatch: once one is pending the
/// check fails as [`CheckFailure::Interrupted`], whatever that call answered, and makes no later call.
///
/// Precondition: `required` is not empty, and each of its tokens names a scope and a service.
pub fn check(
    dispatch: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    required: &[ServiceToken],
    scopes: &mut Scopes,
) -> CheckOutcome {
    let mut outcome = CheckOutcome {
        satisfied: Vec::new(),
        started: Vec::new(),
        failure: None,
    };
    outcome.failure = steps(dispatch, diagnostics, required, scopes, &mut outcome).err();
    if let Some(CheckFailure::NotReady {
        unhealthy,
        not_running,
        absent,
        ..
    }) = &outcome.failure
    {
        outcome.satisfied.retain(|token| {
            ![unhealthy, not_running, absent]
                .iter()
                .any(|short| short.contains(token))
        });
    }
    outcome
}

/// The calls of one check, recording in `outcome` what was running and what was started.
fn steps(
    dispatch: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    required: &[ServiceToken],
    scopes: &mut Scopes,
    outcome: &mut CheckOutcome,
) -> Result<(), CheckFailure> {
    let providers = active(dispatch);
    uninterrupted(dispatch)?;
    let providers = providers.map_err(CheckFailure::Dispatch)?;
    if providers.is_empty() {
        return Err(CheckFailure::NoProvider);
    }

    let index = declared_index(dispatch, diagnostics, &providers, ReadDeclared::Always);
    uninterrupted(dispatch)?;
    catalogued(&index, required)?;

    let patterns: Vec<String> = required.iter().map(ServiceToken::to_string).collect();
    let collected = collect_status(dispatch, diagnostics, &index, &patterns);
    uninterrupted(dispatch)?;
    let Collected::Ran {
        document,
        interrupted,
        ..
    } = collected.map_err(CheckFailure::Dispatch)?
    else {
        return Err(CheckFailure::NoProvider);
    };
    if interrupted {
        return Err(CheckFailure::Interrupted);
    }
    let (running, stopped): (Vec<ServiceToken>, Vec<ServiceToken>) = required
        .iter()
        .cloned()
        .partition(|token| running(&document, token));
    outcome.satisfied = running;

    if !stopped.is_empty() {
        start(dispatch, diagnostics, &index, &stopped, scopes, outcome)?;
    }
    wait(dispatch, diagnostics, &index, &patterns)
}

/// The judgement of what the providers of `index` declare, before anything is observed: no name two of them
/// declare, and a declaration of each token of `required`.
pub(crate) fn catalogued(
    index: &ProviderIndex<'_>,
    required: &[ServiceToken],
) -> Result<(), CheckFailure> {
    if let Some(refusal) = index.collision() {
        return Err(CheckFailure::Dispatch(refusal));
    }
    let undeclared: Vec<ServiceToken> = required
        .iter()
        .filter(|token| !index.entries.iter().any(|entry| declares(entry, token)))
        .cloned()
        .collect();
    if undeclared.is_empty() {
        Ok(())
    } else {
        Err(CheckFailure::Unknown { tokens: undeclared })
    }
}

/// Starts the services of `stopped`, and no other.
fn start(
    dispatch: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    index: &ProviderIndex<'_>,
    stopped: &[ServiceToken],
    scopes: &mut Scopes,
    outcome: &mut CheckOutcome,
) -> Result<(), CheckFailure> {
    let patterns: Vec<String> = stopped.iter().map(ServiceToken::to_string).collect();
    let verb = Verb::Up { budget: TIMEOUT };
    let dispatched = dispatch_with(dispatch, diagnostics, index, verb, &patterns, scopes);
    if let Ok(Dispatched::Ran { cells, .. }) = &dispatched {
        outcome.started = started(index, cells);
    }
    uninterrupted(dispatch)?;
    let (cells, interrupted) = match dispatched.map_err(CheckFailure::Dispatch)? {
        Dispatched::NoProvider => return Err(CheckFailure::NoProvider),
        Dispatched::NoCell => {
            return Err(CheckFailure::Unknown {
                tokens: stopped.to_vec(),
            });
        }
        Dispatched::Ran { cells, interrupted } => (cells, interrupted),
    };
    if interrupted {
        return Err(CheckFailure::Interrupted);
    }

    let mut cells = cells.into_iter();
    while let Some(cell) = cells.next() {
        let target = token_of(&cell).to_string();
        match cell.result {
            CellResult::Failed(failure) => {
                return Err(CheckFailure::Start {
                    provider: cell.backend,
                    target,
                    exit: failure.exit,
                    message: failure.message,
                    not_made: cells
                        .filter(|cell| matches!(cell.result, CellResult::NotMade))
                        .map(|cell| (cell.backend, token_of(&cell).to_string()))
                        .collect(),
                });
            }
            CellResult::Scope(error) => {
                return Err(CheckFailure::Scope {
                    scope: cell.target.scope,
                    error: Box::new(error),
                });
            }
            CellResult::Ok | CellResult::NotMade => {}
        }
    }
    Ok(())
}

/// Waits until every service of `patterns` runs and is not unhealthy.
fn wait(
    dispatch: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    index: &ProviderIndex<'_>,
    patterns: &[String],
) -> Result<(), CheckFailure> {
    let readiness = await_ready(
        dispatch,
        diagnostics,
        index,
        patterns,
        ReadyRule::RunningAndHealth,
        TIMEOUT,
    );
    uninterrupted(dispatch)?;
    match readiness.map_err(CheckFailure::Dispatch)? {
        Readiness::Ready => Ok(()),
        Readiness::NoProvider => Err(CheckFailure::NoProvider),
        Readiness::Interrupted => Err(CheckFailure::Interrupted),
        Readiness::TimedOut {
            timeout,
            unhealthy,
            not_running,
            absent,
            failed_status,
        } => Err(CheckFailure::NotReady {
            timeout,
            unhealthy: tokens(&unhealthy),
            not_running: tokens(&not_running),
            absent: tokens(&absent),
            failed_status,
        }),
    }
}

fn uninterrupted(dispatch: &DispatchPorts<'_>) -> Result<(), CheckFailure> {
    if dispatch.interrupts.pending() {
        Err(CheckFailure::Interrupted)
    } else {
        Ok(())
    }
}

/// Whether the declarations of `entry` hold the service of `token`, in the kind of scope the token names.
fn declares(entry: &IndexEntry<'_>, token: &ServiceToken) -> bool {
    let kind = declared_scope(&token.scope);
    matches!(&entry.declared, Some(Ok(declared)) if declared
        .iter()
        .any(|service| service.scope == kind && service.name == token.service))
}

/// Whether `document` lists the service of `token` as running.
fn running(document: &StatusDocument, token: &ServiceToken) -> bool {
    document
        .envs
        .iter()
        .filter(|env| env.env == token.scope)
        .flat_map(|env| &env.services)
        .any(|service| service.name == token.service && service.state == State::Running)
}

/// The services of the calls of `cells` that succeeded, each by the provider that declares it. A provider
/// that gets a scope is called for every pattern of it, so a call for a service of another provider started
/// nothing.
fn started(index: &ProviderIndex<'_>, cells: &[CellOutcome]) -> Vec<Started> {
    cells
        .iter()
        .filter(|cell| matches!(cell.result, CellResult::Ok))
        .map(|cell| Started {
            token: token_of(cell),
            provider: cell.backend,
        })
        .filter(|started| {
            index.entries.iter().any(|entry| {
                entry.provider.backend() == started.provider && declares(entry, &started.token)
            })
        })
        .collect()
}

/// The token a call of a start was made for; each of its patterns names a service.
fn token_of(cell: &CellOutcome) -> ServiceToken {
    ServiceToken {
        scope: cell.target.scope.clone(),
        service: cell.target.service.clone().unwrap_or_default(),
    }
}

/// The tokens of services the wait names as `<scope>/<service>`.
fn tokens(shown: &[String]) -> Vec<ServiceToken> {
    shown.iter().map(|shown| token(shown)).collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::*;
    use crate::logging::Log;
    use crate::services::host::ProviderHost;
    use crate::services::provider::{Declared, Health, ProviderFailure, Target};
    use crate::services::testing::{
        Fixture, LOOKUP, Lookup, Recorded, RecordingProvider, STATE, Script, env_service, failure,
        listing, shown,
    };

    fn required(shown: &[&str]) -> Vec<ServiceToken> {
        shown.iter().map(|shown| token(shown)).collect()
    }

    fn target(scope: &str, service: &str) -> Target {
        Target {
            scope: scope.to_owned(),
            service: Some(service.to_owned()),
        }
    }

    fn up_and_healthy(name: &str) -> Result<StatusDocument, ProviderFailure> {
        listing("alpha", &[(name, State::Running, Health::Healthy)])
    }

    fn stopped(name: &str) -> Result<StatusDocument, ProviderFailure> {
        listing("alpha", &[(name, State::Stopped, Health::Unknown)])
    }

    /// A script declaring the env services `names`, with `status` answers in order and `up` answers in order.
    fn script(
        names: &[&str],
        status: Vec<(Target, Result<StatusDocument, ProviderFailure>)>,
        up: &[Result<(), ProviderFailure>],
    ) -> Script {
        let declared: Vec<Declared> = names.iter().map(|name| env_service(name)).collect();
        Script {
            declared: [Ok(declared)].into(),
            status,
            up: up.iter().cloned().collect(),
            ..Script::default()
        }
    }

    /// A fixture whose ports hold the one provider `provider`.
    fn fixture(provider: RecordingProvider) -> Fixture {
        Fixture::new(LOOKUP, STATE, Script::default()).activating(provider)
    }

    /// The check of `tokens` over `fixture`.
    fn checked_with(fixture: &Fixture, programs: &Lookup<'_>, tokens: &[&str]) -> CheckOutcome {
        let mut scopes = Scopes::new(BTreeMap::from([
            ("alpha".to_owned(), 1),
            ("beta".to_owned(), 2),
        ]));
        let mut err = Vec::new();
        check(
            &fixture.ports(programs),
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &required(tokens),
            &mut scopes,
        )
    }

    fn checked(fixture: &Fixture, tokens: &[&str]) -> CheckOutcome {
        checked_with(fixture, &Lookup::default(), tokens)
    }

    /// The calls of `script` that observe or act, each as its action and target.
    fn calls(script: &std::sync::Mutex<Script>) -> Vec<String> {
        script
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter_map(|call| match call {
                Recorded::Status(_, target, _) => Some(format!("status {}", shown(target))),
                Recorded::Up(_, target, _, budget) => {
                    assert_eq!(*budget, TIMEOUT);
                    Some(format!("up {}", shown(target)))
                }
                Recorded::Down(_, target, _) => Some(format!("down {}", shown(target))),
                _ => None,
            })
            .collect()
    }

    fn started_by_tmux(shown: &str) -> Started {
        Started {
            token: token(shown),
            provider: Backend::Tmux,
        }
    }

    #[test]
    fn a_running_healthy_service_is_satisfied_and_nothing_is_started() {
        let status = vec![
            (target("alpha", "db"), up_and_healthy("db")),
            (target("alpha", "db"), up_and_healthy("db")),
        ];
        let provider = RecordingProvider::new(Backend::Tmux, script(&["db"], status, &[]));
        let recorded = Arc::clone(&provider.script);

        let outcome = checked(&fixture(provider), &["alpha/db"]);

        assert!(outcome.failure.is_none(), "{outcome:?}");
        assert_eq!(outcome.satisfied, required(&["alpha/db"]));
        assert_eq!(outcome.started, []);
        assert_eq!(calls(&recorded), ["status alpha/db", "status alpha/db"]);
    }

    #[test]
    fn a_stopped_service_alone_is_started_and_then_waited_for() {
        let status = vec![
            (target("alpha", "db"), stopped("db")),
            (target("alpha", "db"), up_and_healthy("db")),
        ];
        let provider =
            RecordingProvider::new(Backend::Tmux, script(&["db", "web"], status, &[Ok(())]));
        let recorded = Arc::clone(&provider.script);

        let outcome = checked(&fixture(provider), &["alpha/db"]);

        assert!(outcome.failure.is_none(), "{outcome:?}");
        assert_eq!(outcome.satisfied, []);
        assert_eq!(outcome.started, [started_by_tmux("alpha/db")]);
        assert_eq!(
            calls(&recorded),
            ["status alpha/db", "up alpha/db", "status alpha/db"]
        );
    }

    #[test]
    fn a_service_with_no_probe_passes_once_it_runs() {
        let running = || listing("alpha", &[("db", State::Running, Health::Unknown)]);
        let status = vec![
            (target("alpha", "db"), stopped("db")),
            (target("alpha", "db"), stopped("db")),
            (target("alpha", "db"), running()),
        ];
        let provider = RecordingProvider::new(Backend::Tmux, script(&["db"], status, &[Ok(())]));
        let fixture = fixture(provider);

        let outcome = checked(&fixture, &["alpha/db"]);

        assert!(outcome.failure.is_none(), "{outcome:?}");
        assert_eq!(fixture.host.monotonic(), Duration::from_secs(1));
    }

    #[test]
    fn a_service_not_running_in_time_is_not_ready_and_not_satisfied() {
        let mut provider = RecordingProvider::new(
            Backend::Tmux,
            script(
                &["db"],
                vec![(target("alpha", "db"), stopped("db"))],
                &[Ok(())],
            ),
        );
        let recorded = Arc::clone(&provider.script);
        let again = Arc::clone(&recorded);
        // Every status call leaves the same answer for the next.
        provider.status_hook = Some(Box::new(move |_, target| {
            again
                .lock()
                .unwrap()
                .status
                .push((target.clone(), stopped("db")));
        }));
        let fixture = fixture(provider);

        let outcome = checked(&fixture, &["alpha/db"]);

        let Some(CheckFailure::NotReady {
            timeout,
            unhealthy,
            not_running,
            absent,
            failed_status,
        }) = outcome.failure
        else {
            panic!("not timed out: {outcome:?}");
        };
        assert_eq!(timeout, TIMEOUT);
        assert_eq!(not_running, required(&["alpha/db"]));
        assert_eq!(unhealthy, []);
        assert_eq!(absent, []);
        assert_eq!(failed_status, []);
        assert_eq!(fixture.host.monotonic(), TIMEOUT);
        assert_eq!(outcome.started, [started_by_tmux("alpha/db")]);
        assert_eq!(outcome.satisfied, []);
    }

    #[test]
    fn a_running_unhealthy_service_is_waited_for_and_never_counted_satisfied() {
        let unhealthy = || listing("alpha", &[("db", State::Running, Health::Unhealthy)]);
        let mut provider = RecordingProvider::new(
            Backend::Tmux,
            script(&["db"], vec![(target("alpha", "db"), unhealthy())], &[]),
        );
        let recorded = Arc::clone(&provider.script);
        let again = Arc::clone(&recorded);
        provider.status_hook = Some(Box::new(move |_, target| {
            again
                .lock()
                .unwrap()
                .status
                .push((target.clone(), unhealthy()));
        }));

        let outcome = checked(&fixture(provider), &["alpha/db"]);

        assert!(
            matches!(&outcome.failure, Some(CheckFailure::NotReady { unhealthy, .. })
                if *unhealthy == required(&["alpha/db"])),
            "{outcome:?}"
        );
        assert_eq!(outcome.satisfied, []);
        assert_eq!(outcome.started, []);
    }

    #[test]
    fn with_no_active_provider_the_check_fails() {
        let fixture = Fixture::new(LOOKUP, STATE, Script::default());

        let outcome = checked(&fixture, &["alpha/db"]);

        assert!(
            matches!(outcome.failure, Some(CheckFailure::NoProvider)),
            "{outcome:?}"
        );
    }

    #[test]
    fn an_undeclared_token_fails_with_nothing_observed_or_started() {
        let provider = RecordingProvider::new(Backend::Tmux, script(&["db"], Vec::new(), &[]));
        let recorded = Arc::clone(&provider.script);

        // A workspace service is not the env service of the same name.
        let outcome = checked(
            &fixture(provider),
            &["alpha/db", "alpha/cache", "workspace/db"],
        );

        assert!(
            matches!(&outcome.failure, Some(CheckFailure::Unknown { tokens })
                if *tokens == required(&["alpha/cache", "workspace/db"])),
            "{outcome:?}"
        );
        assert_eq!(calls(&recorded), Vec::<String>::new());
    }

    #[test]
    fn a_name_two_providers_declare_fails_before_any_status_or_start() {
        let docker = RecordingProvider::new(Backend::Docker, script(&["db"], Vec::new(), &[]));
        let tmux = RecordingProvider::new(Backend::Tmux, script(&["db"], Vec::new(), &[]));
        let (first, second) = (Arc::clone(&docker.script), Arc::clone(&tmux.script));

        let outcome = checked(&fixture(docker).activating(tmux), &["alpha/db"]);

        assert!(
            matches!(
                outcome.failure,
                Some(CheckFailure::Dispatch(DispatchError::Collision { .. }))
            ),
            "{outcome:?}"
        );
        assert_eq!(calls(&first), Vec::<String>::new());
        assert_eq!(calls(&second), Vec::<String>::new());
    }

    #[test]
    fn a_provider_that_cannot_say_what_it_declares_declares_nothing() {
        let provider = RecordingProvider::new(
            Backend::Tmux,
            Script {
                declared: [Err(failure())].into(),
                ..Script::default()
            },
        );
        let recorded = Arc::clone(&provider.script);

        let outcome = checked(&fixture(provider), &["alpha/db"]);

        assert!(
            matches!(&outcome.failure, Some(CheckFailure::Unknown { tokens })
                if *tokens == required(&["alpha/db"])),
            "{outcome:?}"
        );
        assert_eq!(calls(&recorded), Vec::<String>::new());
    }

    #[test]
    fn a_failed_start_names_what_was_not_made_and_keeps_what_was_started() {
        let status = vec![(
            target("alpha", "*"),
            listing(
                "alpha",
                &[
                    ("db", State::Stopped, Health::Unknown),
                    ("web", State::Stopped, Health::Unknown),
                    ("worker", State::Stopped, Health::Unknown),
                ],
            ),
        )];
        let provider = RecordingProvider::new(
            Backend::Tmux,
            script(&["db", "web", "worker"], status, &[Ok(()), Err(failure())]),
        );
        let recorded = Arc::clone(&provider.script);

        let outcome = checked(
            &fixture(provider),
            &["alpha/db", "alpha/web", "alpha/worker"],
        );

        let Some(CheckFailure::Start {
            provider,
            target,
            exit,
            message,
            not_made,
        }) = outcome.failure
        else {
            panic!("not a failed start: {outcome:?}");
        };
        assert_eq!(provider, Backend::Tmux);
        assert_eq!(target, "alpha/web");
        assert_eq!((exit, message), (failure().exit, failure().message));
        assert_eq!(not_made, [(Backend::Tmux, "alpha/worker".to_owned())]);
        assert_eq!(outcome.started, [started_by_tmux("alpha/db")]);
        assert_eq!(
            calls(&recorded),
            ["status alpha/*", "up alpha/db", "up alpha/web"]
        );
    }

    #[test]
    fn a_service_of_two_providers_is_listed_started_by_the_one_that_declares_it() {
        let status = |name: &str| {
            vec![
                (target("alpha", "*"), stopped(name)),
                (target("alpha", "*"), up_and_healthy(name)),
            ]
        };
        let docker = RecordingProvider::new(
            Backend::Docker,
            script(&["db"], status("db"), &[Ok(()), Ok(())]),
        );
        let tmux = RecordingProvider::new(
            Backend::Tmux,
            script(&["web"], status("web"), &[Ok(()), Ok(())]),
        );

        let outcome = checked(
            &fixture(docker).activating(tmux),
            &["alpha/db", "alpha/web"],
        );

        assert!(outcome.failure.is_none(), "{outcome:?}");
        assert_eq!(
            outcome.started,
            [
                Started {
                    token: token("alpha/db"),
                    provider: Backend::Docker,
                },
                started_by_tmux("alpha/web"),
            ]
        );
    }

    #[test]
    fn an_interrupt_outranks_the_failed_declarations_of_the_call_it_arrived_in() {
        let provider = RecordingProvider::new(
            Backend::Tmux,
            Script {
                declared: [Err(failure())].into(),
                interrupting_declared: true,
                ..Script::default()
            },
        );
        let recorded = Arc::clone(&provider.script);

        let outcome = checked(&fixture(provider), &["alpha/db"]);

        assert!(
            matches!(outcome.failure, Some(CheckFailure::Interrupted)),
            "{outcome:?}"
        );
        assert_eq!(calls(&recorded), Vec::<String>::new());
    }

    /// A check of a stopped `alpha/db` whose one `up` notes an interrupt and answers `up`.
    fn interrupted_start(up: Result<(), ProviderFailure>) -> (CheckOutcome, Vec<String>) {
        let mut stopped_db = script(&["db"], vec![(target("alpha", "db"), stopped("db"))], &[up]);
        stopped_db.interrupting = true;
        let provider = RecordingProvider::new(Backend::Tmux, stopped_db);
        let recorded = Arc::clone(&provider.script);
        let outcome = checked(&fixture(provider), &["alpha/db"]);
        (outcome, calls(&recorded))
    }

    #[test]
    fn an_interrupt_during_a_start_ends_the_check_with_no_wait() {
        let (outcome, calls) = interrupted_start(Ok(()));

        assert!(
            matches!(outcome.failure, Some(CheckFailure::Interrupted)),
            "{outcome:?}"
        );
        assert_eq!(outcome.started, [started_by_tmux("alpha/db")]);
        assert_eq!(calls, ["status alpha/db", "up alpha/db"]);
    }

    #[test]
    fn an_interrupt_outranks_the_failure_of_the_start_it_ended() {
        let (outcome, calls) = interrupted_start(Err(failure()));

        assert!(
            matches!(outcome.failure, Some(CheckFailure::Interrupted)),
            "{outcome:?}"
        );
        assert_eq!(outcome.started, []);
        assert_eq!(calls, ["status alpha/db", "up alpha/db"]);
    }

    #[test]
    fn a_lookup_interrupted_for_a_start_is_an_interrupt_and_no_scope_failure() {
        let provider = RecordingProvider::new(
            Backend::Tmux,
            script(&["db"], vec![(target("alpha", "db"), stopped("db"))], &[]),
        );
        let recorded = Arc::clone(&provider.script);
        let fixture = fixture(provider);
        let programs = Lookup {
            interrupt: Some(&fixture.interrupts),
            ..Lookup::default()
        };

        let outcome = checked_with(&fixture, &programs, &["alpha/db"]);

        assert!(
            matches!(outcome.failure, Some(CheckFailure::Interrupted)),
            "{outcome:?}"
        );
        assert_eq!(calls(&recorded), ["status alpha/db"]);
    }

    #[test]
    fn a_failed_lookup_for_a_start_is_a_failure_of_its_scope() {
        let provider = RecordingProvider::new(
            Backend::Tmux,
            script(&["db"], vec![(target("alpha", "db"), stopped("db"))], &[]),
        );
        let recorded = Arc::clone(&provider.script);
        let programs = Lookup {
            code: 1,
            ..Lookup::default()
        };

        let outcome = checked_with(&fixture(provider), &programs, &["alpha/db"]);

        assert!(
            matches!(&outcome.failure, Some(CheckFailure::Scope { scope, .. }) if scope == "alpha"),
            "{outcome:?}"
        );
        assert_eq!(calls(&recorded), ["status alpha/db"]);
    }
}
