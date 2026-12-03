//! The in-memory provider double and the dispatch fixture shared by service and provision unit tests.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use super::dispatch::DispatchPorts;
use super::host::MemoryHost;
use super::provider::*;
use super::{IndexEntry, ProviderIndex, ReadDeclared, declared_index};
use crate::config_load;
use crate::config_model::Workspace;
use crate::diagnostics::Diagnostics;
use crate::files::MemoryFiles;
use crate::logging::Log;
use crate::process::{Interrupts, ProcessEnv};
use crate::programs::{Call, Exit, Finished, Group, Program, RunPrograms, Stdin};
use crate::scope_env::LaunchEnvironment;

/// Owned invocation values, not references to a worker's temporary invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Context {
    pub root: PathBuf,
    pub service_prefix: String,
    pub ports_per_env: i64,
    pub snapshot: BTreeMap<OsString, OsString>,
}

impl From<&Invocation<'_, '_>> for Context {
    fn from(call: &Invocation<'_, '_>) -> Self {
        Self {
            root: call.root.to_owned(),
            service_prefix: call.service_prefix.to_owned(),
            ports_per_env: call.ports_per_env,
            snapshot: call
                .snapshot
                .pairs()
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Recorded {
    Backend,
    Declared(Context),
    Up(Context, Target, LaunchEnvironment, Duration),
    Down(Context, Target, LaunchEnvironment),
    Status(Context, Target, LaunchEnvironment),
    Restart(Context, Vec<String>),
    Logs(Context, Vec<String>, LogOptions),
    Doctor(Context),
    EnvState(PathBuf, String),
}

#[derive(Default)]
pub(crate) struct Script {
    pub calls: Vec<Recorded>,
    /// Whether each `up`, `down`, `restart`, and `logs` call notes an interrupt while it runs.
    pub interrupting: bool,
    /// Whether each `declared` call notes an interrupt while it runs.
    pub interrupting_declared: bool,
    /// Whether the interrupt was deferred during each `restart` and `logs` call, in call order.
    pub deferred: Vec<bool>,
    pub declared: VecDeque<Result<Vec<Declared>, ProviderFailure>>,
    pub up: VecDeque<Result<(), ProviderFailure>>,
    pub down: VecDeque<Result<(), ProviderFailure>>,
    /// Each answer is given to the first call for its target, whatever order the calls arrive in.
    pub status: Vec<(Target, Result<StatusDocument, ProviderFailure>)>,
    pub restart: VecDeque<Result<(), ProviderFailure>>,
    pub logs: VecDeque<(Vec<LogRecord>, Result<(), ProviderFailure>)>,
    pub doctor: VecDeque<Vec<DoctorCheck>>,
    pub env_state: VecDeque<Vec<PathBuf>>,
}

/// How long a wait on a [`Gate`] lasts before the test fails rather than hangs.
const PATIENCE: Duration = Duration::from_secs(10);

/// State that concurrent calls change and wait on, with no wait unbounded.
#[derive(Default)]
pub(crate) struct Gate<S> {
    state: Mutex<S>,
    changed: Condvar,
}

impl<S> Gate<S> {
    pub(crate) fn read(&self) -> MutexGuard<'_, S> {
        self.state.lock().expect("gate")
    }

    pub(crate) fn change(&self, change: impl FnOnce(&mut S)) {
        change(&mut self.read());
        self.changed.notify_all();
    }

    /// Waits until `ready` holds, and fails the test where it does not within [`PATIENCE`].
    pub(crate) fn wait_until(&self, ready: impl Fn(&S) -> bool) -> MutexGuard<'_, S> {
        let (state, waited) = self
            .changed
            .wait_timeout_while(self.read(), PATIENCE, |state| !ready(state))
            .expect("gate");
        assert!(!waited.timed_out(), "the awaited state never came");
        state
    }

    /// Waits for `grace`, or less where `ready` comes to hold; for what must not happen.
    pub(crate) fn linger(&self, grace: Duration, ready: impl Fn(&S) -> bool) {
        let _ = self
            .changed
            .wait_timeout_while(self.read(), grace, |state| !ready(state))
            .expect("gate");
    }
}

/// Run inside a `down` or `status` call, with the call's invocation and target.
pub(crate) type CallHook = Box<dyn Fn(&mut Invocation<'_, '_>, &Target) + Send + Sync>;

/// Run inside a `logs` call, with the call's invocation and sink.
pub(crate) type LogsHook = Box<dyn Fn(&mut Invocation<'_, '_>, &mut dyn LogSink) + Send + Sync>;

pub(crate) struct RecordingProvider {
    pub backend: Backend,
    /// Shared, so a test that boxes the provider keeps a handle on what it recorded.
    pub script: Arc<Mutex<Script>>,
    /// Run after a `status` call is recorded and before it returns, without holding the mutex.
    pub status_hook: Option<CallHook>,
    /// As `status_hook`, for a `down` call.
    pub down_hook: Option<CallHook>,
    /// As `status_hook`, for a `logs` call, before its records are written.
    pub logs_hook: Option<LogsHook>,
}

impl RecordingProvider {
    pub fn new(backend: Backend, script: Script) -> Self {
        Self {
            backend,
            script: Arc::new(Mutex::new(script)),
            status_hook: None,
            down_hook: None,
            logs_hook: None,
        }
    }
}

impl ServiceProvider for RecordingProvider {
    fn backend(&self) -> Backend {
        self.script.lock().unwrap().calls.push(Recorded::Backend);
        self.backend
    }

