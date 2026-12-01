//! The service stop of `destroy`, with stand-in providers, against the host's git in fixture workspaces: what is
//! called and when, what each outcome reports, and which provider state is removed.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use winter_workspace_core::{
    Action, Backend, Call, DeclaredScope, DeclaredService, Diagnostics, DispatchPorts, DoctorCheck,
    Exit, Finished, InitEvent, Interrupts, LaunchEnvironment, Log, LogOptions, LogSink, Options,
    OsFiles, OsPrograms, PinPorts, ProcessEnv, ProviderFailure, ProviderInvocation, ReadDeclared,
    RunEnd, RunPrograms, ServiceProvider, StatusDocument, Target, WriteFiles, active,
    declared_index, destroy, load_workspace,
};
use winter_workspace_test_support::{CommitSpec, TempTree, WorkspaceBuilder, snapshot};

#[path = "support/spans.rs"]
mod spans;
use spans::Spans;

#[path = "support/programs.rs"]
mod programs;

#[path = "support/hosts.rs"]
mod hosts;
use hosts::ScriptedHost;

/// The calls of the providers and the arguments of the programs, in the order they were made.
type Calls = Arc<Mutex<Vec<String>>>;

fn note(calls: &Calls, line: String) {
    calls.lock().expect("the calls").push(line);
}

/// A provider that declares one service of each of its scopes, and whose `down` answers what it was given.
struct StandIn {
    backend: Backend,
    declared: Vec<(&'static str, DeclaredScope)>,
    down: Result<(), ProviderFailure>,
    calls: Calls,
}

impl StandIn {
    /// A provider of `backend` that declares the env service `service` and stops it.
    fn new(backend: Backend, service: &'static str, calls: &Calls) -> Self {
        Self {
            backend,
            declared: vec![(service, DeclaredScope::Env)],
            down: Ok(()),
            calls: Arc::clone(calls),
        }
    }

    fn failing(mut self, message: &str) -> Self {
        self.down = Err(ProviderFailure {
            exit: 1,
            message: message.to_owned(),
        });
        self
    }
}

/// The name of the state directory of a provider.
fn state_name(backend: Backend) -> &'static str {
    match backend {
        Backend::Docker => "docker",
        Backend::ProcessCompose => "process-compose",
        Backend::Tmux => "tmux",
    }
}

impl ServiceProvider for StandIn {
    fn backend(&self) -> Backend {
        self.backend
    }

    fn declared(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
    ) -> Result<Vec<DeclaredService>, ProviderFailure> {
        Ok(self
            .declared
            .iter()
            .map(|&(name, scope)| DeclaredService {
                name: name.to_owned(),
                scope,
            })
            .collect())
    }

    fn down(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
        target: &Target,
        _: &LaunchEnvironment,
    ) -> Result<(), ProviderFailure> {
        let service = target.service.as_deref().unwrap_or("*");
        let name = state_name(self.backend);
        note(
            &self.calls,
            format!("down {name} {}/{service}", target.scope),
        );
        self.down.clone()
    }

    /// The state directory of the provider, and a second path nothing is ever at.
    fn env_state(&self, root: &Path, env: &str) -> Vec<PathBuf> {
        let holder = root.join(env).join(".winter");
        let name = state_name(self.backend);
        vec![holder.join(name), holder.join(format!("{name}-absent"))]
    }

    fn up(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
        _: &Target,
        _: &LaunchEnvironment,
        _: Duration,
    ) -> Result<(), ProviderFailure> {
        unimplemented!()
    }
    fn status(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
        _: &Target,
        _: &LaunchEnvironment,
    ) -> Result<StatusDocument, ProviderFailure> {
        unimplemented!()
    }
    fn restart(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
        _: &[String],
    ) -> Result<(), ProviderFailure> {
        unimplemented!()
    }
    fn logs(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
        _: &[String],
        _: &LogOptions,
        _: &mut dyn LogSink,
    ) -> Result<(), ProviderFailure> {
        unimplemented!()
    }
    fn doctor(&self, _: &mut ProviderInvocation<'_, '_>) -> Vec<DoctorCheck> {
        unimplemented!()
    }
}

