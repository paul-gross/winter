//! The domain entry of `service restart`: every pattern is checked before any call, each provider that is routed
//! one is called once, and each refusal and failed call is written to stderr. No variables of a scope are
//! computed.

use super::commands::{failure_line, no_provider, refused};
use super::dispatch::{DispatchError, DispatchPorts};
use super::provider::{Backend, ProviderFailure};
use super::route::{Routed, route};
use super::{ReadDeclared, active, declared_index};
use crate::diagnostics::{self, Diagnostics};
use crate::termination::repr;

/// One `restart` call to a provider and what it came to.
#[derive(Debug)]
pub struct RestartCall {
    pub backend: Backend,
    pub patterns: Vec<String>,
    pub result: Result<(), ProviderFailure>,
}

/// How a restart ended. Whatever there is to say about it is already written.
#[derive(Debug)]
pub enum Restarted {
    /// No provider is active.
    NoProvider,
    /// A pattern was refused, and no call was made.
    Refused {
        /// The patterns whose scope names no scope.
        scope_failed: Vec<String>,
        /// The `<scope>/<service>` patterns that match no service a provider owns.
        unmatched: Vec<String>,
    },
    Ran {
        /// The calls made, in provider order; none when no pattern was routed.
        calls: Vec<RestartCall>,
        /// Whether an interrupt was noted; no call was made after the one it arrived in.
        interrupted: bool,
    },
}

/// Restarts the services `patterns` match, calling each provider that owns one at most once with its patterns as
/// given.
///
/// Nothing is called when a pattern's scope names no scope, or, of two or more providers, when a
/// `<scope>/<service>` pattern matches no service one owns; a bare pattern that matches none is passed over.
/// Every provider routed a pattern is called whatever the earlier ones returned, and each failure is one
/// diagnostic.
///
/// The interrupt is deferred while the calls run, so that the running call returns; once one is noted no later
/// provider is called.
///
/// Fails on a removed configuration layout, a name two providers declare, or a failed read of what the patterns
/// are matched against, with the diagnostic written and no call made.
pub fn restart(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    patterns: &[String],
) -> Result<Restarted, DispatchError> {
    let providers = match active(ports) {
        Ok(providers) => providers,
        Err(error) => return Err(failed(diagnostics, error)),
    };
    if providers.is_empty() {
        no_provider(diagnostics, &ports.workspace.root);
        return Ok(Restarted::NoProvider);
    }
    let index = declared_index(ports, diagnostics, &providers, ReadDeclared::WhenSeveral);
    if let Some(collision) = index.collision() {
        return Err(failed(diagnostics, collision));
    }
    let routing = match route(ports, &index, patterns) {
        Ok(routing) => routing,
        Err(error) => return Err(failed(diagnostics, error)),
    };

    let scope_failed = routing.scope_failed;
    // A bare pattern that matches no owned service asks for nothing, and is no refusal.
    let unmatched: Vec<String> = routing
        .unmatched
        .into_iter()
        .filter(|pattern| pattern.contains('/'))
        .collect();
    if !scope_failed.is_empty() || !unmatched.is_empty() {
        diagnostics::notice(diagnostics.err, &refusal(&scope_failed, &unmatched));
        return Ok(Restarted::Refused {
            scope_failed,
            unmatched,
        });
    }

    ports.interrupts.defer();
    let calls = call(ports, diagnostics, routing.routed);
    ports.interrupts.release();
    Ok(Restarted::Ran {
        calls,
        interrupted: ports.interrupts.pending(),
    })
}

/// Writes the diagnostic of `error` and hands it back.
fn failed(diagnostics: &mut Diagnostics<'_>, error: DispatchError) -> DispatchError {
    refused(diagnostics, &error);
    error
}

/// The one diagnostic of a refused restart, naming each refused pattern once.
fn refusal(scope_failed: &[String], unmatched: &[String]) -> String {
    let named = |patterns: Vec<&String>| {
        let quoted: Vec<String> = patterns.into_iter().map(|p| repr(p)).collect();
        quoted.join(", ")
    };
    let mut reasons = Vec::new();
    if !scope_failed.is_empty() {
        reasons.push(format!(
            "no environment or workspace matches {}",
            named(scope_failed.iter().collect())
        ));
    }
    let unowned: Vec<&String> = unmatched
        .iter()
        .filter(|pattern| !scope_failed.contains(pattern))
        .collect();
    if !unowned.is_empty() {
        reasons.push(format!("no declared service matches {}", named(unowned)));
    }
    format!("error: nothing was restarted: {}", reasons.join("; "))
}

