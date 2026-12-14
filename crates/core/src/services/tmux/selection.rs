//! What a target or a pattern list selects in a tmux scope: exact declared names, resolved before any action
//! touches tmux.
//!
//! Pure: it reads no session and starts no program. The owned scopes a scope glob expands over come from the
//! caller, and every glob is the `fnmatchcase` of the provider contract.

use super::client::owns;
use super::declarations::{Declarations, ServiceDecl};
use crate::pattern_match::{fnmatchcase, is_glob};
use crate::scope_env::WORKSPACE_SCOPE as WORKSPACE;
use crate::services::provider::ProviderFailure;

/// The services of one scope an action covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selected {
    /// Every declared service of the scope.
    Whole,
    /// Exactly these declared names, in declaration order.
    Names(Vec<String>),
}

/// The services one scope of a pattern list covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeSelection {
    pub scope: String,
    /// Declared names, each once, in declaration order.
    pub services: Vec<String>,
}

/// The declared services of `scope`: the workspace's, or those of a feature environment.
pub(super) fn declared_in<'d>(declarations: &'d Declarations, scope: &str) -> &'d [ServiceDecl] {
    if scope == WORKSPACE {
        &declarations.workspace_services
    } else {
        &declarations.services
    }
}

/// What `service` selects among the `declared` services of `scope`. `with_dependencies` is set for `up` and
/// clear for `down` and `status`.
///
/// An absent service or `*` is `Whole`; a glob selects the names it matches. `up` adds, transitively, every
/// service a selected one names locally in `depends_on`: bare, or qualified by this scope. A selection that
/// names every declared service is `Whole`.
pub fn select_target(
    scope: &str,
    declared: &[ServiceDecl],
    service: Option<&str>,
    with_dependencies: bool,
) -> Result<Selected, ProviderFailure> {
    let glob = match service {
        None | Some("*") => return Ok(Selected::Whole),
        Some(glob) => glob,
    };
    let mut chosen: Vec<bool> = declared
        .iter()
        .map(|decl| fnmatchcase(&decl.name, glob))
        .collect();
    if !chosen.contains(&true) {
        return Err(unmatched(&[format!("{scope}/{glob}")]));
    }
    if with_dependencies {
        let mut pending: Vec<usize> = (0..declared.len()).filter(|at| chosen[*at]).collect();
        while let Some(at) = pending.pop() {
            for dep in &declared[at].depends_on {
                let local = match dep.split_once('/') {
                    Some((dep_scope, local)) if dep_scope == scope => local,
                    Some(_) => continue,
                    None => dep.as_str(),
                };
                if let Some(found) = declared.iter().position(|decl| decl.name == local)
                    && !chosen[found]
                {
                    chosen[found] = true;
                    pending.push(found);
                }
            }
        }
    }
    if chosen.iter().all(|taken| *taken) {
        return Ok(Selected::Whole);
    }
    Ok(Selected::Names(
        declared
            .iter()
            .zip(chosen)
            .filter(|(_, taken)| *taken)
            .map(|(decl, _)| decl.name.clone())
            .collect(),
    ))
}

