//! The `<env>/<repo>` patterns of a command: their parse and match, the worktrees and standalones they
//! select, and the warnings and result entries of those that are missing.
//!
//! No program is started.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::config_model::WorkspaceConfig;
use crate::diagnostics::{self, Diagnostics};
use crate::env_name::{self, Reserved};
use crate::env_selection::{EnvRule, ReachError, reach};
use crate::files::ReadFiles;
use crate::locations;
use crate::pattern_match::{fnmatchcase, is_glob};
use crate::termination::{EnvNameError, InternalError, SelectionError};
use crate::workspace_files::{location, standalone_location};

/// The `env` of the result entry of a missing standalone.
const STANDALONE_ENV: &str = "standalone";

/// One parsed `<env>/<repo>` pattern; a bare `<env>` is held as `<env>/*`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pattern {
    pub env: String,
    pub repo: String,
}

/// A worktree a command acts on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selected {
    /// The environment's name.
    pub env: String,
    /// The entry's resolved name.
    pub repo: String,
    /// `<root>/<env>/<repo>`, joined and never resolved.
    pub path: PathBuf,
    /// The entry's main branch as loaded: its own, else the workspace's.
    pub main_branch: String,
    pub pinned: bool,
    pub nested: bool,
}

/// Why a matched worktree or a standalone is not acted on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
    /// There is nothing at the path.
    Absent,
    /// What is at the path is no repository.
    NotARepository,
}

impl Missing {
    /// The `reason` of a result entry.
    fn reason(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::NotARepository => "not_a_repository",
        }
    }
}

/// What the patterns of a command select.
#[derive(Debug)]
pub struct Selection {
    /// The environments reached, in the order of the rule, whether or not a worktree of theirs matched.
    pub envs: Vec<String>,
    /// The worktrees to act on: by environment, then in merged project order.
    pub worktrees: Vec<Selected>,
    /// The matched worktrees left out, in the same order; each was warned once.
    pub missing: Vec<(Selected, Missing)>,
}

