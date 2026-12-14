//! The restack of a chain of environments. This file holds the chain, the plan of `ws restack` with its
//! refusals, its errors, and the git reads of a link.
//!
//! A link is one environment of the chain and its predecessor, the environment or BASE below it.
//!
//! Each read is of the worktree at `path` of the repository `repo` and opens one operation span. In every
//! read, a git that cannot be started is [`GitFailure::Internal`].

pub(crate) mod execute;

use std::ffi::OsStr;
use std::iter;
use std::path::{Path, PathBuf};

use crate::config_load;
use crate::config_model::Workspace;
use crate::git::{
    self, GitFailure, REPO_ATTRIBUTE, REPO_ERROR_TYPE, REV_PARSE_SPAN, SYMBOLIC_REF_SPAN, Sha,
};
use crate::locations;
use crate::ports::Ports;
use crate::programs::Exit;
use crate::ref_tokens::{self, RefTokenError};
use crate::termination::{ConfigError, GitOperation, InternalError, RepoError, RepoMessage};

const MERGE_BASE_SPAN: &str = "git merge-base";

/// A chain as its tokens give it: the environments, top of the stack first, the BASE below the last of them,
/// and the cut, the boundary the user gives for the bottom link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chain {
    pub envs: Vec<String>,
    pub base: String,
    pub cut: Option<String>,
}

impl Chain {
    /// Each link as its environment and its predecessor, both as typed, top first.
    fn links(&self) -> impl Iterator<Item = (&str, &str)> {
        let predecessors = self.envs.iter().skip(1).chain(iter::once(&self.base));
        self.envs
            .iter()
            .zip(predecessors)
            .map(|(env, predecessor)| (env.as_str(), predecessor.as_str()))
    }
}

/// The chain of the tokens `ENV... BASE`, whose last is BASE. Nothing is read, and the first violation is the
/// one returned: fewer than two tokens, then an ENV that is no literal environment name, in the order given,
/// then an empty BASE.
pub fn chain(tokens: &[String], cut: Option<String>) -> Result<Chain, ChainError> {
    let Some((base, envs)) = tokens.split_last().filter(|(_, envs)| !envs.is_empty()) else {
        return Err(ChainError::OneToken);
    };
    for env in envs {
        let element = || env.clone();
        if env.is_empty() {
            return Err(ChainError::EmptyElement);
        }
        if env.contains(['*', '?', '[']) {
            return Err(ChainError::GlobElement { element: element() });
        }
        if env.contains('/') {
            return Err(ChainError::ScopedElement { element: element() });
        }
    }
    if base.is_empty() {
        return Err(ChainError::EmptyBase);
    }
    Ok(Chain {
        envs: envs.to_vec(),
        base: base.clone(),
        cut,
    })
}

/// Why a link keeps the chain from being restacked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// An environment of the chain, BASE, or the cut names nothing where it is needed.
    MissingRef,
    /// A tracked file has a change.
    Dirty,
    /// A rebase is stopped.
    RebaseInProgress,
    /// `HEAD` is not on the branch of the environment.
    DetachedHead,
    /// The chain repeats a value, or a link reads as typed bottom first.
    InvertedOrder,
    /// Git finds no fork point from the predecessor.
    UnknownBoundary,
    /// Neither the cut nor the predecessor is in the branch of the environment.
    CutNotAncestor,
}

/// One refusal of a link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRefusal {
    pub result: Refusal,
    pub env: String,
    /// As typed.
    pub predecessor: String,
    /// Sorted. Empty for a repeat, and for an environment or BASE that is missing.
    pub repos: Vec<String>,
    /// What is missing, as the environment, BASE as typed, or `--cut`; or the cut that is repeated.
    pub element: Option<String>,
}

/// Where the boundary of a link came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    ForkPoint,
    Cut,
}

/// One repository of a link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkRepo {
    pub repo_name: String,
    /// The object below the commits to replay, as it was when planned. `None`, as is `source`, when the link
    /// skips the repository.
    pub boundary: Option<Sha>,
    pub source: Option<Source>,
    /// The ref of the predecessor in this repository: BASE with its tokens expanded on the bottom link, and
    /// the full branch name on every other.
    pub pred_ref: String,
}

/// An environment and its predecessor, as typed, with every repository of the link in configuration order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub env: String,
    pub predecessor: String,
    pub repos: Vec<LinkRepo>,
}

