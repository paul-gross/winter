//! The overview's observations through the screen and the real scheduler, over a scripted program port.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use ratatui_core::backend::TestBackend;
use ratatui_core::terminal::Terminal;
use serde_json::{Value, json};
use time::UtcOffset;

use super::*;
use crate::config_load;
use crate::dashboard::history::History;
use crate::dashboard::observers::State;
use crate::dashboard::plugins::resolve_plugins;
use crate::dashboard::work::{Done, NO_HOMES, SharedPorts, Work, WorkKind};
use crate::dashboard::{Clock, Notices};
use crate::files::{MemoryFiles, SessionFiles, WriteFiles};
use crate::logging::{Level, Log};
use crate::process::{Homes, ProcessEnv};
use crate::programs::{Call, Exchange, Exchanged, Exit, Finished, Outcome as Answer, RunPrograms};
use crate::services::host::MemoryHost;
use crate::trace::NoTrace;

const CONFIG: &str = "main_branch = \"main\"\n\
    [[project_repository]]\nname = \"api\"\n\
    [[project_repository]]\nname = \"web\"\n\
    [[project_repository]]\nname = \"docs\"\n";
const STATE: &str = "/ws/.winter/state.toml";
const REPOSITORIES: [&str; 3] = ["api", "web", "docs"];

#[path = "workspace_mark_tests.rs"]
mod mark_tests;

/// The first letter of a name in a request, or nothing where it holds none.
fn initial(value: &Value) -> &str {
    value
        .as_str()
        .and_then(|name| name.get(..1))
        .unwrap_or_default()
}

