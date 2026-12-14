//! Workspace screen tests through the screen and worker ports.

mod drawing {
    include!("workspace_drawing_tests.rs");
}
#[path = "workspace_navigation_tests.rs"]
mod workspace_navigation_tests;

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use ratatui_core::backend::TestBackend;
use ratatui_core::buffer::Buffer;
use ratatui_core::style::{Color, Modifier};
use ratatui_core::terminal::Terminal;
use time::UtcOffset;

use super::default_test_keymap;
use super::history::History;
use super::keys::{ActionId, KeyDispatch};
use super::terminal::{Key, KeyCode, Modifiers};
use super::work::{Done, SharedPorts, Ticket, Work, WorkKind};
use super::workspace::WorkspaceScreen;
use super::{Clock, Notices, Screen, ScreenKind, Session, Transition, footer};
use crate::config_load;
use crate::files::{MemoryFiles, SessionFiles};
use crate::logging::{Level, Log};
use crate::process::ProcessEnv;
use crate::programs::{Call, Exit, Finished, RunPrograms};
use crate::services::host::{MemoryHost, ProviderHost};
use crate::trace::NoTrace;

const CONFIG: &str = "/ws/.winter/config.toml";
const STATE: &str = "/ws/.winter/state.toml";
const PROJECTS: &str = "main_branch = \"main\"\n\
    [[project_repository]]\nname = \"api\"\npinned = true\n\
    [[project_repository]]\nname = \"web\"\n\
    [[project_repository]]\nname = \"docs\"\n";

#[derive(Default)]
struct Git {
    broken: AtomicBool,
}

impl RunPrograms for Git {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        let args: Vec<_> = call.args.iter().map(|a| a.to_string_lossy()).collect();
        if self.broken.load(Ordering::SeqCst)
            && call.cwd == Path::new("/ws/projects/web")
            && args.first().is_some_and(|a| a == "status")
        {
            return Ok(Finished {
                exit: Exit::Code(128),
                stdout: Vec::new(),
                stderr: b"broken".to_vec(),
            });
        }
        let stdout = match args.first().map(|a| a.as_ref()) {
            Some("status") => {
                "# branch.oid abc\0# branch.head topic\0# branch.upstream origin/topic\0# branch.ab +0 -0\0"
            }
            Some("rev-list") if args.iter().any(|a| a == "--left-right") => "0\t0\n",
            Some("rev-list") => "0\n",
            Some("symbolic-ref") => "refs/heads/main\n",
            Some("config") if args.iter().any(|a| a.ends_with(".remote")) => "origin\n",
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

struct Rig {
    files: SessionFiles,
    programs: Git,
    host: MemoryHost,
    env: ProcessEnv,
    stop: AtomicBool,
}

struct Release<'a>(&'a SessionFiles);
impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.release(CONFIG);
    }
}

impl Rig {
    fn new(layout: &str) -> Self {
        let config = format!("{PROJECTS}\n[tui.dashboard]\nlayout = \"{layout}\"\n");
        let mut files = MemoryFiles::default()
            .with(CONFIG, config.as_bytes())
            .with(STATE, b"[env_index]\nalpha = 1\nbeta = 2\n");
        for path in [
            "/ws",
            "/ws/projects/api",
            "/ws/projects/web",
            "/ws/projects/docs",
            "/ws/alpha/api",
            "/ws/alpha/web",
            "/ws/alpha/docs",
            "/ws/beta/api",
            "/ws/beta/web",
            "/ws/beta/docs",
        ] {
            files = files.with(&format!("{path}/.git"), b"gitdir: /elsewhere\n");
        }
        Self {
            files: SessionFiles::over(files),
            programs: Git::default(),
            host: MemoryHost::default(),
            env: ProcessEnv::from_vars([]),
            stop: AtomicBool::new(false),
        }
    }

    fn session(&self) -> Session<'_> {
        Session {
            badges: Default::default(),
            init: Default::default(),
            title: "Winter Dashboard".into(),
            launch: config_load::load(&self.files, Path::new("/ws")).expect("workspace"),
            history: History::default(),
            notices: Notices::default(),
            clock: Clock::new(&self.host, UtcOffset::from_hms(5, 30, 0).expect("offset")),
        }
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
}

