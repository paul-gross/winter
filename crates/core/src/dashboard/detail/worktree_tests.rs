//! The worktree detail screen, driven through `Screen` with a `Work` inside a `thread::scope`, `SessionFiles`, a
//! scripted git, a `MemoryHost` clock, and a `TestBackend`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;

use ratatui_core::backend::TestBackend;
use ratatui_core::style::Color;
use ratatui_core::terminal::Terminal;
use time::UtcOffset;

use super::*;
use crate::config_load;
use crate::dashboard::history::History;
use crate::dashboard::work::{SharedPorts, Ticket};
use crate::dashboard::{Clock, Notices};
use crate::files::{MemoryFiles, SessionFiles, WriteFiles};
use crate::logging::{Level, Log};
use crate::process::ProcessEnv;
use crate::programs::{Call, Exit, Finished, RunPrograms};
use crate::services::host::MemoryHost;
use crate::trace::NoTrace;

const CONFIG: &str = "main_branch = \"main\"\n\n\
    [[project_repository]]\nname = \"api\"\n\n\
    [[project_repository]]\nname = \"web\"\n\n\
    [[project_repository]]\nname = \"docs\"\n";
const ENV: &str = "alpha";
const WAIT_TURNS: usize = 2_000;
const WAIT_TURN: Duration = Duration::from_millis(5);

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

/// A gate the scripted git waits at until the test opens it.
struct Latch {
    open: Mutex<bool>,
    changed: Condvar,
}

impl Latch {
    fn closed() -> Arc<Self> {
        Arc::new(Self {
            open: Mutex::new(false),
            changed: Condvar::new(),
        })
    }

    fn open(&self) {
        *self.open.lock().expect("latch") = true;
        self.changed.notify_all();
    }

    fn wait(&self) {
        let mut open = self.open.lock().expect("latch");
        while !*open {
            open = self.changed.wait(open).expect("latch");
        }
    }
}

type Rule = dyn Fn(&Path, &[String]) -> Option<Finished> + Sync;

/// A git that answers a healthy repository on `topic` with a long commit graph, unless its rule answers first,
/// and records the directory of each call.
struct Script {
    cwds: Mutex<Vec<PathBuf>>,
    rule: Box<Rule>,
    latch: Option<Arc<Latch>>,
}

impl Script {
    fn healthy() -> Self {
        Self::with(|_, _| None)
    }

    fn with(rule: impl Fn(&Path, &[String]) -> Option<Finished> + Sync + 'static) -> Self {
        Self {
            cwds: Mutex::default(),
            rule: Box::new(rule),
            latch: None,
        }
    }

    fn behind(mut self, latch: &Arc<Latch>) -> Self {
        self.latch = Some(Arc::clone(latch));
        self
    }

    fn ran_in(&self, path: &str) -> bool {
        self.cwds
            .lock()
            .expect("cwds")
            .iter()
            .any(|cwd| cwd == Path::new(path))
    }
}

impl RunPrograms for Script {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        if let Some(latch) = &self.latch {
            latch.wait();
        }
        let args: Vec<String> = call
            .args
            .iter()
            .map(|word| word.to_string_lossy().into_owned())
            .collect();
        self.cwds.lock().expect("cwds").push(call.cwd.to_path_buf());
        if let Some(answer) = (self.rule)(call.cwd, &args) {
            return Ok(answer);
        }
        Ok(match args.first().map(String::as_str) {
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
            Some("log") if args.iter().any(|arg| arg == "--graph") => finished(
                &(0..40)
                    .map(|n| format!("* abc{n:04} commit {n}\n"))
                    .collect::<String>(),
            ),
            Some("log") => finished("a subject\n"),
            _ => finished(""),
        })
    }
}

fn repositories(mut files: MemoryFiles, paths: &[&str]) -> MemoryFiles {
    for path in paths {
        files = files.with(&format!("{path}/.git"), b"gitdir: /elsewhere\n");
    }
    files
}