    fn declared(&self, call: &mut Invocation<'_, '_>) -> Result<Vec<Declared>, ProviderFailure> {
        let mut script = self.script.lock().unwrap();
        script.calls.push(Recorded::Declared(Context::from(&*call)));
        if script.interrupting_declared {
            call.interrupts.note();
        }
        script.declared.pop_front().expect("scripted declared")
    }

    fn up(
        &self,
        call: &mut Invocation<'_, '_>,
        target: &Target,
        env: &LaunchEnvironment,
        budget: Duration,
    ) -> Result<(), ProviderFailure> {
        let mut script = self.script.lock().unwrap();
        script.calls.push(Recorded::Up(
            Context::from(&*call),
            target.clone(),
            env.clone(),
            budget,
        ));
        if script.interrupting {
            call.interrupts.note();
        }
        script.up.pop_front().expect("scripted up")
    }

    fn down(
        &self,
        call: &mut Invocation<'_, '_>,
        target: &Target,
        env: &LaunchEnvironment,
    ) -> Result<(), ProviderFailure> {
        let mut script = self.script.lock().unwrap();
        script.calls.push(Recorded::Down(
            Context::from(&*call),
            target.clone(),
            env.clone(),
        ));
        if script.interrupting {
            call.interrupts.note();
        }
        let result = script.down.pop_front().expect("scripted down");
        drop(script);
        if let Some(hook) = &self.down_hook {
            hook(call, target);
        }
        result
    }

    fn status(
        &self,
        call: &mut Invocation<'_, '_>,
        target: &Target,
        env: &LaunchEnvironment,
    ) -> Result<StatusDocument, ProviderFailure> {
        let result = {
            let mut script = self.script.lock().unwrap();
            script.calls.push(Recorded::Status(
                Context::from(&*call),
                target.clone(),
                env.clone(),
            ));
            let at = script
                .status
                .iter()
                .position(|(held, _)| held == target)
                .expect("scripted status");
            script.status.remove(at).1
        };
        if let Some(hook) = &self.status_hook {
            hook(call, target);
        }
        result
    }

    fn restart(
        &self,
        call: &mut Invocation<'_, '_>,
        patterns: &[String],
    ) -> Result<(), ProviderFailure> {
        let mut script = self.script.lock().unwrap();
        script
            .calls
            .push(Recorded::Restart(Context::from(&*call), patterns.to_vec()));
        script.deferred.push(call.interrupts.is_deferred());
        if script.interrupting {
            call.interrupts.note();
        }
        script.restart.pop_front().expect("scripted restart")
    }

