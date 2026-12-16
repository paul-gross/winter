//! The dashboard's session, run over a context of in-memory ports and a terminal that answers a script.

#[path = "action_session_tests.rs"]
mod action_session_tests;
#[path = "agent_session_extra_tests.rs"]
mod agent_session_extra_tests;
#[path = "observation_session_tests.rs"]
mod observation_session_tests;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, ThreadId};
use std::time::Duration;

use ratatui_core::buffer::{Buffer, Cell};
use ratatui_core::layout::Size;
use time::UtcOffset;

use super::keys::{Fed, KeyDispatch};
use super::terminal::{
    Key, KeyCode, Modifiers, OpenError, OpenTerminal, ScriptedTerminal, Terminal, TerminalEvent,
};
use super::work::WorkKind;
use super::*;
use crate::context::{Invoked, RootOptions};
use crate::files::{MemoryFiles, OsFiles, OsLogFiles, SessionFiles};
use crate::logging::{Level, Log};
use crate::process::{HoldPanics, Homes, Identity, ProcessEnv};
use crate::programs::{
    Call, Exchange, Exchanged, Exit, Finished, Program, RunPrograms, TerminalLoan,
};
use crate::services::host::MemoryHost;
use crate::termination::Usage;
use crate::trace::{CommandTracer, OperationSpan, RootSpan, TraceLog, roots};

const CONFIG: &str = "main_branch = \"main\"\n[[project_repository]]\nname = \"api\"\n";
const SIZE: Size = Size {
    width: 120,
    height: 30,
};
const REPLY: &[u8] = b"{\"path\":\"/secret/reply\"}";
const WORKSPACE: &str = "Standalone Repositories";
const HISTORY: &str = "No errors captured in this session.";

thread_local! {
    static PROCESSED: RefCell<Vec<work::Ticket>> = const { RefCell::new(Vec::new()) };
}

/// Called on the session thread only after a completion has been handled.
pub(super) fn processed(ticket: work::Ticket) {
    PROCESSED.with_borrow_mut(|tickets| tickets.push(ticket));
}

fn matrix_processed(count: usize) -> bool {
    PROCESSED.with_borrow(|tickets| {
        tickets
            .iter()
            .filter(|ticket| ticket.kind == WorkKind::Matrix)
            .count()
            >= count
    })
}

#[test]
fn agent_matrix_refresh_keeps_last_good_then_recovers_and_returns_to_workspace() {
    let rig = Rig::new();
    let files = &rig.files;
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        press('3'),
        Step::Wait("fable"),
        Step::Snap,
        Step::Do(Box::new(move || {
            files.put("/ws/.winter/config.toml", b"[[broken")
        })),
        press('r'),
        Step::Wait("config error:"),
        Step::Snap,
        Step::Do(Box::new(move || {
            files.put("/ws/.winter/config.toml", CONFIG.as_bytes())
        })),
        press('r'),
        Step::Hold(Box::new(|| matrix_processed(3))),
        Step::Wait("fable"),
        Step::Snap,
        press('1'),
        Step::Wait(WORKSPACE),
        press('4'),
        enter(),
        Step::Wait("AgentMatrixScreen.open"),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    assert!(ran.seen.snaps[0].contains("Code defaults"));
    assert!(ran.seen.snaps[1].contains("fable"));
    assert!(ran.seen.snaps[1].contains("config error:"));
    assert!(!ran.seen.snaps[2].contains("config error:"));
    assert!(ran.seen.snaps[3].contains("AgentMatrixScreen.open"));
    let roots = locked(&rig.roots.opened);
    assert_eq!(
        roots
            .iter()
            .filter(|root| root.name == roots::LOAD_AGENT_MATRIX)
            .count(),
        3
    );
}

#[test]
fn agent_matrix_first_load_failure_is_visible_and_recorded() {
    let rig = Rig::new();
    let files = &rig.files;
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Do(Box::new(move || {
            files.put("/ws/.winter/config.toml", b"[[broken")
        })),
        press('3'),
        Step::Wait("config error:"),
        Step::Snap,
        press('1'),
        press('4'),
        enter(),
        Step::Wait("AgentMatrixScreen.open"),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    assert!(ran.seen.snaps[0].contains("config error:"));
    assert!(!ran.seen.snaps[0].contains("fable"));
    assert!(ran.seen.snaps[1].contains("AgentMatrixScreen.open"));
}

#[test]
fn cancelled_matrix_task_reads_nothing_and_reports_no_effects() {
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;
    let rig = Rig::new();
    let git = Git {
        behaviour: Behaviour::Clean,
        gate: &rig.gate,
        events: &rig.events,
        answer: crate::programs::Outcome::Success,
        reply: REPLY,
        hold_exchange: false,
        hold_runs: &AtomicBool::new(false),
    };
    let tracer = Tracer {
        events: &rig.events,
        roots: &rig.roots,
    };
    let stop = AtomicBool::new(true);
    let writer = crate::files::MemoryTree::default();
    thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel();
        let mut work = Work::new(
            scope,
            &writer,
            &crate::dashboard::work::NO_HOMES,
            sender,
            &stop,
            SharedPorts {
                files: &rig.files,
                programs: &git,
                tracer: &tracer,
                host: &rig.host,
                start: Path::new("/ws"),
                env: &rig.env,
                log: Log::DEFAULT,
            },
        );
        work.start(
            1,
            WorkKind::Matrix,
            roots::LOAD_AGENT_MATRIX,
            agents::load_matrix,
        );
        let done = receiver
            .recv_timeout(GATE_DEADLINE)
            .expect("cancelled worker returns");
        assert!(matches!(done.outcome, work::Outcome::Matrix(None)));
        assert!(done.diagnostics.is_empty());
        assert!(work.finish().is_empty());
    });
    assert!(rig.files.reads().is_empty());
    assert!(rig.files.writes().is_empty());
    let roots = locked(&rig.roots.opened);
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].name, roots::LOAD_AGENT_MATRIX);
    assert!(roots[0].ended);
}

#[test]
fn agent_matrix_warnings_are_replayed_after_terminal_restoration() {
    let rig = Rig::over(
        MemoryFiles::default()
            .with(
                "/ws/.winter/config.toml",
                b"[[standalone_repository]]\nname = 'ext'\n",
            )
            .with("/ws/ext/winter-ext.toml", b"prefix = 'p'")
            .with("/ws/ext/agents/bad.md", b"not an agent"),
    );
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        press('3'),
        Step::Wait("fable"),
        press('q'),
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    assert!(
        ran.stderr.contains("/ws/ext/agents/bad.md"),
        "{}",
        ran.stderr
    );
    assert!(ran.position("drop") < ran.position("stderr"));
    assert!(rig.files.writes().is_empty());
}

#[test]
fn matrix_gated_open_and_two_refreshes_accept_only_newest_and_record_stale_failure() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const SHARED: &str = "/ws/.winter/config.toml";
    const LOCAL: &str = "/ws/.winter/config.local.toml";
    let mut rig = Rig::new();
    rig.release_file_on_terminal_drop = Some(LOCAL);
    let files = &rig.files;
    files.put(LOCAL, b"");
    let before = AtomicUsize::new(0);
    let count = || {
        files
            .reads()
            .iter()
            .filter(|p| p.as_path() == Path::new(LOCAL))
            .count()
    };
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Do(Box::new(|| {
            files.put(
                SHARED,
                format!("agent_model_overrides = 3\n{CONFIG}").as_bytes(),
            );
            before.store(count(), Ordering::SeqCst);
            files.hold(LOCAL);
        })),
        press('3'),
        Step::Hold(Box::new(|| count() > before.load(Ordering::SeqCst))),
        Step::Do(Box::new(|| {
            files.put(
                SHARED,
                format!("{CONFIG}\n[model_tiers.sonnet]\nclaude = 'OLDVALUE'\n").as_bytes(),
            )
        })),
        press('r'),
        Step::Hold(Box::new(|| count() >= before.load(Ordering::SeqCst) + 2)),
        Step::Do(Box::new(|| {
            files.put(
                SHARED,
                format!("{CONFIG}\n[model_tiers.sonnet]\nclaude = 'NEWVALUE'\n").as_bytes(),
            )
        })),
        press('r'),
        Step::Do(Box::new(|| files.release(LOCAL))),
        Step::Wait("NEWVALUE"),
        Step::Snap,
        Step::Hold(Box::new(|| matrix_processed(3))),
        Step::Snap,
        press('1'),
        press('4'),
        enter(),
        Step::Wait("AgentMatrixScreen.open"),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    for screen in &ran.seen.snaps[..2] {
        assert!(screen.contains("NEWVALUE"), "{screen}");
        assert!(!screen.contains("OLDVALUE"), "{screen}");
        assert!(!screen.contains("config error"), "{screen}");
    }
    assert!(ran.seen.snaps[2].contains("AgentMatrixScreen.open"));
    assert!(rig.files.writes().is_empty());
}

fn popped_matrix_completion(bad: bool) -> Ran {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const SHARED: &str = "/ws/.winter/config.toml";
    const LOCAL: &str = "/ws/.winter/config.local.toml";
    let mut rig = Rig::new();
    rig.release_file_on_terminal_drop = Some(LOCAL);
    rig.files.put(LOCAL, b"");
    let files = &rig.files;
    let baseline = AtomicUsize::new(0);
    let count = || {
        files
            .reads()
            .iter()
            .filter(|p| p.as_path() == Path::new(LOCAL))
            .count()
    };
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Do(Box::new(|| {
            if bad {
                files.put(
                    SHARED,
                    format!("agent_model_overrides = 3\n{CONFIG}").as_bytes(),
                );
            }
            baseline.store(count(), Ordering::SeqCst);
            files.hold(LOCAL);
        })),
        press('3'),
        Step::Hold(Box::new(|| count() > baseline.load(Ordering::SeqCst))),
        press('1'),
        Step::Wait(WORKSPACE),
        press('4'),
        Step::Wait(HISTORY),
        Step::Do(Box::new(|| files.release(LOCAL))),
        Step::Hold(Box::new(|| matrix_processed(1))),
        press('r'),
        if bad { enter() } else { Step::Wait(HISTORY) },
        Step::Wait(if bad {
            "AgentMatrixScreen.open"
        } else {
            HISTORY
        }),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    assert!(files.writes().is_empty());
    ran
}

