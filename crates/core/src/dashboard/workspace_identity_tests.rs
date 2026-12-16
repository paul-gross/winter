//! Table-row identity through the workspace screen and the pushed detail worker.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::Duration;

use time::UtcOffset;

use super::history::History;
use super::terminal::{Key, KeyCode, Modifiers};
use super::work::{Done, SharedPorts, Work};
use super::workspace::WorkspaceScreen;
use super::{Clock, Notices, Screen, ScreenKind, Session, Transition};
use crate::config_load;
use crate::files::{MemoryFiles, SessionFiles};
use crate::logging::{Level, Log};
use crate::process::ProcessEnv;
use crate::programs::{Call, Exit, Finished, RunPrograms};
use crate::services::host::MemoryHost;
use crate::trace::NoTrace;

#[derive(Default)]
struct Git(Mutex<Vec<PathBuf>>);

impl RunPrograms for Git {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        self.0.lock().unwrap().push(call.cwd.to_owned());
        let args: Vec<_> = call.args.iter().map(|arg| arg.to_string_lossy()).collect();
        let stdout = match args.first().map(|arg| arg.as_ref()) {
            Some("status") => {
                "# branch.oid abc\0# branch.head topic\0# branch.upstream origin/topic\0# branch.ab +0 -0\0"
            }
            Some("rev-list") if args.iter().any(|arg| arg == "--left-right") => "0\t0\n",
            Some("rev-list") => "0\n",
            Some("symbolic-ref") => "refs/heads/main\n",
            Some("config") if args.iter().any(|arg| arg.ends_with(".remote")) => "origin\n",
            Some("config") => "refs/heads/main\n",
            Some("log") => "a subject\n",
            _ => "",
        };
        Ok(Finished {
            exit: Exit::Code(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        })
    }
}

fn key(code: KeyCode) -> Key {
    Key {
        code,
        modifiers: Modifiers::default(),
    }
}

fn next(done: &mpsc::Receiver<Done>, work: &mut Work<'_, '_>) -> Done {
    for _ in 0..1000 {
        work.join();
        if let Ok(done) = done.recv_timeout(Duration::from_millis(5)) {
            return done;
        }
    }
    panic!("worker did not finish");
}

fn exercise(name: &str, implicit: bool, selected: usize, expected: &str) {
    let config = format!(
        "main_branch = \"main\"\n[[standalone_repository]]\nname = \"{name}\"\npath = \"tools\"\n"
    );
    let mut memory = MemoryFiles::default()
        .with("/ws/.winter/config.toml", config.as_bytes())
        .with("/ws/.git", b"gitdir: /elsewhere\n")
        .with("/ws/tools/.git", b"gitdir: /elsewhere\n")
        .with("/ws/changed/.git", b"gitdir: /elsewhere\n");
    if implicit {
        memory = memory.with("/ws/product/.git", b"gitdir: /elsewhere\n");
    }
    let files = SessionFiles::over(memory);
    let git = Git::default();
    let host = MemoryHost::default();
    let env = ProcessEnv::from_vars([]);
    let stop = AtomicBool::new(false);
    let launch = config_load::load(&files, Path::new("/ws")).unwrap();
    let mut session = Session {
        badges: Default::default(),
        init: Default::default(),
        title: "Dashboard".into(),
        launch,
        history: History::default(),
        notices: Notices::default(),
        plugins: crate::dashboard::plugins::PluginRegistry::empty(),
        plugin_bindings: Default::default(),
        clock: Clock::new(&host, UtcOffset::UTC),
    };
    let ports = SharedPorts {
        files: &files,
        programs: &git,
        tracer: &NoTrace,
        host: &host,
        start: Path::new("/ws"),
        env: &env,
        log: Log {
            threshold: Level::Warning,
            switched: false,
        },
    };
    let writer = crate::files::MemoryTree::default();
    thread::scope(|scope| {
        let (sender, done) = mpsc::channel();
        let mut work = Work::new(
            scope,
            &writer,
            &crate::dashboard::work::NO_HOMES,
            sender,
            &stop,
            ports,
        );
        let mut overview = WorkspaceScreen::new(&session);
        overview.on_tick(Duration::ZERO, &mut session, &mut work);
        let result = next(&done, &mut work);
        overview.on_done(result, &mut session, &mut work);
        for _ in 0..selected {
            overview.on_key(key(KeyCode::Down), &mut session, &mut work);
        }
        // A detail must use the launch snapshot, not a later edit on disk.
        files.put(
            "/ws/.winter/config.toml",
            format!("[[standalone_repository]]\nname = \"{name}\"\npath = \"changed\"\n")
                .as_bytes(),
        );
        let Some(Transition::Push(mut detail)) =
            overview.on_key(key(KeyCode::Enter), &mut session, &mut work)
        else {
            panic!("expected a detail screen");
        };
        assert_eq!(detail.kind(), ScreenKind::Standalone);
        // Exclude all overview probes: only calls started by the pushed screen count.
        git.0.lock().unwrap().clear();
        detail.on_tick(Duration::ZERO, &mut session, &mut work);
        let result = next(&done, &mut work);
        detail.on_done(result, &mut session, &mut work);
        let calls = git.0.lock().unwrap();
        assert!(!calls.is_empty(), "detail must run git");
        assert!(
            calls.iter().all(|cwd| cwd == Path::new(expected)),
            "expected detail calls in {expected}, got {calls:?}"
        );
    });
}

#[test]
fn root_and_standalone_with_the_same_name_open_their_own_paths() {
    exercise("ws", false, 0, "/ws");
    exercise("ws", false, 1, "/ws/tools");
}

#[test]
fn implicit_and_standalone_with_the_same_name_open_their_own_paths() {
    exercise("product", true, 1, "/ws/product");
    exercise("product", true, 2, "/ws/tools");
}