/// Why nothing was selected.
#[derive(Debug, thiserror::Error)]
pub enum SelectError {
    #[error(transparent)]
    EnvName(#[from] EnvNameError),
    #[error(transparent)]
    Selection(#[from] SelectionError),
    #[error(transparent)]
    Internal(#[from] InternalError),
}

impl From<ReachError> for SelectError {
    fn from(error: ReachError) -> Self {
        match error {
            ReachError::Selection(error) => Self::Selection(error),
            ReachError::Internal(error) => Self::Internal(error),
        }
    }
}

/// The standalones `--standalone` and `--all` reach.
#[derive(Debug)]
pub struct Standalones {
    /// The name and path of each standalone to act on, in merged order.
    pub present: Vec<(String, PathBuf)>,
    /// The name of each standalone left out, in merged order; each was warned once.
    pub missing: Vec<(String, Missing)>,
}

/// The pattern `pattern` spells.
///
/// Without a `/` it is an environment half, and the repository half is `*`. Either half of a pattern with a
/// `/` may be empty.
///
/// An empty pattern is [`SelectionError::EmptyPattern`], and one with more than one `/` is
/// [`SelectionError::NotEnvRepo`].
pub fn parse(pattern: &str) -> Result<Pattern, SelectionError> {
    if pattern.is_empty() {
        return Err(SelectionError::EmptyPattern);
    }
    let (env, repo) = pattern.split_once('/').unwrap_or((pattern, "*"));
    if repo.contains('/') {
        return Err(SelectionError::NotEnvRepo {
            pattern: pattern.to_owned(),
        });
    }
    Ok(Pattern {
        env: env.to_owned(),
        repo: repo.to_owned(),
    })
}

/// `patterns`, or the one pattern that matches every worktree when there is none.
pub(crate) fn or_every(patterns: &[Pattern]) -> Cow<'_, [Pattern]> {
    if patterns.is_empty() {
        Cow::Owned(vec![Pattern {
            env: "*".to_owned(),
            repo: "*".to_owned(),
        }])
    } else {
        Cow::Borrowed(patterns)
    }
}

/// The pattern each of `patterns` spells, in order; the first that [`parse`] refuses is the error.
pub(crate) fn parse_all(patterns: &[&String]) -> Result<Vec<Pattern>, SelectionError> {
    patterns.iter().map(|pattern| parse(pattern)).collect()
}

/// Whether the worktree `env`/`repo` matches `pattern`, each half against its own name.
pub fn matches(pattern: &Pattern, env: &str, repo: &str) -> bool {
    fnmatchcase(env, &pattern.env) && fnmatchcase(repo, &pattern.repo)
}

/// The worktrees `patterns` select among the environments they reach under `rule`.
///
/// Each literal environment half must first pass [`env_name::check`], in the order of the patterns, and then
/// be known to [`reach`]; both refusals come before any worktree is looked at. A worktree is selected when
/// any pattern matches it, and once. A selected worktree that does not exist, or is no repository, is warned
/// through `diagnostics` and answered in [`Selection::missing`].
pub fn select(
    files: &dyn ReadFiles,
    diagnostics: &mut Diagnostics<'_>,
    root: &Path,
    config: &WorkspaceConfig,
    registry: &[(String, i64)],
    patterns: &[Pattern],
    rule: EnvRule,
) -> Result<Selection, SelectError> {
    let reserved = Reserved::of(config);
    for pattern in patterns.iter().filter(|pattern| !is_glob(&pattern.env)) {
        env_name::check(&pattern.env, &reserved)?;
    }

    let mut seen = BTreeSet::new();
    let halves: Vec<String> = patterns
        .iter()
        .filter(|pattern| seen.insert(pattern.env.as_str()))
        .map(|pattern| pattern.env.clone())
        .collect();
    let envs = reach(files, root, config, registry, &halves, rule)?;

    let mut worktrees = Vec::new();
    let mut missing = Vec::new();
    for env in &envs {
        for project in &config.project_repositories {
            let repo = &project.common.name;
            if !patterns.iter().any(|pattern| matches(pattern, env, repo)) {
                continue;
            }
            let selected = Selected {
                env: env.clone(),
                repo: repo.clone(),
                path: location(root, &Path::new(env).join(repo)),
                main_branch: project.common.main_branch.clone(),
                pinned: project.pinned,
                nested: project.nested.is_some(),
            };
            match warn_if_missing(files, diagnostics, env, repo, &selected.path) {
                Some(why) => missing.push((selected, why)),
                None => worktrees.push(selected),
            }
        }
    }
    Ok(Selection {
        envs,
        worktrees,
        missing,
    })
}

/// Why the worktree `env`/`repo` at `path` cannot be acted on, if it cannot; one that cannot is warned through
/// `diagnostics`.
pub(crate) fn warn_if_missing(
    files: &dyn ReadFiles,
    diagnostics: &mut Diagnostics<'_>,
    env: &str,
    repo: &str,
    path: &Path,
) -> Option<Missing> {
    let why = absence(files, path)?;
    let fix = format!("winter-workspace env create {env}");
    warn(diagnostics, &format!("{env}/{repo}"), why, &fix);
    Some(why)
}

/// Every declared standalone, in merged order, each looked at once.
///
/// One that does not exist, or is no repository, is warned through `diagnostics` and answered in
/// [`Standalones::missing`].
pub fn standalones(
    files: &dyn ReadFiles,
    diagnostics: &mut Diagnostics<'_>,
    root: &Path,
    config: &WorkspaceConfig,
) -> Standalones {
    let mut present = Vec::new();
    let mut missing = Vec::new();
    for standalone in &config.standalone_repositories {
        let name = &standalone.common.name;
        let path = standalone_location(root, name, &standalone.path);
        match absence(files, &path) {
            Some(why) => {
                let label = format!("standalone/{name}");
                warn(diagnostics, &label, why, "winter-workspace setup");
                missing.push((name.clone(), why));
            }
            None => present.push((name.clone(), path)),
        }
    }
    Standalones { present, missing }
}

/// The `missing` member of a result document: one entry for each of `worktrees`, then one for each of
/// `standalones`, in the order given.
pub fn missing_entries(
    worktrees: &[(Selected, Missing)],
    standalones: &[(String, Missing)],
) -> Vec<Value> {
    targets_missing(worktrees, standalones)
        .map(|(env, repo, why)| json!({"env": env, "repo": repo, "reason": why.reason()}))
        .collect()
}

/// The `target_missing` events of an event stream, in the order of [`missing_entries`].
pub fn target_missing_events(
    worktrees: &[(Selected, Missing)],
    standalones: &[(String, Missing)],
) -> Vec<Value> {
    targets_missing(worktrees, standalones)
        .map(|(env, repo, why)| {
            json!({"type": "target_missing", "env": env, "repo": repo, "reason": why.reason()})
        })
        .collect()
}

/// The environment, repository, and reason of each missing target: the worktrees first.
fn targets_missing<'a>(
    worktrees: &'a [(Selected, Missing)],
    standalones: &'a [(String, Missing)],
) -> impl Iterator<Item = (&'a str, &'a str, Missing)> {
    worktrees
        .iter()
        .map(|(worktree, why)| (worktree.env.as_str(), worktree.repo.as_str(), *why))
        .chain(
            standalones
                .iter()
                .map(|(name, why)| (STANDALONE_ENV, name.as_str(), *why)),
        )
}

/// Why the checkout at `path` cannot be acted on, if it cannot. No directory above `path` is searched for a
/// repository.
pub(crate) fn absence(files: &dyn ReadFiles, path: &Path) -> Option<Missing> {
    if !files.exists(path) {
        Some(Missing::Absent)
    } else if !locations::is_repository(files, path) {
        Some(Missing::NotARepository)
    } else {
        None
    }
}

/// Warns of the missing target `label`; `fix` is the command that would put an absent one in place.
fn warn(diagnostics: &mut Diagnostics<'_>, label: &str, why: Missing, fix: &str) {
    let line = match why {
        Missing::Absent => format!("warning: {label} — missing on disk (run `{fix}`)"),
        Missing::NotARepository => format!("warning: {label} — not a git repository"),
    };
    diagnostics::notice(diagnostics.err, &line);
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use super::*;
    use crate::files::MemoryFiles;
    use crate::logging::Log;

    /// Three aliases, in the index order `zulu`, `alpha`, `mike`; the projects `web` then `api`, of which
    /// `web` has a main branch of its own and is pinned, and `inner`, which is nested.
    const CONFIG: &str = "env_aliases = [\"zulu\", \"alpha\", \"mike\"]\nmain_branch = \"trunk\"\n\n\
        [[project_repository]]\nname = \"web\"\nmain_branch = \"develop\"\npinned = true\n\n\
        [[project_repository]]\nname = \"api\"\n\n\
        [[project_repository]]\nname = \"inner\"\nnested = true\n";

    fn config() -> WorkspaceConfig {
        let files = MemoryFiles::default().with("/ws/.winter/config.toml", CONFIG.as_bytes());
        crate::config_load::load(&files, Path::new("/ws"))
            .expect("a workspace")
            .config
    }

    /// `files` with a repository at each of `worktrees`, each an `<env>/<repo>`.
    fn with_repositories(mut files: MemoryFiles, worktrees: &[&str]) -> MemoryFiles {
        for worktree in worktrees {
            files = files.with(&format!("/ws/{worktree}/.git"), b"gitdir: /elsewhere\n");
        }
        files
    }

    fn patterns(spelled: &[&str]) -> Vec<Pattern> {
        spelled
            .iter()
            .map(|pattern| parse(pattern).expect("a pattern"))
            .collect()
    }

    /// The outcome of a selection under [`EnvRule::Present`], and what it wrote to stderr.
    fn selected(files: &MemoryFiles, spelled: &[&str]) -> (Result<Selection, SelectError>, String) {
        let mut err = Vec::new();
        let outcome = select(
            files,
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            Path::new("/ws"),
            &config(),
            &[],
            &patterns(spelled),
            EnvRule::Present,
        );
        (outcome, String::from_utf8(err).expect("utf-8"))
    }

    fn labels<'a>(worktrees: impl IntoIterator<Item = &'a Selected>) -> Vec<String> {
        worktrees
            .into_iter()
            .map(|worktree| format!("{}/{}", worktree.env, worktree.repo))
            .collect()
    }