    fn logs(
        &self,
        call: &mut Invocation<'_, '_>,
        patterns: &[String],
        options: &LogOptions,
        sink: &mut dyn LogSink,
    ) -> Result<(), ProviderFailure> {
        let (records, result) = {
            let mut script = self.script.lock().unwrap();
            script.calls.push(Recorded::Logs(
                Context::from(&*call),
                patterns.to_vec(),
                options.clone(),
            ));
            script.deferred.push(call.interrupts.is_deferred());
            if script.interrupting {
                call.interrupts.note();
            }
            script.logs.pop_front().expect("scripted logs")
        };
        if let Some(hook) = &self.logs_hook {
            hook(call, sink);
        }
        for record in records {
            if sink.record(record).is_err() {
                break;
            }
        }
        result
    }

    fn doctor(&self, call: &mut Invocation<'_, '_>) -> Vec<DoctorCheck> {
        let mut script = self.script.lock().unwrap();
        script.calls.push(Recorded::Doctor(Context::from(&*call)));
        script.doctor.pop_front().expect("scripted doctor")
    }

    fn env_state(&self, root: &Path, env: &str) -> Vec<PathBuf> {
        let mut script = self.script.lock().unwrap();
        script
            .calls
            .push(Recorded::EnvState(root.to_owned(), env.to_owned()));
        script.env_state.pop_front().expect("scripted env_state")
    }
}

pub(crate) const CONFIG: &str = "service_prefix = \"acme\"\nbase_port = 5000\nports_per_env = 10\n\
    env_aliases = [\"alpha\", \"beta\"]\nenvs_per_workspace = 8\n\n\
    [[project_repository]]\nname = \"api\"\n";
/// One command entry, so each computation for a launch runs one program.
pub(crate) const LOOKUP: &str = "[env.workspace.vars]\nSHARED = { command = \"read-shared\" }\n";
pub(crate) const STATE: &str = "[env_index]\nalpha = 1\nbeta = 2\n";

/// A program port that counts its calls. Each exits with `code`, and notes an interrupt in `interrupt`
/// when there is one.
#[derive(Default)]
pub(crate) struct Lookup<'a> {
    pub(crate) calls: Mutex<usize>,
    pub(crate) code: i32,
    pub(crate) interrupt: Option<&'a Interrupts>,
}

impl Lookup<'_> {
    pub(crate) fn count(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

impl RunPrograms for Lookup<'_> {
    fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
        *self.calls.lock().unwrap() += 1;
        if let Some(interrupts) = self.interrupt {
            interrupts.note();
        }
        Ok(Finished {
            exit: Exit::Code(self.code),
            stdout: b"value".to_vec(),
            stderr: Vec::new(),
        })
    }
}

/// One program call as a [`Scripted`] port was given it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Made {
    pub program: Program,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    /// The per-call overlay, in the order given.
    pub env: Vec<(OsString, OsString)>,
    pub remove: Vec<OsString>,
    pub stdin: Stdin,
    pub group: Group,
    pub timeout: Option<Duration>,
    /// Whether the call watched for an interrupt.
    pub interruptible: bool,
}

impl Made {
    /// The command line, each word as UTF-8.
    pub(crate) fn words(&self) -> Vec<&str> {
        self.args
            .iter()
            .map(|word| word.to_str().expect("utf-8"))
            .collect()
    }
}

/// A program port that records each call and answers the next scripted result; a call beyond the script
/// panics.
#[derive(Default)]
pub(crate) struct Scripted {
    pub(crate) answers: Mutex<VecDeque<io::Result<Finished>>>,
    pub(crate) made: Mutex<Vec<Made>>,
}

impl Scripted {
    /// A port that answers `answers` in order.
    pub(crate) fn answering(answers: impl IntoIterator<Item = io::Result<Finished>>) -> Self {
        Self {
            answers: Mutex::new(answers.into_iter().collect()),
            made: Mutex::default(),
        }
    }

    /// The calls made so far.
    pub(crate) fn made(&self) -> Vec<Made> {
        self.made.lock().expect("the calls").clone()
    }
}