fn workspace_files() -> MemoryFiles {
    repositories(
        MemoryFiles::default()
            .with("/ws/.winter/config.toml", CONFIG.as_bytes())
            .with("/ws/.winter/state.toml", b"[env_index]\nalpha = 1\n"),
        &[
            "/ws",
            "/ws/projects/api",
            "/ws/projects/web",
            "/ws/projects/docs",
            "/ws/alpha/api",
            "/ws/alpha/web",
            "/ws/alpha/docs",
        ],
    )
}

/// The ports, the clock, and the session a screen runs over.
struct Rig {
    files: SessionFiles,
    programs: Script,
    host: MemoryHost,
    env: ProcessEnv,
    stop: AtomicBool,
}

impl Rig {
    fn over(files: MemoryFiles, programs: Script) -> Self {
        Self {
            files: SessionFiles::over(files),
            programs,
            host: MemoryHost::default(),
            env: ProcessEnv::from_vars([]),
            stop: AtomicBool::new(false),
        }
    }

    fn healthy() -> Self {
        Self::over(workspace_files(), Script::healthy())
    }

    fn shared(&self) -> SharedPorts<'_> {
        SharedPorts {
            files: &self.files,
            programs: &self.programs,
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

    fn launch(&self) -> Workspace {
        config_load::load(&self.files, Path::new("/ws")).expect("a workspace")
    }

    fn session(&self) -> Session<'_> {
        Session {
            badges: Default::default(),
            init: Default::default(),
            title: "Winter Dashboard".to_owned(),
            launch: self.launch(),
            history: History::default(),
            notices: Notices::default(),
            plugins: crate::dashboard::plugins::PluginRegistry::empty(),
            plugin_bindings: Default::default(),
            clock: Clock::new(&self.host, UtcOffset::UTC),
        }
    }

    fn screen(&self, repo: &str) -> WorktreeDetail {
        WorktreeDetail::new(500, ENV, repo, Arc::new(self.launch()))
    }
}

/// A screen of the stack that only holds an id.
struct Held(u64);

impl Screen for Held {
    fn id(&self) -> u64 {
        self.0
    }
    fn kind(&self) -> ScreenKind {
        ScreenKind::Worktree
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
        Vec::new()
    }
}

/// The loop's side of a `Done`: delivered when `Work::accepts` takes it with the screen on the stack, dropped
/// otherwise. Answers whether it was delivered.
fn deliver(
    screen: &mut WorktreeDetail,
    done: Done,
    stack: &[Box<dyn Screen>],
    session: &mut Session<'_>,
    work: &mut Work<'_, '_>,
) -> bool {
    if work.accepts(&done.ticket, stack) {
        screen.on_done(done, session, work);
        true
    } else {
        done.outcome.dropped(session);
        false
    }
}

/// A run: the screen, the stack that holds it, and the channel its workers answer on.
struct Run<'w, 's, 'e> {
    screen: WorktreeDetail,
    session: Session<'e>,
    work: Work<'s, 'e>,
    done: mpsc::Receiver<Done>,
    stack: Vec<Box<dyn Screen>>,
    _scope: std::marker::PhantomData<&'w ()>,
}