#[test]
fn a_hidden_matrix_records_its_late_failure_once() {
    let ran = popped_matrix_completion(true);
    let screen = &ran.seen.snaps[0];
    assert_eq!(
        screen
            .lines()
            .filter(|line| line.contains("Location") && line.contains("AgentMatrixScreen.open"))
            .count(),
        1,
        "{screen}"
    );
    assert_eq!(
        screen.matches("Press 4 for Diagnostics").count(),
        1,
        "{screen}"
    );
}

#[test]
fn a_hidden_matrix_accepts_success_without_history_or_notice() {
    let ran = popped_matrix_completion(false);
    let screen = &ran.seen.snaps[0];
    assert!(screen.contains(HISTORY), "{screen}");
    assert!(!screen.contains("AgentMatrixScreen.open"), "{screen}");
    assert!(!screen.contains("config error"), "{screen}");
}

#[test]
fn matrix_late_success_cannot_replace_newer_displayed_tables() {
    const SHARED: &str = "/ws/.winter/config.toml";
    const AGENT: &str = "/ws/ext/agents/a.md";
    let mut rig = Rig::over(
        MemoryFiles::default()
            .with(SHARED, CONFIG.as_bytes())
            .with("/ws/.winter/state.toml", b"[env_index]\nalpha = 1\n")
            .with("/ws/ext/winter-ext.toml", b"prefix = 'p'")
            .with(AGENT, b"---\nname: alpha\ndescription: test\n---\nbody"),
    );
    rig.release_file_on_terminal_drop = Some(AGENT);
    let files = &rig.files;
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Do(Box::new(|| {
            files.put(
                SHARED,
                format!(
                    "{CONFIG}\n[model_tiers.sonnet]\nclaude = 'OLDVALUE'\n[[standalone_repository]]\nname = 'ext'\n"
                )
                .as_bytes(),
            );
            files.hold(AGENT);
        })),
        press('3'),
        Step::Hold(Box::new(|| files.reads().iter().any(|p| p == Path::new(AGENT)))),
        Step::Do(Box::new(|| {
            files.put(
                SHARED,
                format!("{CONFIG}\n[model_tiers.sonnet]\nclaude = 'NEWVALUE'\n").as_bytes(),
            );
        })),
        press('r'),
        Step::Wait("NEWVALUE"),
        Step::Snap,
        Step::Do(Box::new(|| files.release(AGENT))),
        Step::Hold(Box::new(|| matrix_processed(2))),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    for screen in &ran.seen.snaps {
        assert!(screen.contains("NEWVALUE"), "{screen}");
        assert!(!screen.contains("OLDVALUE"), "{screen}");
    }
    assert!(files.writes().is_empty());
}
/// The turns a script waits for the screen before it fails, a millisecond of parking each.
const PATIENCE: usize = 10_000;
/// The longest a thread is held at a gate, or waits for one to be reached, before the test fails.
const GATE_DEADLINE: Duration = Duration::from_secs(10);

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What happened outside the dashboard, in order.
#[derive(Default)]
struct Events {
    /// Input arriving just before the next nonblocking dispatch poll.
    pending_input: Mutex<VecDeque<TerminalEvent>>,
    smaller_viewport: AtomicBool,
    branch_changed: AtomicBool,
    checkout_at_viewport_check: AtomicBool,
    reply_for: Option<fn(&Exchange<'_>) -> Vec<u8>>,
    hold_action: bool,
    noted: Mutex<Vec<String>>,
    started: Mutex<Vec<Program>>,
    /// Every exchange a plugin program was handed, in order.
    exchanged: Mutex<Vec<Sent>>,
    /// Every terminal launch, in order; its request is what the terminal lent.
    launched: Mutex<Vec<Sent>>,
    /// The request of each lend, in order.
    lent: Mutex<Vec<Vec<u8>>>,
    /// The address of the interrupts and the grace of each terminal launch.
    interrupts: Mutex<Vec<(usize, Duration)>>,
}

/// What one exchange was handed.
#[derive(Clone, Debug)]
struct Sent {
    argv: Vec<String>,
    cwd: PathBuf,
    request: String,
    env: Vec<(String, String)>,
    remove: Vec<String>,
}

impl Events {
    fn note(&self, event: &str) {
        locked(&self.noted).push(event.to_owned());
    }

    fn all(&self) -> Vec<String> {
        locked(&self.noted).clone()
    }

    /// Every program a call started, in order.
    fn programs(&self) -> Vec<Program> {
        locked(&self.started).clone()
    }
}

/// What the git of a session does beside answering a clean checkout.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Behaviour {
    #[default]
    Clean,
    /// The status of the environment's checkout fails.
    Broken,
    Panics,
    /// Every call waits until the gate opens, then records that it ended.
    Gated,
    /// As `Gated`, then panics.
    GatedPanic,
    Init,
}

#[derive(Default)]
struct Gate {
    state: Mutex<(usize, bool)>,
    changed: Condvar,
}

impl Gate {
    fn open(&self) {
        locked(&self.state).1 = true;
        self.changed.notify_all();
    }

    fn pass(&self) {
        let mut state = locked(&self.state);
        state.0 += 1;
        self.changed.notify_all();
        self.wait_until(state, |(_, open)| *open, "the gate never opened");
    }

    fn wait_reached(&self) {
        let state = locked(&self.state);
        self.wait_until(
            state,
            |(reached, _)| *reached > 0,
            "the gate was never reached",
        );
    }

    fn wait_until(
        &self,
        state: MutexGuard<'_, (usize, bool)>,
        done: impl Fn(&(usize, bool)) -> bool,
        failure: &str,
    ) {
        let (state, waited) = self
            .changed
            .wait_timeout_while(state, GATE_DEADLINE, |state| !done(state))
            .unwrap_or_else(PoisonError::into_inner);
        drop(state);
        assert!(!waited.timed_out(), "{failure}");
    }
}

struct Git<'r> {
    behaviour: Behaviour,
    gate: &'r Gate,
    events: &'r Events,
    /// What a plugin program's exchange answers, and whether it first waits at the gate.
    answer: crate::programs::Outcome,
    reply: &'static [u8],
    hold_exchange: bool,
    /// Whether every call that runs a program first waits at the gate.
    hold_runs: &'r AtomicBool,
}

fn assert_isolated(call: &Call<'_>) {
    use std::ffi::OsStr;
    assert_eq!(call.stdin, crate::programs::Stdin::Null);
    assert_eq!(
        call.env.last(),
        Some(&(OsStr::new("GIT_TERMINAL_PROMPT"), OsStr::new("0")))
    );
}
impl RunPrograms for Git<'_> {
    fn exchange(&self, exchange: &Exchange<'_>) -> Exchanged {
        let text = |word: &std::ffi::OsStr| word.to_string_lossy().into_owned();
        locked(&self.events.exchanged).push(Sent {
            argv: exchange.args.iter().map(|word| text(word)).collect(),
            cwd: exchange.cwd.to_path_buf(),
            request: String::from_utf8(exchange.request.to_vec()).expect("a JSON request"),
            env: exchange
                .env
                .iter()
                .map(|(name, value)| (text(name), text(value)))
                .collect(),
            remove: exchange.remove.iter().map(|name| text(name)).collect(),
        });
        let mut outcome = self.answer;
        if self.hold_exchange
            || (self.events.hold_action && exchange.args.iter().any(|arg| *arg == "open.sh"))
        {
            self.gate.pass();
            if (exchange.cancel)() {
                self.events.note("exchange cancelled");
                outcome = crate::programs::Outcome::Cancelled;
            }
        }
        Exchanged {
            outcome,
            reply: if outcome == crate::programs::Outcome::Success {
                self.events
                    .reply_for
                    .map_or_else(|| self.reply.to_vec(), |reply| reply(exchange))
            } else {
                Vec::new()
            },
            stdout_bytes: 3,
            stderr_bytes: 5,
        }
    }

    fn terminal(&self, launch: &crate::programs::TerminalLaunch<'_>) -> crate::programs::Outcome {
        let text = |word: &std::ffi::OsStr| word.to_string_lossy().into_owned();
        self.events.note("terminal");
        locked(&self.events.launched).push(Sent {
            argv: launch.args.iter().map(|word| text(word)).collect(),
            cwd: launch.cwd.to_path_buf(),
            request: String::new(),
            env: launch
                .env
                .iter()
                .map(|(name, value)| (text(name), text(value)))
                .collect(),
            remove: launch.remove.iter().map(|name| text(name)).collect(),
        });
        locked(&self.events.interrupts)
            .push((std::ptr::from_ref(launch.interrupts) as usize, launch.grace));
        self.answer
    }

    fn stream(
        &self,
        call: &Call<'_>,
        line: &mut dyn FnMut(&[u8]),
    ) -> Result<Exit, crate::programs::StreamError> {
        assert!(self.behaviour == Behaviour::Init);
        assert_isolated(call);
        assert_eq!(call.args, [std::ffi::OsStr::new("setup")]);
        for _ in 0..200 {
            line(b"setup-output");
        }
        self.gate.pass();
        self.events.note("setup ended");
        Ok(Exit::Code(0))
    }

    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        if self.hold_runs.load(Ordering::SeqCst) {
            self.gate.pass();
        }
        locked(&self.events.started).push(call.program);
        let args: Vec<_> = call
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        match self.behaviour {
            Behaviour::Panics => panic!("boom"),
            Behaviour::Gated | Behaviour::GatedPanic => {
                self.gate.pass();
                self.events.note("git ended");
                if self.behaviour == Behaviour::GatedPanic {
                    panic!("boom");
                }
            }
            Behaviour::Init => {
                assert_isolated(call);
                let clone = args[0] == "clone";
                return Ok(Finished {
                    exit: Exit::Code(if clone { 128 } else { 0 }),
                    stdout: call.cwd.as_os_str().as_encoded_bytes().to_vec(),
                    stderr: if clone {
                        b"bad\x1bclone".to_vec()
                    } else {
                        vec![]
                    },
                });
            }
            Behaviour::Clean | Behaviour::Broken => {}
        }
        let broken = self.behaviour == Behaviour::Broken
            && call.cwd == Path::new("/ws/alpha/api")
            && args.first().is_some_and(|arg| arg == "status");
        let output = match args.first().map(String::as_str) {
            Some("status") if self.events.branch_changed.load(Ordering::SeqCst) => {
                "# branch.oid def\0# branch.head other\0"
            }
            Some("status") => {
                "# branch.oid abc\0# branch.head topic\0# branch.upstream origin/topic\0# branch.ab +0 -0\0"
            }
            Some("rev-list") if args.iter().any(|arg| arg == "--left-right") => "0\t0\n",
            Some("rev-list") => "0\n",
            Some("symbolic-ref") => "refs/heads/main\n",
            Some("config") if args.iter().any(|arg| arg.ends_with(".remote")) => "origin\n",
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

/// One step of a terminal's script.
enum Step<'r> {
    Resize,
    Key(Key),
    /// Waits, without time passing, until the screen holds the text.
    Wait(&'static str),
    /// Holds the next step, without time passing, until the condition holds.
    Hold(Box<dyn Fn() -> bool + Send + 'r>),
    /// Lets the dashboard's clock pass, one wait of the loop at a time.
    Pass(Duration),
    /// Keeps the screen for the test to read.
    Snap,
    Do(Box<dyn FnOnce() + Send + 'r>),
    /// The read of the next event fails.
    Fail,
}

/// How a terminal opens and draws.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Fault {
    #[default]
    None,
    NoTerminal,
    OpenFails,
    /// The first draw fails once a git call waits at the gate.
    DrawFails,
    /// Every reclaim of the terminal fails.
    ReclaimFails,
    /// Every lend of the terminal fails.
    LendFails,
}

/// What the terminal of a session recorded.
#[derive(Default)]
struct Seen {
    screen: String,
    screens: Vec<String>,
    snaps: Vec<String>,
    snap_buffers: Vec<Buffer>,
    timeouts: Vec<Duration>,
    opened: bool,
    /// The cells of each draw, in order.
    drawn: Vec<usize>,
    /// How many draws had been made at each reclaim.
    reclaimed_at: Vec<usize>,
    /// The steps of the script no event was read for.
    unread: usize,
}

struct Opener<'r> {
    host: &'r MemoryHost,
    events: &'r Events,
    gate: &'r Gate,
    release_file: Option<(&'r SessionFiles, &'static str)>,
    fault: Fault,
    script: Mutex<VecDeque<Step<'r>>>,
    seen: Mutex<Seen>,
}

impl OpenTerminal for Opener<'_> {
    fn open(&self) -> Result<Box<dyn Terminal + '_>, OpenError> {
        match self.fault {
            Fault::NoTerminal => return Err(OpenError::NoTerminal),
            Fault::OpenFails => return Err(OpenError::Io(io::Error::other("no raw mode"))),
            Fault::None | Fault::DrawFails | Fault::ReclaimFails | Fault::LendFails => {}
        }
        locked(&self.seen).opened = true;
        self.events.note("open");
        Ok(Box::new(Scripted {
            inner: ScriptedTerminal::new(self.host, SIZE, []),
            opener: self,
            passing: None,
            waited: 0,
        }))
    }
}

