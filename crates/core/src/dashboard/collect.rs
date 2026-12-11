//! One refresh of the dashboard overview: the configuration with its last-good fallback, the workspace table, the
//! environments with their worktrees and tmux state, and the source checkouts, each probe failing alone.
//!
//! Nothing here writes: a worker holds no `WriteFiles`, every failure goes into the result, and no probe stops
//! another.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::history::Cause;
use super::work::WorkerPorts;
use crate::config_load;
use crate::config_model::{DashboardLayout, Workspace};
use crate::diagnostics::Diagnostics;
use crate::environments;
use crate::fan_out::{Group, STATUS_PROBES, fan_out};
use crate::files::ReadFiles;
use crate::git::{self, GitFailure};
use crate::repository_catalog;
use crate::services;
use crate::services::provider::{Backend, ProviderFailure};
use crate::services::tmux::client::{TmuxClient, session_name_for};
use crate::services::tmux::declarations::{self, Declarations};
use crate::state_registry;
use crate::status::{self, Probed};
use crate::targets;
use crate::termination::{ConfigError, InternalError, Termination};
use crate::workspace_files::{PROJECTS_DIR, standalone_location};

/// The longest a `has-session` call may take before the session's state is unknown.
pub(crate) const TMUX_ANSWER: Duration = Duration::from_secs(2);

/// One accepted refresh: everything is read from `workspace`, one loaded configuration.
#[derive(Debug)]
pub(crate) struct Overview {
    /// This refresh's load, or the last good one.
    pub workspace: Arc<Workspace>,
    /// The load that failed when `workspace` is the last good one.
    pub config_failure: Option<Box<ConfigError>>,
    /// The workspace root, product, harness, then declared standalones.
    pub table: Vec<TableRow>,
    /// Every loaded project entry, in merged order.
    pub projects: Vec<Project>,
    /// By ascending index.
    pub environments: Vec<Environment>,
    /// `None` where the tmux provider is not active.
    pub tmux: Option<TmuxSetup>,
    /// What `Auto` resolves to for this workspace.
    pub auto: DashboardLayout,
    /// One per failed probe, in target order.
    pub failures: Vec<TargetFailure>,
}

/// What one probe of a target read. `Absent`: the location does not exist or is no repository; nothing was run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Read<T> {
    Ok(T),
    Absent,
    Unreadable,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TableRow {
    pub name: String,
    pub state: Read<CheckoutRead>,
}