impl Run<'_, '_, '_> {
    /// Receives the next `Done` and delivers it as the loop does; whether it was delivered, and its ticket.
    fn next(&mut self) -> (bool, Ticket) {
        self.next_with_turns(WAIT_TURNS)
    }

    fn next_with_turns(&mut self, turns: usize) -> (bool, Ticket) {
        // The loop joins finished workers on every turn, which also starts a start it held.
        let mut done = None;
        for _ in 0..turns {
            self.work.join();
            match self.done.recv_timeout(WAIT_TURN) {
                Ok(value) => {
                    done = Some(value);
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("worker channel disconnected"),
            }
        }
        let done = done.expect("worker completion did not arrive");
        let ticket = done.ticket;
        let delivered = deliver(
            &mut self.screen,
            done,
            &self.stack,
            &mut self.session,
            &mut self.work,
        );
        (delivered, ticket)
    }

    /// Receives and delivers `count` `Done`s, each as the loop does.
    fn settle(&mut self, count: usize) -> usize {
        let delivered = (0..count).filter(|_| self.next().0).count();
        self.reap();
        delivered
    }

    /// Joins every worker that has finished, as the loop's turns do, until none is left.
    fn reap(&mut self) {
        for _ in 0..WAIT_TURNS {
            self.work.join();
            if self.work.idle() {
                return;
            }
            thread::park_timeout(WAIT_TURN);
        }
        panic!("workers did not finish");
    }

    fn tick(&mut self, secs: u64) {
        self.screen
            .on_tick(Duration::from_secs(secs), &mut self.session, &mut self.work);
    }

    fn action(&mut self, id: &'static str) -> Transition {
        self.screen
            .on_action(ActionId(id), &mut self.session, &mut self.work)
    }

    fn key(&mut self, code: KeyCode) -> Option<Transition> {
        self.screen
            .on_key(plain_key(code), &mut self.session, &mut self.work)
    }

    /// The first tick, and the refresh and the first detail load it leads to.
    fn open(&mut self) {
        self.tick(0);
        assert_eq!(self.settle(2), 2);
    }

    fn drawn(&mut self, width: u16, height: u16) -> (Vec<String>, Terminal<TestBackend>) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("a terminal");
        terminal
            .draw(|frame| self.screen.render(frame, &self.session))
            .expect("a draw");
        let buffer = terminal.backend().buffer().clone();
        let lines = (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_owned())
                    .collect()
            })
            .collect();
        (lines, terminal)
    }
}

#[test]
#[should_panic(expected = "worker completion did not arrive")]
fn missing_completion_fails_instead_of_waiting_forever() {
    run(&Rig::healthy(), "api", |run| {
        run.next_with_turns(2);
    });
}