struct Held(u64);
impl Screen for Held {
    fn id(&self) -> u64 {
        self.0
    }
    fn kind(&self) -> ScreenKind {
        ScreenKind::Workspace
    }
    fn render(&mut self, _: &mut ratatui_core::terminal::Frame<'_>, _: &Session<'_>) {}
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

struct Run<'s, 'e> {
    screen: WorkspaceScreen,
    session: Session<'e>,
    work: Work<'s, 'e>,
    done: mpsc::Receiver<Done>,
    stack: Vec<Box<dyn Screen>>,
}

impl Run<'_, '_> {
    fn tick(&mut self, secs: u64) {
        self.screen
            .on_tick(Duration::from_secs(secs), &mut self.session, &mut self.work);
    }
    fn action(&mut self, name: &'static str) -> Transition {
        self.screen
            .on_action(ActionId(name), &mut self.session, &mut self.work)
    }
    fn key(&mut self, key: Key) -> Option<Transition> {
        self.screen.on_key(key, &mut self.session, &mut self.work)
    }
    fn next(&mut self) -> (bool, Ticket) {
        let mut received = None;
        for _ in 0..1000 {
            self.work.join();
            if let Ok(done) = self.done.recv_timeout(Duration::from_millis(5)) {
                received = Some(done);
                break;
            }
        }
        let done = received.expect("worker completed within the test bound");
        let ticket = done.ticket;
        let accepted = self.work.accepts(&ticket, &self.stack);
        if accepted {
            self.screen.on_done(done, &mut self.session, &mut self.work);
        } else {
            done.outcome.dropped(&mut self.session);
        }
        (accepted, ticket)
    }
    fn draw(&mut self) -> String {
        let buffer = self.buffer();
        (0..45)
            .map(|y| {
                (0..160)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    fn buffer(&mut self) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(160, 45)).expect("terminal");
        terminal
            .draw(|frame| self.screen.render(frame, &self.session))
            .expect("draw");
        terminal.backend().buffer().clone()
    }
    fn open(&mut self) {
        self.tick(0);
        assert!(self.next().0);
    }
}

fn run(rig: &Rig, body: impl FnOnce(&mut Run<'_, '_>)) {
    let writer = crate::files::MemoryTree::default();
    thread::scope(|scope| {
        let session = rig.session();
        let screen = WorkspaceScreen::new(&session);
        let stack: Vec<Box<dyn Screen>> = vec![Box::new(Held(screen.id()))];
        let (sender, done) = mpsc::channel();
        let work = Work::new(
            scope,
            &writer,
            &crate::dashboard::work::NO_HOMES,
            sender,
            &rig.stop,
            rig.shared(),
        );
        body(&mut Run {
            screen,
            session,
            work,
            done,
            stack,
        });
    });
}

fn key(code: KeyCode) -> Key {
    Key {
        code,
        modifiers: Modifiers::default(),
    }
}

#[test]
fn merging_all_requires_a_separate_confirmation() {
    run(&Rig::new("repos-as-rows"), |run| {
        run.open();
        let asks_confirmation = |screen: &WorkspaceScreen| {
            screen
                .own_footer()
                .iter()
                .any(|(_, _, label)| *label == "Confirm merge")
        };
        run.action("workspace.ws_merge_all");
        assert!(!run.work.mutation_running());
        assert!(asks_confirmation(&run.screen));
        run.key(key(KeyCode::Esc));
        assert!(!asks_confirmation(&run.screen));
        assert!(!run.work.mutation_running());

        run.action("workspace.ws_merge_all");
        run.key(key(KeyCode::Enter));
        assert_eq!(run.next().1.kind, WorkKind::Repository);
        assert!(!asks_confirmation(&run.screen));
    });
}

fn wait_for_config(files: &SessionFiles, previous_reads: usize) {
    for _ in 0..1_000_000 {
        if files
            .reads()
            .iter()
            .filter(|p| *p == Path::new(CONFIG))
            .count()
            > previous_reads
        {
            return;
        }
        thread::yield_now();
    }
    panic!("worker did not reach the config gate");
}

#[test]
fn an_overview_taller_than_the_screen_leaves_the_footer_row_empty() {
    let rig = Rig::new("list");
    run(&rig, |run| {
        run.open();
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("terminal");
        terminal
            .draw(|frame| run.screen.render(frame, &run.session))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let row = |y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>();
        assert!(!row(14).trim().is_empty());
        assert_eq!(row(15).trim(), "");
    });
}

#[test]
fn loading_then_tables_and_scheduled_refreshes() {
    let rig = Rig::new("repos-as-rows");
    run(&rig, |run| {
        let previous_reads = rig
            .files
            .reads()
            .iter()
            .filter(|p| *p == Path::new(CONFIG))
            .count();
        rig.files.hold(CONFIG);
        let _release = Release(&rig.files);
        run.tick(0);
        wait_for_config(&rig.files, previous_reads);
        assert!(!run.draw().contains("Feature Repositories"));
        assert_eq!(
            run.screen.refresh_countdown(rig.host.monotonic()),
            Some(ratatui_core::text::Line::default())
        );
        run.tick(30);
        rig.files.release(CONFIG);
        let (accepted, ticket) = run.next();
        assert!(accepted);
        assert_eq!(ticket.generation, 1);
        let text = run.draw();
        assert!(text.contains("Standalone Repositories"), "{text}");
        assert!(text.contains("Feature Repositories"), "{text}");
        run.tick(31);
        assert!(!run.work.running(run.screen.id(), WorkKind::Refresh));
        run.tick(59);
        assert!(!run.work.running(run.screen.id(), WorkKind::Refresh));
        run.tick(60);
        assert_eq!(run.next().1.generation, 2);
    });
}

#[test]
fn countdown_subtracts_whole_elapsed_seconds_from_the_accepted_completion() {
    let rig = Rig::new("repos-as-rows");
    run(&rig, |run| {
        run.open();
        rig.host.sleep(Duration::from_millis(999));
        assert!(
            run.screen
                .refresh_countdown(rig.host.monotonic())
                .unwrap()
                .to_string()
                == "30s"
        );
        rig.host.sleep(Duration::from_millis(1));
        assert!(
            run.screen
                .refresh_countdown(rig.host.monotonic())
                .unwrap()
                .to_string()
                == "29s"
        );
        run.action("workspace.refresh");
        assert!(run.next().0);
        assert!(
            run.screen
                .refresh_countdown(rig.host.monotonic())
                .unwrap()
                .to_string()
                == "30s"
        );
    });
}

#[test]
fn manual_refresh_supersedes_an_inflight_refresh() {
    let rig = Rig::new("repos-as-rows");
    run(&rig, |run| {
        run.open();
        let previous_reads = rig
            .files
            .reads()
            .iter()
            .filter(|p| *p == Path::new(CONFIG))
            .count();
        rig.files.hold(CONFIG);
        let _release = Release(&rig.files);
        run.action("workspace.refresh");
        wait_for_config(&rig.files, previous_reads);
        run.action("workspace.refresh");
        rig.files.release(CONFIG);
        let mut results = [run.next(), run.next()];
        results.sort_by_key(|(_, ticket)| ticket.generation);
        assert_eq!(
            results.map(|(accepted, ticket)| (accepted, ticket.generation)),
            [(false, 2), (true, 3)]
        );
    });
}

#[test]
fn layouts_show_projects_and_environments_and_footer_has_only_supported_actions() {
    for layout in ["repos-as-rows", "repos-as-columns", "list", "auto"] {
        let rig = Rig::new(layout);
        run(&rig, |run| {
            run.open();
            let text = run.draw();
            for name in ["api", "web", "docs", "Alpha", "Beta"] {
                assert!(text.contains(name), "{layout}: {name}\n{text}");
            }
            assert!(text.contains('📌'), "{layout}\n{text}");
            if layout == "auto" {
                assert!(text.contains("auto→"), "{text}");
            }
            assert_eq!(
                footer(
                    &run.screen,
                    &default_test_keymap().natives(ScreenKind::Workspace)
                ),
                [
                    ("r".into(), "Refresh"),
                    ("F".into(), "Fetch all"),
                    ("I".into(), "Init all"),
                    ("P".into(), "Pull all"),
                    ("M".into(), "Merge {main}"),
                    ("t".into(), "Cycle layout"),
                    ("q".into(), "Quit")
                ]
            );
        });
    }
}

#[test]
fn keys_and_actions_open_details_history_and_quit() {
    let rig = Rig::new("repos-as-rows");
    run(&rig, |run| {
        assert!(run.screen.handles(ActionId("workspace.open_agent_matrix")));
        assert!(run.key(key(KeyCode::Char('x'))).is_none());
        assert!(matches!(run.action("app.quit"), Transition::Quit));
        assert!(matches!(
            run.action("workspace.open_log"),
            Transition::Select(crate::dashboard::Tab::Diagnostics)
        ));
        run.open();
        let Some(Transition::Push(detail)) = run.key(key(KeyCode::Enter)) else {
            panic!("standalone");
        };
        assert_eq!(detail.kind(), ScreenKind::Standalone);
        run.key(key(KeyCode::Tab));
        assert!(matches!(
            run.key(key(KeyCode::Enter)),
            Some(Transition::Stay)
        ));
        run.key(key(KeyCode::Right));
        let Some(Transition::Push(detail)) = run.key(key(KeyCode::Enter)) else {
            panic!("worktree");
        };
        assert_eq!(detail.kind(), ScreenKind::Worktree);
    });
}

#[test]
fn actual_table_cells_show_unreadable_magenta_and_clean_dim() {
    let rig = Rig::new("repos-as-rows");
    rig.programs.broken.store(true, Ordering::SeqCst);
    run(&rig, |run| {
        run.open();
        let buffer = run.buffer();
        let cells: Vec<_> = (0..45)
            .flat_map(|y| (0..160).map(move |x| (x, y)))
            .map(|at| &buffer[at])
            .collect();
        assert!(
            cells
                .iter()
                .any(|c| c.symbol() == "?" && c.fg == Color::Magenta)
        );
        assert!(
            cells
                .iter()
                .any(|c| c.symbol() == "·" && c.modifier.contains(Modifier::DIM))
        );
        let commit = (0..45)
            .find_map(|y| {
                (0..151).find_map(|x| {
                    let text: String = (x..x + 9).map(|at| buffer[(at, y)].symbol()).collect();
                    (text == "a subject").then_some((x, y))
                })
            })
            .expect("latest commit rendered");
        assert!(
            buffer[commit].modifier.contains(Modifier::DIM),
            "the latest commit is dim"
        );
    });
}

fn ctrl(code: KeyCode) -> Key {
    Key {
        code,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
    }
}

#[test]
fn takes_matches_the_key_matrix_in_loading_and_both_shown_focuses() {
    let rig = Rig::new("repos-as-rows");
    run(&rig, |run| {
        let keys = [
            key(KeyCode::Tab),
            key(KeyCode::BackTab),
            key(KeyCode::Enter),
            key(KeyCode::Up),
            key(KeyCode::Down),
            key(KeyCode::Left),
            key(KeyCode::Right),
            key(KeyCode::PageUp),
            key(KeyCode::PageDown),
            key(KeyCode::Home),
            key(KeyCode::End),
            ctrl(KeyCode::Home),
            ctrl(KeyCode::End),
            key(KeyCode::Char('h')),
            key(KeyCode::Char('j')),
            key(KeyCode::Char('k')),
            key(KeyCode::Char('l')),
            key(KeyCode::Char('x')),
            key(KeyCode::Char('r')),
            ctrl(KeyCode::PageDown),
        ];
        let taken = |screen: &WorkspaceScreen| {
            keys.iter()
                .enumerate()
                .filter_map(|(i, key)| screen.takes(*key).then_some(i))
                .collect::<Vec<_>>()
        };
        assert_eq!(taken(&run.screen), [0, 1]);
        run.action("workspace.jump_next");
        assert!(run.key(key(KeyCode::Enter)).is_none());
        run.open();
        let expected: Vec<_> = (0..17).collect();
        assert_eq!(taken(&run.screen), expected);
        run.action("workspace.jump_next");
        assert_eq!(taken(&run.screen), expected);
        run.action("workspace.jump_prev");
        assert_eq!(taken(&run.screen), expected);
        assert!(run.screen.handles(ActionId("workspace.open_agent_matrix")));
    });
}

#[test]
fn grid_label_entry_differs_by_layout_and_navigation_reaches_worktrees() {
    for layout in ["repos-as-rows", "repos-as-columns", "list"] {
        let rig = Rig::new(layout);
        run(&rig, |run| {
            run.open();
            run.draw();
            run.action("workspace.jump_next");
            let first = run.key(key(KeyCode::Enter));
            if layout == "repos-as-rows" {
                assert!(matches!(first, Some(Transition::Stay)));
                run.key(key(KeyCode::Right));
            } else {
                assert!(
                    matches!(first, Some(Transition::Push(s)) if s.kind() == ScreenKind::Worktree)
                );
            }
            run.key(key(KeyCode::End));
            assert!(
                matches!(run.key(key(KeyCode::Enter)), Some(Transition::Push(s)) if s.kind() == ScreenKind::Worktree)
            );
            run.key(ctrl(KeyCode::End));
            assert!(
                matches!(run.key(key(KeyCode::Enter)), Some(Transition::Push(s)) if s.kind() == ScreenKind::Worktree)
            );
            run.key(key(KeyCode::PageUp));
            run.key(ctrl(KeyCode::Home));
            run.key(key(KeyCode::Up));
            assert!(
                matches!(run.key(key(KeyCode::Enter)), Some(Transition::Push(s)) if s.kind() == ScreenKind::Standalone)
            );
            run.key(key(KeyCode::BackTab));
            assert!(
                matches!(run.key(key(KeyCode::Enter)), Some(Transition::Push(s)) if s.kind() == ScreenKind::Worktree)
            );
        });
    }
}