/// A [`ScriptedTerminal`] whose events wait on what the screen shows, so that a worker's result is on the screen
/// before the key that follows it, however the threads run.
struct Scripted<'o, 'r> {
    inner: ScriptedTerminal<'o>,
    opener: &'o Opener<'r>,
    passing: Option<Duration>,
    /// The turns the current [`Step::Wait`] or [`Step::Hold`] has not been met.
    waited: usize,
}

impl Drop for Scripted<'_, '_> {
    fn drop(&mut self) {
        self.opener.events.note("drop");
        locked(&self.opener.seen).unread = locked(&self.opener.script).len();
        if let Some((files, path)) = self.opener.release_file {
            files.release(path);
        }
        self.opener.gate.open();
    }
}

fn text(buffer: &Buffer) -> String {
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl Terminal for Scripted<'_, '_> {
    fn size(&self) -> io::Result<Size> {
        if self.opener.events.smaller_viewport.load(Ordering::SeqCst) {
            return Ok(Size { width: 36, ..SIZE });
        }
        self.inner.size()
    }

    fn draw(&mut self, cells: &[(u16, u16, Cell)]) -> io::Result<()> {
        if self.opener.fault == Fault::DrawFails {
            self.opener.gate.wait_reached();
            return Err(io::Error::other("the draw failed"));
        }
        locked(&self.opener.seen).drawn.push(cells.len());
        self.inner.draw(cells)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.opener.events.note("clear");
        self.inner.clear()
    }

    fn set_cursor_visible(&mut self, visible: bool) -> io::Result<()> {
        self.inner.set_cursor_visible(visible)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()?;
        let screen = text(self.inner.frames.last().expect("a flushed frame"));
        let mut seen = locked(&self.opener.seen);
        if seen.screen != screen {
            seen.screens.push(screen.clone());
            seen.screen = screen;
        }
        Ok(())
    }

    fn next_event(&mut self, timeout: Duration) -> io::Result<Option<TerminalEvent>> {
        if timeout.is_zero() {
            // This poll is inside dispatch, after worker preflight and before
            // the UI consumes the permission. No refresh or resize is involved.
            if self
                .opener
                .events
                .checkout_at_viewport_check
                .swap(false, Ordering::SeqCst)
            {
                self.opener
                    .events
                    .branch_changed
                    .store(true, Ordering::SeqCst);
            }
            return Ok(locked(&self.opener.events.pending_input).pop_front());
        }
        locked(&self.opener.seen).timeouts.push(timeout);
        let mut script = locked(&self.opener.script);
        loop {
            let Some(step) = script.pop_front() else {
                return Err(io::Error::other("the script ran out"));
            };
            match step {
                Step::Resize => return Ok(Some(TerminalEvent::Resize)),
                Step::Key(key) => return Ok(Some(TerminalEvent::Key(key))),
                Step::Wait(wanted) => {
                    if !locked(&self.opener.seen).screen.contains(wanted) {
                        let unmet = || format!("the screen never held {wanted:?}");
                        script.push_front(step);
                        return self.park(unmet);
                    }
                    self.waited = 0;
                }
                Step::Hold(ref met) => {
                    if !met() {
                        script.push_front(step);
                        return self.park(|| "the held condition never held".to_owned());
                    }
                    self.waited = 0;
                }
                Step::Pass(left) => {
                    let left = self.passing.unwrap_or(left);
                    if left.is_zero() {
                        self.passing = None;
                        continue;
                    }
                    let wait = left.min(timeout);
                    self.passing = Some(left - wait);
                    script.push_front(step);
                    return self.inner.next_event(wait);
                }
                Step::Snap => {
                    let mut seen = locked(&self.opener.seen);
                    let screen = seen.screen.clone();
                    seen.snaps.push(screen);
                    seen.snap_buffers
                        .push(self.inner.frames.last().expect("a flushed frame").clone());
                }
                Step::Do(action) => action(),
                Step::Fail => return Err(io::Error::other("the read failed")),
            }
        }
    }

    fn lend(&mut self, request: &[u8]) -> io::Result<TerminalLoan> {
        self.opener.events.note("lend");
        locked(&self.opener.events.lent).push(request.to_vec());
        self.inner.lend_fails = self.opener.fault == Fault::LendFails;
        self.inner.lend(request)
    }

    fn reclaim(&mut self) -> io::Result<()> {
        self.opener.events.note("reclaim");
        self.inner.reclaim_fails = self.opener.fault == Fault::ReclaimFails;
        let mut seen = locked(&self.opener.seen);
        let drawn = seen.drawn.len();
        seen.reclaimed_at.push(drawn);
        drop(seen);
        self.inner.reclaim()
    }
}

impl Scripted<'_, '_> {
    /// One turn of a step that is not yet met: parks and lets the loop turn without the clock moving, and fails
    /// with `unmet` when the step has been turned [`PATIENCE`] times.
    fn park(&mut self, unmet: impl FnOnce() -> String) -> io::Result<Option<TerminalEvent>> {
        self.waited += 1;
        if self.waited > PATIENCE {
            return Err(io::Error::other(unmet()));
        }
        thread::park_timeout(Duration::from_millis(1));
        Ok(None)
    }
}

struct Holder<'r>(&'r Events);

impl HoldPanics for Holder<'_> {
    fn hold(&self) {
        self.0.note("hold");
    }

    fn release(&self) {
        self.0.note("release");
    }
}

struct Tracer<'r> {
    events: &'r Events,
    roots: &'r Roots,
}