/// What a chain comes to before anything moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Every refusal, top link first within each step of the checks. No link is built.
    Refused(Vec<PlanRefusal>),
    /// The links, the bottom one first, which is the order they run in, and the root of the workspace.
    Links { root: PathBuf, links: Vec<Link> },
}

/// The plan alone, or the plan and the report of its execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Restacked {
    Refused(Vec<PlanRefusal>),
    /// An unrefused dry run; nothing was written.
    Planned(Vec<Link>),
    Ran {
        links: Vec<Link>,
        report: execute::Report,
    },
}

/// Plans afresh, then executes only an unrefused plan without `dry_run`. Planning errors and refusals
/// leave every worktree untouched; a stopped execution keeps its original links and its report.
pub(crate) fn run(
    ports: &Ports<'_>,
    start: &Path,
    chain: &Chain,
    dry_run: bool,
) -> Result<Restacked, RestackError> {
    match plan(ports, start, chain)? {
        Plan::Refused(refusals) => Ok(Restacked::Refused(refusals)),
        Plan::Links { links, .. } if dry_run => Ok(Restacked::Planned(links)),
        Plan::Links { root, links } => {
            let report = execute::execute(ports, &root, &links);
            Ok(Restacked::Ran { links, report })
        }
    }
}

/// BASE and the cut as they read in one repository.
struct Expanded<'w> {
    repo: &'w str,
    base: String,
    cut: Option<String>,
}

/// The refs of one link and what they name in each repository.
struct LinkRead<'c> {
    env: &'c str,
    predecessor: &'c str,
    env_ref: String,
    repos: Vec<RepoRead<'c>>,
}

struct RepoRead<'c> {
    repo: &'c str,
    path: PathBuf,
    pred_ref: String,
    /// The cut, on the bottom link alone.
    cut: Option<&'c str>,
    env_tip: Option<Sha>,
    pred_tip: Option<Sha>,
}

/// A repository of a link that has a boundary.
struct Bounded<'r> {
    repo: &'r str,
    path: &'r Path,
    env_tip: &'r str,
    pred_tip: &'r str,
    boundary: Sha,
}

/// Plans the restack of `chain` in the workspace of `start`. Nothing is written.
///
/// The workspace is loaded first. A value the chain repeats is then the one refusal, and a token of BASE or of
/// the cut that cannot be expanded for a repository that is not pinned ends the plan, both before git is
/// started. Otherwise every link is read in each such repository, and the chain is refused for every reason
/// found, or each boundary is frozen.
pub fn plan(ports: &Ports<'_>, start: &Path, chain: &Chain) -> Result<Plan, RestackError> {
    let workspace = config_load::load(ports.files, start)
        .map_err(|error| RestackError::Config(Box::new(error)))?;
    plan_workspace(ports, workspace, chain)
}

fn plan_workspace(
    ports: &Ports<'_>,
    workspace: Workspace,
    chain: &Chain,
) -> Result<Plan, RestackError> {
    if let Some(refusal) = repeated(chain) {
        return Ok(Plan::Refused(vec![refusal]));
    }
    let expanded = expansions(&workspace, chain)?;
    let reads = read_links(ports, &workspace.root, &expanded, chain)?;
    let mut refusals = missing_refs(&reads);
    let mut links = Vec::new();
    for read in &reads {
        links.push(check_link(ports, read, &mut refusals)?);
    }
    if !refusals.is_empty() {
        return Ok(Plan::Refused(refusals));
    }
    links.reverse();
    Ok(Plan::Links {
        root: workspace.root,
        links,
    })
}

fn refusal(
    result: Refusal,
    (env, predecessor): (&str, &str),
    repos: &[&str],
    element: Option<&str>,
) -> PlanRefusal {
    let mut repos: Vec<String> = repos.iter().map(|&repo| repo.to_owned()).collect();
    repos.sort();
    PlanRefusal {
        result,
        env: env.to_owned(),
        predecessor: predecessor.to_owned(),
        repos,
        element: element.map(str::to_owned),
    }
}

/// The refusal of a value that occurs twice among the environments and BASE, or else of a cut that is one of
/// them.
fn repeated(chain: &Chain) -> Option<PlanRefusal> {
    let values: Vec<&str> = chain
        .envs
        .iter()
        .chain(iter::once(&chain.base))
        .map(String::as_str)
        .collect();
    let twice = values
        .iter()
        .enumerate()
        .find(|&(at, value)| values[at + 1..].contains(value));
    let (link, element) = match twice {
        Some((_, &value)) => (chain.links().find(|&(env, _)| env == value)?, None),
        None => {
            let cut = chain.cut.as_deref().filter(|cut| values.contains(cut))?;
            (chain.links().last()?, Some(cut))
        }
    };
    Some(refusal(Refusal::InvertedOrder, link, &[], element))
}

