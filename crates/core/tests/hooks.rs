//! Direct lifecycle dispatch, with bounded, pinned real-script fixtures.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use winter_workspace_core::{
    Action, Call, Exit, Finished, HookError, HookPhase, HookScope, InitEvent, NoTrace, OsFiles,
    OsPrograms, PinPorts, ProcessEnv, ReadFiles, RepoMessage, RunPrograms, StreamError,
    Termination, Workspace, dispatch_hooks, load_workspace,
};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

#[macro_use]
#[path = "support/contained.rs"]
mod contained;

struct Fixture {
    tree: TempTree,
    workspace: Workspace,
    env: ProcessEnv,
    programs: OsPrograms,
}

impl Fixture {
    fn new(config: &str) -> Self {
        let tree = TempTree::new().expect("isolated tree");
        let root = WorkspaceBuilder::new(&tree)
            .config(config)
            .build()
            .expect("workspace")
            .root;
        fs::create_dir_all(root.join("alpha")).expect("environment");
        let workspace = load_workspace(&OsFiles, &root).expect("loaded workspace");
        let env = ProcessEnv::from_vars(
            tree.env()
                .variables()
                .map(|(key, value)| (key.to_owned(), value.to_owned())),
        );
        let programs = OsPrograms::new(&env, false);
        Self {
            tree,
            workspace,
            env,
            programs,
        }
    }

    fn manifest(&self, source: &str, body: &str) {
        let directory = self.workspace.root.join(source);
        fs::create_dir_all(&directory).expect("extension directory");
        fs::write(directory.join("winter-ext.toml"), body).expect("manifest");
    }

    fn script(&self, source: &str, body: &str) {
        self.tree
            .executable(
                &self.workspace.root.join(source).join("hook"),
                &format!("#!/bin/sh\n{body}\n"),
            )
            .expect("executable hook");
    }

    fn dispatch(
        &self,
        programs: &dyn RunPrograms,
        phase: HookPhase,
        scope: HookScope<'_>,
        emit: &mut dyn FnMut(InitEvent) -> Result<(), Termination>,
    ) -> Result<bool, Termination> {
        dispatch_hooks(
            &PinPorts {
                files: &OsFiles,
                writer: &OsFiles,
                programs,
                tracer: &NoTrace,
            },
            &self.env,
            &self.workspace,
            phase,
            scope,
            emit,
        )
    }

    fn collect(
        &self,
        programs: &dyn RunPrograms,
        phase: HookPhase,
        scope: HookScope<'_>,
    ) -> (bool, Vec<InitEvent>) {
        let mut events = Vec::new();
        let success = self
            .dispatch(programs, phase, scope, &mut |event| {
                events.push(event);
                Ok(())
            })
            .expect("sink accepts");
        (success, events)
    }
}

fn config(names: &[&str]) -> String {
    names
        .iter()
        .map(|name| format!("[[standalone_repository]]\nname = '{name}'\n"))
        .collect()
}

fn started(repo: &str, phase: HookPhase) -> InitEvent {
    InitEvent::CmdStarted {
        repo: repo.into(),
        command: format!("hook {}", phase.name()),
    }
}

fn line(repo: &str, text: &str) -> InitEvent {
    InitEvent::CmdOutputLine {
        repo: repo.into(),
        line: text.into(),
    }
}

fn completed(repo: &str, phase: HookPhase, code: i32) -> InitEvent {
    InitEvent::CmdCompleted {
        repo: repo.into(),
        command: format!("hook {}", phase.name()),
        returncode: code,
    }
}

fn ran(repo: &str, phase: HookPhase, cwd: &Path) -> InitEvent {
    InitEvent::RepoAction {
        repo: repo.into(),
        location: cwd.display().to_string(),
        action: Action::HookRan,
        detail: phase.name().into(),
    }
}

fn error(repo: &str, error: HookError) -> InitEvent {
    InitEvent::RepoError {
        repo: repo.into(),
        error: RepoMessage::Hook(error).to_string(),
    }
}