/// Runs `body` over a screen on `repo` with the stack holding it.
fn run<R>(rig: &Rig, repo: &str, body: impl FnOnce(&mut Run<'_, '_, '_>) -> R) -> R {
    let writer = crate::files::MemoryTree::default();
    thread::scope(|scope| {
        let (sender, done) = mpsc::channel();
        let work = Work::new(
            scope,
            &writer,
            &crate::dashboard::work::NO_HOMES,
            sender,
            &rig.stop,
            rig.shared(),
        );
        let screen = rig.screen(repo);
        let stack: Vec<Box<dyn Screen>> = vec![Box::new(Held(screen.id()))];
        let mut run = Run {
            screen,
            session: rig.session(),
            work,
            done,
            stack,
            _scope: std::marker::PhantomData,
        };
        body(&mut run)
    })
}

fn entries(run: &Run<'_, '_, '_>) -> Vec<(String, Option<String>)> {
    run.session
        .history
        .entries()
        .iter()
        .map(|entry| (entry.location.clone(), entry.repository.clone()))
        .collect()
}

#[test]
fn a_graph_taller_than_the_screen_leaves_the_footer_row_empty() {
    run(&Rig::healthy(), "api", |run| {
        run.open();
        let (lines, _) = run.drawn(100, 20);
        assert!(lines[18].contains("* abc"), "{lines:#?}");
        assert_eq!(lines[19].trim(), "", "{lines:#?}");
    });
}

#[test]
fn opened_on_api_the_cursor_is_on_its_row_and_the_detail_is_its() {
    run(&Rig::healthy(), "web", |run| {
        run.open();
        assert_eq!(run.screen.cursor, 1);
        assert_eq!(run.screen.detail.as_ref().expect("a detail").name, "web");
    });
}

#[test]
fn opened_on_a_repository_the_launch_no_longer_lists_the_first_row_is_selected() {
    run(&Rig::healthy(), "gone", |run| {
        run.open();
        assert_eq!(run.screen.cursor, 0);
        assert_eq!(run.screen.focused.as_deref(), Some("api"));
        assert_eq!(run.screen.detail.as_ref().expect("a detail").name, "api");
    });
}

#[test]
fn opened_on_a_worktree_the_environment_does_not_hold_the_row_stays_shown_absent() {
    let files = repositories(
        MemoryFiles::default()
            .with("/ws/.winter/config.toml", CONFIG.as_bytes())
            .with("/ws/.winter/state.toml", b"[env_index]\nalpha = 1\n"),
        &["/ws", "/ws/alpha/api", "/ws/alpha/docs"],
    )
    .dir("/ws/alpha");
    let rig = Rig::over(files, Script::healthy());
    run(&rig, "web", |run| {
        run.open();
        assert_eq!(run.screen.cursor, 1);
        assert!(matches!(run.screen.rows[1], (ref name, Read::Absent) if name == "web"));
        let detail = run.screen.detail.as_ref().expect("a detail");
        assert_eq!(
            (
                detail.name.as_str(),
                detail.graph.len(),
                detail.branch.clone()
            ),
            ("web", 0, None)
        );
    });
    assert!(
        !rig.programs.ran_in("/ws/alpha/web"),
        "no git started for it"
    );
}

#[test]
fn rows_list_every_launch_project_with_an_unreadable_worktree_marked_and_an_absent_one_dashed() {
    let files = repositories(
        MemoryFiles::default()
            .with("/ws/.winter/config.toml", CONFIG.as_bytes())
            .with("/ws/.winter/state.toml", b"[env_index]\nalpha = 1\n"),
        &["/ws", "/ws/alpha/api", "/ws/alpha/web"],
    )
    .dir("/ws/alpha");
    let script = Script::with(|cwd, args| {
        (cwd == Path::new("/ws/alpha/api") && args[0] == "status")
            .then(|| exited(128, "fatal: broken"))
    });
    let rig = Rig::over(files, script);
    run(&rig, "web", |run| {
        run.tick(0);
        assert_eq!(run.settle(2), 2);
        let names: Vec<&str> = run
            .screen
            .rows
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(names, ["api", "web", "docs"]);
        assert!(matches!(run.screen.rows[0].1, Read::Unreadable));
        assert!(matches!(run.screen.rows[2].1, Read::Absent));

        let (lines, terminal) = run.drawn(120, 32);
        let row = |name: &str| {
            lines
                .iter()
                .position(|line| line.trim_start_matches([' ', '┃', '│']).starts_with(name))
                .expect("a row")
        };
        let (api, docs) = (row("api"), row("docs"));
        let find = |y: usize, symbol: &str| {
            (0..120u16).find(|x| terminal.backend().buffer()[(*x, y as u16)].symbol() == symbol)
        };
        let columns: Vec<u16> = (0..120u16)
            .filter(|x| terminal.backend().buffer()[(*x, api as u16)].symbol() == "?")
            .collect();
        assert_eq!(
            columns.len(),
            2,
            "Branch and Status of the unreadable row: {}",
            lines[api]
        );
        assert!(
            columns
                .iter()
                .all(|x| terminal.backend().buffer()[(*x, api as u16)].fg == Color::Magenta)
        );
        assert!(lines[docs].contains('—'), "{}", lines[docs]);
        assert!(find(docs, "-").is_some(), "{}", lines[docs]);
        assert_eq!(
            entries(run)[0],
            (
                format!("WorktreeDetailScreen({ENV}).refresh({ENV}/api)"),
                Some("api".to_owned())
            ),
            "a refresh failure of a worktree is captured with its target"
        );
    });
}

#[test]
fn moving_the_cursor_twice_starts_two_loads_and_the_first_done_is_dropped() {
    run(&Rig::healthy(), "api", |run| {
        run.open();
        run.key(KeyCode::Down);
        run.key(KeyCode::Down);
        assert_eq!(run.screen.cursor, 2);
        let delivered: Vec<(bool, u64)> = (0..2)
            .map(|_| {
                let (delivered, ticket) = run.next();
                (delivered, ticket.generation)
            })
            .collect();
        assert_eq!(
            delivered.iter().filter(|(delivered, _)| *delivered).count(),
            1
        );
        assert!(delivered.contains(&(true, 3)), "{delivered:?}");
        assert_eq!(run.screen.detail.as_ref().expect("a detail").name, "docs");
    });
}

#[test]
fn the_first_tick_refreshes_the_schedule_repeats_and_a_poll_never_starts_one_while_it_runs() {
    let latch = Latch::closed();
    let rig = Rig::over(workspace_files(), Script::healthy().behind(&latch));
    run(&rig, "api", |run| {
        run.tick(0);
        assert!(run.work.running(run.screen.id, WorkKind::Refresh));
        run.tick(30);
        run.tick(31);
        latch.open();
        let (delivered, ticket) = run.next();
        assert!(delivered);
        assert_eq!(
            ticket.generation, 1,
            "the poll at 30 s started none beside it"
        );
        assert_eq!(run.settle(1), 1);

        run.tick(40);
        let (delivered, ticket) = run.next();
        assert!(delivered);
        assert_eq!(
            (ticket.kind, ticket.generation),
            (WorkKind::Refresh, 2),
            "the missed poll"
        );
        assert_eq!(run.settle(1), 1);
        run.tick(59);
        assert!(
            !run.work.running(run.screen.id, WorkKind::Refresh),
            "not due at 59 s"
        );
        run.tick(60);
        let (delivered, ticket) = run.next();
        assert!(delivered);
        assert_eq!(
            (ticket.kind, ticket.generation),
            (WorkKind::Refresh, 3),
            "due at 60 s"
        );
        assert_eq!(run.settle(1), 1);
    });
}

#[test]
fn a_poll_at_thirty_seconds_refreshes_again() {
    run(&Rig::healthy(), "api", |run| {
        run.open();
        run.tick(29);
        assert!(run.work.idle(), "not due at 29 s");
        run.tick(30);
        let (delivered, ticket) = run.next();
        assert!(delivered);
        assert_eq!((ticket.kind, ticket.generation), (WorkKind::Refresh, 2));
        assert_eq!(run.settle(1), 1);
    });
}

#[test]
fn r_while_a_refresh_runs_starts_one_and_the_older_done_is_dropped() {
    let latch = Latch::closed();
    let rig = Rig::over(workspace_files(), Script::healthy().behind(&latch));
    run(&rig, "api", |run| {
        run.tick(0);
        run.action("worktree.refresh");
        latch.open();
        // The accepted refresh can start and finish its detail load before the cancelled
        // refresh reports back. Collect by kind rather than assuming channel order.
        let mut seen = Vec::new();
        let mut detail_delivered = false;
        for _ in 0..3 {
            let done = run.next();
            if done.1.kind == WorkKind::Refresh {
                seen.push(done);
            } else if done.1.kind == WorkKind::Detail {
                detail_delivered = done.0;
            }
        }
        seen.sort_by_key(|(_, ticket)| ticket.generation);
        assert_eq!(
            seen.iter()
                .map(|(delivered, ticket)| (*delivered, ticket.generation))
                .collect::<Vec<_>>(),
            [(false, 1), (true, 2)]
        );
        assert!(detail_delivered);
        run.reap();
    });
}

#[test]
fn a_refresh_reads_the_launch_configuration_and_no_tmux_declaration() {
    let rig = Rig::healthy();
    let before_edit = run(&rig, "api", |run| {
        run.open();
        let before_edit = rig.files.reads().len();
        rig.files.put(
            "/ws/.winter/config.toml",
            b"[[project_repository]]\nname = \"other\"\n",
        );
        run.tick(30);
        assert_eq!(run.settle(2), 2);
        let names: Vec<&str> = run
            .screen
            .rows
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(
            names,
            ["api", "web", "docs"],
            "the launch configuration, not the edited file"
        );
        before_edit
    });
    let read = rig.files.reads().split_off(before_edit);
    assert!(
        read.iter()
            .all(|path| !path.to_string_lossy().contains(".winter/")),
        "{read:?}"
    );
}

#[test]
fn a_failing_detail_load_is_captured_and_the_detail_and_scroll_shown_before_stay() {
    let broken = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&broken);
    let script = Script::with(move |cwd, args| {
        (flag.load(Ordering::SeqCst) && cwd == Path::new("/ws/alpha/web") && args[0] == "status")
            .then(|| exited(128, "fatal: broken"))
    });
    let rig = Rig::over(workspace_files(), script);
    run(&rig, "api", |run| {
        run.open();
        run.drawn(60, 20);
        run.key(KeyCode::Tab);
        run.key(KeyCode::Down);
        run.key(KeyCode::Down);
        assert_eq!(run.screen.scroll, 2);
        run.key(KeyCode::Tab);
        broken.store(true, Ordering::SeqCst);
        run.action("worktree.cursor_down");
        assert_eq!(run.settle(1), 1);
        assert!(run.screen.detail.is_none());
        assert_eq!(run.screen.scroll, 0);
        assert_eq!(
            entries(run),
            [(
                format!("WorktreeDetailScreen({ENV}).load_repo_detail(web)"),
                Some("web".to_owned())
            )]
        );
        assert_eq!(run.session.history.entries().len(), 1);
        assert!(
            run.session
                .notices
                .open(Duration::ZERO)
                .any(|n| n.title.as_deref() == Some("git error"))
        );
    });
}