/// Notes the arguments of every program call among the provider calls.
struct Recording(OsPrograms, Calls);

impl Recording {
    fn note(&self, call: &Call<'_>) {
        let args: Vec<_> = call
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        note(&self.1, args.join(" "));
    }
}

impl RunPrograms for Recording {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        self.note(call);
        self.0.run(call)
    }

    fn stream(&self, call: &Call<'_>, line: &mut dyn FnMut(&[u8])) -> io::Result<Exit> {
        self.note(call);
        self.0.stream(call, line)
    }
}

/// The file port of the operating system, which cannot remove the one path it names.
struct Stuck(PathBuf);

impl WriteFiles for Stuck {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        OsFiles.create_dir_all(path)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        if path == self.0 {
            return Err(io::Error::other("held"));
        }
        OsFiles.remove(path)
    }

    fn remove_empty_dir(&self, path: &Path) -> io::Result<()> {
        OsFiles.remove_empty_dir(path)
    }

    fn update<'e>(
        &self,
        path: &Path,
        edit: &mut (dyn FnMut(Option<&[u8]>) -> Option<Vec<u8>> + 'e),
    ) -> io::Result<bool> {
        OsFiles.update(path, edit)
    }
}

struct Fixture {
    tree: TempTree,
    root: PathBuf,
    calls: Calls,
}

/// A workspace that declares `api`, with the environment `alpha` holding a worktree of it, the providers of
/// `docker` and `tmux` configured, and a state directory of each of them in `alpha`.
fn fixture() -> Fixture {
    fixture_recording("[env_index]\nalpha = 1\n")
}

/// [`fixture`] with the env index registry `state`.
fn fixture_recording(state: &str) -> Fixture {
    let tree = TempTree::new().expect("an isolated tree");
    let seed = CommitSpec {
        message: "seed".to_owned(),
        files: vec![("README".to_owned(), b"fixture\n".to_vec())],
        ..CommitSpec::default()
    };
    let root = WorkspaceBuilder::new(&tree)
        .config("[[project_repository]]\nname = 'api'\nurl = 'https://fixture.invalid/api.git'\n")
        .state(state)
        .root_repository("")
        .remote("api", vec![seed])
        .project("api")
        .env_worktree("alpha", "api")
        .file(".winter/config/service-docker/config.toml", b"")
        .file(".winter/config/service-tmux/config.toml", b"")
        .file("alpha/.winter/docker/log", b"docker\n")
        .file("alpha/.winter/tmux/log", b"tmux\n")
        .build()
        .expect("a workspace")
        .root;
    Fixture {
        tree,
        root,
        calls: Calls::default(),
    }
}

struct Ran {
    events: Vec<InitEvent>,
    success: bool,
    stderr: String,
}

impl Fixture {
    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("the calls").clone()
    }

    fn downs(&self) -> Vec<String> {
        let mut calls = self.calls();
        calls.retain(|call| call.starts_with("down "));
        calls
    }

    fn action(&self, repo: &str, relative: &str, action: Action) -> InitEvent {
        InitEvent::RepoAction {
            repo: repo.to_owned(),
            location: self.path(relative).display().to_string(),
            action,
            detail: String::new(),
        }
    }

    fn destroy(&self, providers: Vec<StandIn>) -> Ran {
        self.run(providers, false, &OsFiles)
    }

    /// Tears down `alpha` under `force` with `providers`, indexed as a run of the command indexes them.
    fn run(&self, providers: Vec<StandIn>, dry_run: bool, writer: &dyn WriteFiles) -> Ran {
        let env = ProcessEnv::from_vars(
            self.tree
                .env()
                .variables()
                .map(|(name, value)| (name.to_owned(), value.to_owned())),
        );
        let programs = Recording(programs::pinned(&self.tree), Arc::clone(&self.calls));
        let providers: Vec<Box<dyn ServiceProvider>> = providers
            .into_iter()
            .map(|provider| Box::new(provider) as Box<dyn ServiceProvider>)
            .collect();
        let workspace = load_workspace(&OsFiles, &self.root).expect("a configuration");
        let spans = Spans::default();
        let ports = PinPorts {
            files: &OsFiles,
            writer,
            programs: &programs,
            tracer: &spans,
        };
        let interrupts = Interrupts::new();
        let dispatch = DispatchPorts {
            providers: &providers,
            workspace: &workspace,
            snapshot: &env,
            files: &OsFiles,
            host: &ScriptedHost,
            programs: &programs,
            interrupts: &interrupts,
        };
        let mut stderr = Vec::new();
        let mut events = Vec::new();
        let end = {
            let mut diagnostics = Diagnostics {
                err: &mut stderr,
                log: Log::DEFAULT,
            };
            let index = active(&dispatch).map(|active| {
                declared_index(
                    &dispatch,
                    &mut diagnostics,
                    &active,
                    ReadDeclared::WhenSeveral,
                )
            });
            destroy(
                &ports,
                &env,
                &mut diagnostics,
                &workspace,
                "alpha",
                Options {
                    force: true,
                    dry_run,
                },
                &dispatch,
                &index,
                &mut |event, _| {
                    events.push(event.clone());
                    Ok(())
                },
            )
        };
        let RunEnd::Completed { success } = end else {
            panic!("{end:?}: {events:?}");
        };
        Ran {
            events,
            success,
            stderr: String::from_utf8(stderr).expect("text"),
        }
    }
}