/// What a scripted observer replies of a subject, named by the initials of its environment and repository.
type Script = fn(&str) -> Value;
/// The observer whose exchanges a test scripts, and one beside it.
const FIRST: &str = "alpha-p";
const SECOND: &str = "zeta-p";

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Programs {
    /// The plugin and repositories of each exchange, in the order they started.
    calls: Mutex<VecDeque<(String, Vec<String>)>>,
    /// The repository whose batch of [`FIRST`] exits 3.
    fail: Mutex<Option<&'static str>>,
    /// Holds the next exchange of [`FIRST`] until its sender sends or drops.
    hold: Mutex<Option<mpsc::Receiver<()>>>,
    /// What a plugin replies of each subject, in place of numbering its exchanges.
    scripts: Mutex<Vec<(&'static str, Script)>>,
    /// Whether branches are short, so that one batch holds every subject.
    short: AtomicBool,
    /// The checkout with one uncommitted file.
    changed: Mutex<Option<&'static str>>,
    /// The checkout whose status cannot be read.
    broken: Mutex<Option<&'static str>>,
}

impl Programs {
    fn calls_of(&self, plugin: &str) -> Vec<Vec<String>> {
        locked(&self.calls)
            .iter()
            .filter(|(owner, _)| owner == plugin)
            .map(|(_, repositories)| repositories.clone())
            .collect()
    }
}

impl RunPrograms for Programs {
    /// A clean checkout, unless set otherwise, on a branch so long that each worktree subject needs a batch of its
    /// own.
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        let args: Vec<_> = call.args.iter().map(|arg| arg.to_string_lossy()).collect();
        let length = if self.short.load(Ordering::SeqCst) {
            5
        } else {
            600_000
        };
        let mut status = format!(
            "# branch.oid abc\0# branch.head {}\0# branch.upstream origin/topic\0# branch.ab +0 -0\0",
            "b".repeat(length)
        );
        let at = |held: &Mutex<Option<&str>>| {
            locked(held).is_some_and(|path| call.cwd == Path::new(path))
        };
        if at(&self.changed) {
            status.push_str("1 .M N... 100644 100644 100644 abc abc file\0");
        }
        let code = i32::from(at(&self.broken) && args.first().is_some_and(|arg| arg == "status"));
        let stdout = match args.first().map(|arg| arg.as_ref()) {
            Some("status") => status.as_str(),
            Some("rev-list") if args.iter().any(|arg| arg == "--left-right") => "0\t0\n",
            Some("rev-list") => "0\n",
            Some("symbolic-ref") => "refs/heads/main\n",
            Some("config") if args.iter().any(|arg| arg.ends_with(".remote")) => "origin\n",
            Some("config") => "refs/heads/main\n",
            Some("log") => "a subject\n",
            _ => "",
        };
        Ok(Finished {
            exit: Exit::Code(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        })
    }

    fn exchange(&self, exchange: &Exchange<'_>) -> Exchanged {
        let plugin = exchange
            .cwd
            .file_name()
            .expect("a plugin directory")
            .to_string_lossy()
            .into_owned();
        let request: Value = serde_json::from_slice(exchange.request).expect("a request");
        let items = request["items"].as_array().expect("items");
        let repositories: Vec<String> = items
            .iter()
            .map(|item| {
                item["selection"]["repository"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect();
        let call = {
            let mut calls = locked(&self.calls);
            calls.push_back((plugin.clone(), repositories.clone()));
            calls.iter().filter(|(owner, _)| *owner == plugin).count()
        };
        if plugin == FIRST {
            let held = locked(&self.hold).take();
            if let Some(held) = held {
                let _ = held.recv_timeout(Duration::from_secs(10));
            }
        }
        let failed = plugin == FIRST
            && locked(&self.fail).is_some_and(|repo| repositories.iter().any(|held| held == repo));
        let script = locked(&self.scripts)
            .iter()
            .find(|(owner, _)| *owner == plugin)
            .map(|(_, script)| *script);
        let replies: Vec<Value> = items
            .iter()
            .map(|item| {
                if let Some(script) = script {
                    let selection = &item["selection"];
                    let mut reply = script(&format!(
                        "{}{}",
                        initial(&selection["environment"]["name"]),
                        initial(&selection["repository"]["name"])
                    ));
                    reply["ref"] = item["ref"].clone();
                    return reply;
                }
                json!({
                    "ref": item["ref"],
                    "spans": [{"text": format!("#{call}"), "tone": "normal"}],
                    "target": {"private": "t"},
                })
            })
            .collect();
        Exchanged {
            outcome: if failed {
                Answer::Exit(Exit::Code(3))
            } else {
                Answer::Success
            },
            reply: json!({ "items": replies }).to_string().into_bytes(),
            stdout_bytes: 0,
            stderr_bytes: 0,
        }
    }
}

struct Rig {
    files: SessionFiles,
    programs: Programs,
    host: MemoryHost,
    env: ProcessEnv,
    stop: AtomicBool,
}

impl Rig {
    fn new() -> Self {
        Self::build(&["alpha"], "\"worktree\"", &[])
    }

    /// A workspace of `environments` without the worktrees at `absent`, with both plugins observing `scopes`.
    fn build(environments: &[&str], scopes: &str, absent: &[&str]) -> Self {
        let state: String = (1..)
            .zip(environments)
            .map(|(index, name)| format!("{name} = {index}\n"))
            .collect();
        let mut files = MemoryFiles::default()
            .with("/ws/.winter/config.toml", CONFIG.as_bytes())
            .with(STATE, format!("[env_index]\n{state}").as_bytes());
        files = files.with("/ws/.git", b"gitdir: /elsewhere\n");
        for root in std::iter::once(&"projects").chain(environments) {
            for repository in REPOSITORIES {
                let checkout = format!("/ws/{root}/{repository}");
                if !absent.contains(&checkout.as_str()) {
                    files = files.with(&format!("{checkout}/.git"), b"gitdir: /x\n");
                }
            }
        }
        for plugin in [FIRST, SECOND] {
            files = files.with(
                &format!("/home/me/.config/winter/plugins/{plugin}/winter-plugin.toml"),
                format!(
                    "version = 1\nid = \"{plugin}\"\n[[observations]]\nid = \"mr\"\n\
                     scopes = [{scopes}]\ncommand = [\"./observe\"]\n"
                )
                .as_bytes(),
            );
        }
        Self {
            files: SessionFiles::over(files),
            programs: Programs::default(),
            host: MemoryHost::default(),
            env: ProcessEnv::from_vars([]),
            stop: AtomicBool::new(false),
        }
    }

    fn session(&self) -> Session<'_> {
        let launch = config_load::load(&self.files, Path::new("/ws")).expect("workspace");
        let homes = Homes {
            own: Some(PathBuf::from("/home/me")),
            user: |_| None,
        };
        Session {
            badges: Default::default(),
            init: Default::default(),
            title: "Winter Dashboard".into(),
            plugins: resolve_plugins(&self.files, &homes, &launch),
            launch,
            history: History::default(),
            notices: Notices::default(),
            plugin_bindings: Default::default(),
            clock: Clock::new(&self.host, UtcOffset::UTC),
        }
    }
}

struct Run<'s, 'e> {
    rig: &'e Rig,
    screen: WorkspaceScreen,
    session: Session<'e>,
    work: Work<'s, 'e>,
    done: mpsc::Receiver<Done>,
    stack: Vec<Box<dyn Screen>>,
}

/// Stands for the screen on the stack, so that its results are accepted.
struct OnStack(u64);

impl Screen for OnStack {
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
        Vec::new()
    }
}

impl Run<'_, '_> {
    /// One turn of the loop: the finished workers reaped, then at most one result handled.
    fn turn(&mut self) -> bool {
        assert!(self.work.join().is_empty(), "worker panicked");
        let Ok(done) = self.done.recv_timeout(Duration::from_millis(5)) else {
            return false;
        };
        let accepted = self.work.accepts(&done.ticket, &self.stack);
        if accepted {
            self.screen.on_done(done, &mut self.session, &mut self.work);
        } else {
            done.outcome.dropped(&mut self.session);
        }
        true
    }

    #[track_caller]
    fn until(&mut self, met: impl Fn(&Self) -> bool) {
        for _ in 0..2000 {
            if met(self) {
                return;
            }
            self.turn();
        }
        panic!("the condition never held");
    }

    /// Turns until nothing runs or waits.
    fn settle(&mut self) {
        for _ in 0..2000 {
            if !self.turn() && self.work.idle() {
                return;
            }
        }
        panic!("the work never settled");
    }

    fn open(&mut self) {
        self.screen
            .on_tick(Duration::ZERO, &mut self.session, &mut self.work);
    }

    fn refresh(&mut self) {
        self.screen.on_action(
            ActionId("workspace.refresh"),
            &mut self.session,
            &mut self.work,
        );
    }

    fn accepted(&self) -> bool {
        self.screen.overview().is_some() && self.screen.poll.running_since.is_none()
    }

    /// The state each observer of `plugin` holds for each worktree.
    fn marks(&self, plugin: &str) -> Vec<String> {
        REPOSITORIES
            .iter()
            .map(|repository| {
                let (_, state) = self
                    .screen
                    .observers
                    .marks("alpha", Some(repository))
                    .find(|(owner, _)| *owner == plugin)
                    .expect("an entry");
                match state {
                    State::Spans {
                        spans,
                        target: Some(_),
                    } => spans[0].text.clone(),
                    State::Waiting { prior: Some(prior) } => format!("waiting {}", prior[0].text),
                    other => format!("{other:?}"),
                }
            })
            .collect()
    }
}

fn run(rig: &Rig, body: impl FnOnce(&mut Run<'_, '_>)) {
    let writer = crate::files::MemoryTree::default();
    thread::scope(|scope| {
        let session = rig.session();
        let screen = WorkspaceScreen::new(&session);
        let stack: Vec<Box<dyn Screen>> = vec![Box::new(OnStack(screen.id()))];
        let (sender, done) = mpsc::channel();
        let work = Work::new(
            scope,
            &writer,
            &NO_HOMES,
            sender,
            &rig.stop,
            SharedPorts {
                files: &rig.files,
                programs: &rig.programs,
                tracer: &NoTrace,
                host: &rig.host,
                start: Path::new("/ws"),
                env: &rig.env,
                log: Log {
                    threshold: Level::Warning,
                    switched: false,
                },
            },
        );
        body(&mut Run {
            rig,
            screen,
            session,
            work,
            done,
            stack,
        });
    });
}

fn one_each() -> [Vec<String>; 3] {
    REPOSITORIES.map(|repository| vec![repository.to_owned()])
}

#[test]
fn a_failed_middle_batch_marks_its_subjects_and_publishes_both_neighbours() {
    let rig = Rig::new();
    *locked(&rig.programs.fail) = Some("web");
    run(&rig, |run| {
        run.open();
        run.settle();

        assert_eq!(run.rig.programs.calls_of(FIRST), one_each());
        assert_eq!(run.marks(FIRST), ["#1", "Failed", "#3"]);
        assert_eq!(run.marks(SECOND), ["#1", "#2", "#3"]);
        let [entry] = run.session.history.entries() else {
            panic!("{:?}", run.session.history.entries());
        };
        assert_eq!(entry.location, "Plugin alpha-p: observer mr");
        assert_eq!(entry.message, "its program exited with status 3");
    });
}

#[test]
fn a_refresh_discards_the_running_batch_and_never_sends_the_old_runs_later_ones() {
    let rig = Rig::new();
    run(&rig, |run| {
        let (release, held) = mpsc::channel();
        *locked(&run.rig.programs.hold) = Some(held);
        run.open();
        run.until(|run| run.rig.programs.calls_of(FIRST).len() == 1);

        run.refresh();
        run.until(Run::accepted);
        assert_eq!(run.rig.programs.calls_of(FIRST).len(), 1);
        assert_eq!(run.marks(FIRST), ["Waiting { prior: None }"; 3]);
        release.send(()).expect("the exchange is held");
        run.settle();

        let calls = run.rig.programs.calls_of(FIRST);
        assert_eq!(calls[0], ["api"]);
        assert_eq!(calls[1..], one_each());
        assert_eq!(run.marks(FIRST), ["#2", "#3", "#4"]);
        assert!(run.marks(SECOND).iter().all(|mark| mark.starts_with('#')));
    });
}

#[test]
fn results_survive_cursor_moves_and_layout_cycling_which_send_nothing() {
    let rig = Rig::new();
    run(&rig, |run| {
        run.open();
        run.settle();
        let before = (run.marks(FIRST), locked(&run.rig.programs.calls).len());

        let mut terminal = Terminal::new(TestBackend::new(160, 45)).expect("terminal");
        for code in [KeyCode::Tab, KeyCode::Down, KeyCode::Right] {
            let key = Key {
                code,
                modifiers: Modifiers::default(),
            };
            run.screen.on_key(key, &mut run.session, &mut run.work);
        }
        for _ in 0..4 {
            run.screen.on_action(
                ActionId("workspace.cycle_layout"),
                &mut run.session,
                &mut run.work,
            );
            terminal
                .draw(|frame| run.screen.render(frame, &run.session))
                .expect("draw");
        }

        assert!(run.work.idle());
        assert_eq!(
            (run.marks(FIRST), locked(&run.rig.programs.calls).len()),
            before
        );
    });
}

#[test]
fn a_failed_native_refresh_leaves_entries_waiting_and_a_return_observes_nothing() {
    let rig = Rig::new();
    run(&rig, |run| {
        run.open();
        run.settle();
        let calls = locked(&run.rig.programs.calls).len();

        run.rig.files.put(STATE, b"[[broken");
        run.refresh();
        run.settle();
        assert_eq!(run.marks(FIRST), ["waiting #1", "waiting #2", "waiting #3"]);
        run.screen.hidden(Duration::ZERO, &mut run.work);
        run.screen.shown(Duration::ZERO, &mut run.work);
        run.settle();

        assert_eq!(run.marks(FIRST), ["waiting #1", "waiting #2", "waiting #3"]);
        assert_eq!(locked(&run.rig.programs.calls).len(), calls);
    });
}

#[test]
fn a_plugin_that_moved_fails_its_observer_and_launches_nothing() {
    let rig = Rig::new();
    run(&rig, |run| {
        let declaration = format!("/home/me/.config/winter/plugins/{FIRST}/winter-plugin.toml");
        run.rig
            .files
            .remove(Path::new(&declaration))
            .expect("removed");
        run.open();
        run.settle();

        assert!(run.rig.programs.calls_of(FIRST).is_empty());
        assert_eq!(run.marks(FIRST), ["Failed"; 3]);
        assert_eq!(run.rig.programs.calls_of(SECOND), one_each());
        let entry = &run.session.history.entries()[0];
        assert_eq!(entry.location, "Plugin alpha-p: observer mr");
        assert_eq!(
            entry.message,
            "the plugin's declaration is gone; restart the dashboard"
        );
    });
}

#[test]
fn a_hidden_screen_observes_nothing_until_it_is_shown_again() {
    let rig = Rig::new();
    run(&rig, |run| {
        run.open();
        run.settle();
        let calls = run.rig.programs.calls_of(FIRST).len();

        run.screen.hidden(Duration::ZERO, &mut run.work);
        assert_eq!(run.marks(FIRST), ["waiting #1", "waiting #2", "waiting #3"]);
        run.refresh();
        run.settle();
        assert_eq!(run.rig.programs.calls_of(FIRST).len(), calls);
        run.screen.shown(Duration::ZERO, &mut run.work);
        run.screen.shown(Duration::ZERO, &mut run.work);
        run.settle();

        assert_eq!(run.rig.programs.calls_of(FIRST).len(), 2 * calls);
        assert_eq!(run.marks(FIRST), ["#4", "#5", "#6"]);
        assert!(!run.work.running(run.screen.id(), WorkKind::Refresh));
    });
}
