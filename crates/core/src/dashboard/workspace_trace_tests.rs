//! The workspace screen's refresh root, observed through the scoped worker.

use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use time::UtcOffset;

use super::history::History;
use super::work::{SharedPorts, Work, WorkKind};
use super::workspace::WorkspaceScreen;
use super::{Clock, Notices, Screen, Session};
use crate::config_load;
use crate::files::{MemoryFiles, SessionFiles};
use crate::logging::{Level, Log};
use crate::process::ProcessEnv;
use crate::programs::{Call, Finished, RunPrograms};
use crate::services::host::MemoryHost;
use crate::trace::{CommandTracer, OperationSpan, RootSpan, TraceLog};

#[derive(Default)]
struct Recorder(Mutex<Vec<&'static str>>);

struct Root<'a>(&'a Recorder);

impl OperationSpan for Root<'_> {
    fn failed(&mut self, _: &'static str) {}
}

impl RootSpan for Root<'_> {
    fn tracer(&self) -> &dyn CommandTracer {
        self.0
    }
}

impl CommandTracer for Recorder {
    fn command_started(&self, _: &[String], _: TraceLog) {}

    fn root(&self, name: &'static str) -> Option<Box<dyn RootSpan + '_>> {
        self.0.lock().expect("roots").push(name);
        Some(Box::new(Root(self)))
    }
}

struct NoPrograms;

impl RunPrograms for NoPrograms {
    fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
        Err(io::Error::other("no program in this fixture"))
    }
}

#[test]
fn workspace_refresh_uses_the_dashboard_workspace_root() {
    let files = SessionFiles::over(
        MemoryFiles::default().with("/ws/.winter/config.toml", b"main_branch = \"main\"\n"),
    );
    let programs = NoPrograms;
    let host = MemoryHost::default();
    let env = ProcessEnv::from_vars([]);
    let tracer = Recorder::default();
    let stop = AtomicBool::new(false);
    let mut session = Session {
        badges: Default::default(),
        init: Default::default(),
        title: "Winter Dashboard".into(),
        launch: config_load::load(&files, Path::new("/ws")).expect("workspace"),
        history: History::default(),
        notices: Notices::default(),
        plugins: crate::dashboard::plugins::PluginRegistry::empty(),
        plugin_bindings: Default::default(),
        clock: Clock::new(&host, UtcOffset::UTC),
    };
    let ports = SharedPorts {
        files: &files,
        programs: &programs,
        tracer: &tracer,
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
        let (sender, receiver) = mpsc::channel();
        let mut work = Work::new(
            scope,
            &writer,
            &crate::dashboard::work::NO_HOMES,
            sender,
            &stop,
            ports,
        );
        let mut stack: Vec<Box<dyn Screen>> = vec![Box::new(WorkspaceScreen::new(&session))];
        stack[0].on_tick(Duration::ZERO, &mut session, &mut work);
        let done = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("refresh completes");
        assert_eq!(done.ticket.kind, WorkKind::Refresh);
        assert!(work.accepts(&done.ticket, &stack));
        stack[0].on_done(done, &mut session, &mut work);
        assert!(work.join().is_empty());
    });

    assert_eq!(
        *tracer.0.lock().expect("roots"),
        ["dashboard refresh workspace"]
    );
}