impl CommandTracer for Tracer<'_> {
    fn command_started(&self, _: &[String], _: TraceLog) {}
    fn set_command_attribute(&self, _: &'static str, _: &str) {}
    fn session_started(&self) {
        self.events.note("session");
    }

    fn operation(
        &self,
        name: &'static str,
        _: &[(&'static str, &str)],
    ) -> Box<dyn OperationSpan + '_> {
        locked(&self.roots.outside).push(name);
        Box::new(Operation {
            record: None,
            context: None,
        })
    }

    fn root(&self, name: &'static str) -> Option<Box<dyn RootSpan + '_>> {
        Some(Box::new(self.roots.open(name)))
    }
}

/// A root span as the session's tracer recorded it.
struct RootRecord {
    name: &'static str,
    opened_on: ThreadId,
    ended: bool,
    /// The names of the operations opened through the tracer of this root.
    operations: Vec<&'static str>,
    /// The attributes given to those operations, as opened or set afterwards, in order.
    attributes: Vec<(&'static str, String)>,
}

/// The root spans of a session, in the order they opened.
#[derive(Default)]
struct Roots {
    opened: Mutex<Vec<RootRecord>>,
    /// The names of the operations opened through the session's tracer, under no root.
    outside: Mutex<Vec<&'static str>>,
    /// The trace context every operation of a root answers as its `child_context`.
    context: Option<(String, Option<String>)>,
    /// The next root of this name reports when the thread that opened it has ended.
    watched: Mutex<Option<(&'static str, mpsc::Sender<()>)>>,
}

/// Reports, as its thread ends, that everything the thread did is done, its `Done` sent.
struct ThreadEnd(mpsc::Sender<()>);

impl Drop for ThreadEnd {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

thread_local! {
    static THREAD_END: RefCell<Option<ThreadEnd>> = const { RefCell::new(None) };
}

impl Roots {
    /// Answers a receiver told when the thread of the next root named `name` has ended.
    fn watch(&self, name: &'static str) -> mpsc::Receiver<()> {
        let (sender, ended) = mpsc::channel();
        *locked(&self.watched) = Some((name, sender));
        ended
    }

    fn open(&self, name: &'static str) -> RecordedRoot<'_> {
        let watched = locked(&self.watched).take_if(|(wanted, _)| *wanted == name);
        if let Some((_, sender)) = watched {
            THREAD_END.set(Some(ThreadEnd(sender)));
        }
        let mut held = locked(&self.opened);
        held.push(RootRecord {
            name,
            opened_on: thread::current().id(),
            ended: false,
            operations: Vec::new(),
            attributes: Vec::new(),
        });
        RecordedRoot {
            at: held.len() - 1,
            roots: self,
        }
    }

    fn ended(&self) -> usize {
        locked(&self.opened)
            .iter()
            .filter(|root| root.ended)
            .count()
    }
}

/// An open root, and the tracer of its work.
struct RecordedRoot<'r> {
    roots: &'r Roots,
    at: usize,
}

impl OperationSpan for RecordedRoot<'_> {
    fn failed(&mut self, _: &'static str) {}
}

impl RootSpan for RecordedRoot<'_> {
    fn tracer(&self) -> &dyn CommandTracer {
        self
    }
}

impl CommandTracer for RecordedRoot<'_> {
    fn command_started(&self, _: &[String], _: TraceLog) {}

    fn operation(
        &self,
        name: &'static str,
        attributes: &[(&'static str, &str)],
    ) -> Box<dyn OperationSpan + '_> {
        let mut opened = locked(&self.roots.opened);
        opened[self.at].operations.push(name);
        opened[self.at].attributes.extend(
            attributes
                .iter()
                .map(|(key, value)| (*key, (*value).to_owned())),
        );
        Box::new(Operation {
            record: Some((self.roots, self.at)),
            context: self.roots.context.clone(),
        })
    }
}

impl Drop for RecordedRoot<'_> {
    fn drop(&mut self) {
        locked(&self.roots.opened)[self.at].ended = true;
    }
}

/// An operation span: it records the attributes set on it under its root, and answers the scripted context.
struct Operation<'r> {
    record: Option<(&'r Roots, usize)>,
    context: Option<(String, Option<String>)>,
}

impl OperationSpan for Operation<'_> {
    fn failed(&mut self, error_type: &'static str) {
        self.set_attribute("error.type", error_type);
    }

    fn set_attribute(&mut self, key: &'static str, value: &str) {
        if let Some((roots, at)) = self.record {
            locked(&roots.opened)[at]
                .attributes
                .push((key, value.to_owned()));
        }
    }

    fn child_context(&self) -> Option<(String, Option<String>)> {
        self.context.clone()
    }
}

/// A stderr handle that records when it is written.
struct Stderr<'r> {
    events: &'r Events,
    written: Vec<u8>,
}

impl Write for Stderr<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !bytes.is_empty() {
            self.events.note("stderr");
        }
        self.written.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The ports of one session.
struct Rig {
    files: SessionFiles,
    host: MemoryHost,
    env: ProcessEnv,
    events: Events,
    roots: Roots,
    gate: Gate,
    interrupts: Interrupts,
    cwd: PathBuf,
    /// The launch home, where personal plugins and grants are found.
    home: Option<PathBuf>,
    source_override: Option<String>,
    behaviour: Behaviour,
    fault: Fault,
    release_file_on_terminal_drop: Option<&'static str>,
    /// What a plugin program's exchange answers; it first waits at the gate when `hold_exchange`.
    answer: crate::programs::Outcome,
    /// What a successful exchange replies.
    reply: &'static [u8],
    hold_exchange: bool,
    /// Whether the programs of calls that run one wait at the gate.
    hold_runs: AtomicBool,
}

/// What a session ended with and left behind.
struct Ran {
    ending: Termination,
    stdout: Vec<u8>,
    stderr: String,
    events: Vec<String>,
    programs: Vec<Program>,
    seen: Seen,
}

impl Ran {
    #[track_caller]
    fn success(&self) {
        assert!(
            matches!(self.ending, Termination::Success),
            "{:?}\n{}",
            self.ending,
            self.seen.screen
        );
    }

    fn message(&self) -> String {
        self.ending.diagnostic().unwrap_or_default()
    }

    fn position(&self, event: &str) -> usize {
        self.events
            .iter()
            .position(|held| held == event)
            .unwrap_or_else(|| panic!("no {event:?} in {:?}", self.events))
    }
}

impl Rig {
    fn new() -> Self {
        Self::over(
            MemoryFiles::default()
                .with("/ws/.winter/config.toml", CONFIG.as_bytes())
                .with("/ws/.winter/state.toml", b"[env_index]\nalpha = 1\n")
                .with("/ws/.git", b"gitdir: /elsewhere\n")
                .with("/ws/projects/api/.git", b"gitdir: /elsewhere\n")
                .with("/ws/alpha/api/.git", b"gitdir: /elsewhere\n"),
        )
    }

    fn over(files: MemoryFiles) -> Self {
        Self {
            files: SessionFiles::over(files),
            host: MemoryHost::default(),
            env: ProcessEnv::from_vars([]),
            events: Events::default(),
            roots: Roots::default(),
            gate: Gate::default(),
            interrupts: Interrupts::new(),
            cwd: PathBuf::from("/ws"),
            home: None,
            source_override: None,
            behaviour: Behaviour::Clean,
            fault: Fault::None,
            release_file_on_terminal_drop: None,
            answer: crate::programs::Outcome::Success,
            reply: REPLY,
            hold_exchange: false,
            hold_runs: AtomicBool::new(false),
        }
    }

    /// Runs the dashboard over `script`.
    fn run<'r>(&'r self, script: Vec<Step<'r>>) -> Ran {
        self.drive(script, super::run)
    }

    fn run_with<'r>(
        &'r self,
        script: Vec<Step<'r>>,
        keys: &mut dyn KeyDispatch,
        first: impl FnOnce(&Session<'_>) -> Box<dyn Screen>,
    ) -> Ran {
        self.drive(script, |cx| run_screens(cx, Some(keys), first))
    }

    fn drive<'r>(
        &'r self,
        script: Vec<Step<'r>>,
        dashboard: impl FnOnce(&mut Context<'_>) -> Termination,
    ) -> Ran {
        PROCESSED.with_borrow_mut(Vec::clear);
        let opener = Opener {
            host: &self.host,
            events: &self.events,
            gate: &self.gate,
            release_file: self
                .release_file_on_terminal_drop
                .map(|path| (&self.files, path)),
            fault: self.fault,
            script: Mutex::new(script.into()),
            seen: Mutex::default(),
        };
        let git = Git {
            behaviour: self.behaviour,
            gate: &self.gate,
            events: &self.events,
            answer: self.answer,
            reply: self.reply,
            hold_exchange: self.hold_exchange,
            hold_runs: &self.hold_runs,
        };
        let holder = Holder(&self.events);
        let tracer = Tracer {
            events: &self.events,
            roots: &self.roots,
        };
        let identity = Identity {
            program: "winter-workspace",
            version: "0.1.0",
        };
        let invoked = Invoked {
            path: vec!["dashboard".to_owned()],
            usage: Usage {
                line: String::new(),
                help_command: String::new(),
            },
        };
        let root = RootOptions {
            source_override: self.source_override.clone(),
        };
        let homes = Homes {
            own: self.home.clone(),
            user: |_| None,
        };
        let mut stdin: &[u8] = &[];
        let mut stdout = Vec::new();
        let mut stderr = Stderr {
            events: &self.events,
            written: Vec::new(),
        };
        let ending = dashboard(&mut Context {
            cwd: &self.cwd,
            env: &self.env,
            identity: &identity,
            stdin: &mut stdin,
            out: &mut stdout,
            err: &mut stderr,
            out_is_terminal: false,
            err_is_terminal: false,
            files: &self.files,
            file_writer: &self.files,
            scratch: &OsFiles,
            log_files: &OsLogFiles,
            programs: &git,
            host: &self.host,
            tracer: &tracer,
            terminal: &opener,
            panics: &holder,
            invoked: &invoked,
            root: &root,
            log: Log {
                threshold: Level::Warning,
                switched: false,
            },
            interrupts: &self.interrupts,
            homes: &homes,
            local_offset: UtcOffset::UTC,
        });
        Ran {
            ending,
            stdout,
            stderr: String::from_utf8(stderr.written).expect("UTF-8 on stderr"),
            events: self.events.all(),
            programs: self.events.programs(),
            seen: opener.seen.into_inner().expect("the record"),
        }
    }
}

fn key(c: char) -> Key {
    Key {
        code: KeyCode::Char(c),
        modifiers: Modifiers::default(),
    }
}

fn ctrl(c: char) -> Key {
    Key {
        code: KeyCode::Char(c),
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
    }
}

fn press<'r>(c: char) -> Step<'r> {
    Step::Key(key(c))
}

fn last_row(screen: &str) -> &str {
    screen.lines().last().unwrap_or_default().trim_end()
}

const CONFIG_PATH: &str = "/ws/.winter/config.toml";
const COLUMNS: &str = "Feature Repositories — repos-as-columns";

fn configured(bindings: &str) -> Rig {
    let rig = Rig::new();
    rig.files.put(
        CONFIG_PATH,
        format!("{CONFIG}[keybindings.bindings]\n{bindings}").as_bytes(),
    );
    rig
}

fn enter<'r>() -> Step<'r> {
    Step::Key(Key {
        code: KeyCode::Enter,
        modifiers: Modifiers::default(),
    })
}

#[test]
fn a_bad_leader_fails_before_the_terminal_opens() {
    let rig = Rig::new();
    rig.files.put(
        CONFIG_PATH,
        format!("{CONFIG}[keybindings]\nleader = '<foo>'").as_bytes(),
    );
    let ran = rig.run(vec![]);
    assert!(matches!(ran.ending, Termination::Config(_)));
    assert_eq!(ran.ending.exit_code(), 1);
    assert!(ran.message().contains("keybindings.leader"));
    assert!(!ran.seen.opened);
}