/// BASE and the cut expanded for each project that is not pinned, in configuration order.
fn expansions<'w>(
    workspace: &'w Workspace,
    chain: &Chain,
) -> Result<Vec<Expanded<'w>>, RestackError> {
    workspace
        .config
        .project_repositories
        .iter()
        .filter(|project| !project.pinned)
        .map(|project| {
            let repo = project.common.name.as_str();
            let expand = |r#ref: &str| {
                ref_tokens::expand(r#ref, repo, &project.common.main_branch)
                    .map_err(RestackError::RefToken)
            };
            Ok(Expanded {
                repo,
                base: expand(&chain.base)?,
                cut: chain.cut.as_deref().map(expand).transpose()?,
            })
        })
        .collect()
}

/// The tips of every link in every repository, top link first. A branch is named in full, so that a tag of the
/// same name never stands in for it.
fn read_links<'c>(
    ports: &Ports<'_>,
    root: &Path,
    expanded: &'c [Expanded<'c>],
    chain: &'c Chain,
) -> Result<Vec<LinkRead<'c>>, GitFailure> {
    let bottom = chain.envs.len().saturating_sub(1);
    let mut links = Vec::new();
    for (at, (env, predecessor)) in chain.links().enumerate() {
        let env_ref = format!("refs/heads/{env}");
        let mut repos = Vec::new();
        for Expanded { repo, base, cut } in expanded {
            let path = root.join(env).join(repo);
            let (pred_ref, cut) = if at == bottom {
                (base.clone(), cut.as_deref())
            } else {
                (format!("refs/heads/{predecessor}"), None)
            };
            let env_tip = tip(ports, repo, &path, &env_ref)?;
            let pred_tip = tip(ports, repo, &path, &pred_ref)?;
            repos.push(RepoRead {
                repo,
                path,
                pred_ref,
                cut,
                env_tip,
                pred_tip,
            });
        }
        links.push(LinkRead {
            env,
            predecessor,
            env_ref,
            repos,
        });
    }
    Ok(links)
}

/// The refusals of an environment that no repository has, top link first, then that of a BASE that no
/// repository with the bottom environment has.
fn missing_refs(links: &[LinkRead<'_>]) -> Vec<PlanRefusal> {
    let missing = |link: &LinkRead<'_>, element| {
        let named = (link.env, link.predecessor);
        refusal(Refusal::MissingRef, named, &[], Some(element))
    };
    let mut refusals: Vec<PlanRefusal> = links
        .iter()
        .filter(|link| link.repos.iter().all(|repo| repo.env_tip.is_none()))
        .map(|link| missing(link, link.env))
        .collect();
    if let Some(bottom) = links.last() {
        let mut holding = bottom
            .repos
            .iter()
            .filter(|repo| repo.env_tip.is_some())
            .peekable();
        if holding.peek().is_some() && holding.all(|repo| repo.pred_tip.is_none()) {
            refusals.push(missing(bottom, bottom.predecessor));
        }
    }
    refusals
}

