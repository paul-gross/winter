//! Recovery through the screen and its scoped refresh workers, over in-memory ports.

#[path = "workspace_snapshot_tests.rs"]
mod snapshot;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, mpsc};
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
use crate::services::host::MemoryHost;
use crate::trace::NoTrace;

const CONFIG: &str = "main_branch = \"main\"\n[[project_repository]]\nname = \"api\"\n";
const STATE: &[u8] = b"[env_index]\nalpha = 1\n";

#[derive(Default)]
struct Git {
    calls: Mutex<Vec<PathBuf>>,
    fail: AtomicBool,
}
impl RunPrograms for Git {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        self.calls.lock().unwrap().push(call.cwd.to_owned());
        let args: Vec<_> = call
            .args
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        let broken = self.fail.load(std::sync::atomic::Ordering::SeqCst)
            && call.cwd == Path::new("/ws/alpha/api")
            && args.first().is_some_and(|a| a == "status");
        let output = match args.first().map(String::as_str) {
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
            exit: Exit::Code(if broken { 128 } else { 0 }),
            stdout: output.as_bytes().to_vec(),
            stderr: if broken { b"broken".to_vec() } else { vec![] },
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
            .with("/ws/.winter/config.toml", CONFIG.as_bytes())
            .with("/ws/.winter/state.toml", STATE);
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
            clock: Clock::new(&self.host, UtcOffset::from_hms(5, 30, 0).unwrap()),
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
    fn next(&mut self) -> bool {
        let mut received = None;
        for _ in 0..1000 {
            self.work.join();
            if let Ok(done) = self.done.recv_timeout(Duration::from_millis(5)) {
                received = Some(done);
                break;
            }
        }
        let done = received.expect("refresh did not finish");
        if self.work.accepts(&done.ticket, &self.stack) {
            self.screen.on_done(done, &mut self.session, &mut self.work);
            true
        } else {
            done.outcome.dropped(&mut self.session);
            false
        }
    }
    fn text(&mut self) -> String {
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|f| self.screen.render(f, &self.session))
            .unwrap();
        let b = terminal.backend().buffer();
        (0..40)
            .map(|y| {
                (0..120)
                    .map(|x| b[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    fn locations(&self) -> Vec<&str> {
        self.session
            .history
            .entries()
            .iter()
            .map(|e| e.location.as_str())
            .collect()
    }
}
fn run(rig: &Rig, body: impl FnOnce(&mut Run<'_, '_>)) {
    let writer = crate::files::MemoryTree::default();
    thread::scope(|scope| {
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
fn malformed_reload_reprobes_last_good_and_orders_config_before_target_failure() {
    let rig = Rig::new();
    run(&rig, |r| {
        r.tick(0);
        assert!(r.next());
        rig.git.calls.lock().unwrap().clear();
        rig.files.put("/ws/.winter/config.toml", b"invalid [");
        rig.git
            .fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
        r.refresh();
        assert!(r.next());
        assert!(
            rig.git
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|p| p == Path::new("/ws/alpha/api"))
        );
        assert_eq!(
            r.locations(),
            [
                "WorkspaceScreen.refresh(config)",
                "WorkspaceScreen.refresh(alpha/api)"
            ]
        );
        assert!(
            r.session
                .notices
                .open(Duration::ZERO)
                .any(|n| n.title.as_deref() == Some("config error"))
        );
        assert!(!r.text().contains("stale since"));
    });
}

#[test]
fn whole_failure_keeps_previous_view_uses_local_time_and_recovers_changed_config() {
    let rig = Rig::new();
    run(&rig, |r| {
        r.tick(0);
        assert!(r.next());
        assert!(r.text().contains("api"));
        rig.files.put("/ws/.winter/config.toml", b"invalid [");
        rig.files.put("/ws/.winter/state.toml", b"invalid [");
        r.refresh();
        assert!(r.next());
        let text = r.text();
        assert!(text.contains("api"), "{text}");
        assert!(text.contains("stale since 05:30:00"), "{text}");
        assert_eq!(
            r.locations(),
            ["WorkspaceScreen.refresh(config)", "WorkspaceScreen.refresh"]
        );
        rig.files.put(
            "/ws/.winter/config.toml",
            b"main_branch = \"main\"\n[[project_repository]]\nname = \"web\"\n",
        );
        rig.files.put("/ws/.winter/state.toml", STATE);
        r.refresh();
        assert!(r.next());
        let text = r.text();
        assert!(text.contains("web"), "{text}");
        assert!(!text.contains("stale since"), "{text}");
        assert!(!r.work.running(r.screen.id(), WorkKind::Refresh));
    });
}

#[test]
fn first_refresh_failure_shows_empty_stale_panels() {
    let rig = Rig::new();
    run(&rig, |r| {
        rig.files.put("/ws/.winter/state.toml", b"invalid [");
        r.tick(0);
        assert!(r.next());
        let text = r.text();
        assert!(text.contains("stale since 05:30:00"), "{text}");
        assert!(text.contains("Feature Repositories"), "{text}");
        assert!(!text.contains("api"), "{text}");
        assert_eq!(r.locations(), ["WorkspaceScreen.refresh"]);
    });
}
