//! In-memory provider double shared by service unit tests.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use super::provider::*;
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
    /// Whether each `up` and `down` call notes an interrupt while it runs.
    pub interrupting: bool,
    pub declared: VecDeque<Result<Vec<Declared>, ProviderFailure>>,
    pub up: VecDeque<Result<(), ProviderFailure>>,
    pub down: VecDeque<Result<(), ProviderFailure>>,
    pub status: VecDeque<Result<StatusDocument, ProviderFailure>>,
    pub restart: VecDeque<Result<(), ProviderFailure>>,
    pub logs: VecDeque<(Vec<LogRecord>, Result<(), ProviderFailure>)>,
    pub doctor: VecDeque<Vec<DoctorCheck>>,
    pub env_state: VecDeque<Vec<PathBuf>>,
}

pub(crate) struct RecordingProvider {
    pub backend: Backend,
    /// Shared, so a test that boxes the provider keeps a handle on what it recorded.
    pub script: Arc<Mutex<Script>>,
    /// Synchronizes inside status, after recording but before returning, without holding the mutex.
    pub status_barrier: Option<Arc<Barrier>>,
}

impl RecordingProvider {
    pub fn new(backend: Backend, script: Script) -> Self {
        Self {
            backend,
            script: Arc::new(Mutex::new(script)),
            status_barrier: None,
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
        script.down.pop_front().expect("scripted down")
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
            script.status.pop_front().expect("scripted status")
        };
        if let Some(barrier) = &self.status_barrier {
            barrier.wait();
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
            script.logs.pop_front().expect("scripted logs")
        };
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::programs::{Call, Finished, RunPrograms};
    use crate::services::host::MemoryHost;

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
                status: [Ok(StatusDocument { envs: vec![] }), Err(failure())].into(),
                ..Script::default()
            },
        );
        provider.status_barrier = Some(Arc::new(Barrier::new(2)));
        let shared: &dyn ServiceProvider = &provider;
        let results = std::thread::scope(|threads| {
            let first = threads
                .spawn(|| with_call(|call| shared.status(call, &target("alpha"), &env("alpha"))));
            let second = threads
                .spawn(|| with_call(|call| shared.status(call, &target("beta"), &env("beta"))));
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert!(results.contains(&Ok(StatusDocument { envs: vec![] })));
        assert!(results.contains(&Err(failure())));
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