/// The events of `ran` that report the service stop or an error.
fn service_events(ran: &Ran) -> Vec<InitEvent> {
    ran.events
        .iter()
        .filter(|event| {
            matches!(
                event,
                InitEvent::RepoAction {
                    action: Action::ServicesStopped | Action::ServiceStateRemoved,
                    ..
                } | InitEvent::RepoError { .. }
            )
        })
        .cloned()
        .collect()
}

fn stopped(provider: &str) -> InitEvent {
    InitEvent::RepoAction {
        repo: "alpha".to_owned(),
        location: provider.to_owned(),
        action: Action::ServicesStopped,
        detail: String::new(),
    }
}

#[test]
fn services_are_stopped_before_any_worktree_goes_and_the_state_is_removed() {
    let f = fixture();
    fs::remove_file(f.path(".winter/config/service-docker/config.toml")).expect("one provider");
    fs::remove_dir_all(f.path("alpha/.winter/docker")).expect("one state");

    let ran = f.destroy(vec![StandIn::new(Backend::Tmux, "web", &f.calls)]);

    assert!(ran.success, "{:?}", ran.events);
    assert_eq!(ran.stderr, "");
    assert_eq!(f.downs(), ["down tmux alpha/*"]);
    let calls = f.calls();
    let down = calls.iter().position(|call| call.starts_with("down "));
    let removal = calls
        .iter()
        .position(|call| call.starts_with("worktree remove"));
    assert!(removal.is_some() && down < removal, "{calls:?}");
    assert_eq!(
        ran.events[1..5],
        [
            stopped("service-tmux"),
            f.action("alpha", "alpha/.winter/tmux", Action::ServiceStateRemoved),
            f.action("api", "alpha/api", Action::WorktreeRemoved),
            f.action("alpha", "alpha", Action::EnvRemoved),
        ]
    );
    assert!(!f.path("alpha").exists());
}

#[test]
fn no_workspace_scope_service_is_selected() {
    let f = fixture();
    let mut docker = StandIn::new(Backend::Docker, "database", &f.calls);
    docker.declared = vec![("database", DeclaredScope::Workspace)];
    let mut tmux = StandIn::new(Backend::Tmux, "web", &f.calls);
    tmux.declared.push(("proxy", DeclaredScope::Workspace));

    let ran = f.destroy(vec![docker, tmux]);

    assert!(ran.success, "{:?}", ran.events);
    assert_eq!(f.downs(), ["down tmux alpha/*"]);
    // A provider with no call keeps its state, and with it the directory that holds it.
    assert!(f.path("alpha/.winter/docker/log").is_file());
    assert!(!f.path("alpha/.winter/tmux").exists());
}