#[test]
fn only_the_leader_sequence_opens_history_and_it_is_not_native() {
    let rig = configured("'workspace.open_log' = '<leader>l'");
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        press('L'),
        Step::Snap,
        press('\\'),
        Step::Pass(Duration::from_millis(900)),
        press('l'),
        Step::Snap,
        Step::Key(ctrl('c')),
    ]);
    ran.success();
    assert!(ran.seen.snaps[0].contains(WORKSPACE));
    assert!(!last_row(&ran.seen.snaps[0]).contains("Log"));
    assert!(ran.seen.snaps[1].contains(HISTORY));
}

#[test]
fn a_prefix_cycles_only_on_timeout_or_when_the_sequence_breaks() {
    for finish in [Step::Pass(Duration::from_millis(2)), press('c')] {
        let rig = configured("'workspace.cycle_layout' = 'g'\n'workspace.open_log' = 'gl'");
        let ran = rig.run(vec![
            Step::Wait(WORKSPACE),
            press('g'),
            Step::Pass(Duration::from_millis(999)),
            Step::Snap,
            finish,
            Step::Snap,
            Step::Key(ctrl('c')),
        ]);
        ran.success();
        assert!(ran.seen.snaps[0].contains("auto→"));
        assert!(ran.seen.snaps[1].contains(COLUMNS));
        assert!(!ran.seen.screens.iter().any(|s| s.contains(HISTORY)));
    }
}

#[test]
fn the_key_breaking_a_layout_prefix_reaches_the_workspace_key_handler() {
    // The overview has no visible response to c. Observe delivery at the screen port.
    let rig = configured("'workspace.cycle_layout' = 'g'\n'workspace.open_log' = 'gl'");
    let screen = Stub::new(|_, _| Transition::Stay);
    let taken = Arc::clone(&screen.taken);
    let ran = rig.drive(vec![press('g'), press('c'), Step::Key(ctrl('c'))], |cx| {
        run_screens(cx, None, |_| Box::new(screen))
    });
    ran.success();
    assert_eq!(*locked(&taken), [key('c')]);
}

#[test]
fn quit_chords_override_bindings_and_a_held_prefix() {
    for prefix in [false, true] {
        let rig = configured(
            "'app.quit' = 'x'\n'workspace.refresh' = '<C-c>'\n'workspace.open_log' = 'gl'",
        );
        let mut script = vec![Step::Wait(WORKSPACE)];
        if prefix {
            script.push(press('g'));
        }
        script.push(Step::Key(ctrl('c')));
        let ran = rig.run(script);
        ran.success();
        assert_eq!(
            locked(&rig.roots.opened)
                .iter()
                .filter(|root| root.name == roots::REFRESH_WORKSPACE)
                .count(),
            1
        );
        assert!(!ran.seen.screens.iter().any(|s| s.contains(HISTORY)));
    }
    let rig = configured("'app.quit' = 'x'\n'workspace.refresh' = '<C-c>'");
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Key(ctrl('j')),
        press('l'),
        enter(),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    assert!(last_row(&ran.seen.snaps[0]).contains("q Back"));
}

const REPORT_BINDINGS: &str =
    "'workspace.refresh' = '<C-r'\n'nope' = 'y'\n'worktree.refresh' = 'q'";

#[test]
fn reports_are_posted_on_placement_but_never_shown_or_recorded_in_history() {
    let rig = configured(REPORT_BINDINGS);
    let ran = rig.run(vec![
        Step::Snap,
        Step::Wait(WORKSPACE),
        press('r'),
        Step::Hold(Box::new(|| rig.roots.ended() >= 2)),
        Step::Key(ctrl('j')),
        press('l'),
        enter(),
        Step::Snap,
        press('4'),
        Step::Snap,
        press('1'),
        Step::Snap,
        Step::Key(ctrl('c')),
    ]);
    ran.success();
    let snaps = &ran.seen.snaps;
    assert!(
        snaps[0].contains("invalid key spec") && snaps[0].contains("unknown action id"),
        "{}",
        snaps[0]
    );
    assert!(!snaps[0].contains("worktree.refresh"));
    assert!(
        snaps[2].contains(HISTORY) && !snaps[2].contains("keybindings"),
        "{}",
        snaps[2]
    );
    assert!(snaps[1].contains("all bind"), "{}", snaps[1]);
    assert!(last_row(&snaps[1]).contains("q Refresh"));
}

#[test]
fn the_native_collision_is_posted_on_every_worktree_placement() {
    // Refresh wins native q, so exercise repeated placement directly without a Back binding.
    let rig = configured(REPORT_BINDINGS);
    let launch = config_load::load(&rig.files, &rig.cwd).unwrap();
    let mut keys = Keymap::build(&launch.config.keybindings).unwrap();
    let mut notices = Notices::default();
    for now in [Duration::ZERO, Duration::from_secs(9)] {
        assert_eq!(notices.open(now).count(), 0);
        keys.opened(ScreenKind::Worktree, now, &mut notices);
        let posted: Vec<_> = notices.open(now).collect();
        assert_eq!(posted.len(), 1);
        assert!(
            posted[0]
                .text
                .contains("only worktree.refresh takes effect")
        );
    }
}

#[test]
fn returning_to_the_workspace_and_reopening_detail_posts_the_collision_again() {
    // Include q in a sequence so the last single (Back) wins the collision.
    let rig = configured(&format!("{REPORT_BINDINGS}\n'worktree.cursor_left' = 'zq'"));
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Key(ctrl('j')),
        press('l'),
        enter(),
        Step::Snap,
        press('q'),
        Step::Pass(Duration::from_secs(9)),
        Step::Snap,
        enter(),
        Step::Snap,
        Step::Key(ctrl('c')),
    ]);
    ran.success();
    let snaps = &ran.seen.snaps;
    assert!(snaps[0].contains("all bind"));
    assert!(snaps[1].contains(WORKSPACE) && !snaps[1].contains("keybindings"));
    assert!(snaps[2].contains("all bind"));
}

#[test]
fn history_keeps_its_fixed_clear_key_even_after_a_broken_sequence() {
    for broken in [false, true] {
        let mut rig = configured(
            "'history.clear' = 'x'\n'workspace.open_log' = 'g'\n'workspace.refresh' = 'gx'",
        );
        rig.behaviour = Behaviour::Broken;
        let mut script = vec![Step::Wait("git error"), press('g')];
        if !broken {
            script.extend([Step::Pass(Duration::from_secs(1)), press('x'), Step::Snap]);
        }
        script.extend([press('c'), Step::Snap, Step::Key(ctrl('c'))]);
        let ran = rig.run(script);
        ran.success();
        if !broken {
            assert!(last_row(&ran.seen.snaps[0]).contains("c Clear"));
            assert!(!ran.seen.snaps[0].contains(HISTORY));
        }
        assert!(ran.seen.snaps.last().unwrap().contains(HISTORY));
    }
}

#[test]
fn after_a_push_the_breaking_key_uses_the_new_native() {
    let rig = configured(
        "'worktree.open_detail' = 'g'\n'workspace.refresh' = 'gx'\n'worktree.open_log' = 'L'",
    );
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Key(ctrl('j')),
        press('l'),
        press('g'),
        press('L'),
        Step::Snap,
        press('1'),
        Step::Snap,
        Step::Key(ctrl('c')),
    ]);
    ran.success();
    assert!(ran.seen.snaps[0].contains(HISTORY));
    assert!(!ran.seen.snaps[1].contains(HISTORY));
}

#[test]
fn after_a_push_the_second_completed_action_is_dropped() {
    let rig = configured(
        "'workspace.open_log' = 'g'\n'workspace.refresh' = 'gx'\n'workspace.cycle_layout' = 'c'\n'workspace.open_agent_matrix' = 'zc'",
    );
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        press('g'),
        press('c'),
        Step::Snap,
        press('1'),
        Step::Snap,
        Step::Key(ctrl('c')),
    ]);
    ran.success();
    assert!(ran.seen.snaps[0].contains(HISTORY));
    assert!(ran.seen.snaps[1].contains("auto→"));
}

#[test]
fn grid_navigation_precedes_a_native_refresh() {
    let rig = configured("'workspace.refresh' = 'j'");
    rig.files.put(
        "/ws/.winter/state.toml",
        b"[env_index]\nalpha = 1\nbeta = 2\n",
    );
    rig.files.put("/ws/beta/api/.git", b"gitdir: /elsewhere\n");
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        press('t'),
        Step::Key(ctrl('j')),
        press('j'),
        enter(),
        Step::Wait("Branch    "),
        Step::Snap,
        Step::Key(ctrl('c')),
    ]);
    ran.success();
    assert!(
        ran.seen.snaps[0]
            .lines()
            .any(|line| line.contains("Repositories  beta")),
        "{}",
        ran.seen.snaps[0]
    );
    assert_eq!(
        locked(&rig.roots.opened)
            .iter()
            .filter(|r| r.name == roots::REFRESH_WORKSPACE)
            .count(),
        1
    );
}

#[test]
fn refreshing_the_overview_does_not_reload_the_keymap() {
    let rig = configured("'workspace.open_log' = 'x'");
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Do(Box::new(|| {
            rig.files.put(
                CONFIG_PATH,
                format!("{CONFIG}[keybindings.bindings]\n'workspace.open_log' = 'y'\n'nope' = 'z'")
                    .as_bytes(),
            );
        })),
        press('r'),
        Step::Hold(Box::new(|| rig.roots.ended() >= 2)),
        press('y'),
        Step::Snap,
        press('x'),
        Step::Snap,
        Step::Key(ctrl('c')),
    ]);
    ran.success();
    assert!(ran.seen.snaps[0].contains(WORKSPACE));
    assert!(ran.seen.snaps[1].contains(HISTORY));
    assert!(!ran.seen.screens.iter().any(|s| s.contains("keybindings")));
}

