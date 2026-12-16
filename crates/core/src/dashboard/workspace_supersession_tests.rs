//! Refresh ordering and cadence through the real screen and scoped workers.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use ratatui_core::backend::TestBackend;
use ratatui_core::terminal::{Frame, Terminal};
use time::UtcOffset;

use super::work::{SharedPorts, WorkKind};
use super::workspace::WorkspaceScreen;
use super::*;
use crate::config_load;
use crate::files::{MemoryFiles, SessionFiles};
use crate::logging::{Level, Log};
use crate::process::ProcessEnv;
use crate::programs::{Call, Exit, Finished, RunPrograms};
use crate::services::host::{MemoryHost, ProviderHost};
use crate::trace::NoTrace;

const CONFIG: &str = "/ws/.winter/config.toml";
const STATE: &str = "/ws/.winter/state.toml";
const VALID: &[u8] = b"main_branch = \"main\"\n[[project_repository]]\nname = \"api\"\n";

#[derive(Default)]
struct Git {
    gate: (Mutex<(bool, bool)>, Condvar),
    entered: Mutex<Option<mpsc::Sender<()>>>,
    hold: AtomicBool,
}

impl Git {
    fn release(&self) {
        self.gate.0.lock().unwrap().1 = true;
        self.gate.1.notify_all();
    }
}

// The guard lives inside the scope, so an assertion failure cannot strand a worker.
struct Release<'a>(&'a Git);
impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl RunPrograms for Git {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        let args: Vec<_> = call.args.iter().map(|a| a.to_string_lossy()).collect();
        if call.cwd == Path::new("/ws/alpha/api")
            && args.first().is_some_and(|a| a == "status")
            && self.hold.swap(false, Ordering::SeqCst)
        {
            let mut gate = self.gate.0.lock().unwrap();
            gate.0 = true;
            if let Some(sender) = self.entered.lock().unwrap().take() {
                let _ = sender.send(());
            }
            while !gate.1 {
                gate = self.gate.1.wait(gate).unwrap();
            }
            return Ok(Finished {
                exit: Exit::Code(128),
                stdout: vec![],
                stderr: b"old failure".to_vec(),
            });
        }
        let output = match args.first().map(|a| a.as_ref()) {
            Some("status") => {
                "# branch.oid abc\0# branch.head topic\0# branch.upstream origin/topic\0# branch.ab +0 -0\0"
            }
            Some("rev-list") if args.iter().any(|a| a == "--left-right") => "0\t0\n",
            Some("rev-list") => "0\n",
            Some("symbolic-ref") => "refs/heads/main\n",
            Some("config") if args.iter().any(|a| a.ends_with(".remote")) => "origin\n",
            Some("config") => "refs/heads/main\n",
            Some("log") => "subject\n",
            _ => "",
        };
        Ok(Finished {
            exit: Exit::Code(0),
            stdout: output.as_bytes().to_vec(),
            stderr: vec![],
        })
    }
}

struct Rig {
    files: SessionFiles,
    git: Git,
    host: MemoryHost,
    env: ProcessEnv,
    stop: AtomicBool,
}
impl Rig {
    fn new() -> Self {
        let mut files = MemoryFiles::default()
            .with(CONFIG, VALID)
            .with(STATE, b"[env_index]\nalpha = 1\n");
        for p in [
            "/ws",
            "/ws/projects/api",
            "/ws/alpha/api",
            "/ws/projects/web",
            "/ws/alpha/web",
        ] {
            files = files.with(&format!("{p}/.git"), b"gitdir: /elsewhere\n");
        }
        Self {
            files: SessionFiles::over(files),
            git: Git::default(),
            host: MemoryHost::default(),
            env: ProcessEnv::from_vars([]),
            stop: AtomicBool::new(false),
        }
    }
    fn session(&self) -> Session<'_> {
        Session {
            badges: Default::default(),
            init: Default::default(),
            title: "Dashboard".into(),
            launch: config_load::load(&self.files, Path::new("/ws")).unwrap(),
            history: History::default(),
            notices: Notices::default(),
            plugins: crate::dashboard::plugins::PluginRegistry::empty(),
            plugin_bindings: Default::default(),
            clock: Clock::new(&self.host, UtcOffset::UTC),
        }
    }
    fn ports(&self) -> SharedPorts<'_> {
        SharedPorts {
            files: &self.files,
            programs: &self.git,
            tracer: &NoTrace,
            host: &self.host,
            start: Path::new("/ws"),
            env: &self.env,
            log: Log {
                threshold: Level::Warning,
                switched: false,
            },
        }
    }
}