impl RunPrograms for Scripted {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        let owned = |words: &[&OsStr]| words.iter().map(|&word| word.to_owned()).collect();
        self.made.lock().expect("the calls").push(Made {
            program: call.program,
            args: owned(call.args),
            cwd: call.cwd.to_owned(),
            env: call
                .env
                .iter()
                .map(|&(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
            remove: owned(call.remove),
            stdin: call.stdin,
            group: call.group,
            timeout: call.timeout,
            interruptible: call.interrupts.is_some(),
        });
        let mut answers = self.answers.lock().expect("the answers");
        answers.pop_front().expect("a scripted answer")
    }
}

/// A program that ended with `code`, having written `stdout` and `stderr`.
pub(crate) fn ended(code: i32, stdout: &str, stderr: &str) -> io::Result<Finished> {
    Ok(Finished {
        exit: Exit::Code(code),
        stdout: stdout.into(),
        stderr: stderr.into(),
    })
}

/// A log sink for a call that is to write no record.
pub(crate) struct Unread;

impl LogSink for Unread {
    fn record(&mut self, record: LogRecord) -> Result<(), Closed> {
        panic!("no record is expected: {record:?}")
    }
}

/// Runs `act` with an invocation in `/ws` over `files`, `host`, `programs`, and a snapshot of `vars`; answers it
/// and what it wrote on stderr.
pub(crate) fn invoking<T>(
    files: &MemoryFiles,
    host: &MemoryHost,
    programs: &dyn RunPrograms,
    vars: &[(&str, &str)],
    act: impl FnOnce(&mut Invocation<'_, '_>) -> T,
) -> (T, String) {
    let snapshot = ProcessEnv::from_vars(
        vars.iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value))),
    );
    let interrupts = Interrupts::new();
    let mut err = Vec::new();
    let answer = {
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let mut call = Invocation {
            root: Path::new("/ws"),
            service_prefix: "acme",
            ports_per_env: 10,
            snapshot: &snapshot,
            files,
            host,
            programs,
            interrupts: &interrupts,
            diagnostics: &mut diagnostics,
        };
        act(&mut call)
    };
    (answer, String::from_utf8(err).expect("utf-8 diagnostics"))
}

/// Runs `act` on `provider` with an invocation over in-memory ports, and checks that it started no program and
/// wrote no diagnostic.
pub(crate) fn calling<T>(
    provider: &dyn ServiceProvider,
    act: impl FnOnce(&dyn ServiceProvider, &mut Invocation<'_, '_>) -> T,
) -> T {
    calling_over(provider, MemoryFiles::default(), act)
}

/// As [`calling`], over `files`.
pub(crate) fn calling_over<T>(
    provider: &dyn ServiceProvider,
    files: MemoryFiles,
    act: impl FnOnce(&dyn ServiceProvider, &mut Invocation<'_, '_>) -> T,
) -> T {
    let host = MemoryHost::default();
    let programs = Lookup::default();
    let (answer, written) = invoking(&files, &host, &programs, &[], |call| act(provider, call));
    assert_eq!(programs.count(), 0);
    assert_eq!(written, "");
    answer
}

/// Checks that `answer` is the failure of an action not built: exit 1 and a message naming `action`.
pub(crate) fn assert_unbuilt<T: std::fmt::Debug>(answer: Result<T, ProviderFailure>, action: &str) {
    let failure = answer.expect_err(action);
    assert_eq!(failure.exit, 1, "{action}");
    assert!(
        failure.message.contains(&format!("`{action}`")),
        "{}",
        failure.message
    );
}

/// The whole of scope `alpha`.
pub(crate) fn target() -> Target {
    Target {
        scope: "alpha".to_owned(),
        service: None,
    }
}

/// A launch environment that changes nothing.
pub(crate) fn environment() -> LaunchEnvironment {
    LaunchEnvironment {
        remove: Vec::new(),
        env: Vec::new(),
    }
}

/// The environments `alpha` and `beta`, recorded and present, and a directory `gamma` that is neither.
pub(crate) fn files(bands: &str, state: &str) -> MemoryFiles {
    MemoryFiles::default()
        .with(
            "/ws/.winter/config.toml",
            format!("{CONFIG}\n{bands}").as_bytes(),
        )
        .with("/ws/.winter/state.toml", state.as_bytes())
        .dir("/ws/alpha/api")
        .dir("/ws/beta/api")
        .dir("/ws/gamma")
}