/// A workspace table row. `ahead` and `behind` are against the branch's tracking operand; `latest_commit` is
/// HEAD's subject, whatever `ahead` is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckoutRead {
    pub branch: Option<String>,
    pub ahead: u64,
    pub behind: u64,
    pub dirty: u64,
    pub latest_commit: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Project {
    pub name: String,
    pub pinned: bool,
    /// The source checkout at `<root>/projects/<name>`.
    pub source: Read<Probed>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Environment {
    pub name: String,
    pub state: EnvState,
    /// `None` where the tmux provider is not active.
    pub tmux: Option<TmuxState>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EnvState {
    /// The environment's directory exists and could not be listed.
    Unreadable,
    /// One cell per loaded project entry, in project order.
    Read {
        cells: Vec<Read<Probed>>,
        following: Following,
    },
}

/// The branch of origin the environment follows and how many other distinct origin branches its worktrees follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Following {
    pub branch: Option<String>,
    pub others: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TmuxState {
    Running,
    Stopped,
    Unknown,
}

/// The tmux declarations a refresh names each environment's session from, or why they did not load.
pub(crate) type TmuxSetup = Arc<Result<Declarations, ProviderFailure>>;

/// A failed probe: the target it names, the repository it concerned, and its cause.
#[derive(Debug)]
pub(crate) struct TargetFailure {
    pub target: String,
    pub repository: Option<String>,
    pub cause: Cause,
}

/// A refresh with nothing new to show: the env index registry every environment needs could not be read, or the
/// refresh was cancelled.
#[derive(Debug)]
pub(crate) struct RefreshFailure {
    pub config_failure: Option<Box<ConfigError>>,
    pub cause: Cause,
}

/// What one task of the refresh answers.
enum Answer {
    Table(Read<CheckoutRead>, Option<Cause>),
    Probe(Read<Probed>, Option<Cause>),
    Tmux(TmuxState, Option<ProviderFailure>),
    /// The refresh was cancelled before the task started anything.
    Cancelled,
}

/// A worktree or source checkout to probe.
struct ProbeTarget {
    name: String,
    path: PathBuf,
    main_branch: String,
    pinned: bool,
}

enum Task {
    Table { name: String, path: PathBuf },
    Probe(ProbeTarget),
    Tmux { env: String },
}

/// What the tmux probes of a refresh share: the declarations, the service prefix, and the client.
struct TmuxProbe<'a> {
    declarations: &'a Declarations,
    service_prefix: &'a str,
    client: &'a TmuxClient<'a>,
}

/// The refresh of the overview: the task of the workspace screen's Refresh work.
///
/// A task that panics is re-raised here, on the worker, so that the work's join sees the panic. A refresh that was
/// cancelled answers a failure its `Done` drops.
pub(crate) fn overview(
    ports: &WorkerPorts<'_>,
    last_good: Arc<Workspace>,
) -> Result<Overview, RefreshFailure> {
    let (workspace, config_failure) = match config_load::load(ports.files, ports.start) {
        Ok(loaded) => (Arc::new(loaded), None),
        Err(error) => (last_good, Some(Box::new(error))),
    };
    let root = workspace.root.as_path();
    let config = &workspace.config;
    let registry = match state_registry::read_in_order(ports.files, root) {
        Ok(registry) => registry,
        Err(error) => {
            return Err(RefreshFailure {
                config_failure,
                cause: Cause::Config(Box::new(error)),
            });
        }
    };

    let table = table_targets(ports.files, &workspace);
    let candidates: Vec<_> = environments::candidates(ports.files, root, config, &registry)
        .into_iter()
        .filter(|candidate| !matches!(candidate.listed, Ok(false)))
        .collect();

    let setup = tmux_setup(ports, root);
    let client = observer(ports, root, setup.as_deref());
    let probe = tmux_probe(setup.as_deref(), client.as_ref(), &config.service_prefix);
    let active = setup.is_some();

    let mut tasks: Vec<Task> = table
        .iter()
        .map(|(name, path, _)| Task::Table {
            name: name.clone(),
            path: path.clone(),
        })
        .collect();
    tasks.extend(config.project_repositories.iter().map(|entry| {
        Task::Probe(ProbeTarget {
            name: entry.common.name.clone(),
            path: root.join(PROJECTS_DIR).join(&entry.common.name),
            main_branch: entry.common.main_branch.clone(),
            pinned: entry.pinned,
        })
    }));
    for candidate in &candidates {
        tasks.extend(environment_tasks(
            &workspace,
            &candidate.name,
            candidate.listed.is_ok(),
            probe.is_some(),
        ));
    }

    let mut answers = probe_all(ports, &tasks, probe.as_ref());
    if answers
        .iter()
        .any(|answer| matches!(answer, Answer::Cancelled))
    {
        return Err(RefreshFailure {
            config_failure,
            cause: Cause::Other("the refresh was cancelled".to_owned()),
        });
    }
    let mut answers = answers.drain(..);

    let mut failures = Vec::new();
    let table: Vec<TableRow> = table
        .into_iter()
        .map(|(name, _, _)| {
            let (state, cause) = match answers.next() {
                Some(Answer::Table(state, cause)) => (state, cause),
                _ => (Read::Absent, None),
            };
            failures.extend(cause.map(|cause| TargetFailure {
                target: format!("standalone/{name}"),
                repository: Some(name.clone()),
                cause,
            }));
            TableRow { name, state }
        })
        .collect();
    let projects: Vec<Project> = config
        .project_repositories
        .iter()
        .map(|entry| {
            let (source, cause) = probed_answer(answers.next());
            let name = entry.common.name.clone();
            failures.extend(cause.map(|cause| TargetFailure {
                target: format!("{PROJECTS_DIR}/{name}"),
                repository: Some(name.clone()),
                cause,
            }));
            Project {
                name,
                pinned: entry.pinned,
                source,
            }
        })
        .collect();
    if let Some(failure) = setup_failure(setup.as_deref(), client.as_ref()) {
        failures.push(TargetFailure {
            target: "tmux".to_owned(),
            repository: None,
            cause: Cause::Tmux(failure),
        });
    }
    let environments: Vec<Environment> = candidates
        .into_iter()
        .map(|candidate| {
            let listing = candidate.listed.map(|_| ());
            build_environment(
                &workspace,
                &candidate.name,
                listing,
                active,
                probe.is_some(),
                &mut answers,
                &mut failures,
            )
        })
        .collect();

    let auto = status::resolved_layout(
        DashboardLayout::Auto,
        environments.len(),
        config.project_repositories.len(),
    );
    Ok(Overview {
        workspace,
        config_failure,
        table,
        projects,
        environments,
        tmux: setup,
        auto,
        failures,
    })
}

/// One environment of `workspace`, read as the overview reads it: its worktrees, its following, and, when `tmux`
/// is `Some`, its session state over that setup. Nothing is loaded: the caller passes the configuration and the
/// setup it holds. A cancelled read answers an unreadable environment, which its `Done` drops.
pub(crate) fn environment(
    ports: &WorkerPorts<'_>,
    workspace: &Workspace,
    name: &str,
    tmux: Option<&TmuxSetup>,
) -> (EnvState, Option<TmuxState>, Vec<TargetFailure>) {
    let root = workspace.root.as_path();
    let listing = ports
        .files
        .entries(&root.join(name))
        .map(|_| ())
        .map_err(InternalError::unexpected);
    let setup = tmux.map(Arc::clone);
    let client = observer(ports, root, setup.as_deref());
    let probe = tmux_probe(
        setup.as_deref(),
        client.as_ref(),
        &workspace.config.service_prefix,
    );
    let tasks = environment_tasks(workspace, name, listing.is_ok(), probe.is_some());
    let answers = probe_all(ports, &tasks, probe.as_ref());
    let mut failures = Vec::new();
    if answers
        .iter()
        .any(|answer| matches!(answer, Answer::Cancelled))
    {
        return (EnvState::Unreadable, None, failures);
    }
    let mut answers = answers.into_iter();
    let read = build_environment(
        workspace,
        name,
        listing,
        setup.is_some(),
        probe.is_some(),
        &mut answers,
        &mut failures,
    );
    // The observer's failure belongs to this environment alone here: the overview named it already.
    if let (Some(Ok(_)), Some(Err(failure))) = (setup.as_deref(), client.as_ref()) {
        failures.push(TargetFailure {
            target: format!("{name}/tmux"),
            repository: None,
            cause: Cause::Tmux(failure.clone()),
        });
    }
    (read.state, read.tmux, failures)
}

/// The targets of the workspace table, in table order, with nothing probed: the name, the location, and the
/// main branch of each, empty for the root and the implicit repositories.
pub(crate) fn table_targets(
    files: &dyn ReadFiles,
    workspace: &Workspace,
) -> Vec<(String, PathBuf, String)> {
    let root = workspace.root.as_path();
    let own = root.file_name().map_or_else(
        || root.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let mut table = vec![(own, root.to_path_buf(), String::new())];
    table.extend(
        repository_catalog::implicit(files, root)
            .into_iter()
            .map(|(name, path)| (name.to_owned(), path, String::new())),
    );
    table.extend(
        workspace
            .config
            .standalone_repositories
            .iter()
            .map(|entry| {
                (
                    entry.common.name.clone(),
                    standalone_location(root, &entry.common.name, &entry.path),
                    entry.common.main_branch.clone(),
                )
            }),
    );
    table
}

/// The tasks of one environment: a worktree probe for each project entry when it listed, then its tmux probe.
fn environment_tasks(workspace: &Workspace, env: &str, listed: bool, tmux: bool) -> Vec<Task> {
    let root = workspace.root.as_path();
    let mut tasks = Vec::new();
    if listed {
        tasks.extend(workspace.config.project_repositories.iter().map(|entry| {
            Task::Probe(ProbeTarget {
                name: entry.common.name.clone(),
                path: root.join(env).join(&entry.common.name),
                main_branch: entry.common.main_branch.clone(),
                pinned: entry.pinned,
            })
        }));
    }
    if tmux {
        tasks.push(Task::Tmux {
            env: env.to_owned(),
        });
    }
    tasks
}

/// The environment `name`, from the answers of its tasks in the order [`environment_tasks`] made them; each
/// failed probe adds one failure to `failures`.
fn build_environment(
    workspace: &Workspace,
    name: &str,
    listing: Result<(), InternalError>,
    active: bool,
    probed: bool,
    answers: &mut impl Iterator<Item = Answer>,
    failures: &mut Vec<TargetFailure>,
) -> Environment {
    let state = match listing {
        Err(error) => {
            failures.push(TargetFailure {
                target: name.to_owned(),
                repository: None,
                cause: Cause::Internal(Box::new(error)),
            });
            EnvState::Unreadable
        }
        Ok(()) => {
            let mut cells = Vec::new();
            for entry in &workspace.config.project_repositories {
                let (cell, cause) = probed_answer(answers.next());
                failures.extend(cause.map(|cause| TargetFailure {
                    target: format!("{name}/{}", entry.common.name),
                    repository: Some(entry.common.name.clone()),
                    cause,
                }));
                cells.push(cell);
            }
            let reads: Vec<&Probed> = cells
                .iter()
                .filter_map(|cell| match cell {
                    Read::Ok(probed) => Some(probed),
                    _ => None,
                })
                .collect();
            let branches = status::followed(&reads);
            let following = Following {
                branch: branches.first().map(|branch| (*branch).to_owned()),
                others: branches.len().saturating_sub(1),
            };
            EnvState::Read { cells, following }
        }
    };
    let tmux = active.then(|| {
        if !probed {
            return TmuxState::Unknown;
        }
        let (state, failure) = match answers.next() {
            Some(Answer::Tmux(state, failure)) => (state, failure),
            _ => (TmuxState::Unknown, None),
        };
        failures.extend(failure.map(|failure| TargetFailure {
            target: format!("{name}/tmux"),
            repository: None,
            cause: Cause::Tmux(failure),
        }));
        state
    });
    Environment {
        name: name.to_owned(),
        state,
        tmux,
    }
}

fn probed_answer(answer: Option<Answer>) -> (Read<Probed>, Option<Cause>) {
    match answer {
        Some(Answer::Probe(read, cause)) => (read, cause),
        _ => (Read::Absent, None),
    }
}

/// The tmux declarations of the workspace, loaded once for a refresh, when the tmux provider is active. Their
/// warnings are `winter service`'s to give, so they are dropped.
fn tmux_setup(ports: &WorkerPorts<'_>, root: &Path) -> Option<TmuxSetup> {
    services::configured(ports.files, root, Backend::Tmux).then(|| {
        let mut sink = std::io::sink();
        let mut quiet = Diagnostics {
            err: &mut sink,
            log: ports.log,
        };
        Arc::new(
            declarations::load(ports.files, root, &mut quiet).map_err(|error| error.failure(root)),
        )
    })
}

/// The client that observes sessions, once the declarations loaded.
fn observer<'a>(
    ports: &WorkerPorts<'a>,
    root: &'a Path,
    setup: Option<&Result<Declarations, ProviderFailure>>,
) -> Option<Result<TmuxClient<'a>, ProviderFailure>> {
    matches!(setup, Some(Ok(_)))
        .then(|| TmuxClient::observer(ports.programs, ports.host, ports.files, root, ports.env))
}