case!(ordered_success_failure_and_absent_phase, ordered_fixture, {
    let f = Fixture::new(&config(&["a", "b", "c", "d"]));
    for name in ["a", "b", "d"] {
        f.manifest(name, "[hooks]\non_env_init = 'hook'\n");
        f.script(
            name,
            if name == "b" {
                "echo b; exit 3"
            } else {
                "echo ok"
            },
        );
    }
    f.manifest("c", "");
    let phase = HookPhase::OnEnvInit;
    let cwd = f.workspace.root.join("alpha");
    let (ok, events) = f.collect(
        &f.programs,
        phase,
        HookScope::Env {
            name: "alpha",
            index: 7,
        },
    );
    assert!(!ok);
    assert_eq!(
        events,
        [
            started("a", phase),
            line("a", "ok"),
            completed("a", phase, 0),
            ran("a", phase, &cwd),
            started("b", phase),
            line("b", "b"),
            completed("b", phase, 3),
            error(
                "b",
                HookError::Exit {
                    name: phase.name().into(),
                    code: 3
                }
            ),
            started("d", phase),
            line("d", "ok"),
            completed("d", phase, 0),
            ran("d", phase, &cwd),
        ]
    );
});

case!(adoption_and_empty_hooks_are_silent, silent_fixture, {
    for mode in ["none", "all"] {
        let f = Fixture::new(&format!(
            "adopt_extensions = '{mode}'\n{}extension = false\n{}",
            config(&["off"]),
            config(&["plain", "absent", "empty", "active"])
        ));
        f.manifest("off", "[hooks]\non_env_init = 'hook'\n");
        f.script("off", "echo should-not-run; touch forbidden");
        fs::create_dir_all(f.workspace.root.join("plain")).expect("manifestless source");
        f.script("plain", "touch forbidden");
        f.manifest("empty", "[hooks]\non_env_init = ''\n");
        f.manifest(
            "active",
            if mode == "none" {
                "[hooks]\non_env_init = 'hook'\n"
            } else {
                ""
            },
        );
        f.script("active", "echo should-not-run; touch forbidden");
        let before = snapshot(f.tree.root());
        let (ok, events) = f.collect(
            &f.programs,
            HookPhase::OnEnvInit,
            HookScope::Env {
                name: "alpha",
                index: 1,
            },
        );
        assert!(ok);
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(snapshot(f.tree.root()), before);
    }
});

case!(merged_order_sources_and_all_phase_scopes, scopes_fixture, {
    let f = Fixture::new(&format!(
        "{}[[project_repository]]\nname = 'project'\nextension = true\n",
        config(&["z", "a"])
    ));
    for source in ["z", "a", "projects/project"] {
        f.manifest(source, "[hooks]\non_env_init = 'hook'\non_env_destroy = 'hook'\non_workspace_reconcile = 'hook'\n");
        f.script(source, "printf '%s|%s|%s|%s\\n' \"$WINTER_EXT_DIR\" \"$PWD\" \"${WINTER_ENV-unset}\" \"${WINTER_ENV_INDEX-unset}\"");
    }
    for (phase, scope, cwd, env) in [
        (
            HookPhase::OnEnvInit,
            HookScope::Env {
                name: "alpha",
                index: 7,
            },
            f.workspace.root.join("alpha"),
            "alpha|7",
        ),
        (
            HookPhase::OnEnvDestroy,
            HookScope::Env {
                name: "alpha",
                index: 9,
            },
            f.workspace.root.join("alpha"),
            "alpha|9",
        ),
        (
            HookPhase::OnWorkspaceReconcile,
            HookScope::Workspace,
            f.workspace.root.clone(),
            "unset|unset",
        ),
    ] {
        let (ok, events) = f.collect(&f.programs, phase, scope);
        assert!(ok);
        let mut expected = Vec::new();
        for (repo, source) in [("z", "z"), ("a", "a"), ("project", "projects/project")] {
            expected.extend([
                started(repo, phase),
                line(
                    repo,
                    &format!(
                        "{}|{}|{env}",
                        f.workspace.root.join(source).display(),
                        cwd.display()
                    ),
                ),
                completed(repo, phase, 0),
                ran(repo, phase, &cwd),
            ]);
        }
        assert_eq!(events, expected);
    }
});