/// Calls each of `routed` in turn, until an interrupt is noted, writing the diagnostic of each call that failed.
fn call(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    routed: Vec<Routed<'_>>,
) -> Vec<RestartCall> {
    let mut calls = Vec::new();
    for Routed { provider, patterns } in routed {
        let backend = provider.backend();
        let result = provider.restart(&mut ports.invocation(diagnostics), &patterns);
        if let Err(failure) = &result {
            let line = failure_line(backend, &patterns.join(", "), failure);
            diagnostics::notice(diagnostics.err, &line);
        }
        calls.push(RestartCall {
            backend,
            patterns,
            result,
        });
        if ports.interrupts.pending() {
            break;
        }
    }
    calls
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::super::testing::{
        Fixture, LOOKUP, Lookup, Recorded, RecordingProvider, STATE, Script, env_service, failure,
        owned, workspace_service,
    };
    use super::*;
    use crate::logging::Log;

    /// A fixture of some active providers, with the script of each.
    struct Active {
        fixture: Fixture,
        scripts: Vec<(Backend, Arc<Mutex<Script>>)>,
    }

    impl Active {
        fn new(providers: Vec<(Backend, Script)>) -> Self {
            Self::over(STATE, providers)
        }

        fn over(state: &str, providers: Vec<(Backend, Script)>) -> Self {
            let mut fixture = Fixture::new(LOOKUP, state, Script::default());
            let mut scripts = Vec::new();
            for (backend, script) in providers {
                let provider = RecordingProvider::new(backend, script);
                scripts.push((backend, Arc::clone(&provider.script)));
                fixture = fixture.activating(provider);
            }
            Self { fixture, scripts }
        }

        /// What `restart` answers for `patterns`, and what it wrote to stderr. No program is run.
        fn restart(&self, patterns: &[&str]) -> (Result<Restarted, DispatchError>, String) {
            let programs = Lookup::default();
            let mut err = Vec::new();
            let answer = restart(
                &self.fixture.ports(&programs),
                &mut Diagnostics {
                    err: &mut err,
                    log: Log::DEFAULT,
                },
                &owned(patterns),
            );
            assert_eq!(programs.count(), 0);
            assert!(!self.fixture.interrupts.is_deferred());
            (answer, String::from_utf8(err).expect("UTF-8"))
        }

        /// The patterns of each `restart` call made to the provider of `backend`.
        fn restarts(&self, backend: Backend) -> Vec<Vec<String>> {
            let (_, script) = self
                .scripts
                .iter()
                .find(|(held, _)| *held == backend)
                .expect("a provider of the backend");
            script
                .lock()
                .unwrap()
                .calls
                .iter()
                .filter_map(|call| match call {
                    Recorded::Restart(_, patterns) => Some(patterns.clone()),
                    _ => None,
                })
                .collect()
        }

        fn assert_no_restart(&self) {
            for (backend, _) in &self.scripts {
                assert_eq!(self.restarts(*backend), Vec::<Vec<String>>::new());
            }
        }
    }

    fn sole(results: Vec<Result<(), ProviderFailure>>) -> Active {
        Active::new(vec![(
            Backend::Tmux,
            Script {
                restart: results.into(),
                ..Script::default()
            },
        )])
    }

    /// Docker declaring the workspace service `db` and tmux the env service `api`, with the given answers.
    fn split(docker: Script, tmux: Script) -> Active {
        Active::new(vec![
            (
                Backend::Docker,
                Script {
                    declared: [Ok(vec![workspace_service("db")])].into(),
                    ..docker
                },
            ),
            (
                Backend::Tmux,
                Script {
                    declared: [Ok(vec![env_service("api")])].into(),
                    ..tmux
                },
            ),
        ])
    }

    fn answering(result: Result<(), ProviderFailure>) -> Script {
        Script {
            restart: [result].into(),
            ..Script::default()
        }
    }

    /// The backend, patterns, and success of each call, and whether the restart was interrupted.
    fn ran(answer: Result<Restarted, DispatchError>) -> (Vec<(Backend, Vec<String>, bool)>, bool) {
        let Ok(Restarted::Ran { calls, interrupted }) = answer else {
            panic!("not run: {answer:?}");
        };
        let calls = calls
            .into_iter()
            .map(|call| (call.backend, call.patterns, call.result.is_ok()))
            .collect();
        (calls, interrupted)
    }

    fn refusal_of(answer: Result<Restarted, DispatchError>) -> (Vec<String>, Vec<String>) {
        let Ok(Restarted::Refused {
            scope_failed,
            unmatched,
        }) = answer
        else {
            panic!("not refused: {answer:?}");
        };
        (scope_failed, unmatched)
    }

    #[test]
    fn a_sole_provider_gets_one_call_with_every_pattern_in_order() {
        let active = sole(vec![Ok(())]);

        let (answer, err) = active.restart(&["alpha/api", "b*"]);

        let patterns = owned(&["alpha/api", "b*"]);
        assert_eq!(
            ran(answer),
            (vec![(Backend::Tmux, patterns.clone(), true)], false)
        );
        assert_eq!(active.restarts(Backend::Tmux), [patterns]);
        assert_eq!(err, "");
    }

    #[test]
    fn an_unknown_scope_is_refused_with_one_diagnostic_and_no_call() {
        let active = sole(Vec::new());

        let (answer, err) = active.restart(&["alpha/api", "ghost/api"]);

        assert_eq!(refusal_of(answer), (owned(&["ghost/api"]), Vec::new()));
        assert_eq!(
            err,
            "error: nothing was restarted: no environment or workspace matches 'ghost/api'\n"
        );
        active.assert_no_restart();
    }

    #[test]
    fn an_unrecorded_directory_passes_the_scope_check_and_is_restarted() {
        let active = sole(vec![Ok(())]);

        let (answer, err) = active.restart(&["gamma/api"]);

        assert!(!ran(answer).1);
        assert_eq!(active.restarts(Backend::Tmux), [owned(&["gamma/api"])]);
        assert_eq!(err, "");
    }

    #[test]
    fn each_of_two_providers_gets_its_own_patterns() {
        let active = split(answering(Ok(())), answering(Ok(())));

        let (answer, err) = active.restart(&["alpha/api", "workspace/db"]);

        assert_eq!(
            ran(answer),
            (
                vec![
                    (Backend::Docker, owned(&["workspace/db"]), true),
                    (Backend::Tmux, owned(&["alpha/api"]), true),
                ],
                false
            )
        );
        assert_eq!(err, "");
    }

    #[test]
    fn a_service_no_provider_owns_is_refused_before_any_call() {
        let active = split(Script::default(), Script::default());

        let (answer, err) = active.restart(&["workspace/db", "alpha/nope", "ghost/nope"]);

        assert_eq!(
            refusal_of(answer),
            (owned(&["ghost/nope"]), owned(&["alpha/nope", "ghost/nope"]))
        );
        assert_eq!(
            err,
            "error: nothing was restarted: no environment or workspace matches 'ghost/nope'; \
             no declared service matches 'alpha/nope'\n"
        );
        active.assert_no_restart();
    }

    #[test]
    fn a_bare_pattern_no_provider_owns_is_passed_over() {
        let docker_only = || {
            Active::new(
                [Backend::Docker, Backend::Tmux]
                    .map(|backend| {
                        let script = Script {
                            declared: [Ok(Vec::new())].into(),
                            ..Script::default()
                        };
                        (backend, script)
                    })
                    .into(),
            )
        };
        let active = docker_only();

        let (answer, err) = active.restart(&["alpha"]);

        assert_eq!(ran(answer), (Vec::new(), false));
        assert_eq!(err, "");
        active.assert_no_restart();
    }

    #[test]
    fn a_failed_call_is_written_and_the_later_provider_is_still_called() {
        let active = split(answering(Err(failure())), answering(Ok(())));

        let (answer, err) = active.restart(&["workspace/db", "alpha/api", "al*/api"]);

        assert_eq!(
            ran(answer).0,
            [
                (Backend::Docker, owned(&["workspace/db"]), false),
                (Backend::Tmux, owned(&["alpha/api", "al*/api"]), true),
            ]
        );
        assert_eq!(
            err,
            "error: docker service provider — workspace/db: exit 3: it failed\n"
        );
    }

    #[test]
    fn a_name_two_providers_declare_is_refused_with_no_call() {
        let declaring_api = || Script {
            declared: [Ok(vec![env_service("api")])].into(),
            ..Script::default()
        };
        let active = Active::new(vec![
            (Backend::Docker, declaring_api()),
            (Backend::Tmux, declaring_api()),
        ]);

        let (answer, err) = active.restart(&["alpha/api"]);

        assert!(
            matches!(answer, Err(DispatchError::Collision { .. })),
            "{answer:?}"
        );
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(
            err.starts_with("error: the service 'api' is declared"),
            "{err}"
        );
        active.assert_no_restart();
    }

    #[test]
    fn a_failed_declared_is_warned_about_once_and_its_services_are_unowned() {
        let active = Active::new(vec![
            (
                Backend::Docker,
                Script {
                    declared: [Ok(vec![workspace_service("db")])].into(),
                    ..Script::default()
                },
            ),
            (
                Backend::Tmux,
                Script {
                    declared: [Err(failure())].into(),
                    ..Script::default()
                },
            ),
        ]);

        let (answer, err) = active.restart(&["alpha/api"]);

        assert_eq!(refusal_of(answer), (Vec::new(), owned(&["alpha/api"])));
        assert_eq!(
            err,
            "warning: tmux service provider — it failed\n\
             error: nothing was restarted: no declared service matches 'alpha/api'\n"
        );
        active.assert_no_restart();
    }

    #[test]
    fn an_interrupt_during_a_call_leaves_the_later_providers_uncalled() {
        let docker = Script {
            interrupting: true,
            ..answering(Err(failure()))
        };
        let active = split(docker, Script::default());

        let (answer, err) = active.restart(&["workspace/db", "alpha/api"]);

        assert_eq!(
            ran(answer),
            (
                vec![(Backend::Docker, owned(&["workspace/db"]), false)],
                true
            )
        );
        assert_eq!(
            err,
            "error: docker service provider — workspace/db: exit 3: it failed\n"
        );
        assert_eq!(active.restarts(Backend::Tmux), Vec::<Vec<String>>::new());
        let (_, docker) = &active.scripts[0];
        assert_eq!(docker.lock().unwrap().deferred, [true]);
    }

    #[test]
    fn a_state_file_that_cannot_be_parsed_is_refused_before_any_call() {
        let active = Active::over("[env_index\n", vec![(Backend::Tmux, Script::default())]);

        let (answer, err) = active.restart(&["alpha/api"]);

        assert!(
            matches!(answer, Err(DispatchError::Config(_))),
            "{answer:?}"
        );
        // One diagnostic, though the parse error it carries is several lines.
        assert!(err.starts_with("error: cannot load "), "{err}");
        assert_eq!(err.matches("error: cannot").count(), 1, "{err}");
        active.assert_no_restart();
    }

    #[test]
    fn no_active_provider_is_refused_with_one_diagnostic_naming_each_configuration() {
        let active = Active::new(Vec::new());

        let (answer, err) = active.restart(&["alpha/api"]);

        assert!(matches!(answer, Ok(Restarted::NoProvider)), "{answer:?}");
        assert_eq!(err.lines().count(), 1, "{err}");
        for backend in ["docker", "process-compose", "tmux"] {
            let path = format!("/ws/.winter/config/service-{backend}/config.toml");
            assert!(err.contains(&path), "{err}");
        }
    }

    #[test]
    fn a_removed_layout_is_refused_with_one_diagnostic() {
        let mut active = Active::new(Vec::new());
        active.fixture.files = std::mem::take(&mut active.fixture.files)
            .with("/ws/.winter/config/winter-service-tmux/config.toml", b"");

        let (answer, err) = active.restart(&["alpha/api"]);

        assert!(
            matches!(answer, Err(DispatchError::RemovedLayout { .. })),
            "{answer:?}"
        );
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(err.starts_with("error: "), "{err}");
    }
}
