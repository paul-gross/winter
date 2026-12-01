//! Routing patterns to the providers: whether each pattern's scope can exist, and which providers own a service
//! each pattern matches. It calls no provider and writes nothing; the caller judges what is refused.

use super::ProviderIndex;
use super::dispatch::{
    DispatchError, DispatchPorts, PatternParts, declared_scope, environment_names,
};
use super::provider::{Declared, ServiceProvider};
use crate::env_selection::known_env;
use crate::pattern_match::{fnmatchcase, is_glob};
use crate::scope_env::WORKSPACE_SCOPE;
use crate::state_registry;

/// The patterns one provider is to be called with.
pub struct Routed<'p> {
    pub provider: &'p dyn ServiceProvider,
    pub patterns: Vec<String>,
}

/// Where the patterns go, and which of them go nowhere.
pub struct Routing<'p> {
    /// The providers with a pattern to be called with, in provider order.
    pub routed: Vec<Routed<'p>>,
    /// The patterns whose scope names no scope, each once, in the order given.
    pub scope_failed: Vec<String>,
    /// The patterns that match no service a provider owns, each once, in the order given; empty with one
    /// provider, which owns every service.
    pub unmatched: Vec<String>,
}

/// Routes `patterns`, each `<scope>/<service>` or a bare `<scope>`, over the providers of `index`.
///
/// A scope passes when it is `workspace` or `*`, when it matches the name of an environment that is recorded or
/// present, either as the glob of the other, or when it is a literal naming a directory of the workspace. An
/// empty scope never passes.
///
/// A sole provider is routed every pattern as given, whatever the scope check found. Of two or more, each is
/// routed the patterns that match a service it declares, in the order given and each once: segment by segment,
/// either segment as the glob of the other, a bare pattern as `<scope>/*`, and the workspace by its literal name
/// alone. A provider whose declarations failed owns nothing. A name two providers declare is not looked for
/// here: [`ProviderIndex::collision`] does that.
///
/// Fails where the env index registry or the environments present cannot be read.
///
/// Precondition: with two or more providers in `index`, their declarations were read.
pub fn route<'p>(
    ports: &DispatchPorts<'_>,
    index: &ProviderIndex<'p>,
    patterns: &[String],
) -> Result<Routing<'p>, DispatchError> {
    let scope_failed = scope_failures(ports, patterns)?;
    if let [sole] = &index.entries[..] {
        return Ok(Routing {
            routed: vec![Routed {
                provider: sole.provider,
                patterns: patterns.to_vec(),
            }],
            scope_failed,
            unmatched: Vec::new(),
        });
    }
    let distinct = distinct(patterns);
    let mut matched = vec![false; distinct.len()];
    let mut routed = Vec::new();
    for entry in &index.entries {
        let Some(Ok(declared)) = &entry.declared else {
            continue;
        };
        let mut owned = Vec::new();
        for (&pattern, matched) in distinct.iter().zip(&mut matched) {
            let parts = PatternParts::of(pattern);
            if declared.iter().any(|service| matches(&parts, service)) {
                *matched = true;
                owned.push(pattern.to_owned());
            }
        }
        if !owned.is_empty() {
            routed.push(Routed {
                provider: entry.provider,
                patterns: owned,
            });
        }
    }
    let unmatched = distinct
        .iter()
        .zip(matched)
        .filter(|(_, matched)| !matched)
        .map(|(&pattern, _)| pattern.to_owned())
        .collect();
    Ok(Routing {
        routed,
        scope_failed,
        unmatched,
    })
}

/// `patterns` without repeats, in the order first given.
fn distinct(patterns: &[String]) -> Vec<&str> {
    let mut distinct: Vec<&str> = Vec::new();
    for pattern in patterns {
        if !distinct.contains(&pattern.as_str()) {
            distinct.push(pattern);
        }
    }
    distinct
}

/// Whether `pattern` matches the declared `service`.
///
/// A declared env service is in every environment, so any scope segment but `workspace` matches it.
fn matches(pattern: &PatternParts<'_>, service: &Declared) -> bool {
    service.scope == declared_scope(pattern.scope)
        && either(&service.name, pattern.service.unwrap_or("*"))
}

/// Whether one of the two matches the other as its glob.
fn either(one: &str, other: &str) -> bool {
    fnmatchcase(one, other) || fnmatchcase(other, one)
}

/// The patterns whose scope names no scope, each once. The environments present are listed only for a scope
/// that nothing else settles.
fn scope_failures(
    ports: &DispatchPorts<'_>,
    patterns: &[String],
) -> Result<Vec<String>, DispatchError> {
    let root = &ports.workspace.root;
    let registry = state_registry::read_in_order(ports.files, root)?;
    let mut environments = None;
    let mut failed = Vec::new();
    for pattern in distinct(patterns) {
        let scope = PatternParts::of(pattern).scope;
        if scope == WORKSPACE_SCOPE || scope == "*" {
            continue;
        }
        // An empty segment would name the workspace root, which is no environment.
        if scope.is_empty() {
            failed.push(pattern.to_owned());
            continue;
        }
        if !is_glob(scope) && known_env(ports.files, root, &registry, scope) {
            continue;
        }
        let names = match &mut environments {
            Some(names) => names,
            unread => unread.insert(environment_names(ports, &registry)?),
        };
        if !names.iter().any(|env| either(env, scope)) {
            failed.push(pattern.to_owned());
        }
    }
    Ok(failed)
}

#[cfg(test)]
mod tests {
    use super::super::provider::Backend;
    use super::super::testing::{
        Fixture, LOOKUP, NoLookup, Pair, STATE, Script, declaring, env_service, failure, owned,
        workspace_service,
    };
    use super::*;