#[test]
fn an_environment_that_cannot_be_listed_shows_a_question_mark_and_keeps_the_rows() {
    let rig = Rig::healthy();
    run(&rig, "api", |run| {
        run.open();
        let before: Vec<String> = run
            .screen
            .rows
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        rig.files.remove(Path::new("/ws/alpha")).expect("removed");
        run.tick(30);
        assert_eq!(run.settle(1), 1);
        assert!(
            !run.work.running(run.screen.id, WorkKind::Detail),
            "no detail load follows"
        );
        let after: Vec<String> = run
            .screen
            .rows
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        assert_eq!(before, after);
        assert!(matches!(
            run.screen.header.as_ref().expect("a header").state,
            EnvState::Unreadable
        ));
        let (lines, _) = run.drawn(60, 20);
        assert!(
            lines.iter().any(|line| line.contains("Alpha  ?")),
            "{lines:?}"
        );
        assert!(
            lines[3..]
                .iter()
                .any(|line| line.trim_start_matches([' ', '┃', '│']).starts_with("api"))
        );
        assert_eq!(
            entries(run)[0].0,
            format!("WorktreeDetailScreen({ENV}).refresh({ENV})")
        );
    });
}

#[test]
fn the_title_bar_reads_the_env_title_and_the_branch_label_and_disconnected_with_none() {
    run(&Rig::healthy(), "api", |run| {
        let (lines, _) = run.drawn(60, 20);
        assert!(
            !lines[1].contains("Alpha"),
            "empty before the first refresh ends: {}",
            lines[1]
        );
        run.open();
        let (lines, _) = run.drawn(60, 20);
        assert!(
            lines.iter().any(|line| line.contains("Alpha  topic")),
            "{lines:?}"
        );
        assert!(lines[0].contains("Winter Dashboard"));
    });
    let detached = Script::with(|_, args| {
        (args[0] == "status").then(|| finished("# branch.oid abc\0# branch.head (detached)\0"))
    });
    run(&Rig::over(workspace_files(), detached), "api", |run| {
        run.open();
        let (lines, _) = run.drawn(60, 20);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Alpha  disconnected")),
            "{lines:?}"
        );
    });
}