    fn pattern(env: &str, repo: &str) -> Pattern {
        Pattern {
            env: env.to_owned(),
            repo: repo.to_owned(),
        }
    }

    fn worktree(env: &str, repo: &str) -> Selected {
        Selected {
            env: env.to_owned(),
            repo: repo.to_owned(),
            path: PathBuf::from(format!("/ws/{env}/{repo}")),
            main_branch: "trunk".to_owned(),
            pinned: false,
            nested: false,
        }
    }

    #[test]
    fn an_empty_pattern_is_refused() {
        assert!(matches!(parse(""), Err(SelectionError::EmptyPattern)));
    }

    #[test]
    fn a_pattern_with_two_slashes_is_refused_as_given() {
        let error = parse("a/b/c").expect_err("a refusal");

        assert!(
            matches!(&error, SelectionError::NotEnvRepo { pattern } if pattern == "a/b/c"),
            "{error:?}"
        );
    }

    #[test]
    fn a_pattern_is_split_at_its_slash_and_a_bare_one_takes_every_repository() {
        let parsed = |spelled| parse(spelled).expect("a pattern");

        assert_eq!(parsed("alpha"), pattern("alpha", "*"));
        assert_eq!(parsed("alpha/api"), pattern("alpha", "api"));
        assert_eq!(parsed("/x"), pattern("", "x"));
        assert_eq!(parsed("x/"), pattern("x", ""));
    }