fn tmux_probe<'a>(
    setup: Option<&'a Result<Declarations, ProviderFailure>>,
    client: Option<&'a Result<TmuxClient<'a>, ProviderFailure>>,
    service_prefix: &'a str,
) -> Option<TmuxProbe<'a>> {
    match (setup, client) {
        (Some(Ok(declarations)), Some(Ok(client))) => Some(TmuxProbe {
            declarations,
            service_prefix,
            client,
        }),
        _ => None,
    }
}

/// Why a refresh's tmux setup failed, if it did: the declarations that did not load, else the client that could
/// not be built.
fn setup_failure(
    setup: Option<&Result<Declarations, ProviderFailure>>,
    client: Option<&Result<TmuxClient<'_>, ProviderFailure>>,
) -> Option<ProviderFailure> {
    match (setup, client) {
        (Some(Err(failure)), _) | (_, Some(Err(failure))) => Some(failure.clone()),
        _ => None,
    }
}

/// Runs every task in one `fan_out`, one group per location, and answers in task order. A task that panicked is
/// re-raised here.
fn probe_all(ports: &WorkerPorts<'_>, tasks: &[Task], tmux: Option<&TmuxProbe<'_>>) -> Vec<Answer> {
    let groups = tasks
        .iter()
        .map(|task| Group {
            key: match task {
                Task::Table { path, .. } => path.display().to_string(),
                Task::Probe(target) => target.path.display().to_string(),
                Task::Tmux { env } => format!("tmux:{env}"),
            },
            tasks: vec![task],
        })
        .collect();
    let work = |task: &&Task, _: &mut Diagnostics<'_>| answer(ports, task, tmux);
    match fan_out(STATUS_PROBES, groups, &work, &mut |_| Ok(())) {
        Ok(answers) => answers,
        Err(Termination::Internal(error)) => panic!("{error}"),
        Err(other) => panic!("a probe run ended: {other:?}"),
    }
}

fn answer(ports: &WorkerPorts<'_>, task: &Task, tmux: Option<&TmuxProbe<'_>>) -> Answer {
    if (ports.cancelled)() {
        return Answer::Cancelled;
    }
    match task {
        Task::Table { name, path } => {
            if targets::absence(ports.files, path).is_some() {
                return Answer::Table(Read::Absent, None);
            }
            match checkout(ports, name, path) {
                Ok(read) => Answer::Table(Read::Ok(read), None),
                Err(failure) => Answer::Table(Read::Unreadable, Some(cause(failure))),
            }
        }
        Task::Probe(target) => {
            if targets::absence(ports.files, &target.path).is_some() {
                return Answer::Probe(Read::Absent, None);
            }
            match status::probe_with(
                ports.programs,
                ports.tracer,
                &target.name,
                &target.path,
                &target.main_branch,
                target.pinned,
            ) {
                Ok(read) => Answer::Probe(Read::Ok(read), None),
                Err(failure) => Answer::Probe(Read::Unreadable, Some(cause(failure))),
            }
        }
        Task::Tmux { env } => match tmux {
            Some(probe) => {
                let (state, failure) = session_state(probe, env);
                Answer::Tmux(state, failure)
            }
            None => Answer::Tmux(TmuxState::Unknown, None),
        },
    }
}