/// One dispatch's ports over an in-memory workspace, with the recording provider its index holds.
pub(crate) struct Fixture {
    pub(crate) files: MemoryFiles,
    pub(crate) workspace: Workspace,
    pub(crate) snapshot: ProcessEnv,
    pub(crate) host: MemoryHost,
    pub(crate) interrupts: Interrupts,
    pub(crate) provider: RecordingProvider,
    pub(crate) script: Arc<Mutex<Script>>,
    /// The providers [`Fixture::ports`] hands out; none until [`Fixture::activating`] adds one.
    providers: Vec<Box<dyn ServiceProvider>>,
}

impl Fixture {
    pub(crate) fn new(bands: &str, state: &str, script: Script) -> Self {
        Self::over(files(bands, state), script)
    }

    pub(crate) fn over(files: MemoryFiles, script: Script) -> Self {
        let workspace = config_load::load(&files, Path::new("/ws")).expect("a workspace");
        let provider = RecordingProvider::new(Backend::Tmux, script);
        let script = Arc::clone(&provider.script);
        Self {
            files,
            workspace,
            snapshot: ProcessEnv::from_vars([("WINTER_ENV".into(), "beta".into())]),
            host: MemoryHost::default(),
            interrupts: Interrupts::new(),
            provider,
            script,
            providers: Vec::new(),
        }
    }

    /// The fixture with `provider` among the providers of its ports, and its configuration file present.
    pub(crate) fn activating(mut self, provider: RecordingProvider) -> Self {
        let config = format!(
            "/ws/.winter/config/service-{}/config.toml",
            provider.backend.name()
        );
        self.files = std::mem::take(&mut self.files).with(&config, b"");
        self.providers.push(Box::new(provider));
        self
    }

    /// A fixture of one command entry whose `up` and `down` calls all succeed.
    pub(crate) fn succeeding() -> Self {
        Self::new(LOOKUP, STATE, succeeding())
    }

    pub(crate) fn ports<'a>(&'a self, programs: &'a dyn RunPrograms) -> DispatchPorts<'a> {
        DispatchPorts {
            providers: &self.providers,
            workspace: &self.workspace,
            snapshot: &self.snapshot,
            files: &self.files,
            host: &self.host,
            programs,
            interrupts: &self.interrupts,
        }
    }

    pub(crate) fn index(&self) -> ProviderIndex<'_> {
        ProviderIndex {
            entries: vec![IndexEntry {
                provider: &self.provider,
                declared: None,
            }],
        }
    }
}

pub(crate) fn succeeding() -> Script {
    Script {
        up: std::iter::repeat_n(Ok(()), 8).collect(),
        down: std::iter::repeat_n(Ok(()), 8).collect(),
        ..Script::default()
    }
}

pub(crate) fn failure() -> ProviderFailure {
    ProviderFailure {
        exit: 3,
        message: "it failed".to_owned(),
    }
}

pub(crate) fn owned(patterns: &[&str]) -> Vec<String> {
    patterns.iter().map(|&p| p.to_owned()).collect()
}

pub(crate) fn shown(target: &Target) -> String {
    match &target.service {
        Some(service) => format!("{}/{service}", target.scope),
        None => target.scope.clone(),
    }
}

pub(crate) fn service(name: &str, scope: DeclaredScope) -> Declared {
    Declared {
        name: name.to_owned(),
        scope,
    }
}

/// A status answer listing each service of the scope `scope` with its state and health.
pub(crate) fn listing(
    scope: &str,
    services: &[(&str, State, Health)],
) -> Result<StatusDocument, ProviderFailure> {
    Ok(StatusDocument {
        envs: vec![EnvStatus {
            env: scope.to_owned(),
            session: None,
            port_base: None,
            services: services
                .iter()
                .map(|&(name, state, health)| ServiceStatus {
                    name: name.to_owned(),
                    state,
                    health,
                    ports: Vec::new(),
                    handle: None,
                    log_path: None,
                    since: None,
                })
                .collect(),
        }],
    })
}

pub(crate) fn env_service(name: &str) -> Declared {
    service(name, DeclaredScope::Env)
}

pub(crate) fn workspace_service(name: &str) -> Declared {
    service(name, DeclaredScope::Workspace)
}