#[test]
fn a_configuration_that_does_not_load_ends_as_its_error_before_the_terminal_opens() {
    for (files, cwd) in [
        (
            MemoryFiles::default().with("/ws/.winter/config.toml", b"main_branch = [\n"),
            "/ws",
        ),
        (MemoryFiles::default(), "/nowhere"),
    ] {
        let mut rig = Rig::over(files);
        rig.cwd = PathBuf::from(cwd);

        let ran = rig.run(Vec::new());

        assert!(matches!(ran.ending, Termination::Config(_)), "{cwd}");
        assert_eq!(ran.ending.exit_code(), 1, "{cwd}");
        assert!(!ran.seen.opened, "{cwd}");
        assert_eq!(ran.events, ["session", "release"], "{cwd}");
        assert!(ran.stdout.is_empty() && ran.stderr.is_empty(), "{cwd}");
        assert!(!rig.interrupts.is_deferred(), "{cwd}");
    }
}

#[test]
fn a_terminal_that_does_not_open_ends_as_a_dashboard_error() {
    for (fault, message) in [
        (Fault::NoTerminal, "error: the dashboard needs a terminal"),
        (Fault::OpenFails, "error: terminal: no raw mode"),
    ] {
        let mut rig = Rig::new();
        rig.fault = fault;

        let ran = rig.run(Vec::new());

        assert_eq!(ran.message(), message);
        assert_eq!(ran.ending.exit_code(), 1, "{message}");
        assert_eq!(ran.events, ["session", "hold", "release"], "{message}");
    }
}

#[test]
fn an_interrupt_pending_when_the_terminal_does_not_open_takes_the_place_of_that_ending() {
    let mut rig = Rig::new();
    rig.fault = Fault::NoTerminal;
    rig.interrupts.note();

    let ran = rig.run(Vec::new());

    assert!(matches!(ran.ending, Termination::Interrupted));
}

#[test]
fn l_opens_the_history_screen_q_returns_and_q_quits_with_the_terminal_dropped() {
    let rig = Rig::new();

    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        press('4'),
        Step::Wait(HISTORY),
        press('1'),
        Step::Wait(WORKSPACE),
        press('q'),
    ]);

    ran.success();
    let order: Vec<bool> = ran
        .seen
        .screens
        .iter()
        .filter(|screen| screen.contains(WORKSPACE) || screen.contains(HISTORY))
        .map(|screen| screen.contains(HISTORY))
        .collect();
    let mut kinds = order.clone();
    kinds.dedup();
    assert_eq!(kinds, [false, true, false], "{order:?}");
    assert_eq!(ran.events, ["session", "hold", "open", "drop", "release"]);
}

#[test]
fn each_refresh_of_a_session_runs_under_its_own_root_on_a_worker() {
    let rig = Rig::new();
    let roots = &rig.roots;
    let until_ended = |count: usize| {
        Step::Hold(Box::new(move || {
            locked(&roots.opened)
                .iter()
                .filter(|root| root.ended && root.name == roots::REFRESH_WORKSPACE)
                .count()
                >= count
        }) as Box<_>)
    };

    let ran = rig.run(vec![
        until_ended(1),
        press('r'),
        until_ended(2),
        press('r'),
        until_ended(3),
        press('r'),
        // A start still held at the quit never runs.
        until_ended(4),
        press('q'),
    ]);

    ran.success();
    assert_eq!(*locked(&rig.roots.outside), [""; 0]);
    let roots = locked(&rig.roots.opened);
    let held: Vec<_> = roots
        .iter()
        .filter(|root| root.name == crate::trace::roots::REFRESH_WORKSPACE)
        .collect();
    let names: Vec<_> = held.iter().map(|root| root.name).collect();
    assert_eq!(names, [roots::REFRESH_WORKSPACE; 4]);
    // The git calls of one refresh run in any order.
    let sorted = |root: &RootRecord| {
        let mut operations = root.operations.clone();
        operations.sort_unstable();
        operations
    };
    for root in held.iter() {
        assert_ne!(root.opened_on, thread::current().id());
        assert!(!root.operations.is_empty());
        assert_eq!(sorted(root), sorted(held[0]));
    }
}

#[test]
fn ctrl_c_and_ctrl_q_quit_from_the_history_screen() {
    for chord in ['c', 'q'] {
        let rig = Rig::new();

        let ran = rig.run(vec![
            Step::Wait(WORKSPACE),
            press('4'),
            Step::Wait(HISTORY),
            Step::Key(ctrl(chord)),
        ]);

        ran.success();
    }
}

#[test]
fn an_interrupt_noted_while_the_loop_runs_ends_interrupted_after_the_release() {
    let rig = Rig::new();
    let interrupts = &rig.interrupts;

    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Do(Box::new(move || {
            assert!(interrupts.is_deferred());
            interrupts.note();
        })),
    ]);

    assert!(matches!(ran.ending, Termination::Interrupted));
    assert_eq!(ran.ending.exit_code(), 130);
    assert!(ran.position("drop") < ran.position("release"));
    assert!(!rig.interrupts.is_deferred());
}

#[test]
fn a_task_that_panics_ends_as_the_internal_failure_after_the_terminal_is_dropped() {
    let mut rig = Rig::new();
    rig.behaviour = Behaviour::Panics;

    let ran = rig.run(vec![Step::Wait("a screen that never comes")]);

    let Termination::Internal(error) = &ran.ending else {
        panic!("{:?}", ran.ending);
    };
    assert!(
        matches!(&**error, InternalError::Panic { message, .. } if message.contains("boom")),
        "{error}"
    );
    assert_eq!(ran.ending.exit_code(), 1);
    // The held report is written by the release.
    assert!(ran.position("drop") < ran.position("release"));
}

#[test]
fn a_worker_that_panics_while_the_quit_waits_for_it_ends_as_the_internal_failure() {
    let mut rig = Rig::new();
    rig.behaviour = Behaviour::GatedPanic;
    let gate = &rig.gate;

    let ran = rig.run(vec![
        Step::Do(Box::new(move || gate.wait_reached())),
        press('q'),
    ]);

    assert!(
        matches!(&ran.ending, Termination::Internal(error)
            if matches!(&**error, InternalError::Panic { message, .. } if message.contains("boom"))),
        "{:?}",
        ran.ending
    );
}

#[test]
fn a_draw_that_fails_ends_as_a_terminal_error_once_every_worker_is_joined() {
    let mut rig = Rig::new();
    rig.behaviour = Behaviour::Gated;
    rig.fault = Fault::DrawFails;

    let ran = rig.run(Vec::new());

    assert_eq!(ran.message(), "error: terminal: the draw failed");
    assert_eq!(ran.ending.exit_code(), 1);
    // The gate opens as the terminal drops, so a git call that ends before the release was waited for.
    assert!(ran.position("drop") < ran.position("git ended"));
    assert!(ran.position("git ended") < ran.position("release"));
    assert_eq!(ran.events.last().map(String::as_str), Some("release"));
}

#[test]
fn a_read_of_the_next_event_that_fails_ends_as_a_terminal_error() {
    let rig = Rig::new();

    let ran = rig.run(vec![Step::Fail]);

    assert_eq!(ran.message(), "error: terminal: the read failed");
}

#[test]
fn a_captured_failures_notice_is_drawn_at_the_bottom_right_for_six_seconds() {
    let mut rig = Rig::new();
    rig.behaviour = Behaviour::Broken;

    let ran = rig.run(vec![
        Step::Wait("git error"),
        Step::Snap,
        Step::Pass(Duration::from_millis(5900)),
        Step::Snap,
        Step::Pass(Duration::from_millis(200)),
        Step::Snap,
        press('q'),
    ]);

    ran.success();
    let [first, near, past] = ran.seen.snaps.as_slice() else {
        panic!("{:?}", ran.seen.snaps);
    };
    let rows: Vec<&str> = first.lines().collect();
    let title = rows
        .iter()
        .position(|row| row.contains("git error"))
        .expect("the title");
    let hint = rows
        .iter()
        .position(|row| row.contains("Press 4 for Diagnostics"))
        .expect("the hint");
    assert!(title < hint, "{first}");
    // Above the footer, and ending in the right half of the screen.
    assert_eq!(hint, rows.len() - 2, "{first}");
    let column = rows[title]
        .chars()
        .position(|c| c == '│')
        .expect("the bar of the notice");
    assert!(
        column > 0 && column < usize::from(SIZE.width - 1),
        "{first}"
    );
    assert!(near.contains("git error"), "{near}");
    assert!(!past.contains("git error"), "{past}");
}

#[test]
fn a_newer_notice_is_drawn_below_an_older_one() {
    let host = MemoryHost::default();
    let mut notices = Notices::default();
    for text in ["older", "newer"] {
        let notice = Notice {
            hidden_on: None,
            batch: None,
            severity: Severity::Error,
            title: None,
            text: format!("{text}\u{1b}"),
        };
        notices.notify(host.monotonic(), notice, Duration::from_secs(5));
    }
    let mut terminal =
        ratatui_core::terminal::Terminal::new(ratatui_core::backend::TestBackend::new(40, 12))
            .expect("a terminal");

    terminal
        .draw(|frame| draw_notices(frame, notices.open(host.monotonic())))
        .expect("drawn");

    let screen = text(terminal.backend().buffer());
    let row = |wanted: &str| screen.lines().position(|line| line.contains(wanted));
    assert!(row("older^[") < row("newer^["), "{screen}");
    assert_eq!(row("newer^["), Some(10), "{screen}");
    assert!(screen.lines().nth(10).expect("a row").ends_with("newer^["));
}

/// The rows, trimmed, of a frame of `width` by `height` with one error notice of `text` over it.
fn drawn_notice(width: u16, height: u16, text_of_notice: &str) -> Vec<String> {
    let mut notices = Notices::default();
    let notice = Notice {
        hidden_on: None,
        batch: None,
        severity: Severity::Error,
        title: None,
        text: text_of_notice.to_owned(),
    };
    notices.notify(Duration::ZERO, notice, Duration::from_secs(5));
    let mut terminal = ratatui_core::terminal::Terminal::new(
        ratatui_core::backend::TestBackend::new(width, height),
    )
    .expect("a terminal");
    terminal
        .draw(|frame| draw_notices(frame, notices.open(Duration::ZERO)))
        .expect("drawn");
    text(terminal.backend().buffer())
        .lines()
        .map(|row| row.trim_end().to_owned())
        .collect()
}