#[test]
fn the_detail_is_drawn_below_the_table() {
    run(&Rig::healthy(), "api", |run| {
        run.open();
        let (lines, _) = run.drawn(60, 24);
        let text = lines.join("\n");
        assert!(text.contains("Repo"), "{text}");
        assert!(text.contains("Branch    topic"), "{text}");
        assert!(text.contains("abc0000 commit 0"), "{text}");
    });
}

#[test]
fn keys_in_the_table_pane_move_the_cursor_and_load_and_in_the_graph_pane_scroll() {
    run(&Rig::healthy(), "api", |run| {
        run.open();
        run.drawn(60, 24);
        assert!(matches!(run.key(KeyCode::Down), Some(Transition::Stay)));
        assert_eq!(run.screen.cursor, 1);
        assert_eq!(run.settle(1), 1);
        assert_eq!(run.screen.detail.as_ref().expect("a detail").name, "web");
        run.key(KeyCode::Up);
        assert_eq!(run.screen.cursor, 0);
        assert_eq!(run.screen.detail.as_ref().unwrap().name, "api");
        run.screen
            .on_key(ctrl_key(KeyCode::End), &mut run.session, &mut run.work);
        assert_eq!(run.screen.cursor, 2);
        assert_eq!(run.settle(1), 1);
        run.screen
            .on_key(ctrl_key(KeyCode::Home), &mut run.session, &mut run.work);
        assert_eq!(run.screen.cursor, 0);
        assert_eq!(run.screen.detail.as_ref().unwrap().name, "api");
        run.key(KeyCode::PageDown);
        assert_eq!(
            run.screen.cursor,
            run.screen.table_page.min(2),
            "by the table's visible height, clamped"
        );
        run.screen
            .on_key(ctrl_key(KeyCode::End), &mut run.session, &mut run.work);
        assert_eq!(run.screen.detail.as_ref().unwrap().name, "docs");

        assert!(matches!(run.key(KeyCode::Tab), Some(Transition::Stay)));
        assert_eq!(run.screen.pane, Pane::Graph);
        run.key(KeyCode::Down);
        run.key(KeyCode::Down);
        assert_eq!((run.screen.cursor, run.screen.scroll), (2, 2));
        run.key(KeyCode::End);
        run.drawn(60, 24);
        assert_eq!(run.screen.scroll, run.screen.max_graph_scroll());
        run.key(KeyCode::Home);
        assert_eq!(run.screen.scroll, 0);
        run.key(KeyCode::PageDown);
        assert_eq!(run.screen.scroll, run.screen.graph_page);
        assert!(run.work.idle(), "scrolling loads nothing");
        run.key(KeyCode::BackTab);
        assert_eq!(run.screen.pane, Pane::Table);
        assert!(run.key(KeyCode::Char('x')).is_none());
    });
}