/// A script whose one `declared` answers `declared` and whose `up` and `down` calls all succeed.
pub(crate) fn declaring(declared: Result<Vec<Declared>, ProviderFailure>) -> Script {
    Script {
        declared: [declared].into(),
        ..succeeding()
    }
}

/// The ports of one dispatch over two active providers, docker and tmux.
pub(crate) struct Pair {
    pub(crate) tmux: Fixture,
    pub(crate) docker: RecordingProvider,
}

impl Pair {
    pub(crate) fn new(docker: Script, tmux: Script) -> Self {
        Self {
            tmux: Fixture::new(LOOKUP, STATE, tmux),
            docker: RecordingProvider::new(Backend::Docker, docker),
        }
    }

    /// Docker declaring the workspace service `db`, and tmux the env service `api`.
    pub(crate) fn split() -> Self {
        Self::new(
            declaring(Ok(vec![workspace_service("db")])),
            declaring(Ok(vec![env_service("api")])),
        )
    }

    /// Docker declaring the env service `db`, and tmux the env service `api`.
    pub(crate) fn both_env() -> Self {
        Self::new(
            declaring(Ok(vec![env_service("db")])),
            declaring(Ok(vec![env_service("api")])),
        )
    }

    /// The index of the two providers, and what reading it wrote to stderr.
    pub(crate) fn index(&self) -> (ProviderIndex<'_>, String) {
        let mut err = Vec::new();
        let index = declared_index(
            &self.tmux.ports(&NoLookup),
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &[&self.docker, &self.tmux.provider],
            ReadDeclared::WhenSeveral,
        );
        (index, String::from_utf8(err).expect("UTF-8"))
    }
}

/// A program port for the reading of an index, which starts no program.
pub(crate) struct NoLookup;

impl RunPrograms for NoLookup {
    fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
        panic!("an index starts no program")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoPrograms;
    impl RunPrograms for NoPrograms {
        fn run(&self, _: &Call<'_>) -> std::io::Result<Finished> {
            panic!("provider double must not run a program")
        }
    }

    fn with_call<T>(f: impl FnOnce(&mut Invocation<'_, '_>) -> T) -> T {
        let files = MemoryFiles::default();
        let host = MemoryHost::default();
        let snapshot = ProcessEnv::from_vars([("KEY".into(), "value".into())]);
        let interrupts = Interrupts::new();
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        f(&mut Invocation {
            root: Path::new("/fixture"),
            service_prefix: "winter",
            ports_per_env: 20,
            snapshot: &snapshot,
            files: &files,
            host: &host,
            programs: &NoPrograms,
            interrupts: &interrupts,
            diagnostics: &mut diagnostics,
        })
    }

    fn context() -> Context {
        Context {
            root: "/fixture".into(),
            service_prefix: "winter".into(),
            ports_per_env: 20,
            snapshot: BTreeMap::from([("KEY".into(), "value".into())]),
        }
    }

    fn env(scope: &str) -> LaunchEnvironment {
        LaunchEnvironment {
            remove: vec!["WINTER_ENV"],
            env: vec![("WINTER_ENV".into(), scope.into())],
        }
    }

    fn target(scope: &str) -> Target {
        Target {
            scope: scope.into(),
            service: Some("api*".into()),
        }
    }

    fn failure() -> ProviderFailure {
        ProviderFailure {
            exit: 17,
            message: "scripted failure".into(),
        }
    }