    #[test]
    fn a_star_stays_within_its_half_and_a_run_of_stars_is_one() {
        assert!(!matches(&pattern("*", "web"), "alpha", "x/web"));
        assert!(!matches(&pattern("a*", "*"), "x", "api"));
        assert!(!matches(&pattern("*i", "web"), "alpha", "api"));
        assert!(matches(&pattern("**", "a**"), "alpha", "api"));
        assert!(matches(&pattern("al*", "*"), "alpha", "api"));
    }

    #[test]
    fn a_literal_half_is_exact_and_case_sensitive() {
        let literal = pattern("alpha", "api");

        assert!(matches(&literal, "alpha", "api"));
        for (env, repo) in [("Alpha", "api"), ("alpha", "API"), ("alphas", "api")] {
            assert!(!matches(&literal, env, repo), "{env}/{repo}");
        }
    }

    #[test]
    fn a_worktree_two_patterns_match_is_selected_once() {
        let files = with_repositories(MemoryFiles::default(), &["alpha/api"]);

        let (outcome, warnings) = selected(&files, &["alpha/api", "a*/a*"]);

        assert_eq!(
            labels(&outcome.expect("a selection").worktrees),
            ["alpha/api"]
        );
        assert_eq!(warnings, "");
    }

    #[test]
    fn worktrees_come_by_environment_and_then_in_merged_project_order() {
        let files = with_repositories(
            MemoryFiles::default(),
            &["alpha/api", "alpha/web", "zulu/api", "zulu/web"],
        );

        let (outcome, _) = selected(&files, &["alpha/api", "alpha/web", "zulu/api", "z*/web"]);

        assert_eq!(
            labels(&outcome.expect("a selection").worktrees),
            ["zulu/web", "zulu/api", "alpha/web", "alpha/api"]
        );
    }

    #[test]
    fn a_selected_worktree_carries_what_its_entry_declares() {
        let files = with_repositories(
            MemoryFiles::default(),
            &["alpha/web", "alpha/api", "alpha/inner"],
        );

        let (outcome, _) = selected(&files, &["alpha"]);

        assert_eq!(
            outcome.expect("a selection").worktrees,
            [
                Selected {
                    main_branch: "develop".to_owned(),
                    pinned: true,
                    ..worktree("alpha", "web")
                },
                worktree("alpha", "api"),
                Selected {
                    nested: true,
                    ..worktree("alpha", "inner")
                },
            ]
        );
    }