#[test]
fn batch_notices_reserve_footer_and_count_only_visible_rows() {
    for (width, height, expected_shown) in [(120, 36, 10), (60, 10, 5), (80, 4, 0)] {
        let batch = super::BatchNotice {
            status: "Failed".into(),
            rows: (0..13)
                .map(|i| format!("repo{i:02}: {}", "a long reason ".repeat(20)))
                .collect(),
            processed: 27,
        };
        let mut notices = Notices::default();
        notices.notify(
            Duration::ZERO,
            Notice {
                hidden_on: None,
                batch: Some(batch),
                severity: Severity::Error,
                title: None,
                text: String::new(),
            },
            Duration::from_secs(5),
        );
        let mut terminal = ratatui_core::terminal::Terminal::new(
            ratatui_core::backend::TestBackend::new(width, height),
        )
        .unwrap();
        terminal
            .draw(|frame| draw_notices(frame, notices.open(Duration::ZERO)))
            .unwrap();
        let screen = text(terminal.backend().buffer());
        if height > 4 {
            assert!(screen.contains("Failed"), "{screen}");
        }
        assert!(
            screen.contains(&format!(
                "27 processed · {} additional exceptions",
                13 - expected_shown
            )),
            "{screen}"
        );
        assert_eq!(screen.matches("repo").count(), expected_shown, "{screen}");
    }
}

#[test]
fn a_long_notice_is_no_wider_than_sixty_columns() {
    let rows = drawn_notice(100, 6, &"x".repeat(80));

    let margin = " ".repeat(40);
    assert_eq!(
        rows[3],
        format!("{margin}│ {}", "x".repeat(58)),
        "{rows:#?}"
    );
    assert_eq!(
        rows[4],
        format!("{margin}│ {}", "x".repeat(22)),
        "{rows:#?}"
    );
}

#[test]
fn a_notice_line_too_wide_for_the_frame_wraps_onto_the_rows_it_needs() {
    let words = ["a", "b", "c"].map(|letter| letter.repeat(20));

    let rows = drawn_notice(30, 6, &words.join(" "));

    let wanted: Vec<String> = words.iter().map(|word| format!("│ {word}")).collect();
    assert_eq!(rows[2..5], wanted, "{rows:#?}");
    assert_eq!(rows[..2], ["", ""], "{rows:#?}");
}

#[test]
fn a_notice_taller_than_the_frame_preserves_the_header_and_leaves_the_footer_row() {
    let rows = drawn_notice(20, 5, "one\ntwo\nthree\nfour\nfive\nsix");

    let shown: Vec<&str> = rows.iter().map(|row| row.trim_start()).collect();
    assert_eq!(shown, ["", "", "│ one", "│ two", ""]);
}

#[test]
fn the_footer_reads_the_natives_of_the_top_screen() {
    let rig = Rig::new();

    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Snap,
        press('4'),
        Step::Wait(HISTORY),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);

    ran.success();
    assert!(last_row(&ran.seen.snaps[0]).starts_with(
        "r Refresh  F Fetch all  I Setup all  P Pull all  M Merge {main}  t Cycle layout  q Quit"
    ));
    assert_eq!(
        last_row(&ran.seen.snaps[1]),
        "q Quit  c Clear  r Refresh  p Plugins"
    );
}

#[test]
fn the_header_reads_the_title_with_the_source_override_when_one_is_given() {
    for (source, header) in [
        (None, "Winter Dashboard"),
        (Some("X".to_owned()), "Winter Dashboard — X"),
    ] {
        let mut rig = Rig::new();
        rig.source_override = source;

        let ran = rig.run(vec![Step::Wait(WORKSPACE), Step::Snap, press('q')]);

        ran.success();
        assert_eq!(
            ran.seen.snaps[0].lines().next().map(str::trim),
            Some(header)
        );
    }
}

#[test]
fn no_wait_of_the_loop_is_longer_than_a_tick() {
    let rig = Rig::new();

    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Pass(Duration::from_millis(250)),
        press('q'),
    ]);

    ran.success();
    assert_eq!(TICK, Duration::from_millis(100));
    assert!(!ran.seen.timeouts.is_empty());
    assert!(ran.seen.timeouts.iter().all(|timeout| *timeout == TICK));
}

/// A screen that starts two pieces of work one after the other, each writing to its diagnostics, after one of the
/// kind whose diagnostics are dropped.
struct Writing {
    id: u64,
    step: u8,
    begun: bool,
}

impl Writing {
    fn start(&self, work: &mut Work<'_, '_>, kind: WorkKind, line: &'static str) {
        work.start(self.id, kind, roots::REFRESH_WORKSPACE, move |_, out| {
            diagnostics::notice(&mut *out.err, line);
            work::Outcome::Test(0)
        });
    }
}

impl Screen for Writing {
    fn id(&self) -> u64 {
        self.id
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
    fn on_done(&mut self, _: Done, _: &mut Session<'_>, work: &mut Work<'_, '_>) -> Transition {
        self.step += 1;
        match self.step {
            1 => self.start(work, WorkKind::Refresh, "first"),
            2 => self.start(work, WorkKind::Detail, "second"),
            _ => return Transition::Quit,
        }
        Transition::Stay
    }
    fn on_tick(&mut self, _: Duration, _: &mut Session<'_>, work: &mut Work<'_, '_>) -> Transition {
        if !std::mem::replace(&mut self.begun, true) {
            self.start(work, WorkKind::Init, "dropped");
        }
        Transition::Stay
    }
    fn own_footer(&self) -> Vec<(Key, String, &'static str)> {
        Vec::new()
    }
}

#[test]
fn a_workers_diagnostics_are_written_to_stderr_after_the_terminal_drops_in_the_order_recorded() {
    let rig = Rig::new();

    let ran = rig.run_with(
        vec![Step::Wait("a screen that never comes")],
        &mut default_test_keymap(),
        |_| {
            Box::new(Writing {
                id: next_screen_id(),
                step: 0,
                begun: false,
            })
        },
    );

    ran.success();
    assert_eq!(ran.stderr, "first\nsecond\n");
    assert!(ran.stdout.is_empty());
    assert!(ran.position("drop") < ran.position("stderr"));
    assert!(ran.position("release") < ran.position("stderr"));
}

/// A dispatch that answers the key `x` with several items, holds a sequence after the key `d`, and records the
/// screens it is told were opened.
#[derive(Default)]
struct Sequences {
    opened: Vec<ScreenKind>,
    held: Option<Duration>,
    due: Vec<Fed>,
}

impl KeyDispatch for Sequences {
    fn feed(&mut self, screen: ScreenKind, pressed: Key, now: Duration) -> Vec<Fed> {
        let item = |c| Fed::Key {
            key: key(c),
            native: default_test_keymap().native(screen, key(c)),
        };
        match pressed.code {
            // Opens the history, goes back with a key it takes, then presses a key and completes an action.
            KeyCode::Char('x') => vec![
                item('4'),
                item('1'),
                // Its native is left for the loop to ask of the screen then on top.
                Fed::Key {
                    key: key('t'),
                    native: None,
                },
                Fed::Action(ActionId("app.quit")),
            ],
            KeyCode::Char('d') => {
                self.held = Some(now + Duration::from_millis(30));
                self.due = vec![Fed::Action(ActionId("workspace.open_log"))];
                Vec::new()
            }
            _ => default_test_keymap().feed(screen, pressed, now),
        }
    }

    fn opened(&mut self, screen: ScreenKind, _: Duration, _: &mut Notices) {
        self.opened.push(screen);
    }

    fn deadline(&self) -> Option<Duration> {
        self.held
    }

    fn fire_due(&mut self, _: ScreenKind, now: Duration) -> Vec<Fed> {
        if self.held.is_some_and(|due| now >= due) {
            self.held = None;
            return std::mem::take(&mut self.due);
        }
        Vec::new()
    }

    fn clear_held(&mut self) {
        self.held = None;
        self.due.clear();
    }

    fn natives(&self, screen: ScreenKind) -> Vec<Native> {
        default_test_keymap().natives(screen)
    }