    /// What `route` answers, as the backends with their patterns, the failed scopes, and the unmatched.
    type Answer = (Vec<(Backend, Vec<String>)>, Vec<String>, Vec<String>);

    fn answer(routing: Routing<'_>) -> Answer {
        let routed = routing
            .routed
            .into_iter()
            .map(|routed| (routed.provider.backend(), routed.patterns))
            .collect();
        (routed, routing.scope_failed, routing.unmatched)
    }

    fn one(fixture: &Fixture, patterns: &[&str]) -> Answer {
        let ports = fixture.ports(&NoLookup);
        answer(route(&ports, &fixture.index(), &owned(patterns)).expect("routed"))
    }

    fn several(pair: &Pair, patterns: &[&str]) -> Answer {
        let (index, _) = pair.index();
        let ports = pair.tmux.ports(&NoLookup);
        answer(route(&ports, &index, &owned(patterns)).expect("routed"))
    }

    fn sole() -> Fixture {
        Fixture::new(LOOKUP, STATE, Script::default())
    }

    fn to(backend: Backend, patterns: &[&str]) -> (Backend, Vec<String>) {
        (backend, owned(patterns))
    }

    #[test]
    fn a_sole_provider_gets_every_pattern_as_given_and_the_failing_ones_are_named_once() {
        let patterns = [
            "alpha/api",
            "ghost/api",
            "b*",
            "ghost/api",
            "alpha/api",
            "nope*",
        ];

        assert_eq!(
            one(&sole(), &patterns),
            (
                vec![to(Backend::Tmux, &patterns)],
                owned(&["ghost/api", "nope*"]),
                Vec::new()
            )
        );
    }

    #[test]
    fn a_scope_passes_by_name_by_glob_in_either_direction_or_as_a_directory() {
        let patterns = [
            "workspace/db",
            "*",
            "alpha",
            "gamma/api",
            "[b]eta/api",
            "al*/api",
        ];

        assert_eq!(one(&sole(), &patterns).1, Vec::<String>::new());
    }

    #[test]
    fn an_empty_scope_or_a_glob_that_reaches_no_environment_fails() {
        // `work*` is no spelling of the workspace, and `gam*` reaches no environment that is present.
        let patterns = ["", "/api", "work*", "gam*"];

        assert_eq!(one(&sole(), &patterns).1, owned(&patterns));
    }

    #[test]
    fn a_glob_reaches_an_environment_that_is_only_recorded_or_only_present() {
        // `delta` is recorded and has no directory; `beta` is present and not recorded.
        let state = "[env_index]\nalpha = 1\ndelta = 3\n";
        let fixture = Fixture::new(LOOKUP, state, Script::default());

        assert_eq!(one(&fixture, &["del*", "bet*"]).1, Vec::<String>::new());
    }

    #[test]
    fn each_provider_gets_the_patterns_that_match_a_service_it_owns_in_order_and_once() {
        let pair = Pair::split();

        assert_eq!(
            several(
                &pair,
                &["alpha/api", "workspace/db", "alpha/api", "alpha/a*"]
            ),
            (
                vec![
                    to(Backend::Docker, &["workspace/db"]),
                    to(Backend::Tmux, &["alpha/api", "alpha/a*"]),
                ],
                Vec::new(),
                Vec::new()
            )
        );
    }

    #[test]
    fn a_pattern_that_matches_no_owned_service_is_unmatched_bare_or_not() {
        let pair = Pair::new(
            declaring(Ok(vec![env_service("db")])),
            declaring(Ok(vec![env_service("api")])),
        );

        assert_eq!(
            several(
                &pair,
                &["alpha/nope", "workspace", "alpha/db", "alpha/nope"]
            ),
            (
                vec![to(Backend::Docker, &["alpha/db"])],
                Vec::new(),
                owned(&["alpha/nope", "workspace"])
            )
        );
    }

    #[test]
    fn the_workspace_is_matched_by_its_literal_name_alone() {
        let pair = Pair::split();

        assert_eq!(
            several(&pair, &["*/db", "alpha/db"]),
            (Vec::new(), Vec::new(), owned(&["*/db", "alpha/db"]))
        );
        assert_eq!(
            several(&Pair::split(), &["workspace/api", "*", "workspace"]),
            (
                vec![
                    to(Backend::Docker, &["workspace"]),
                    to(Backend::Tmux, &["*"]),
                ],
                Vec::new(),
                owned(&["workspace/api"])
            )
        );
    }

    #[test]
    fn either_service_segment_may_be_the_glob() {
        let pair = Pair::new(
            declaring(Ok(vec![workspace_service("db")])),
            declaring(Ok(vec![env_service("api-*")])),
        );

        assert_eq!(
            several(&pair, &["alpha/api-web", "workspace/d?"]),
            (
                vec![
                    to(Backend::Docker, &["workspace/d?"]),
                    to(Backend::Tmux, &["alpha/api-web"]),
                ],
                Vec::new(),
                Vec::new()
            )
        );
    }

    #[test]
    fn a_provider_whose_declarations_failed_owns_nothing() {
        let pair = Pair::new(
            declaring(Ok(vec![workspace_service("db")])),
            declaring(Err(failure())),
        );

        assert_eq!(
            several(&pair, &["alpha/api"]),
            (Vec::new(), Vec::new(), owned(&["alpha/api"]))
        );
    }

    #[test]
    fn a_state_file_that_cannot_be_parsed_is_a_config_error() {
        let fixture = Fixture::new(LOOKUP, "[env_index\n", Script::default());
        let ports = fixture.ports(&NoLookup);

        let routing = route(&ports, &fixture.index(), &owned(&["alpha/api"]));

        assert!(matches!(routing, Err(DispatchError::Config(_))));
    }
}