#[test]
fn takes_is_true_for_exactly_the_list_of_the_present_pane() {
    let rig = Rig::healthy();
    let mut screen = rig.screen("api");
    let candidates = [
        plain_key(KeyCode::Tab),
        plain_key(KeyCode::BackTab),
        plain_key(KeyCode::Up),
        plain_key(KeyCode::Down),
        plain_key(KeyCode::PageUp),
        plain_key(KeyCode::PageDown),
        ctrl_key(KeyCode::Home),
        ctrl_key(KeyCode::End),
        ctrl_key(KeyCode::PageUp),
        ctrl_key(KeyCode::PageDown),
        plain_key(KeyCode::Left),
        plain_key(KeyCode::Right),
        plain_key(KeyCode::Home),
        plain_key(KeyCode::End),
        plain_key(KeyCode::Enter),
        plain_key(KeyCode::Char('j')),
        plain_key(KeyCode::Char('r')),
        plain_key(KeyCode::Char('q')),
    ];
    let taken_of = |screen: &WorktreeDetail| {
        candidates
            .iter()
            .enumerate()
            .filter(|(_, key)| screen.takes(**key))
            .map(|(at, _)| at)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        taken_of(&screen),
        [0, 1, 2, 3, 4, 5, 6, 7, 10, 11, 12, 13, 14]
    );
    screen.pane = Pane::Graph;
    assert_eq!(taken_of(&screen), [0, 1, 2, 3, 4, 5, 8, 9, 10, 11, 12, 13]);
}