case!(
    manifest_and_preflight_failures_do_not_start_or_stop_siblings,
    refusals_fixture,
    {
        let f = Fixture::new(&config(&["bad", "escape", "missing", "mode", "good"]));
        f.manifest("bad", "[provision]\n");
        f.manifest("escape", "[hooks]\non_env_init = '../outside'\n");
        f.manifest("missing", "[hooks]\non_env_init = 'gone'\n");
        f.manifest("mode", "[hooks]\non_env_init = 'hook'\n");
        fs::write(f.workspace.root.join("mode/hook"), b"not executable").expect("plain file");
        f.manifest("good", "[hooks]\non_env_init = 'hook'\n");
        f.script("good", "exit 0");
        let phase = HookPhase::OnEnvInit;
        let (ok, events) = f.collect(&f.programs, phase, HookScope::Workspace);
        assert!(!ok);
        assert!(
            matches!(&events[0], InitEvent::RepoError { repo, error } if repo == "bad" && error.contains("provision")),
            "{events:?}"
        );
        assert_eq!(
            &events[1..],
            [
                error(
                    "escape",
                    HookError::EscapesExtension {
                        hook: phase.name().into()
                    }
                ),
                error(
                    "missing",
                    HookError::NotFound {
                        hook: phase.name().into(),
                        path: f.workspace.root.join("missing/gone")
                    }
                ),
                error(
                    "mode",
                    HookError::NotExecutable {
                        hook: phase.name().into()
                    }
                ),
                started("good", phase),
                completed("good", phase, 0),
                ran("good", phase, &f.workspace.root),
            ]
        );
    }
);

case!(merged_bytes_and_signal_exit, bytes_fixture, {
    let f = Fixture::new(&config(&["bytes", "signal"]));
    for name in ["bytes", "signal"] {
        f.manifest(name, "[hooks]\non_env_init = 'hook'\n");
    }
    f.script(
        "bytes",
        "printf 'out\\n'; printf 'err\\n' >&2; printf '\\377\\n'; printf tail",
    );
    f.script("signal", "kill -9 $$");
    let phase = HookPhase::OnEnvInit;
    let (ok, events) = f.collect(&f.programs, phase, HookScope::Workspace);
    assert!(!ok);
    assert_eq!(
        events,
        [
            started("bytes", phase),
            line("bytes", "out"),
            line("bytes", "err"),
            line("bytes", "\u{fffd}"),
            line("bytes", "tail"),
            completed("bytes", phase, 0),
            ran("bytes", phase, &f.workspace.root),
            started("signal", phase),
            completed("signal", phase, -9),
            error(
                "signal",
                HookError::Exit {
                    name: phase.name().into(),
                    code: -9
                }
            ),
        ]
    );
});

case!(
    repeat_dispatch_rereads_manifest_and_never_retries,
    repeat_fixture,
    {
        let f = Fixture::new(&config(&["a", "b", "new"]));
        for name in ["a", "b"] {
            f.manifest(name, "[hooks]\non_env_init = 'hook'\n");
            f.script(
                name,
                if name == "a" {
                    "echo a >>counts; echo first"
                } else {
                    "echo b >>counts; exit 3"
                },
            );
        }
        let phase = HookPhase::OnEnvInit;
        let (ok, first) = f.collect(&f.programs, phase, HookScope::Workspace);
        assert!(!ok);
        assert!(first.contains(&line("a", "first")));
        f.tree
            .executable(
                &f.workspace.root.join("a/second"),
                "#!/bin/sh\necho a >>counts; echo second\n",
            )
            .expect("second script");
        f.manifest("a", "[hooks]\non_env_init = 'second'\n");
        f.manifest("new", "[hooks]\non_env_init = 'hook'\n");
        f.script("new", "echo new >>counts");
        let (ok, second) = f.collect(&f.programs, phase, HookScope::Workspace);
        assert!(!ok);
        assert!(second.contains(&line("a", "second")));
        assert!(!second.contains(&line("a", "first")));
        assert!(second.contains(&ran("new", phase, &f.workspace.root)));
        assert_eq!(
            fs::read_to_string(f.workspace.root.join("counts")).expect("counts"),
            "a\nb\na\nb\nnew\n"
        );
    }
);