struct Held(u64);
impl Screen for Held {
    fn id(&self) -> u64 {
        self.0
    }
    fn kind(&self) -> ScreenKind {
        ScreenKind::Workspace
    }
    fn render(&mut self, _: &mut Frame<'_>, _: &Session<'_>) {}
    fn on_action(&mut self, _: ActionId, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
        Transition::Stay
    }
    fn on_key(&mut self, _: Key, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Option<Transition> {
        None
    }
    fn takes(&self, _: Key) -> bool {
        false
    }
    fn handles(&self, _: ActionId) -> bool {
        false
    }
    fn on_done(&mut self, _: Done, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
        Transition::Stay
    }
    fn on_tick(&mut self, _: Duration, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
        Transition::Stay
    }
    fn own_footer(&self) -> Vec<(Key, String, &'static str)> {
        vec![]
    }
}

struct Run<'s, 'e> {
    screen: WorkspaceScreen,
    session: Session<'e>,
    work: Work<'s, 'e>,
    done: mpsc::Receiver<Done>,
    stack: Vec<Box<dyn Screen>>,
}
impl Run<'_, '_> {
    fn tick(&mut self, at: u64) {
        self.screen
            .on_tick(Duration::from_secs(at), &mut self.session, &mut self.work);
    }
    fn refresh(&mut self) {
        self.screen.on_action(
            ActionId("workspace.refresh"),
            &mut self.session,
            &mut self.work,
        );
    }
    fn next(&mut self) -> (u64, bool) {
        let done = self
            .done
            .recv_timeout(Duration::from_secs(5))
            .expect("worker completed");
        let generation = done.ticket.generation;
        let ticket = done.ticket;
        let accepted = self.work.accepts(&done.ticket, &self.stack);
        if accepted {
            self.screen.on_done(done, &mut self.session, &mut self.work);
        } else {
            done.outcome.dropped(&mut self.session);
        }
        self.work.join_received(ticket);
        (generation, accepted)
    }
    fn countdown(&self) -> String {
        self.screen
            .refresh_countdown(self.session.clock.monotonic())
            .unwrap()
            .to_string()
    }
    fn text(&mut self) -> String {
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|f| self.screen.render(f, &self.session))
            .unwrap();
        let b = terminal.backend().buffer();
        (0..40)
            .map(|y| (0..120).map(|x| b[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }
}
fn run(rig: &Rig, body: impl FnOnce(&mut Run<'_, '_>)) {
    let writer = crate::files::MemoryTree::default();
    thread::scope(|scope| {
        let _release = Release(&rig.git);
        let (tx, done) = mpsc::channel();
        let work = Work::new(
            scope,
            &writer,
            &crate::dashboard::work::NO_HOMES,
            tx,
            &rig.stop,
            rig.ports(),
        );
        let session = rig.session();
        let screen = WorkspaceScreen::new(&session);
        let stack: Vec<Box<dyn Screen>> = vec![Box::new(Held(screen.id()))];
        body(&mut Run {
            screen,
            session,
            work,
            done,
            stack,
        });
    });
}

#[test]
fn old_failure_finishing_after_new_success_changes_nothing() {
    let rig = Rig::new();
    run(&rig, |r| {
        r.tick(0);
        assert_eq!(r.next(), (1, true));
        let (tx, rx) = mpsc::channel();
        *rig.git.entered.lock().unwrap() = Some(tx);
        rig.git.hold.store(true, Ordering::SeqCst);
        r.refresh();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("old refresh reached gate");
        rig.files.put(
            CONFIG,
            b"main_branch = \"main\"\n[[project_repository]]\nname = \"web\"\n",
        );
        r.refresh();
        assert_eq!(r.next(), (3, true));
        let shown = r.text();
        assert!(shown.contains("web"), "{shown}");
        assert!(!shown.contains("api"), "{shown}");
        rig.host.sleep(Duration::from_millis(2_500));
        let before = r.text();
        assert_eq!(r.countdown(), "28s");
        let history = r.session.history.entries().len();
        rig.git.release();
        assert_eq!(r.next(), (2, false));
        assert_eq!(r.text(), before);
        assert_eq!(r.session.history.entries().len(), history);
    });
}

#[test]
fn scheduled_refreshes_are_anchored_at_the_first_tick() {
    let rig = Rig::new();
    run(&rig, |r| {
        r.tick(5);
        assert_eq!(r.next(), (1, true));
        r.tick(34);
        assert!(!r.work.running(r.screen.id(), WorkKind::Refresh));
        r.tick(35);
        assert_eq!(r.next(), (2, true));
        r.tick(64);
        assert!(!r.work.running(r.screen.id(), WorkKind::Refresh));
        r.tick(65);
        assert_eq!(r.next(), (3, true));
    });
}

#[test]
fn failed_refresh_resets_countdown_at_fractional_completion() {
    let rig = Rig::new();
    run(&rig, |r| {
        r.tick(0);
        assert_eq!(r.next(), (1, true));
        rig.host.sleep(Duration::from_millis(12_345));
        rig.files.put(STATE, b"invalid [");
        r.refresh();
        assert_eq!(r.next(), (2, true));
        assert_eq!(r.countdown(), "30s");
        rig.host.sleep(Duration::from_millis(999));
        assert_eq!(r.countdown(), "30s");
        rig.host.sleep(Duration::from_millis(1));
        assert_eq!(r.countdown(), "29s");
        assert_eq!(r.session.history.entries().len(), 1);
    });
}