#[test]
fn j_moves_the_cursor_in_either_pane_and_h_and_l_scroll_the_table() {
    run(&Rig::healthy(), "api", |run| {
        run.open();
        run.screen.pane = Pane::Graph;
        run.action("worktree.cursor_down");
        assert_eq!(run.screen.cursor, 1);
        assert_eq!(run.settle(1), 1);
        run.action("worktree.cursor_up");
        assert_eq!(run.screen.cursor, 0);
        assert_eq!(run.screen.detail.as_ref().unwrap().name, "api");

        run.drawn(12, 24);
        assert!(run.screen.max_table_scroll() > 0);
        run.action("worktree.cursor_right");
        assert_eq!(run.screen.table_scroll, 1);
        run.action("worktree.cursor_left");
        assert_eq!(run.screen.table_scroll, 0);
        run.screen.pane = Pane::Table;
        run.key(KeyCode::End);
        assert_eq!(run.screen.table_scroll, run.screen.max_table_scroll());
        run.key(KeyCode::Home);
        assert_eq!(run.screen.table_scroll, 0);
        let (lines, _) = run.drawn(12, 24);
        assert!(lines.iter().any(|line| line.contains("Repo")), "{lines:?}");
    });
}

#[test]
fn a_configured_log_action_selects_diagnostics_and_q_pops() {
    run(&Rig::healthy(), "api", |run| {
        assert!(matches!(
            run.action("worktree.open_log"),
            Transition::Select(crate::dashboard::Tab::Diagnostics)
        ));
        assert!(matches!(run.action("worktree.back"), Transition::Pop));
        assert!(matches!(
            run.action("worktree.cursor_down"),
            Transition::Stay
        ));
    });
}

#[test]
fn it_handles_its_seven_actions_and_shows_no_own_footer() {
    let rig = Rig::healthy();
    let screen = rig.screen("api");
    for id in [
        "worktree.refresh",
        "worktree.open_log",
        "worktree.back",
        "worktree.cursor_down",
        "worktree.cursor_up",
        "worktree.cursor_left",
        "worktree.cursor_right",
    ] {
        assert!(screen.handles(ActionId(id)), "{id}");
    }
    assert!(!screen.handles(ActionId("workspace.refresh")));
    assert!(screen.own_footer().is_empty());
    assert_eq!(screen.kind(), ScreenKind::Worktree);
}

#[test]
fn a_done_arriving_after_the_screen_was_popped_is_not_delivered() {
    run(&Rig::healthy(), "api", |run| {
        run.tick(0);
        run.stack.clear();
        let (delivered, _) = run.next();
        assert!(!delivered);
        assert!(run.screen.header.is_none());
        assert!(
            !run.work.running(run.screen.id, WorkKind::Detail),
            "nothing followed"
        );
    });
}

#[test]
fn default_keymap_preserves_worktree_footer() {
    use crate::dashboard::keys::KeyDispatch;
    let screen = Rig::healthy().screen("api");
    let map = crate::dashboard::default_test_keymap();
    assert_eq!(
        crate::dashboard::footer(&screen, &map.natives(screen.kind())),
        [("r".into(), "Refresh"), ("q".into(), "Back")]
    );
}