case!(
    sink_refusal_waits_for_running_hook_and_stops_later_hooks,
    sink_fixture,
    {
        let f = Fixture::new(&config(&["a", "b"]));
        for name in ["a", "b"] {
            f.manifest(name, "[hooks]\non_env_init = 'hook'\n");
        }
        // The sink releases the script only after refusing its first line. No clocks or sleeps.
        f.script(
            "a",
            "echo first; while test ! -f released; do :; done; echo second; echo ended >ended",
        );
        f.script("b", "touch forbidden");
        let mut events = Vec::new();
        let result = f.dispatch(
            &f.programs,
            HookPhase::OnEnvInit,
            HookScope::Workspace,
            &mut |event| {
                let refuse = matches!(event, InitEvent::CmdOutputLine { .. });
                events.push(event);
                if refuse {
                    fs::write(f.workspace.root.join("released"), b"").expect("release script");
                    Err(Termination::BrokenPipe)
                } else {
                    Ok(())
                }
            },
        );
        assert!(matches!(result, Err(Termination::BrokenPipe)));
        assert_eq!(
            events,
            [started("a", HookPhase::OnEnvInit), line("a", "first")]
        );
        assert_eq!(
            fs::read_to_string(f.workspace.root.join("ended")).expect("hook ended before return"),
            "ended\n"
        );
        assert!(!f.workspace.root.join("forbidden").exists());
    }
);

struct NoReads;
impl ReadFiles for NoReads {
    fn read(&self, _: &Path) -> io::Result<Option<Vec<u8>>> {
        panic!("unexpected read")
    }
    fn is_file(&self, _: &Path) -> bool {
        panic!("unexpected file probe")
    }
    fn exists(&self, _: &Path) -> bool {
        panic!("unexpected existence probe")
    }
    fn missing(&self, _: &Path) -> bool {
        panic!("unexpected missing probe")
    }
    fn is_dir(&self, _: &Path) -> bool {
        panic!("unexpected directory probe")
    }
    fn entries(&self, _: &Path) -> io::Result<Vec<OsString>> {
        panic!("unexpected directory listing")
    }
    fn read_link(&self, _: &Path) -> io::Result<Option<PathBuf>> {
        panic!("unexpected link read")
    }
    fn is_executable(&self, _: &Path) -> bool {
        panic!("unexpected executable probe")
    }
}

#[test]
fn adoption_none_does_not_even_probe_the_extension_set() {
    let f = Fixture::new(&format!("adopt_extensions = 'none'\n{}", config(&["a"])));
    let programs = Faults(Mutex::new(Vec::new()));
    let result = dispatch_hooks(
        &PinPorts {
            files: &NoReads,
            writer: &OsFiles,
            programs: &programs,
            tracer: &NoTrace,
        },
        &f.env,
        &f.workspace,
        HookPhase::OnEnvInit,
        HookScope::Workspace,
        &mut |_| panic!("no event under none"),
    );
    assert!(matches!(result, Ok(true)));
    assert!(programs.0.lock().expect("calls").is_empty());
}

#[test]
fn sink_refusing_start_prevents_even_the_first_program_call() {
    let f = Fixture::new(&config(&["a", "b"]));
    for name in ["a", "b"] {
        f.manifest(name, "[hooks]\non_env_init = 'hook'\n");
        f.script(name, "exit 0");
    }
    let programs = Faults(Mutex::new(Vec::new()));
    let mut events = Vec::new();
    let result = f.dispatch(
        &programs,
        HookPhase::OnEnvInit,
        HookScope::Workspace,
        &mut |event| {
            events.push(event);
            Err(Termination::BrokenPipe)
        },
    );
    assert!(matches!(result, Err(Termination::BrokenPipe)));
    assert_eq!(events, [started("a", HookPhase::OnEnvInit)]);
    assert!(programs.0.lock().expect("calls").is_empty());
}