    fn native(&self, screen: ScreenKind, pressed: Key) -> Option<ActionId> {
        default_test_keymap().native(screen, pressed)
    }
}

#[test]
fn what_follows_a_transition_reaches_the_new_top_screen_and_completed_actions_are_dropped() {
    let rig = Rig::new();
    let mut keys = Sequences::default();

    let ran = rig.run_with(
        vec![
            Step::Wait(WORKSPACE),
            press('x'),
            // Still running: the completed quit was dropped. The layout cycled by the last key.
            Step::Wait("Feature Repositories — repos-as-columns"),
            press('q'),
        ],
        &mut keys,
        |session| Box::new(WorkspaceScreen::new(session)),
    );

    ran.success();
    assert_eq!(keys.opened, [ScreenKind::Workspace, ScreenKind::History]);
}

#[test]
fn a_held_sequence_shortens_the_wait_and_fires_its_action_on_the_top_screen() {
    let rig = Rig::new();
    let mut keys = Sequences::default();

    let ran = rig.run_with(
        vec![
            Step::Wait(WORKSPACE),
            press('d'),
            Step::Pass(Duration::from_millis(30)),
            Step::Wait(HISTORY),
            Step::Key(ctrl('c')),
        ],
        &mut keys,
        |session| Box::new(WorkspaceScreen::new(session)),
    );

    ran.success();
    assert!(
        ran.seen.timeouts.contains(&Duration::from_millis(30)),
        "{:?}",
        ran.seen.timeouts
    );
}

/// A screen that takes every key, noting it, and does on each tick what `tick` says.
struct Stub {
    id: u64,
    begun: bool,
    joined: bool,
    tick: fn(&mut Stub, &mut Work<'_, '_>) -> Transition,
    taken: Arc<Mutex<Vec<Key>>>,
}

impl Stub {
    fn new(tick: fn(&mut Stub, &mut Work<'_, '_>) -> Transition) -> Self {
        Self {
            id: next_screen_id(),
            begun: false,
            joined: false,
            tick,
            taken: Arc::default(),
        }
    }
}

impl Screen for Stub {
    fn id(&self) -> u64 {
        self.id
    }
    fn kind(&self) -> ScreenKind {
        ScreenKind::Workspace
    }
    fn render(&mut self, _: &mut Frame<'_>, _: &Session<'_>) {}
    fn on_action(&mut self, _: ActionId, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
        Transition::Stay
    }
    fn on_key(
        &mut self,
        key: Key,
        _: &mut Session<'_>,
        _: &mut Work<'_, '_>,
    ) -> Option<Transition> {
        locked(&self.taken).push(key);
        Some(Transition::Stay)
    }
    fn takes(&self, _: Key) -> bool {
        true
    }
    fn handles(&self, _: ActionId) -> bool {
        true
    }
    fn on_done(&mut self, _: Done, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
        Transition::Stay
    }
    fn on_tick(&mut self, _: Duration, _: &mut Session<'_>, work: &mut Work<'_, '_>) -> Transition {
        (self.tick)(self, work)
    }
    fn own_footer(&self) -> Vec<(Key, String, &'static str)> {
        Vec::new()
    }
}

/// A dispatch that claims every key, noting it: as an action when `bound`, else as a key with a native for the
/// screen to take.
struct Claiming {
    bound: bool,
    fed: Vec<Key>,
}

impl KeyDispatch for Claiming {
    fn feed(&mut self, _: ScreenKind, pressed: Key, _: Duration) -> Vec<Fed> {
        self.fed.push(pressed);
        let action = ActionId("app.claimed");
        vec![if self.bound {
            Fed::Action(action)
        } else {
            Fed::Key {
                key: pressed,
                native: Some(action),
            }
        }]
    }
    fn opened(&mut self, _: ScreenKind, _: Duration, _: &mut Notices) {}
    fn deadline(&self) -> Option<Duration> {
        None
    }
    fn fire_due(&mut self, _: ScreenKind, _: Duration) -> Vec<Fed> {
        Vec::new()
    }
    fn clear_held(&mut self) {}
    fn natives(&self, _: ScreenKind) -> Vec<Native> {
        Vec::new()
    }
    fn native(&self, _: ScreenKind, _: Key) -> Option<ActionId> {
        None
    }
}

#[test]
fn ctrl_c_and_ctrl_q_quit_before_a_binding_or_the_screen_sees_them() {
    for (chord, bound) in [('c', true), ('c', false), ('q', true), ('q', false)] {
        let rig = Rig::new();
        let mut keys = Claiming {
            bound,
            fed: Vec::new(),
        };
        let screen = Stub::new(|_, _| Transition::Stay);
        let taken = Arc::clone(&screen.taken);

        let ran = rig.run_with(vec![Step::Key(ctrl(chord))], &mut keys, |_| {
            Box::new(screen)
        });

        ran.success();
        assert!(keys.fed.is_empty(), "{chord} {bound}");
        assert!(locked(&taken).is_empty(), "{chord} {bound}");
    }
}

/// Starts `line` as a worker that writes it to its diagnostics.
fn start_writing(work: &mut Work<'_, '_>, screen: u64, kind: WorkKind, line: &'static str) {
    work.start(screen, kind, roots::REFRESH_WORKSPACE, move |_, out| {
        diagnostics::notice(&mut *out.err, line);
        work::Outcome::Test(0)
    });
}

#[test]
fn superseded_work_and_work_of_a_closed_screen_still_have_their_diagnostics_written() {
    let rig = Rig::new();
    let screen = Stub::new(|screen, work| {
        if !std::mem::replace(&mut screen.begun, true) {
            start_writing(work, screen.id, WorkKind::Refresh, "superseded");
            start_writing(work, screen.id, WorkKind::Refresh, "latest");
            let closed = next_screen_id();
            start_writing(work, closed, WorkKind::Detail, "closed");
            start_writing(work, closed, WorkKind::Init, "init");
        } else if screen.joined {
            return Transition::Quit;
        } else {
            // Quitting a turn after the last join lets the loop take what that worker sent.
            screen.joined = work.idle();
        }
        Transition::Stay
    });

    let ran = rig.run_with(
        vec![Step::Wait("a screen that never comes")],
        &mut default_test_keymap(),
        |_| Box::new(screen),
    );

    ran.success();
    let mut written: Vec<&str> = ran.stderr.lines().collect();
    written.sort_unstable();
    assert_eq!(written, ["closed", "latest", "superseded"]);
}

const HOME: &str = "/home/me";

fn escape<'r>() -> Step<'r> {
    Step::Key(Key {
        code: KeyCode::Esc,
        modifiers: Modifiers::default(),
    })
}

fn end<'r>() -> Step<'r> {
    Step::Key(Key {
        code: KeyCode::End,
        modifiers: Modifiers::default(),
    })
}

fn declaration(id: &str, command: &str) -> String {
    format!(
        "version = 1\nid = \"{id}\"\n[[actions]]\nid = \"open\"\ntitle = \"Open {id}\"\nkey = \"o\"\nscopes = [\"workspace\"]\nmode = \"background\"\ncommand = [\"{command}\", \"/marker\"]\n"
    )
}

/// A rig whose history holds a failure, with plugins of every kind the inventory names.
fn plugin_rig() -> Rig {
    let mut rig =
        configured("'workspace.open_log' = 'g'\n'plugin.codediff' = 'x'\n'plugin.nvim.open' = 'n'");
    rig.behaviour = Behaviour::Broken;
    rig.home = Some(PathBuf::from(HOME));
    rig.files.put(
        "/home/me/.config/winter/plugins/nvim/winter-plugin.toml",
        declaration("nvim", "touch").as_bytes(),
    );
    rig.files.put(
        "/ws/.winter/plugins/gitlab/winter-plugin.toml",
        declaration("gitlab", "touch").as_bytes(),
    );
    rig.files.put(
        "/ws/.winter/plugins/gitlab/plugin.py",
        b"raise SystemExit\n",
    );
    rig
}

#[test]
fn p_opens_the_plugin_inventory_and_escape_returns_to_the_same_history() {
    let rig = plugin_rig();
    let ran = rig.run(vec![
        Step::Wait("git error"),
        press('g'),
        Step::Wait("Diagnostics"),
        press('j'),
        Step::Snap,
        press('p'),
        Step::Snap,
        end(),
        Step::Snap,
        escape(),
        Step::Snap,
        press('p'),
        press('q'),
        Step::Snap,
        Step::Key(ctrl('c')),
    ]);
    ran.success();
    let [list, top, bottom, back, again] = ran.seen.snaps.as_slice() else {
        panic!("{:?}", ran.seen.snaps);
    };
    assert!(last_row(list).contains("p Plugins"), "{list}");
    assert!(!list.contains("Plugin Inventory"));
    assert!(top.contains("Plugin Inventory"), "{top}");
    assert!(top.contains("nvim [personal] enabled"), "{top}");
    assert!(
        top.contains("/home/me/.config/winter/plugins/nvim"),
        "{top}"
    );
    assert!(top.contains("winter-workspace context dashboard"), "{top}");
    assert!(top.contains("Action  nvim.open  key o"), "{top}");
    assert!(last_row(top).contains("Esc"), "{top}");
    assert!(!last_row(top).contains("Plugins"), "{top}");
    assert!(bottom.contains("unresolved binding"), "{bottom}");
    assert!(
        bottom.contains("workspace focus on the overview  n  plugin.nvim.open"),
        "{bottom}"
    );
    assert!(bottom.contains("Key conflicts"), "{bottom}");
    assert!(bottom.contains("plugin.codediff = \"x\""), "{bottom}");
    assert!(!bottom.contains("Binding plugin.nvim.open"), "{bottom}");
    assert!(bottom.contains("legacy plugin.py"), "{bottom}");
    assert_eq!(back, list);
    assert!(!again.contains("Plugin Inventory"));
    assert!(again.contains("Diagnostics"));
    for screen in &ran.seen.screens {
        assert!(
            !screen.contains("touch") && !screen.contains("/marker"),
            "{screen}"
        );
    }
}

#[test]
fn the_inventory_says_why_a_workspace_source_is_not_enabled() {
    let rig = plugin_rig();
    let ran = rig.run(vec![
        Step::Wait("git error"),
        press('g'),
        press('p'),
        Step::Wait("gitlab [workspace] not granted"),
        Step::Snap,
        Step::Key(ctrl('c')),
    ]);
    ran.success();
    let screen = &ran.seen.snaps[0];
    assert!(screen.contains("no [[enable]] grant"), "{screen}");
}

#[test]
fn the_inventory_writes_nothing_to_history_and_sanitizes_file_text() {
    let rig = plugin_rig();
    rig.files.put(
        "/ws/.winter/plugins/bad/winter-plugin.toml",
        b"version = 1\nid = \"bad\"\n[bogus\x1b[2J\n",
    );
    rig.files.put(
        CONFIG_PATH,
        format!("{CONFIG}[keybindings.bindings]\n'workspace.open_log' = 'g'\n\"plugin.a\\u001bb\" = 'x'\n").as_bytes(),
    );
    let ran = rig.run(vec![
        Step::Wait("git error"),
        press('g'),
        press('p'),
        end(),
        Step::Snap,
        escape(),
        press('r'),
        Step::Snap,
        Step::Key(ctrl('c')),
    ]);
    ran.success();
    for screen in &ran.seen.screens {
        assert!(!screen.contains('\u{1b}'), "{screen:?}");
    }
    assert!(
        ran.seen.snaps[0].contains("plugin.a^[b"),
        "{}",
        ran.seen.snaps[0]
    );
    assert!(ran.seen.snaps[1].contains("git"), "{}", ran.seen.snaps[1]);
}

#[test]
fn a_plugin_added_after_launch_is_absent_after_refreshes_and_no_program_is_started() {
    let rig = plugin_rig();
    let ran = rig.run(vec![
        Step::Wait("git error"),
        Step::Do(Box::new(|| {
            rig.files.put(
                "/home/me/.config/winter/plugins/later/winter-plugin.toml",
                declaration("later", "touch").as_bytes(),
            );
        })),
        press('r'),
        Step::Pass(Duration::from_secs(31)),
        press('r'),
        press('g'),
        press('r'),
        press('p'),
        Step::Wait("nvim [personal] enabled"),
        Step::Snap,
        end(),
        Step::Snap,
        Step::Key(ctrl('c')),
    ]);
    ran.success();
    for screen in &ran.seen.snaps {
        assert!(!screen.contains("later"), "{screen}");
    }
    assert!(!ran.programs.is_empty());
    assert!(ran.programs.iter().all(|program| *program == Program::Git));
}