/// The scopes and services a pattern list of `restart` or `logs` selects. Each pattern is `<scope>/<service>`
/// or a bare `<scope>`, which covers every service of the scope.
///
/// `workspace` selects the workspace scope; a scope glob selects the `owned` scopes it matches, in the order
/// given, never `workspace`; a literal selects that scope. Each candidate scope gets the declared names the
/// service segment matches, each once; scopes keep their first-selected order, with `workspace` first when
/// `workspace_first`. Patterns that select nothing are one failure naming every one of them.
pub fn select_patterns(
    declarations: &Declarations,
    owned: &[String],
    patterns: &[String],
    workspace_first: bool,
) -> Result<Vec<ScopeSelection>, ProviderFailure> {
    let mut selected: Vec<ScopeSelection> = Vec::new();
    let mut empty: Vec<String> = Vec::new();
    for pattern in patterns {
        let (scope_glob, service_glob) = pattern.split_once('/').unwrap_or((pattern, "*"));
        let scopes: Vec<&str> = if is_glob(scope_glob) {
            owned
                .iter()
                .map(String::as_str)
                .filter(|scope| *scope != WORKSPACE && fnmatchcase(scope, scope_glob))
                .collect()
        } else {
            vec![scope_glob]
        };
        let mut any = false;
        for scope in scopes {
            let names: Vec<&str> = declared_in(declarations, scope)
                .iter()
                .map(|decl| decl.name.as_str())
                .filter(|name| fnmatchcase(name, service_glob))
                .collect();
            if names.is_empty() {
                continue;
            }
            any = true;
            let at = selected
                .iter()
                .position(|entry| entry.scope == scope)
                .unwrap_or_else(|| {
                    selected.push(ScopeSelection {
                        scope: scope.to_owned(),
                        services: Vec::new(),
                    });
                    selected.len() - 1
                });
            for name in names {
                if !selected[at].services.iter().any(|have| have == name) {
                    selected[at].services.push(name.to_owned());
                }
            }
        }
        if !any && !empty.contains(pattern) {
            empty.push(pattern.clone());
        }
    }
    if !empty.is_empty() {
        return Err(unmatched(&empty));
    }
    // Restore declaration order within each scope.
    for entry in &mut selected {
        let declared = declared_in(declarations, &entry.scope);
        entry.services.sort_by_key(|name| {
            declared
                .iter()
                .position(|decl| decl.name == *name)
                .unwrap_or(usize::MAX)
        });
    }
    if workspace_first {
        selected.sort_by_key(|entry| entry.scope != WORKSPACE);
    }
    Ok(selected)
}

/// The scopes of the sessions `rows` lists that `root` owns, named `<prefix>-<scope>`, in the order listed,
/// without `workspace`.
pub fn owned_scopes(rows: &[super::client::SessionRow], root: &str, prefix: &str) -> Vec<String> {
    rows.iter()
        .filter(|row| {
            !row.scope.is_empty()
                && row.scope != WORKSPACE
                && owns(row, root, &row.scope)
                && row.name == format!("{prefix}-{}", row.scope)
        })
        .map(|row| row.scope.clone())
        .collect()
}

fn unmatched(patterns: &[String]) -> ProviderFailure {
    let named: Vec<String> = patterns
        .iter()
        .map(|pattern| format!("pattern '{pattern}' matched no services"))
        .collect();
    ProviderFailure {
        kind: crate::services::provider::ProviderFailureKind::Other,
        exit: 1,
        message: named.join("; "),
    }
}

#[cfg(test)]
mod tests {
    use super::super::client::SessionRow;
    use super::super::declarations::{LogConfig, LogMode, PaneTarget};
    use super::*;

    fn decl(name: &str, depends_on: &[&str]) -> ServiceDecl {
        ServiceDecl {
            name: name.to_owned(),
            target: PaneTarget { window: 0, pane: 0 },
            cmd: "x".to_owned(),
            log: LogMode::File,
            health: None,
            startup: None,
            port: None,
            cwd: None,
            depends_on: depends_on.iter().map(|dep| (*dep).to_owned()).collect(),
            env: Vec::new(),
        }
    }

    fn list(names: &[&str]) -> Vec<ServiceDecl> {
        names.iter().map(|name| decl(name, &[])).collect()
    }

    fn names(selected: &Selected) -> Vec<&str> {
        match selected {
            Selected::Names(names) => names.iter().map(String::as_str).collect(),
            Selected::Whole => panic!("whole"),
        }
    }

    #[test]
    fn a_glob_selects_the_names_it_matches() {
        let declared = list(&["api", "api-worker", "web"]);
        let selected = select_target("alpha", &declared, Some("api*"), true).expect("selected");
        assert_eq!(names(&selected), ["api", "api-worker"]);
        assert_eq!(
            select_target("alpha", &declared, Some("*"), true).expect("selected"),
            Selected::Whole
        );
        assert_eq!(
            select_target("alpha", &declared, None, false).expect("selected"),
            Selected::Whole
        );
    }

    #[test]
    fn a_glob_matching_nothing_fails_naming_scope_and_glob() {
        let declared = list(&["api", "web"]);
        let failure = select_target("alpha", &declared, Some("x*"), true).expect_err("fails");
        assert_eq!(failure.exit, 1);
        assert_eq!(failure.message, "pattern 'alpha/x*' matched no services");
    }