#[test]
fn sink_refusal_takes_precedence_over_a_subsequent_stream_read_failure() {
    let f = Fixture::new(&config(&["read", "good"]));
    for name in ["read", "good"] {
        f.manifest(name, "[hooks]\non_env_init = 'hook'\n");
        f.script(name, "exit 0");
    }
    let programs = Faults(Mutex::new(Vec::new()));
    let mut events = Vec::new();
    let result = f.dispatch(
        &programs,
        HookPhase::OnEnvInit,
        HookScope::Workspace,
        &mut |event| {
            let refuse = matches!(event, InitEvent::CmdOutputLine { .. });
            events.push(event);
            if refuse {
                Err(Termination::BrokenPipe)
            } else {
                Ok(())
            }
        },
    );
    assert!(matches!(result, Err(Termination::BrokenPipe)));
    assert_eq!(
        events,
        [
            started("read", HookPhase::OnEnvInit),
            line("read", "before fault")
        ]
    );
    assert_eq!(*programs.0.lock().expect("calls"), ["read"]);
}

struct Faults(Mutex<Vec<String>>);
impl RunPrograms for Faults {
    fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
        panic!("dispatch must stream");
    }
    fn stream(&self, call: &Call<'_>, line: &mut dyn FnMut(&[u8])) -> Result<Exit, StreamError> {
        let source = Path::new(call.args[0])
            .parent()
            .expect("source")
            .file_name()
            .expect("name")
            .to_str()
            .expect("utf8");
        self.0.lock().expect("calls").push(source.into());
        match source {
            "start" => Err(StreamError::Start(io::Error::other("spawn fault"))),
            "read" => {
                line(b"before fault");
                Err(StreamError::Read(io::Error::other("read fault")))
            }
            _ => Ok(Exit::Code(0)),
        }
    }
}

#[test]
fn stream_faults_have_no_completion_and_continue_without_retry() {
    let f = Fixture::new(&config(&["start", "read", "good"]));
    for name in ["start", "read", "good"] {
        f.manifest(name, "[hooks]\non_env_init = 'hook'\n");
        f.script(name, "exit 0");
    }
    let programs = Faults(Mutex::new(Vec::new()));
    let phase = HookPhase::OnEnvInit;
    let (ok, events) = f.collect(&programs, phase, HookScope::Workspace);
    assert!(!ok);
    assert_eq!(
        events,
        [
            started("start", phase),
            error(
                "start",
                HookError::Spawn {
                    name: phase.name().into(),
                    cause: "spawn fault".into()
                }
            ),
            started("read", phase),
            line("read", "before fault"),
            error(
                "read",
                HookError::Read {
                    name: phase.name().into(),
                    cause: "read fault".into()
                }
            ),
            started("good", phase),
            completed("good", phase, 0),
            ran("good", phase, &f.workspace.root),
        ]
    );
    assert_eq!(
        *programs.0.lock().expect("calls"),
        ["start", "read", "good"]
    );
}

case!(
    legacy_service_hooks_are_inert,
    legacy_service_destroy_fixture,
    {
        let f = Fixture::new(&config(&[
            "orchestrator",
            "provider",
            "implementer",
            "metadata",
            "implements_metadata",
            "current",
        ]));
        for (name, registration) in [
            ("orchestrator", "orchestrate_services = false\n"),
            ("provider", "[provides]\nservice = 'docker'\n"),
            ("implementer", "[implements]\nservice = 'tmux'\n"),
            ("metadata", "[provides]\nother = 'value'\n"),
            ("implements_metadata", "[implements]\nother = 'value'\n"),
            ("current", ""),
        ] {
            f.manifest(
                name,
                &format!(
                    "{registration}\n[hooks]\non_env_init = 'hook'\non_env_destroy = 'hook'\non_workspace_reconcile = 'hook'\n"
                ),
            );
            f.script(name, "exit 0");
        }
        let scope = HookScope::Env {
            name: "alpha",
            index: 1,
        };
        for (phase, scope) in [
            (HookPhase::OnEnvInit, scope),
            (HookPhase::OnEnvDestroy, scope),
            (HookPhase::OnWorkspaceReconcile, HookScope::Workspace),
        ] {
            let (ok, events) = f.collect(&f.programs, phase, scope);
            assert!(ok);
            let started: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    InitEvent::CmdStarted { repo, .. } => Some(repo.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(started, ["metadata", "implements_metadata", "current"]);
            assert_eq!(events.len(), 9);
        }
    }
);