    #[test]
    fn a_reached_environment_is_listed_though_no_repository_of_it_matched() {
        let files = with_repositories(MemoryFiles::default(), &["alpha/api", "zulu/api"]);

        let (outcome, warnings) = selected(&files, &["alpha/nothing", "zulu/api"]);
        let outcome = outcome.expect("a selection");

        assert_eq!(outcome.envs, ["zulu", "alpha"]);
        assert_eq!(labels(&outcome.worktrees), ["zulu/api"]);
        assert_eq!(warnings, "");
    }

    #[test]
    fn every_literal_name_is_checked_before_any_environment_is_looked_for() {
        // `yankee` names no environment, and comes first.
        let (outcome, warnings) = selected(&MemoryFiles::default(), &["yankee", "projects/x"]);
        let error = outcome.expect_err("a refusal");

        assert!(
            matches!(
                &error,
                SelectError::EnvName(EnvNameError::Reserved { name, .. }) if name == "projects"
            ),
            "{error:?}"
        );
        assert_eq!(warnings, "");
    }

    #[test]
    fn an_empty_environment_half_is_refused_as_a_name() {
        let (outcome, _) = selected(&MemoryFiles::default(), &["/x"]);

        assert!(matches!(
            outcome,
            Err(SelectError::EnvName(EnvNameError::Empty))
        ));
    }

    #[test]
    fn a_literal_name_of_no_environment_is_refused() {
        let (outcome, _) = selected(&MemoryFiles::default(), &["*", "yankee"]);
        let error = outcome.expect_err("a refusal");

        assert!(
            matches!(
                &error,
                SelectError::Selection(SelectionError::UnknownEnv { env, .. }) if env == "yankee"
            ),
            "{error:?}"
        );
    }

    #[test]
    fn a_failure_to_list_the_environments_is_internal() {
        let files = MemoryFiles::default().failing_dir("/ws/alpha", ErrorKind::PermissionDenied);

        let (outcome, _) = selected(&files, &["*"]);

        assert!(matches!(outcome, Err(SelectError::Internal(_))));
    }

    #[test]
    fn a_missing_worktree_is_warned_once_and_left_out() {
        // `web` is a repository, `api` is a directory with no `.git`, and `inner` is a dangling link.
        let files = with_repositories(MemoryFiles::default(), &["alpha/web"])
            .dir("/ws/alpha/api")
            .link("/ws/alpha/inner", "/gone");

        let (outcome, warnings) = selected(&files, &["alpha", "alpha/*"]);
        let outcome = outcome.expect("a selection");

        assert_eq!(labels(&outcome.worktrees), ["alpha/web"]);
        assert_eq!(
            labels(outcome.missing.iter().map(|(worktree, _)| worktree)),
            ["alpha/api", "alpha/inner"]
        );
        assert_eq!(
            outcome
                .missing
                .iter()
                .map(|(_, why)| *why)
                .collect::<Vec<_>>(),
            [Missing::NotARepository, Missing::Absent]
        );
        assert_eq!(
            warnings,
            "warning: alpha/api — not a git repository\n\
             warning: alpha/inner — missing on disk (run `winter-workspace env create alpha`)\n"
        );
    }

    #[test]
    fn the_entries_and_events_of_missing_targets_name_the_worktrees_first() {
        let worktrees = [(worktree("alpha", "api"), Missing::Absent)];
        let standalones = [("docs".to_owned(), Missing::NotARepository)];

        assert_eq!(
            missing_entries(&worktrees, &standalones),
            [
                json!({"env": "alpha", "repo": "api", "reason": "absent"}),
                json!({"env": "standalone", "repo": "docs", "reason": "not_a_repository"}),
            ]
        );
        assert_eq!(
            target_missing_events(&worktrees, &standalones),
            [
                json!({"type": "target_missing", "env": "alpha", "repo": "api", "reason": "absent"}),
                json!({"type": "target_missing", "env": "standalone", "repo": "docs",
                       "reason": "not_a_repository"}),
            ]
        );
    }
}