    #[test]
    fn concurrent_trait_calls_overlap_and_keep_owned_arguments_and_results() {
        let mut provider = RecordingProvider::new(
            Backend::Docker,
            Script {
                status: vec![
                    (target("beta"), Err(failure())),
                    (target("alpha"), Ok(StatusDocument { envs: vec![] })),
                ],
                ..Script::default()
            },
        );
        let entered = Gate::<usize>::default();
        provider.status_hook = Some(Box::new(move |_, _| {
            entered.change(|entered| *entered += 1);
            drop(entered.wait_until(|entered| *entered == 2));
        }));
        let shared: &dyn ServiceProvider = &provider;
        let results = std::thread::scope(|threads| {
            let first = threads
                .spawn(|| with_call(|call| shared.status(call, &target("alpha"), &env("alpha"))));
            let second = threads
                .spawn(|| with_call(|call| shared.status(call, &target("beta"), &env("beta"))));
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert_eq!(
            results,
            [Ok(StatusDocument { envs: vec![] }), Err(failure())]
        );
        let script = provider.script.lock().unwrap();
        assert_eq!(script.calls.len(), 2);
        for scope in ["alpha", "beta"] {
            assert!(
                script
                    .calls
                    .contains(&Recorded::Status(context(), target(scope), env(scope)))
            );
        }
        assert!(script.status.is_empty());
    }

    struct Sink {
        records: Vec<LogRecord>,
        closed: bool,
    }
    impl LogSink for Sink {
        fn record(&mut self, record: LogRecord) -> Result<(), Closed> {
            self.records.push(record);
            if self.closed { Err(Closed) } else { Ok(()) }
        }
    }

    #[test]
    fn every_method_records_arguments_and_answers_its_script() {
        let declared = vec![Declared {
            name: "api".into(),
            scope: DeclaredScope::Env,
        }];
        let checks = vec![DoctorCheck {
            name: "configuration",
            status: CheckStatus::Warn,
            message: Some("check".into()),
            remediation: None,
        }];
        let paths = vec![PathBuf::from("/fixture/alpha/runtime")];
        let record = LogRecord {
            ts: None,
            env: "alpha".into(),
            svc: "api".into(),
            msg: "line".into(),
        };
        let provider = RecordingProvider::new(
            Backend::Tmux,
            Script {
                declared: [Ok(declared.clone()), Err(failure())].into(),
                up: [Err(failure())].into(),
                down: [Ok(())].into(),
                restart: [Err(failure())].into(),
                logs: [
                    (vec![record.clone()], Err(failure())),
                    (vec![record.clone(), record.clone()], Ok(())),
                ]
                .into(),
                doctor: [checks.clone()].into(),
                env_state: [paths.clone()].into(),
                ..Script::default()
            },
        );
        let shared: &dyn ServiceProvider = &provider;
        let patterns = vec!["alpha/api*".into(), "workspace/db".into()];
        let options = LogOptions {
            tail: Tail::Last(3),
            since: Some(time::OffsetDateTime::UNIX_EPOCH),
            until: None,
            follow: true,
            timestamps: true,
        };
        with_call(|call| {
            assert_eq!(shared.backend(), Backend::Tmux);
            assert_eq!(shared.declared(call), Ok(declared));
            assert_eq!(shared.declared(call), Err(failure()));
            assert_eq!(
                shared.up(
                    call,
                    &target("alpha"),
                    &env("alpha"),
                    Duration::from_secs(5)
                ),
                Err(failure())
            );
            assert_eq!(shared.down(call, &target("alpha"), &env("alpha")), Ok(()));
            assert_eq!(shared.restart(call, &patterns), Err(failure()));
            let mut sink = Sink {
                records: vec![],
                closed: false,
            };
            assert_eq!(
                shared.logs(call, &patterns, &options, &mut sink),
                Err(failure())
            );
            assert_eq!(sink.records, vec![record.clone()]);
            sink.records.clear();
            sink.closed = true;
            assert_eq!(shared.logs(call, &patterns, &options, &mut sink), Ok(()));
            assert_eq!(sink.records, vec![record]);
            assert_eq!(shared.doctor(call), checks);
            assert_eq!(shared.env_state(Path::new("/fixture"), "alpha"), paths);
        });
        assert_eq!(
            provider.script.lock().unwrap().calls,
            vec![
                Recorded::Backend,
                Recorded::Declared(context()),
                Recorded::Declared(context()),
                Recorded::Up(
                    context(),
                    target("alpha"),
                    env("alpha"),
                    Duration::from_secs(5)
                ),
                Recorded::Down(context(), target("alpha"), env("alpha")),
                Recorded::Restart(context(), patterns.clone()),
                Recorded::Logs(context(), patterns.clone(), options.clone()),
                Recorded::Logs(context(), patterns, options),
                Recorded::Doctor(context()),
                Recorded::EnvState("/fixture".into(), "alpha".into()),
            ]
        );
    }
}