    #[test]
    fn up_adds_the_transitive_local_dependencies() {
        let declared = vec![
            decl("db", &[]),
            decl("api", &["db"]),
            decl("web", &["api"]),
            decl("docs", &[]),
        ];
        let selected = select_target("alpha", &declared, Some("web"), true).expect("selected");
        assert_eq!(names(&selected), ["db", "api", "web"]);
        let without = select_target("alpha", &declared, Some("web"), false).expect("selected");
        assert_eq!(names(&without), ["web"]);
        let all = &declared[..3];
        assert_eq!(
            select_target("alpha", all, Some("web"), true).expect("selected"),
            Selected::Whole
        );
    }

    #[test]
    fn a_dependency_of_another_scope_adds_nothing() {
        let declared = vec![decl("x", &[]), decl("web", &["other/x", "alpha/x"])];
        let selected = select_target("alpha", &declared, Some("web"), true).expect("selected");
        assert_eq!(selected, Selected::Whole);
        let declared = vec![decl("x", &[]), decl("web", &["other/x"]), decl("z", &[])];
        let selected = select_target("alpha", &declared, Some("web"), true).expect("selected");
        assert_eq!(names(&selected), ["web"]);
    }

    fn row(name: &str, workspace: &str, scope: &str) -> SessionRow {
        SessionRow {
            name: name.to_owned(),
            workspace: workspace.to_owned(),
            scope: scope.to_owned(),
        }
    }

    #[test]
    fn owned_scopes_are_this_workspaces_marked_feature_sessions() {
        let rows = [
            row("winter-alpha", "/w", "alpha"),
            row("winter-workspace", "/w", "workspace"),
            row("winter-gamma", "/other", "gamma"),
            row("winter-delta", "", ""),
            row("winter-beta", "/w", "beta"),
        ];
        assert_eq!(owned_scopes(&rows, "/w", "winter"), ["alpha", "beta"]);
    }

    fn declarations() -> Declarations {
        Declarations {
            session_prefix: None,
            env_file: None,
            layout_hook: None,
            workspace_layout_hook: None,
            logs: LogConfig::default(),
            services: list(&["api", "web"]),
            workspace_services: list(&["db"]),
        }
    }

    fn owned() -> Vec<String> {
        vec!["alpha".to_owned(), "beta".to_owned()]
    }

    fn patterns(list: &[&str]) -> Vec<String> {
        list.iter().map(|pattern| (*pattern).to_owned()).collect()
    }

    #[test]
    fn a_scope_glob_selects_owned_scopes_alone() {
        let selected =
            select_patterns(&declarations(), &owned(), &patterns(&["*/api"]), false).expect("ok");
        let scopes: Vec<&str> = selected.iter().map(|entry| entry.scope.as_str()).collect();
        assert_eq!(scopes, ["alpha", "beta"]);
        assert!(selected.iter().all(|entry| entry.services == ["api"]));
    }

    #[test]
    fn restart_puts_the_workspace_first() {
        let selected = select_patterns(
            &declarations(),
            &owned(),
            &patterns(&["alpha/api", "workspace/db"]),
            true,
        )
        .expect("ok");
        let scopes: Vec<&str> = selected.iter().map(|entry| entry.scope.as_str()).collect();
        assert_eq!(scopes, ["workspace", "alpha"]);
    }

    #[test]
    fn patterns_selecting_nothing_are_one_failure_naming_each() {
        let failure = select_patterns(
            &declarations(),
            &owned(),
            &patterns(&["alpha/nope", "alpha/api", "beta/x"]),
            true,
        )
        .expect_err("fails");
        assert_eq!(
            failure.message,
            "pattern 'alpha/nope' matched no services; pattern 'beta/x' matched no services"
        );
    }

    #[test]
    fn services_repeat_once_in_declaration_order() {
        let selected = select_patterns(
            &declarations(),
            &owned(),
            &patterns(&["alpha/web", "alpha/*"]),
            false,
        )
        .expect("ok");
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].services, ["api", "web"]);
    }
}