fn checkout(ports: &WorkerPorts<'_>, name: &str, path: &Path) -> Result<CheckoutRead, GitFailure> {
    let (branch, dirty, ahead, behind) = status::tracked(ports.programs, ports.tracer, name, path)?;
    let latest_commit = git::head_subject(ports.programs, path)?;
    Ok(CheckoutRead {
        branch,
        ahead,
        behind,
        dirty,
        latest_commit,
    })
}

fn session_state(probe: &TmuxProbe<'_>, env: &str) -> (TmuxState, Option<ProviderFailure>) {
    let name = match session_name_for(probe.declarations, probe.service_prefix, env) {
        Ok(name) => name,
        Err(failure) => return (TmuxState::Unknown, Some(failure)),
    };
    match probe.client.has_session(&name, TMUX_ANSWER) {
        Ok(true) => (TmuxState::Running, None),
        Ok(false) => (TmuxState::Stopped, None),
        Err(failure) => (TmuxState::Unknown, Some(failure)),
    }
}

fn cause(failure: GitFailure) -> Cause {
    match failure {
        GitFailure::Repo(error) => Cause::Repo(error),
        GitFailure::Internal(error) => Cause::Internal(error),
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex};

    use super::*;
    use crate::files::{Edit, MemoryFiles, WriteFiles};
    use crate::logging::Log;
    use crate::ports::Ports;
    use crate::process::ProcessEnv;
    use crate::programs::{Call, Exit, Finished, Program, RunPrograms};
    use crate::services::host::MemoryHost;
    use crate::trace::NoTrace;

    const CONFIG: &str = "env_aliases = [\"alpha\", \"beta\"]\nmain_branch = \"main\"\n\n\
        [[project_repository]]\nname = \"api\"\n\n\
        [[project_repository]]\nname = \"web\"\npinned = true\n\n\
        [[standalone_repository]]\nname = \"lib\"\n";
    const TMUX: &str = "/usr/bin/tmux";
    const TMUX_CONFIG: &str = "/ws/.winter/config/service-tmux/config.toml";

    /// One call a scripted program port saw.
    #[derive(Clone, Debug)]
    struct Seen {
        program: Program,
        cwd: PathBuf,
        args: Vec<String>,
        timeout: Option<Duration>,
    }

    type Rule = dyn Fn(&Call<'_>, &[String]) -> Option<io::Result<Finished>> + Sync;

    /// A program port that answers a healthy repository to every git call and a stopped-session-free tmux, unless
    /// its rule answers first.
    struct Script {
        seen: Mutex<Vec<Seen>>,
        rule: Box<Rule>,
    }

    impl Script {
        fn healthy() -> Self {
            Self::with(|_, _| None)
        }

        fn with(
            rule: impl Fn(&Call<'_>, &[String]) -> Option<io::Result<Finished>> + Sync + 'static,
        ) -> Self {
            Self {
                seen: Mutex::default(),
                rule: Box::new(rule),
            }
        }

        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().expect("seen").clone()
        }

        fn git_in(&self, path: &str) -> usize {
            let path = Path::new(path);
            self.seen()
                .iter()
                .filter(|seen| seen.program == Program::Git && seen.cwd == path)
                .count()
        }
    }

    fn finished(stdout: &str) -> Finished {
        Finished {
            exit: Exit::Code(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    fn exited(code: i32, stderr: &str) -> Finished {
        Finished {
            exit: Exit::Code(code),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    /// What a repository on `topic` with nothing to report answers to `args`.
    fn healthy(args: &[String]) -> Finished {
        match args.first().map(String::as_str) {
            Some("status") => finished(
                "# branch.oid abc\0# branch.head topic\0# branch.upstream origin/topic\0\
                 # branch.ab +0 -0\0",
            ),
            Some("rev-list") if args.iter().any(|arg| arg == "--left-right") => finished("0\t0\n"),
            Some("rev-list") => finished("0\n"),
            Some("symbolic-ref") => finished("refs/heads/main\n"),
            Some("config") if args.iter().any(|arg| arg.ends_with(".remote")) => {
                finished("origin\n")
            }
            Some("config") => finished("refs/heads/main\n"),
            Some("log") => finished("a subject\n"),
            _ => finished(""),
        }
    }

    impl RunPrograms for Script {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let args: Vec<String> = call
                .args
                .iter()
                .map(|word| word.to_string_lossy().into_owned())
                .collect();
            self.seen.lock().expect("seen").push(Seen {
                program: call.program,
                cwd: call.cwd.to_path_buf(),
                args: args.clone(),
                timeout: call.timeout,
            });
            if let Some(answer) = (self.rule)(call, &args) {
                return answer;
            }
            if call.program == Program::Argv {
                return Ok(finished(""));
            }
            Ok(healthy(&args))
        }
    }

    /// `files` with a repository at each of `paths`.
    fn repositories(mut files: MemoryFiles, paths: &[&str]) -> MemoryFiles {
        for path in paths {
            files = files.with(&format!("{path}/.git"), b"gitdir: /elsewhere\n");
        }
        files
    }

    /// A workspace of `CONFIG` with the environments `alpha` and `beta`, every location a repository.
    fn workspace() -> MemoryFiles {
        repositories(
            MemoryFiles::default()
                .with("/ws/.winter/config.toml", CONFIG.as_bytes())
                .with(
                    "/ws/.winter/state.toml",
                    b"[env_index]\nalpha = 1\nbeta = 2\n",
                ),
            &[
                "/ws",
                "/ws/lib",
                "/ws/projects/api",
                "/ws/projects/web",
                "/ws/alpha/api",
                "/ws/alpha/web",
                "/ws/beta/api",
                "/ws/beta/web",
            ],
        )
    }

    fn host() -> MemoryHost {
        let host = MemoryHost::default();
        host.state
            .lock()
            .expect("state")
            .executable
            .insert(TMUX.into());
        host
    }

    fn env() -> ProcessEnv {
        ProcessEnv::from_vars([("PATH".into(), "/usr/bin".into())])
    }

    /// Runs `act` over worker ports on `files` and `programs`, cancelled once `cancelled` is set.
    fn refresh<T>(
        files: &MemoryFiles,
        programs: &dyn RunPrograms,
        cancelled: &AtomicBool,
        act: impl FnOnce(&WorkerPorts<'_>) -> T,
    ) -> T {
        let host = host();
        let env = env();
        let is_cancelled = || cancelled.load(Ordering::SeqCst);
        act(&WorkerPorts {
            files,
            programs,
            tracer: &NoTrace,
            host: &host,
            cancelled: &is_cancelled,
            start: Path::new("/ws"),
            env: &env,
            log: Log::DEFAULT,
        })
    }

    fn overview_of(
        files: &MemoryFiles,
        programs: &dyn RunPrograms,
    ) -> Result<Overview, RefreshFailure> {
        refresh(files, programs, &AtomicBool::new(false), |ports| {
            overview(ports, last_good())
        })
    }

    /// The workspace a refresh falls back to: a root of its own, so a fallback is told from a fresh load.
    fn last_good() -> Arc<Workspace> {
        last_good_at("/old")
    }

    fn last_good_at(root: &str) -> Arc<Workspace> {
        let files = MemoryFiles::default().with(&format!("{root}/.winter/config.toml"), b"");
        Arc::new(config_load::load(&files, Path::new(root)).expect("a workspace"))
    }

    fn cells(environment: &Environment) -> &[Read<Probed>] {
        match &environment.state {
            EnvState::Read { cells, .. } => cells,
            EnvState::Unreadable => panic!("{} is unreadable", environment.name),
        }
    }

    fn targets(overview: &Overview) -> Vec<&str> {
        overview
            .failures
            .iter()
            .map(|failure| failure.target.as_str())
            .collect()
    }

    #[test]
    fn a_healthy_workspace_reads_every_target_in_order_and_fails_none() {
        let files = workspace()
            .dir("/ws/product")
            .with("/ws/product/.git", b"gitdir: /elsewhere\n");
        let seen = overview_of(&files, &Script::healthy()).expect("an overview");

        let names: Vec<&str> = seen.table.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["ws", "product", "lib"]);
        assert!(
            seen.table
                .iter()
                .all(|row| matches!(row.state, Read::Ok(_)))
        );
        let projects: Vec<(&str, bool)> = seen
            .projects
            .iter()
            .map(|project| (project.name.as_str(), project.pinned))
            .collect();
        assert_eq!(projects, [("api", false), ("web", true)]);
        let order: Vec<&str> = seen
            .environments
            .iter()
            .map(|env| env.name.as_str())
            .collect();
        assert_eq!(order, ["alpha", "beta"]);
        assert!(
            seen.environments
                .iter()
                .all(|env| cells(env).iter().all(|cell| matches!(cell, Read::Ok(_))))
        );
        assert!(seen.failures.is_empty());
        assert!(seen.tmux.is_none() && seen.environments.iter().all(|env| env.tmux.is_none()));
        assert!(seen.config_failure.is_none());
        assert_eq!(seen.workspace.root, Path::new("/ws"));
        assert_eq!(seen.auto, DashboardLayout::ReposAsColumns);
    }

    #[test]
    fn a_table_row_carries_branch_counts_and_the_latest_subject() {
        let seen = overview_of(&workspace(), &Script::healthy()).expect("an overview");

        assert_eq!(
            seen.table[0].state,
            Read::Ok(CheckoutRead {
                branch: Some("main".to_owned()),
                ahead: 0,
                behind: 0,
                dirty: 0,
                latest_commit: Some("a subject".to_owned()),
            })
        );
    }

    #[test]
    fn a_failing_git_marks_its_target_alone_and_names_it() {
        let programs = Script::with(|call, args| {
            (call.cwd == Path::new("/ws/alpha/api") && args[0] == "status")
                .then(|| Ok(exited(128, "fatal: broken")))
        });
        let seen = overview_of(&workspace(), &programs).expect("an overview");

        assert!(matches!(cells(&seen.environments[0])[0], Read::Unreadable));
        assert!(matches!(cells(&seen.environments[0])[1], Read::Ok(_)));
        assert!(
            cells(&seen.environments[1])
                .iter()
                .all(|cell| matches!(cell, Read::Ok(_)))
        );
        assert_eq!(targets(&seen), ["alpha/api"]);
        assert_eq!(seen.failures[0].repository.as_deref(), Some("api"));
        assert!(
            matches!(&seen.failures[0].cause, Cause::Repo(error) if format!("{error}").contains("broken") || !format!("{error}").is_empty())
        );
    }

    #[test]
    fn a_git_that_cannot_start_is_an_internal_cause_on_that_target_alone() {
        let programs = Script::with(|call, _| {
            (call.cwd == Path::new("/ws/projects/web")).then(|| Err(io::Error::other("no git")))
        });
        let seen = overview_of(&workspace(), &programs).expect("an overview");

        assert!(matches!(seen.projects[1].source, Read::Unreadable));
        assert!(matches!(seen.projects[0].source, Read::Ok(_)));
        assert_eq!(targets(&seen), ["projects/web"]);
        assert!(matches!(seen.failures[0].cause, Cause::Internal(_)));
    }

    #[test]
    fn a_failing_table_row_is_unreadable_and_named_where_the_rest_still_read() {
        let programs = Script::with(|call, args| {
            (call.cwd == Path::new("/ws/lib") && args[0] == "symbolic-ref")
                .then(|| Ok(exited(128, "fatal: bad")))
        });
        let seen = overview_of(&workspace(), &programs).expect("an overview");

        assert!(matches!(seen.table[0].state, Read::Ok(_)));
        assert!(matches!(seen.table[1].state, Read::Unreadable));
        assert_eq!(targets(&seen), ["standalone/lib"]);
    }

    #[test]
    fn a_missing_or_non_repository_location_is_absent_and_nothing_is_run_there() {
        let files = MemoryFiles::default()
            .with("/ws/.winter/config.toml", CONFIG.as_bytes())
            .with("/ws/.winter/state.toml", b"[env_index]\nalpha = 1\n")
            .dir("/ws/alpha/api")
            .dir("/ws/alpha/web")
            .dir("/ws/lib")
            .with("/ws/alpha/web/.git", b"gitdir: /elsewhere\n");
        let programs = Script::healthy();
        let seen = overview_of(&files, &programs).expect("an overview");

        assert_eq!(cells(&seen.environments[0])[0], Read::Absent);
        assert!(matches!(cells(&seen.environments[0])[1], Read::Ok(_)));
        assert_eq!(seen.table[1].state, Read::Absent);
        assert_eq!(seen.projects[0].source, Read::Absent);
        assert!(seen.failures.is_empty());
        assert_eq!(programs.git_in("/ws/alpha/api"), 0);
        assert_eq!(programs.git_in("/ws/lib"), 0);
    }

    #[test]
    fn an_environment_that_cannot_be_listed_is_unreadable_and_the_others_still_read() {
        let files = workspace().failing_dir("/ws/alpha", io::ErrorKind::PermissionDenied);
        let seen = overview_of(&files, &Script::healthy()).expect("an overview");

        assert_eq!(seen.environments[0].name, "alpha");
        assert_eq!(seen.environments[0].state, EnvState::Unreadable);
        assert!(matches!(cells(&seen.environments[1])[0], Read::Ok(_)));
        assert_eq!(targets(&seen), ["alpha"]);
        assert!(seen.failures[0].repository.is_none());
        assert!(matches!(seen.failures[0].cause, Cause::Internal(_)));
    }

    #[test]
    fn a_configuration_that_does_not_load_falls_back_to_the_last_good_one() {
        let files = workspace().with("/ws/.winter/config.toml", b"this is = not [toml");
        let fallback = last_good();
        let seen = refresh(
            &files,
            &Script::healthy(),
            &AtomicBool::new(false),
            |ports| overview(ports, Arc::clone(&fallback)),
        )
        .expect("an overview");

        assert!(Arc::ptr_eq(&seen.workspace, &fallback));
        assert!(seen.config_failure.is_some());
    }

    #[test]
    fn an_unreadable_registry_is_a_refresh_failure_that_carries_the_configuration_failure() {
        let files = workspace()
            .with("/ws/.winter/config.toml", b"this is = not [toml")
            .with("/ws/.winter/state.toml", b"[env_index\n");
        let failure = refresh(
            &files,
            &Script::healthy(),
            &AtomicBool::new(false),
            |ports| overview(ports, last_good_at("/ws")),
        )
        .expect_err("no overview");

        assert!(failure.config_failure.is_some());
        assert!(matches!(failure.cause, Cause::Config(_)));
    }

    #[test]
    fn a_registry_failure_alone_carries_no_configuration_failure() {
        let files = workspace().with("/ws/.winter/state.toml", b"[env_index\n");
        let failure = overview_of(&files, &Script::healthy()).expect_err("no overview");

        assert!(failure.config_failure.is_none());
    }

    #[test]
    fn an_environment_added_or_removed_between_refreshes_shows_in_the_next() {
        let programs = Script::healthy();
        let before = overview_of(&workspace(), &programs).expect("an overview");
        let without = MemoryFiles::default()
            .with("/ws/.winter/config.toml", CONFIG.as_bytes())
            .with("/ws/.winter/state.toml", b"[env_index]\nalpha = 1\n");
        let without = repositories(without, &["/ws/alpha/api"]);
        let after = overview_of(&without, &programs).expect("an overview");

        assert_eq!(before.environments.len(), 2);
        let names: Vec<&str> = after
            .environments
            .iter()
            .map(|env| env.name.as_str())
            .collect();
        assert_eq!(names, ["alpha"]);
    }

    /// A status answer for a worktree whose branch follows `upstream`.
    fn following(path: &'static str, upstream: &'static str) -> (&'static str, &'static str) {
        (path, upstream)
    }

    #[test]
    fn an_environment_follows_the_first_branch_and_counts_the_others_leaving_pinned_aside() {
        let table: Vec<(&str, &str)> = vec![
            following("/ws/alpha/api", "origin/one"),
            following("/ws/alpha/web", "origin/two"),
            following("/ws/beta/api", "origin/one"),
            following("/ws/beta/web", "origin/other"),
        ];
        let programs = Script::with(move |call, args| {
            if args[0] != "status" {
                return None;
            }
            let (_, upstream) = table.iter().find(|(path, _)| call.cwd == Path::new(path))?;
            Some(Ok(finished(&format!(
                "# branch.oid abc\0# branch.head topic\0# branch.upstream {upstream}\0# branch.ab +0 -0\0"
            ))))
        });
        let seen = overview_of(&workspace(), &programs).expect("an overview");

        // `web` is pinned: alpha follows `one` alone, and beta too.
        for env in &seen.environments {
            let EnvState::Read { following, .. } = &env.state else {
                panic!("readable");
            };
            assert_eq!(
                following,
                &Following {
                    branch: Some("one".to_owned()),
                    others: 0
                }
            );
        }
    }

    #[test]
    fn an_environment_whose_unpinned_worktrees_follow_two_branches_counts_the_other() {
        let programs = Script::with(|call, args| {
            if args[0] != "status" {
                return None;
            }
            let upstream = if call.cwd == Path::new("/ws/beta/api") {
                "origin/two"
            } else {
                "origin/one"
            };
            Some(Ok(finished(&format!(
                "# branch.oid abc\0# branch.head topic\0# branch.upstream {upstream}\0# branch.ab +0 -0\0"
            ))))
        });
        let config = format!("{CONFIG}\n[[project_repository]]\nname = \"db\"\n");
        let files = workspace()
            .with("/ws/.winter/config.toml", config.as_bytes())
            .with("/ws/beta/db/.git", b"gitdir: /elsewhere\n");
        let seen = overview_of(&files, &programs).expect("an overview");
        let EnvState::Read { following, .. } = &seen.environments[1].state else {
            panic!("readable");
        };

        assert_eq!(
            following,
            &Following {
                branch: Some("two".to_owned()),
                others: 1
            }
        );
    }

    #[test]
    fn an_unreadable_or_absent_worktree_follows_nothing() {
        let programs = Script::with(|call, args| {
            (call.cwd == Path::new("/ws/alpha/api") && args[0] == "status")
                .then(|| Ok(exited(128, "fatal")))
        });
        let files = workspace().with(
            "/ws/.winter/config.toml",
            b"env_aliases = [\"alpha\"]\n[[project_repository]]\nname = \"api\"\n",
        );
        let seen = overview_of(&files, &programs).expect("an overview");
        let EnvState::Read { following, .. } = &seen.environments[0].state else {
            panic!("readable");
        };

        assert_eq!(
            following,
            &Following {
                branch: None,
                others: 0
            }
        );
    }

    fn with_tmux(files: MemoryFiles) -> MemoryFiles {
        files.with(TMUX_CONFIG, b"")
    }

    fn tmux_answer(
        beta: Finished,
    ) -> impl Fn(&Call<'_>, &[String]) -> Option<io::Result<Finished>> + Sync + 'static {
        move |call, args| {
            if call.program != Program::Argv {
                return None;
            }
            assert!(args.iter().any(|arg| arg == "has-session"));
            if args.iter().any(|arg| arg == "=winter-beta:") {
                Some(Ok(beta.clone()))
            } else {
                Some(Ok(finished("")))
            }
        }
    }

    #[test]
    fn tmux_reads_running_stopped_and_unknown_per_environment_with_an_exact_target() {
        let programs = Script::with(tmux_answer(exited(1, "can't find session: winter-beta")));
        let seen = overview_of(&with_tmux(workspace()), &programs).expect("an overview");

        assert!(seen.tmux.is_some());
        let states: Vec<_> = seen.environments.iter().map(|env| env.tmux).collect();
        assert_eq!(states, [Some(TmuxState::Running), Some(TmuxState::Stopped)]);
        let calls: Vec<_> = programs
            .seen()
            .into_iter()
            .filter(|seen| seen.program == Program::Argv)
            .collect();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|call| call.timeout == Some(TMUX_ANSWER)));
        assert!(seen.failures.is_empty());
    }

    #[test]
    fn a_server_that_is_not_running_is_stopped() {
        let programs = Script::with(tmux_answer(exited(
            1,
            "no server running on /tmp/tmux-1000/winter",
        )));
        let seen = overview_of(&with_tmux(workspace()), &programs).expect("an overview");

        assert_eq!(seen.environments[1].tmux, Some(TmuxState::Stopped));
    }

    #[test]
    fn a_has_session_that_gives_no_answer_in_time_or_fails_otherwise_is_unknown_and_named() {
        let timed_out = |call: &Call<'_>| Finished {
            exit: Exit::Signal(9),
            stdout: Vec::new(),
            stderr: crate::programs::timeout_line(call, TMUX_ANSWER).into_bytes(),
        };
        let programs = Script::with(move |call, args| {
            if call.program != Program::Argv {
                return None;
            }
            if args.iter().any(|arg| arg == "=winter-beta:") {
                Some(Ok(timed_out(call)))
            } else {
                Some(Ok(exited(2, "boom")))
            }
        });
        let seen = overview_of(&with_tmux(workspace()), &programs).expect("an overview");

        let states: Vec<_> = seen.environments.iter().map(|env| env.tmux).collect();
        assert_eq!(states, [Some(TmuxState::Unknown), Some(TmuxState::Unknown)]);
        assert_eq!(targets(&seen), ["alpha/tmux", "beta/tmux"]);
        assert!(
            matches!(&seen.failures[1].cause, Cause::Tmux(failure) if failure.message.contains("no answer within 2 s"))
        );
    }

    #[test]
    fn declarations_that_do_not_load_make_every_environment_unknown_with_one_setup_failure() {
        let files = workspace().with(TMUX_CONFIG, b"this is = not [toml");
        let programs = Script::healthy();
        let seen = overview_of(&files, &programs).expect("an overview");

        assert!(matches!(seen.tmux.as_deref(), Some(Err(_))));
        assert!(
            seen.environments
                .iter()
                .all(|env| env.tmux == Some(TmuxState::Unknown))
        );
        assert_eq!(targets(&seen), ["tmux"]);
        assert!(matches!(seen.failures[0].cause, Cause::Tmux(_)));
        assert!(
            programs
                .seen()
                .iter()
                .all(|seen| seen.program != Program::Argv)
        );
    }

    #[test]
    fn a_missing_tmux_is_unknown_with_one_setup_failure() {
        let files = with_tmux(workspace());
        let programs = Script::healthy();
        let host = MemoryHost::default();
        let env = ProcessEnv::from_vars([("PATH".into(), "/usr/bin".into())]);
        let never = || false;
        let seen = overview(
            &WorkerPorts {
                files: &files,
                programs: &programs,
                tracer: &NoTrace,
                host: &host,
                cancelled: &never,
                start: Path::new("/ws"),
                env: &env,
                log: Log::DEFAULT,
            },
            last_good(),
        )
        .expect("an overview");

        assert!(
            seen.environments
                .iter()
                .all(|env| env.tmux == Some(TmuxState::Unknown))
        );
        assert_eq!(targets(&seen), ["tmux"]);
    }

    #[test]
    fn the_environment_read_matches_the_overview_for_that_environment() {
        let files = with_tmux(workspace());
        let programs = Script::with(tmux_answer(exited(1, "can't find session: winter-beta")));
        let whole = overview_of(&files, &programs).expect("an overview");
        let (state, tmux, failures) =
            refresh(&files, &programs, &AtomicBool::new(false), |ports| {
                environment(ports, &whole.workspace, "beta", whole.tmux.as_ref())
            });

        assert_eq!(state, whole.environments[1].state);
        assert_eq!(tmux, Some(TmuxState::Stopped));
        assert!(failures.is_empty());
    }

    #[test]
    fn the_environment_read_of_an_unlistable_directory_is_unreadable_with_its_failure() {
        let files = workspace().failing_dir("/ws/alpha", io::ErrorKind::PermissionDenied);
        let whole = overview_of(&workspace(), &Script::healthy()).expect("an overview");
        let (state, tmux, failures) = refresh(
            &files,
            &Script::healthy(),
            &AtomicBool::new(false),
            |ports| environment(ports, &whole.workspace, "alpha", None),
        );

        assert_eq!(state, EnvState::Unreadable);
        assert_eq!(tmux, None);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].target, "alpha");
    }

    #[test]
    fn the_table_targets_name_the_root_the_implicit_repositories_and_the_standalones_in_order() {
        let files = workspace()
            .dir("/ws/product")
            .with("/ws/context/harness/.git", b"");
        let loaded = config_load::load(&files, Path::new("/ws")).expect("a workspace");
        let rows = table_targets(&files, &loaded);

        assert_eq!(
            rows,
            [
                ("ws".to_owned(), PathBuf::from("/ws"), String::new()),
                (
                    "product".to_owned(),
                    PathBuf::from("/ws/product"),
                    String::new()
                ),
                (
                    "harness".to_owned(),
                    PathBuf::from("/ws/context/harness"),
                    String::new()
                ),
                (
                    "lib".to_owned(),
                    PathBuf::from("/ws/lib"),
                    "main".to_owned()
                ),
            ]
        );
    }

    /// Answers each git status once enough probes are in flight to fill the bound, or every probe has started, so
    /// that a run past the bound shows as a larger peak.
    struct Held {
        total: usize,
        state: Mutex<(usize, usize, usize)>,
        moved: Condvar,
    }

    impl RunPrograms for Held {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let args: Vec<String> = call
                .args
                .iter()
                .map(|w| w.to_string_lossy().into_owned())
                .collect();
            if args[0] == "status" || args[0] == "symbolic-ref" {
                let mut state = self.state.lock().expect("state");
                state.0 += 1;
                state.1 += 1;
                state.2 = state.2.max(state.1);
                self.moved.notify_all();
                let total = self.total;
                let (mut state, waited) = self
                    .moved
                    .wait_timeout_while(state, Duration::from_secs(10), |state| {
                        state.1 < STATUS_PROBES && state.0 < total
                    })
                    .expect("state");
                assert!(!waited.timed_out(), "the probes never filled the bound");
                state.1 -= 1;
                self.moved.notify_all();
            }
            Ok(healthy(&args))
        }
    }

    #[test]
    fn at_most_eight_probes_run_at_once_across_the_whole_refresh() {
        // The root, two sources, and two environments of two worktrees, and the standalone, make seven probes of
        // CONFIG; twelve project entries make thirty.
        let names: Vec<String> = (0..12).map(|n| format!("p{n}")).collect();
        let mut config = String::from("env_aliases = [\"alpha\", \"beta\"]\n");
        let mut paths = vec!["/ws".to_owned()];
        for name in &names {
            config.push_str(&format!("[[project_repository]]\nname = \"{name}\"\n"));
            for place in ["projects", "alpha", "beta"] {
                paths.push(format!("/ws/{place}/{name}"));
            }
        }
        let files = repositories(
            MemoryFiles::default()
                .with("/ws/.winter/config.toml", config.as_bytes())
                .with(
                    "/ws/.winter/state.toml",
                    b"[env_index]\nalpha = 1\nbeta = 2\n",
                ),
            &paths.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let programs = Held {
            total: paths.len(),
            state: Mutex::new((0, 0, 0)),
            moved: Condvar::new(),
        };

        let seen = overview_of(&files, &programs).expect("an overview");

        assert!(seen.failures.is_empty());
        assert_eq!(programs.state.lock().expect("state").2, STATUS_PROBES);
    }

    #[test]
    fn a_cancelled_refresh_starts_no_git_and_answers_a_failure() {
        let programs = Script::healthy();
        let cancelled = AtomicBool::new(true);
        let failure = refresh(&workspace(), &programs, &cancelled, |ports| {
            overview(ports, last_good())
        })
        .expect_err("a dropped refresh");

        assert!(programs.seen().is_empty());
        assert!(matches!(failure.cause, Cause::Other(_)));
    }

    #[test]
    #[should_panic(expected = "the probe broke")]
    fn a_panicking_probe_is_re_raised_on_the_worker() {
        let programs = Script::with(|call, _| {
            assert!(call.cwd != Path::new("/ws/alpha/api"), "the probe broke");
            None
        });
        let _ = overview_of(&workspace(), &programs);
    }

    /// Writes nothing: every write fails.
    struct Refusing;

    impl WriteFiles for Refusing {
        fn symlink(&self, _: &Path, _: &Path) -> io::Result<()> {
            Err(io::Error::other("no writes"))
        }
        fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
            Err(io::Error::other("no writes"))
        }
        fn rename_new(&self, _: &Path, _: &Path) -> io::Result<()> {
            Err(io::Error::other("no writes"))
        }
        fn exchange(&self, _: &Path, _: &Path) -> io::Result<()> {
            Err(io::Error::other("no writes"))
        }
        fn copy_tree(&self, _: &Path, _: &Path) -> io::Result<()> {
            Err(io::Error::other("no writes"))
        }
        fn replace(&self, _: &Path, _: Option<u32>, _: &[u8]) -> io::Result<()> {
            Err(io::Error::other("no writes"))
        }
        fn writable_mode(&self, _: &Path) -> io::Result<u32> {
            Err(io::Error::other("no writes"))
        }
        fn create_dir_all(&self, _: &Path) -> io::Result<()> {
            Err(io::Error::other("no writes"))
        }
        fn remove(&self, _: &Path) -> io::Result<()> {
            Err(io::Error::other("no writes"))
        }
        fn remove_empty_dir(&self, _: &Path) -> io::Result<()> {
            Err(io::Error::other("no writes"))
        }
        fn update(&self, _: &Path, _: &mut Edit<'_>) -> io::Result<bool> {
            Err(io::Error::other("no writes"))
        }
    }

    #[test]
    fn every_worktree_reads_as_ws_status_reads_it() {
        let files = workspace();
        let programs = Script::healthy();
        let seen = overview_of(&files, &programs).expect("an overview");
        let ports = Ports {
            files: &files,
            writer: &Refusing,
            programs: &programs,
            tracer: &NoTrace,
        };
        let mut err = Vec::new();
        let snapshot = status::collect(
            &ports,
            &ProcessEnv::from_vars([]),
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            Path::new("/ws"),
            &[],
            0,
        )
        .expect("a snapshot");

        assert_eq!(snapshot.environments.len(), seen.environments.len());
        for (row, read) in snapshot.environments.iter().zip(&seen.environments) {
            let probed: Vec<&Probed> = cells(read)
                .iter()
                .map(|cell| match cell {
                    Read::Ok(probed) => probed,
                    other => panic!("{other:?}"),
                })
                .collect();
            let rows: Vec<_> = row.worktrees.iter().map(|worktree| &worktree.row).collect();
            let seen_rows: Vec<_> = probed.iter().map(|probed| &probed.row).collect();
            assert_eq!(rows, seen_rows);
        }
        assert_eq!(snapshot.dashboard.1, seen.auto);
    }
}