/// Checks the repositories that participate in a link, those where both its tips resolve: their safety, then
/// their boundaries, then the order of the link. Each reason found is added to `refusals`.
fn check_link(
    ports: &Ports<'_>,
    link: &LinkRead<'_>,
    refusals: &mut Vec<PlanRefusal>,
) -> Result<Link, GitFailure> {
    let named = (link.env, link.predecessor);
    let (mut dirty, mut stopped, mut detached) = (Vec::new(), Vec::new(), Vec::new());
    for read in &link.repos {
        if read.env_tip.is_none() || read.pred_tip.is_none() {
            continue;
        }
        let (repo, path) = (read.repo, read.path.as_path());
        if git::dirty(ports.programs, ports.tracer, repo, path)? {
            dirty.push(repo);
        }
        if rebasing(ports, repo, path)? {
            stopped.push(repo);
        }
        if branch(ports, repo, path)?.as_deref() != Some(link.env) {
            detached.push(repo);
        }
    }
    for (result, repos) in [
        (Refusal::Dirty, dirty),
        (Refusal::RebaseInProgress, stopped),
        (Refusal::DetachedHead, detached),
    ] {
        if !repos.is_empty() {
            refusals.push(refusal(result, named, &repos, None));
        }
    }

    let (mut no_cut, mut not_ancestor, mut unknown) = (Vec::new(), Vec::new(), Vec::new());
    let mut bounded = Vec::new();
    let mut repos = Vec::new();
    for read in &link.repos {
        let (repo, path) = (read.repo, read.path.as_path());
        let mut found = None;
        if let (Some(env_tip), Some(pred_tip)) = (&read.env_tip, &read.pred_tip) {
            match read.cut {
                Some(cut) => match tip(ports, repo, path, cut)? {
                    None => no_cut.push(repo),
                    // The second answer is that of a repository already replayed onto its predecessor.
                    Some(cut_tip)
                        if ancestor(ports, repo, path, &cut_tip, env_tip)?
                            || ancestor(ports, repo, path, pred_tip, env_tip)? =>
                    {
                        found = Some((cut_tip, Source::Cut));
                    }
                    Some(_) => not_ancestor.push(repo),
                },
                None => match fork(ports, repo, path, &read.pred_ref, &link.env_ref)? {
                    Some(forked) => found = Some((forked, Source::ForkPoint)),
                    None => unknown.push(repo),
                },
            }
            if let Some((boundary, _)) = &found {
                bounded.push(Bounded {
                    repo,
                    path,
                    env_tip,
                    pred_tip,
                    boundary: boundary.clone(),
                });
            }
        }
        let (boundary, source) = found.unzip();
        repos.push(LinkRepo {
            repo_name: repo.to_owned(),
            boundary,
            source,
            pred_ref: read.pred_ref.clone(),
        });
    }
    for (result, repos, element) in [
        (Refusal::MissingRef, no_cut, Some("--cut")),
        (Refusal::CutNotAncestor, not_ancestor, None),
        (Refusal::UnknownBoundary, unknown, None),
    ] {
        if !repos.is_empty() {
            refusals.push(refusal(result, named, &repos, element));
        }
    }
    if inverted(ports, &bounded)? {
        let repos: Vec<&str> = bounded.iter().map(|bounded| bounded.repo).collect();
        refusals.push(refusal(Refusal::InvertedOrder, named, &repos, None));
    }

    Ok(Link {
        env: link.env.to_owned(),
        predecessor: link.predecessor.to_owned(),
        repos,
    })
}