#[test]
fn a_failed_stop_is_one_warning_that_keeps_that_providers_state_alone() {
    let f = fixture();

    let ran = f.destroy(vec![
        StandIn::new(Backend::Docker, "database", &f.calls).failing("the daemon is gone"),
        StandIn::new(Backend::Tmux, "web", &f.calls),
    ]);

    assert!(ran.success, "{:?}", ran.events);
    assert_eq!(
        ran.stderr,
        "stopping services — service-docker: the daemon is gone\n"
    );
    assert_eq!(f.downs(), ["down docker alpha/*", "down tmux alpha/*"]);
    assert_eq!(
        service_events(&ran),
        [
            stopped("service-tmux"),
            f.action("alpha", "alpha/.winter/tmux", Action::ServiceStateRemoved),
        ]
    );
    assert!(f.path("alpha/.winter/docker/log").is_file());
    assert!(!f.path("alpha/.winter/tmux").exists());
    assert!(!f.path("alpha/api").exists());
}

#[test]
fn a_service_two_providers_declare_is_one_warning_and_nothing_is_called_or_removed() {
    let f = fixture();

    let ran = f.destroy(vec![
        StandIn::new(Backend::Docker, "web", &f.calls),
        StandIn::new(Backend::Tmux, "web", &f.calls),
    ]);

    assert!(ran.success, "{:?}", ran.events);
    assert_eq!(ran.stderr.lines().count(), 1, "{}", ran.stderr);
    assert!(
        ran.stderr.starts_with(
            "stopping services — service-docker, service-tmux: the service 'web' is declared by both"
        ),
        "{}",
        ran.stderr
    );
    assert_eq!(f.downs(), [""; 0]);
    assert_eq!(service_events(&ran), []);
    assert!(f.path("alpha/.winter/docker/log").is_file());
    assert!(f.path("alpha/.winter/tmux/log").is_file());
    assert!(!f.path("alpha/api").exists());
}

#[test]
fn an_environment_with_no_record_is_stopped_with_one_warning_of_its_unknown_index() {
    let f = fixture_recording("[env_index]\n");

    let ran = f.destroy(vec![
        StandIn::new(Backend::Docker, "database", &f.calls),
        StandIn::new(Backend::Tmux, "web", &f.calls),
    ]);

    assert!(ran.success, "{:?}", ran.events);
    assert_eq!(ran.stderr.lines().count(), 1, "{}", ran.stderr);
    assert!(
        ran.stderr
            .ends_with("; the index and port base of 'alpha' are unknown\n"),
        "{}",
        ran.stderr
    );
    assert_eq!(f.downs(), ["down docker alpha/*", "down tmux alpha/*"]);
}

#[test]
fn a_dry_run_stops_nothing_and_removes_no_state() {
    let f = fixture();
    let before = snapshot(&f.path("alpha/.winter"));

    let ran = f.run(
        vec![
            StandIn::new(Backend::Docker, "database", &f.calls).failing("never called"),
            StandIn::new(Backend::Tmux, "web", &f.calls),
        ],
        true,
        &OsFiles,
    );

    assert!(ran.success, "{:?}", ran.events);
    assert_eq!(ran.stderr, "");
    assert_eq!(f.downs(), [""; 0]);
    assert_eq!(service_events(&ran), []);
    assert_eq!(snapshot(&f.path("alpha/.winter")), before);
}

#[test]
fn a_state_path_that_cannot_be_removed_fails_the_target_and_the_worktrees_still_go() {
    let f = fixture();
    let stuck = Stuck(f.path("alpha/.winter/docker"));

    let ran = f.run(
        vec![
            StandIn::new(Backend::Docker, "database", &f.calls),
            StandIn::new(Backend::Tmux, "web", &f.calls),
        ],
        false,
        &stuck,
    );

    assert!(!ran.success, "{:?}", ran.events);
    assert_eq!(
        service_events(&ran),
        [
            stopped("service-docker"),
            stopped("service-tmux"),
            InitEvent::RepoError {
                repo: "alpha".to_owned(),
                error: "removing service state — held".to_owned(),
            },
            f.action("alpha", "alpha/.winter/tmux", Action::ServiceStateRemoved),
        ]
    );
    assert!(f.path("alpha/.winter/docker/log").is_file());
    assert!(!f.path("alpha/api").exists());
}