/// Whether a link reads as typed bottom first: in every repository with a boundary, of which there is one at
/// least, the environment is strictly behind its predecessor, and in none is it at its boundary. A chain typed
/// backwards in another shape is not detected.
fn inverted(ports: &Ports<'_>, bounded: &[Bounded<'_>]) -> Result<bool, GitFailure> {
    let may_be = !bounded.is_empty()
        && bounded
            .iter()
            .all(|read| read.env_tip != read.boundary.as_str() && read.env_tip != read.pred_tip);
    if !may_be {
        return Ok(false);
    }
    for read in bounded {
        if !ancestor(ports, read.repo, read.path, read.env_tip, read.pred_tip)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The id of the object `ref` names, which for an annotated tag is that of the tag and not of its commit.
/// `None` when `ref` names no object, the worktree is missing, or `path` is no repository. Git takes a full
/// object id as it is written, without looking for the object, so such a `ref` is answered whether or not the
/// repository holds it.
///
/// A caller that means a branch passes its full name, so that a tag of the same name never stands in for it.
pub fn tip(
    ports: &Ports<'_>,
    repo: &str,
    path: &Path,
    r#ref: &str,
) -> Result<Option<Sha>, GitFailure> {
    // Git searches the directories above `path`, so it would answer for a repository that holds it.
    if !locations::is_repository(ports.files, path) {
        let _span = ports
            .tracer
            .operation(REV_PARSE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
        return Ok(None);
    }
    git::quiet_verified(ports.programs, ports.tracer, repo, path, OsStr::new(r#ref))
}

/// Whether `a` is `b` or one of its ancestors. False when git cannot tell, the worktree is missing, or `path`
/// is no repository.
pub fn ancestor(
    ports: &Ports<'_>,
    repo: &str,
    path: &Path,
    a: &str,
    b: &str,
) -> Result<bool, GitFailure> {
    let _span = ports
        .tracer
        .operation(MERGE_BASE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    if !locations::is_repository(ports.files, path) {
        return Ok(false);
    }
    let args = ["merge-base", "--is-ancestor", a, b];
    Ok(git::run(ports.programs, path, &args)?.exit == Exit::Code(0))
}

/// The commit at which `env_ref` forked from `pred_ref`, found through the reflog of `pred_ref`, so that it
/// survives a rewrite of that ref. `None` when git finds none, the worktree is missing, or `path` is no
/// repository; there is no fallback to the merge base.
pub fn fork(
    ports: &Ports<'_>,
    repo: &str,
    path: &Path,
    pred_ref: &str,
    env_ref: &str,
) -> Result<Option<Sha>, GitFailure> {
    let _span = ports
        .tracer
        .operation(MERGE_BASE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    if !locations::is_repository(ports.files, path) {
        return Ok(None);
    }
    let args = ["merge-base", "--fork-point", pred_ref, env_ref];
    let finished = git::run(ports.programs, path, &args)?;
    let sha = String::from_utf8_lossy(&finished.stdout).trim().to_owned();
    Ok((finished.exit == Exit::Code(0) && !sha.is_empty()).then_some(sha))
}

/// Whether a rebase of either backend is stopped in the worktree. False when the worktree is missing or
/// `path` is no repository; a marker git cannot locate counts as absent.
pub fn rebasing(ports: &Ports<'_>, repo: &str, path: &Path) -> Result<bool, GitFailure> {
    let _span = ports
        .tracer
        .operation(REV_PARSE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    if !locations::is_repository(ports.files, path) {
        return Ok(false);
    }
    for marker in ["rebase-merge", "rebase-apply"] {
        let finished = git::run(ports.programs, path, &git_path_args(marker))?;
        if finished.exit == Exit::Code(0) && ports.files.exists(&git_path(path, finished.stdout)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The arguments that ask git where `entry` of the git directory of a worktree is.
fn git_path_args(entry: &str) -> [&str; 3] {
    ["rev-parse", "--git-path", entry]
}

/// The path git answered [`git_path_args`] with in the worktree at `path`: git names the entry absolutely, or
/// relative to the worktree.
fn git_path(path: &Path, stdout: Vec<u8>) -> PathBuf {
    path.join(git::line(stdout))
}

/// The branch `HEAD` is on, or `None` when it is detached.
///
/// Unlike the other reads, a worktree that is missing, that is no repository, or that git cannot answer for is
/// an error.
pub fn branch(ports: &Ports<'_>, repo: &str, path: &Path) -> Result<Option<String>, GitFailure> {
    let operation = GitOperation::TrackingRead;
    if !locations::is_repository(ports.files, path) {
        let mut span = ports
            .tracer
            .operation(SYMBOLIC_REF_SPAN, &[(REPO_ATTRIBUTE, repo)]);
        span.failed(REPO_ERROR_TYPE);
        return Err(GitFailure::Repo(Box::new(RepoError {
            message: RepoMessage::GitFailure {
                operation,
                repo: repo.to_owned(),
            },
            program: None,
            subcommand: None,
            args: Vec::new(),
            cwd: Some(path.to_path_buf()),
            exit: None,
            stderr: None,
        })));
    }
    let head = git::symbolic_head(ports.programs, ports.tracer, repo, path, operation)?;
    Ok(head.map(|name| name.to_string_lossy().into_owned()))
}

/// Why the tokens of a chain are refused, before anything is read. `element` is one element of the chain as typed.
#[derive(Debug, thiserror::Error)]
pub enum ChainError {
    #[error("restack requires at least one ENV and a trailing BASE")]
    OneToken,
    #[error("Empty chain element is not allowed")]
    EmptyElement,
    #[error("Invalid chain element '{element}' — restack takes literal env names, not globs")]
    GlobElement { element: String },
    #[error("Invalid chain element '{element}' — restack has no '<env>/<repo>' scoping")]
    ScopedElement { element: String },
    #[error("Empty BASE is not allowed")]
    EmptyBase,
}

/// Why a restack could not be planned. The run ends before any write.
#[derive(Debug, thiserror::Error)]
pub enum RestackError {
    /// Root discovery and the load.
    #[error(transparent)]
    Config(Box<ConfigError>),
    /// A token of BASE or of the cut that cannot be expanded.
    #[error(transparent)]
    RefToken(RefTokenError),
    /// A git read of a worktree that failed.
    #[error(transparent)]
    Repo(Box<RepoError>),
    /// A git that could not be started.
    #[error(transparent)]
    Internal(Box<InternalError>),
}

impl From<GitFailure> for RestackError {
    fn from(failure: GitFailure) -> Self {
        match failure {
            GitFailure::Repo(error) => Self::Repo(error),
            GitFailure::Internal(error) => Self::Internal(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Mutex;

    use super::*;
    use crate::files::{MemoryFiles, OsFiles};
    use crate::programs::{Call, Finished, RunPrograms};
    use crate::termination::ConfigError;
    use crate::trace::{CommandTracer, NoTrace, OperationSpan, TraceLog};

    /// A git that succeeds and writes one line.
    struct Answers;

    impl RunPrograms for Answers {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            Ok(Finished {
                exit: Exit::Code(0),
                stdout: b"refs/heads/alpha\n".to_vec(),
                stderr: Vec::new(),
            })
        }
    }

    struct CannotStart;

    impl RunPrograms for CannotStart {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            Err(io::Error::other("no git"))
        }
    }

    /// The name of a span and its attributes.
    type Span = (&'static str, Vec<(&'static str, String)>);

    #[derive(Default)]
    struct Spans(Mutex<Vec<Span>>);

    struct Open;

    impl OperationSpan for Open {
        fn failed(&mut self, _: &'static str) {}
    }

    impl CommandTracer for Spans {
        fn command_started(&self, _: &[String], _: TraceLog) {}

        fn operation(
            &self,
            name: &'static str,
            attributes: &[(&'static str, &str)],
        ) -> Box<dyn OperationSpan + '_> {
            let attributes = attributes
                .iter()
                .map(|(key, value)| (*key, (*value).to_owned()))
                .collect();
            self.0.lock().expect("the spans").push((name, attributes));
            Box::new(Open)
        }
    }

    #[test]
    fn a_git_that_cannot_be_started_is_an_internal_failure_of_every_read() {
        let files = MemoryFiles::default().with("/ws/alpha/api/.git", b"gitdir: /nowhere\n");
        let ports = Ports {
            files: &files,
            writer: &OsFiles,
            programs: &CannotStart,
            tracer: &NoTrace,
        };
        let path = Path::new("/ws/alpha/api");

        let failures = [
            tip(&ports, "api", path, "a").err(),
            ancestor(&ports, "api", path, "a", "b").err(),
            fork(&ports, "api", path, "a", "b").err(),
            rebasing(&ports, "api", path).err(),
            branch(&ports, "api", path).err(),
        ];

        for failure in failures {
            assert!(
                matches!(failure, Some(GitFailure::Internal(_))),
                "{failure:?}"
            );
        }
    }

    #[test]
    fn each_read_opens_the_span_of_its_git_subcommand_with_the_repository() {
        let files = MemoryFiles::default().with("/ws/alpha/api/.git", b"gitdir: /nowhere\n");
        let spans = Spans::default();
        // No read writes, so the writer is never called.
        let ports = Ports {
            files: &files,
            writer: &OsFiles,
            programs: &Answers,
            tracer: &spans,
        };
        let path = Path::new("/ws/alpha/api");
        let opened = || std::mem::take(&mut *spans.0.lock().expect("the spans"));
        let one = |name| vec![(name, vec![(REPO_ATTRIBUTE, "api".to_owned())])];

        tip(&ports, "api", path, "refs/heads/alpha").expect("a tip");
        assert_eq!(opened(), one("git rev-parse"), "tip");
        ancestor(&ports, "api", path, "a", "b").expect("an answer");
        assert_eq!(opened(), one("git merge-base"), "ancestor");
        fork(&ports, "api", path, "a", "b").expect("a fork point");
        assert_eq!(opened(), one("git merge-base"), "fork");
        rebasing(&ports, "api", path).expect("an answer");
        assert_eq!(opened(), one("git rev-parse"), "rebasing");
        branch(&ports, "api", path).expect("a branch");
        assert_eq!(opened(), one("git symbolic-ref"), "branch");
    }

    #[test]
    fn each_chain_error_renders_the_specs_wording() {
        let element = || "it's*".to_owned();
        let cases = [
            (
                ChainError::OneToken,
                "restack requires at least one ENV and a trailing BASE",
            ),
            (
                ChainError::EmptyElement,
                "Empty chain element is not allowed",
            ),
            (
                ChainError::GlobElement { element: element() },
                "Invalid chain element 'it's*' — restack takes literal env names, not globs",
            ),
            (
                ChainError::ScopedElement { element: element() },
                "Invalid chain element 'it's*' — restack has no '<env>/<repo>' scoping",
            ),
            (ChainError::EmptyBase, "Empty BASE is not allowed"),
        ];
        for (error, text) in cases {
            assert_eq!(error.to_string(), text);
        }
    }

    fn tokens(tokens: &[&str]) -> Vec<String> {
        tokens.iter().map(|&token| token.to_owned()).collect()
    }

    fn chained(typed: &[&str], cut: Option<&str>) -> Chain {
        chain(&tokens(typed), cut.map(str::to_owned)).expect("a chain")
    }

    #[test]
    fn fewer_than_two_tokens_are_one_token() {
        for typed in [&[][..], &["main"]] {
            let error = chain(&tokens(typed), None).expect_err("a refusal");

            assert!(matches!(error, ChainError::OneToken), "{error:?}");
        }
    }

    #[test]
    fn an_env_that_is_no_literal_name_is_refused_naming_it() {
        for env in ["a*", "a?", "a[", "a*/b"] {
            let error = chain(&tokens(&["ok", env, "main"]), None).expect_err("a refusal");

            assert!(
                matches!(&error, ChainError::GlobElement { element } if element == env),
                "{error:?}"
            );
        }
        let scoped = chain(&tokens(&["a/b", "main"]), None).expect_err("a refusal");
        let empty = chain(&tokens(&["", "main"]), None).expect_err("a refusal");

        assert!(
            matches!(&scoped, ChainError::ScopedElement { element } if element == "a/b"),
            "{scoped:?}"
        );
        assert!(matches!(empty, ChainError::EmptyElement), "{empty:?}");
    }

    #[test]
    fn an_empty_base_is_refused_after_every_env() {
        let base = chain(&tokens(&["alpha", ""]), None).expect_err("a refusal");
        let env = chain(&tokens(&["a*", ""]), None).expect_err("a refusal");

        assert!(matches!(base, ChainError::EmptyBase), "{base:?}");
        assert!(matches!(env, ChainError::GlobElement { .. }), "{env:?}");
    }

    #[test]
    fn a_chain_holds_the_envs_top_first_the_base_and_the_cut() {
        let found = chained(&["upper", "lower", "main"], Some("abc"));

        assert_eq!(
            found,
            Chain {
                envs: tokens(&["upper", "lower"]),
                base: "main".to_owned(),
                cut: Some("abc".to_owned()),
            }
        );
    }

    /// A git that records the arguments of each call and answers nothing.
    #[derive(Default)]
    struct Recorded(Mutex<Vec<Vec<String>>>);

    impl RunPrograms for Recorded {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let args = call
                .args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            self.0.lock().expect("the calls").push(args);
            Ok(Finished {
                exit: Exit::Code(1),
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }
    }

    /// A workspace of the projects `api` and `web`, with a worktree of `api` in `upper`.
    fn workspace_files() -> MemoryFiles {
        MemoryFiles::default()
            .with(
                "/ws/.winter/config.toml",
                b"[[project_repository]]\nname = \"api\"\n\n[[project_repository]]\nname = \"web\"\n",
            )
            .with("/ws/upper/api/.git", b"gitdir: /nowhere\n")
    }

    fn ports<'p>(files: &'p MemoryFiles, programs: &'p dyn RunPrograms) -> Ports<'p> {
        // A plan writes nothing, so the writer is never called.
        Ports {
            files,
            writer: &OsFiles,
            programs,
            tracer: &NoTrace,
        }
    }

    /// The plan of `chain` in the workspace of `workspace_files`, and the number of git calls it made.
    fn planned(start: &str, chain: &Chain) -> (Result<Plan, RestackError>, usize) {
        let (files, programs) = (workspace_files(), Recorded::default());
        let result = plan(&ports(&files, &programs), Path::new(start), chain);
        let calls = programs.0.lock().expect("the calls").len();
        (result, calls)
    }

    fn inverted_order(env: &str, predecessor: &str, element: Option<&str>) -> Plan {
        Plan::Refused(vec![PlanRefusal {
            result: Refusal::InvertedOrder,
            env: env.to_owned(),
            predecessor: predecessor.to_owned(),
            repos: Vec::new(),
            element: element.map(str::to_owned),
        }])
    }

    #[test]
    fn a_repeat_is_the_one_refusal_of_the_first_link_of_that_env_and_nothing_is_read() {
        let cases: [(&[&str], _); 3] = [
            (&["a", "b", "a", "{mian}"], ("a", "b")),
            (&["a", "b", "b", "{mian}"], ("b", "b")),
            (&["a", "{mian}", "{mian}"], ("{mian}", "{mian}")),
        ];
        for (typed, (env, predecessor)) in cases {
            // The cut repeats BASE too, and the BASE token is unknown: neither is reported.
            let mut chain = chained(typed, None);
            chain.cut = Some(chain.base.clone());

            let (result, calls) = planned("/ws", &chain);

            let expected = inverted_order(env, predecessor, None);
            assert_eq!(result.expect("a plan"), expected, "{typed:?}");
            assert_eq!(calls, 0);
        }
    }

    #[test]
    fn a_cut_equal_to_base_or_to_an_env_is_the_one_refusal_of_the_bottom_link() {
        for cut in ["{mian}", "upper"] {
            let chain = chained(&["upper", "lower", "{mian}"], Some(cut));

            let (result, calls) = planned("/ws", &chain);

            let expected = inverted_order("lower", "{mian}", Some(cut));
            assert_eq!(result.expect("a plan"), expected);
            assert_eq!(calls, 0);
        }
    }

    #[test]
    fn an_unknown_token_of_base_or_of_the_cut_ends_the_plan_before_git_is_started() {
        for chain in [
            chained(&["upper", "{mian}"], None),
            chained(&["upper", "main"], Some("{mian}")),
        ] {
            let (result, calls) = planned("/ws", &chain);

            assert!(
                matches!(
                    result,
                    Err(RestackError::RefToken(RefTokenError::Unknown { .. }))
                ),
                "{result:?}"
            );
            assert_eq!(calls, 0);
        }
    }

    #[test]
    fn a_repository_with_no_main_branch_refuses_a_token_though_it_has_no_branch_of_the_chain() {
        let (files, programs) = (workspace_files(), Recorded::default());
        let mut workspace = config_load::load(&files, Path::new("/ws")).expect("a workspace");
        workspace.config.project_repositories[1]
            .common
            .main_branch
            .clear();

        let result = plan_workspace(
            &ports(&files, &programs),
            workspace,
            &chained(&["upper", "{main}"], None),
        );

        assert!(
            matches!(
                &result,
                Err(RestackError::RefToken(RefTokenError::NoMainBranch { repo, .. })) if repo == "web"
            ),
            "{result:?}"
        );
        assert!(programs.0.lock().expect("the calls").is_empty());
    }

    #[test]
    fn a_start_under_no_workspace_root_is_the_config_error_and_git_is_not_started() {
        let (result, calls) = planned("/elsewhere", &chained(&["upper", "main"], None));

        assert!(
            matches!(&result, Err(RestackError::Config(error)) if matches!(**error, ConfigError::RootNotFound { .. })),
            "{result:?}"
        );
        assert_eq!(calls, 0);
    }

    #[test]
    fn a_git_that_cannot_be_started_ends_the_plan_as_the_internal_failure() {
        let files = workspace_files();

        let result = plan(
            &ports(&files, &CannotStart),
            Path::new("/ws"),
            &chained(&["upper", "main"], None),
        );

        assert!(
            matches!(result, Err(RestackError::Internal(_))),
            "{result:?}"
        );
    }

    #[test]
    fn run_returns_refusals_without_execution_in_either_mode() {
        let (files, programs) = (workspace_files(), Recorded::default());
        for dry_run in [false, true] {
            let result = run(
                &ports(&files, &programs),
                Path::new("/ws"),
                &chained(&["upper", "upper"], None),
                dry_run,
            )
            .expect("a refused run");
            let Plan::Refused(expected) = inverted_order("upper", "upper", None) else {
                unreachable!("the expected refusal");
            };
            assert_eq!(result, Restacked::Refused(expected));
        }
        assert!(programs.0.lock().expect("the calls").is_empty());
    }

    #[test]
    fn run_propagates_planning_errors_in_either_mode() {
        let files = workspace_files();
        for dry_run in [false, true] {
            let result = run(
                &ports(&files, &CannotStart),
                Path::new("/ws"),
                &chained(&["upper", "main"], None),
                dry_run,
            );
            assert!(
                matches!(result, Err(RestackError::Internal(_))),
                "{result:?}"
            );
        }
    }
}
