//! The dashboard's scoped workers: what a screen starts, what its worker sends back, and the rules that keep a
//! stale or closed screen from being updated.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, ScopedJoinHandle};
use std::time::Duration;

mod oneshot;

use super::collect::{EnvState, Overview, RefreshFailure, TargetFailure};
use super::detail::RepoDetail;
use super::history::Cause;
use super::{Screen, Session};
use crate::diagnostics::Diagnostics;
use crate::files::{ReadFiles, WriteFiles};
use crate::logging::Log;
use crate::process::Homes;
use crate::process::ProcessEnv;
use crate::programs::RunPrograms;
use crate::services::host::ProviderHost;
use crate::termination::panic_text;
use crate::trace::{CommandTracer, open_root};
pub(super) use oneshot::ReadKey;
use oneshot::{JobId, Policy, Step};

#[cfg(test)]
pub(crate) static NO_HOMES: Homes = Homes {
    own: None,
    user: |_| None,
};

/// Screen id 0, `SESSION`, is no screen's: work started under it belongs to the session.
pub(crate) const SESSION: u64 = 0;

/// The most workers of one screen and kind alive at once: the latest and one cancelled one draining.
const ALIVE: usize = 2;

/// The screen instance and generation a piece of work belongs to. Each screen instance draws a fresh id when it is
/// built; each start of a kind of work on it takes the next generation of that kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Ticket {
    pub screen: u64,
    pub kind: WorkKind,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum WorkKind {
    Refresh,
    Detail,
    Matrix,
    ServiceAction,
    ServiceDiscovery,
    ServiceUsage,
    ServiceLogs,
    DockerStats,
    Init,
    Repository,
    /// A deliberate plugin action's one-shot child, held to its own slot.
    PluginAction,
    /// One chunk of an observer's read series, among the shared read slots.
    Read,
}

impl WorkKind {
    fn mutates(self) -> bool {
        matches!(
            self,
            Self::Repository | Self::Init | Self::ServiceAction | Self::PluginAction
        )
    }
}

/// How often a worker that waits for the loop checks that it was cancelled.
const HANDOFF_POLL: Duration = Duration::from_millis(50);

/// A terminal-mode program that is validated and ready to start: what the worker hands the loop, which alone may
/// lend the terminal.
pub(crate) struct Launch {
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: Vec<(OsString, OsString)>,
    pub remove: Vec<OsString>,
    /// What the program reads from its descriptor 3.
    pub request: Vec<u8>,
}

/// A [`Launch`] with the way back to the worker that waits for how it ended.
pub(crate) struct Handoff {
    pub launch: Launch,
    reply: mpsc::Sender<crate::programs::Outcome>,
}

impl Handoff {
    /// Tells the waiting worker how the program ended. A worker that stopped waiting is not told.
    pub(crate) fn answer(self, outcome: crate::programs::Outcome) {
        let _ = self.reply.send(outcome);
    }
}

/// Hands `launch` to the loop through `ready` and waits for how the program ended. Answers `None` when the worker is
/// cancelled first, or the loop dropped the handoff without starting the program.
pub(crate) fn hand_over(
    ready: &mpsc::Sender<Handoff>,
    launch: Launch,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<crate::programs::Outcome> {
    let (reply, answer) = mpsc::channel();
    ready.send(Handoff { launch, reply }).ok()?;
    loop {
        match answer.recv_timeout(HANDOFF_POLL) {
            Ok(outcome) => return Some(outcome),
            Err(mpsc::RecvTimeoutError::Timeout) if !cancelled() => {}
            Err(_) => return None,
        }
    }
}

/// A finished piece of work: its ticket, what it produced, and what its worker's diagnostics wrote.
pub(crate) struct Done {
    pub ticket: Ticket,
    pub outcome: Outcome,
    pub diagnostics: Vec<u8>,
}

/// One variant per result; each leaf that starts work adds its own.
pub(crate) enum Outcome {
    /// One refresh of the workspace overview.
    Overview(Result<Overview, RefreshFailure>),
    /// One read of an environment and its failed probes.
    Environment(EnvState, Vec<TargetFailure>),
    /// One repository's detail, or why it could not be read.
    RepoDetail {
        repo: String,
        read: Result<RepoDetail, Cause>,
    },
    Init(super::agents::init::InitEnd),
    Repository(super::workspace::operations::Report),
    Standalone(Option<Result<RepoDetail, Cause>>),
    /// A matrix load, or `None` when cancelled before reading.
    Matrix(Option<Result<crate::agent_cells::Tables, crate::termination::ConfigError>>),
    Services(super::services::Update),
    /// How a background plugin action ended.
    PluginAction(Box<super::action::Report>),
    /// What one chunk of an observer's read series said.
    Observed(Box<super::observers::Observed>),
    #[cfg(test)]
    Test(u32),
}

impl Outcome {
    /// A dropped matrix failure remains in history without a notice; other dropped results leave nothing.
    pub(crate) fn dropped(self, session: &mut Session<'_>) {
        match self {
            Outcome::Matrix(Some(Err(error))) => {
                super::history::record(session, super::agents::failure(error))
            }
            Outcome::Matrix(_)
            | Outcome::Services(_)
            | Outcome::PluginAction(_)
            | Outcome::Observed(_) => {}
            Outcome::Init(_)
            | Outcome::Repository(_)
            | Outcome::Overview(_)
            | Outcome::Environment(..)
            | Outcome::RepoDetail { .. }
            | Outcome::Standalone(_) => {}
            #[cfg(test)]
            Outcome::Test(_) => {}
        }
    }
}

/// The ports every worker reaches: those of the invocation's `Context`, which are `Sync`, and the session's tracer.
#[derive(Clone, Copy)]
pub(crate) struct SharedPorts<'env> {
    pub files: &'env dyn ReadFiles,
    pub programs: &'env dyn RunPrograms,
    pub tracer: &'env dyn CommandTracer,
    pub host: &'env dyn ProviderHost,
    /// The invocation's cwd, where every load discovers the workspace root.
    pub start: &'env Path,
    pub env: &'env ProcessEnv,
    pub log: Log,
}

/// The ports a worker reaches. Its `Diagnostics`, handed beside them, is over a buffer of its own with `log`.
#[derive(Clone, Copy)]
pub(crate) struct WorkerPorts<'p> {
    pub files: &'p dyn ReadFiles,
    pub programs: &'p dyn RunPrograms,
    /// The tracer of the worker's root span.
    pub tracer: &'p dyn CommandTracer,
    pub host: &'p dyn ProviderHost,
    /// Whether the dashboard is quitting, or a newer start superseded this worker.
    pub cancelled: &'p (dyn Fn() -> bool + Sync),
    pub start: &'p Path,
    pub env: &'p ProcessEnv,
    pub log: Log,
}

pub(crate) struct MutatingPorts<'p> {
    pub read: WorkerPorts<'p>,
    pub writer: &'p dyn WriteFiles,
    pub homes: &'p Homes,
}

type Key = (u64, WorkKind);

/// A start held until a draining worker of its screen and kind is joined.
type Held<'scope, 'env> = Box<dyn FnOnce(&mut Work<'scope, 'env>) + 'scope>;

/// The scoped workers of the dashboard, on the loop's thread.
pub(crate) struct Work<'scope, 'env> {
    service_refresh_requested: bool,
    scope: &'scope thread::Scope<'scope, 'env>,
    writer: &'env dyn WriteFiles,
    homes: &'env Homes,
    done: mpsc::Sender<Done>,
    /// Where a terminal action's worker hands the loop its program, and where the loop takes it from.
    ready: mpsc::Sender<Handoff>,
    handoffs: mpsc::Receiver<Handoff>,
    /// Set at quit.
    stop: &'env AtomicBool,
    ports: SharedPorts<'env>,
    /// A start waiting for a drain, by screen and kind.
    pending: HashMap<Key, Held<'scope, 'env>>,
    /// The newest generation of each screen and kind, and its cancel flag.
    latest: HashMap<Key, (u64, Arc<AtomicBool>)>,
    /// Tickets whose worker has finished its task and is about to send the `Done`; each worker marks its own, and
    /// the join clears them.
    sent: Arc<Mutex<HashSet<Ticket>>>,
    /// Every worker not yet joined, superseded ones included.
    workers: Vec<(Ticket, ScopedJoinHandle<'scope, ()>)>,
    /// The admission of one-shot children: deliberate actions and read chunks. A job's id is its ticket's generation.
    oneshot: Policy<Held<'scope, 'env>>,
    /// The cancel flag of each one-shot job not yet reaped or dropped.
    flags: HashMap<JobId, Arc<AtomicBool>>,
}

impl<'scope, 'env> Work<'scope, 'env> {
    pub(crate) fn new(
        scope: &'scope thread::Scope<'scope, 'env>,
        writer: &'env dyn WriteFiles,
        homes: &'env Homes,
        done: mpsc::Sender<Done>,
        stop: &'env AtomicBool,
        ports: SharedPorts<'env>,
    ) -> Self {
        let (ready, handoffs) = mpsc::channel();
        Self {
            service_refresh_requested: false,
            scope,
            writer,
            homes,
            done,
            ready,
            handoffs,
            stop,
            ports,
            pending: HashMap::new(),
            latest: HashMap::new(),
            sent: Arc::default(),
            workers: Vec::new(),
            oneshot: Policy::new(),
            flags: HashMap::new(),
        }
    }

    /// Starts `task` on a scoped thread with the next generation of (`screen`, `kind`), records it as the latest,
    /// and sets the cancel flag of the generation it supersedes. On that thread: the root span `root`, the
    /// `WorkerPorts` over its tracer, the task, the root ended, the ticket marked sent, then the `Done` sent.
    ///
    /// With two workers of (`screen`, `kind`) alive the start is held instead, replacing any start held before it,
    /// and runs when [`Work::join`] joins a worker of that kind.
    pub(crate) fn start(
        &mut self,
        screen: u64,
        kind: WorkKind,
        root: &'static str,
        task: impl FnOnce(&WorkerPorts<'_>, &mut Diagnostics<'_>) -> Outcome + Send + 'scope,
    ) {
        let key = (screen, kind);
        let (generation, cancel) = self.supersede(key);
        let ticket = Ticket {
            screen,
            kind,
            generation,
        };
        if self.alive(key) >= ALIVE {
            self.pending.insert(
                key,
                Box::new(move |work| work.launch(ticket, cancel, root, task)),
            );
        } else {
            self.launch(ticket, cancel, root, task);
        }
    }

    /// The sender of a terminal action's worker.
    pub(super) fn ready(&self) -> mpsc::Sender<Handoff> {
        self.ready.clone()
    }

    /// The next program a worker handed over, without waiting.
    pub(super) fn take_handoff(&mut self) -> Option<Handoff> {
        self.handoffs.try_recv().ok()
    }

    /// The program port of the session.
    pub(super) fn programs(&self) -> &'env dyn RunPrograms {
        self.ports.programs
    }

    /// The event loop admits one mutation across all tabs, including held and draining workers.
    pub(super) fn mutation_running(&self) -> bool {
        self.workers.iter().any(|(ticket, _)| ticket.kind.mutates())
            || self.pending.keys().any(|(_, kind)| kind.mutates())
    }

    pub(super) fn request_service_refresh(&mut self) {
        self.service_refresh_requested = true;
    }

    pub(super) fn take_service_refresh_request(&mut self) -> bool {
        std::mem::take(&mut self.service_refresh_requested)
    }

    /// Explicit repository and reconciliation actions may hand a worker the write side.
    pub(crate) fn start_mutating(
        &mut self,
        screen: u64,
        kind: WorkKind,
        root: &'static str,
        task: impl FnOnce(&MutatingPorts<'_>, &mut Diagnostics<'_>) -> Outcome + Send + 'scope,
    ) {
        let (writer, homes) = (self.writer, self.homes);
        self.start(screen, kind, root, move |read, diagnostics| {
            task(
                &MutatingPorts {
                    read: *read,
                    writer,
                    homes,
                },
                diagnostics,
            )
        });
    }

    /// Whether no worker is left to join and no start is held.
    #[cfg(test)]
    pub(crate) fn idle(&self) -> bool {
        self.workers.is_empty() && self.pending.is_empty()
    }

    pub(super) fn linux(&self) -> bool {
        self.ports.host.os() == "linux"
    }

    /// Long-lived observers must drain completely before their replacement starts.
    pub(super) fn vacant(&self, screen: u64, kind: WorkKind) -> bool {
        self.alive((screen, kind)) == 0 && !self.pending.contains_key(&(screen, kind))
    }

    pub(super) fn cancel(&mut self, screen: u64, kind: WorkKind) {
        let key = (screen, kind);
        self.pending.remove(&key);
        if let Some((_, flag)) = self.latest.get(&key) {
            flag.store(true, Ordering::SeqCst);
        }
    }

    /// Whether the latest work of (`screen`, `kind`) has not yet sent its `Done`.
    pub(crate) fn running(&self, screen: u64, kind: WorkKind) -> bool {
        let key = (screen, kind);
        if self.pending.contains_key(&key) {
            return true;
        }
        let Some((generation, _)) = self.latest.get(&key) else {
            return false;
        };
        let ticket = Ticket {
            screen,
            kind,
            generation: *generation,
        };
        let sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
        self.workers.iter().any(|(held, _)| *held == ticket) && !sent.contains(&ticket)
    }

    /// True when `ticket` is still the latest of its screen and kind, and its screen is on `stack` or is `SESSION`.
    pub(crate) fn accepts(&self, ticket: &Ticket, stack: &[Box<dyn Screen>]) -> bool {
        let latest = if ticket.kind == WorkKind::Read {
            self.oneshot.current(ticket.generation)
        } else {
            self.latest
                .get(&(ticket.screen, ticket.kind))
                .is_some_and(|(generation, _)| *generation == ticket.generation)
        };
        latest
            && (ticket.screen == SESSION || stack.iter().any(|screen| screen.id() == ticket.screen))
    }

    /// Joins every worker whose thread has finished, superseded ones included, then runs each held start whose
    /// screen and kind is below its bound. Answers the text of each panic found, in the order the workers started.
    /// It reaps panics and never catches them.
    pub(crate) fn join(&mut self) -> Vec<String> {
        let (finished, running): (Vec<_>, Vec<_>) = std::mem::take(&mut self.workers)
            .into_iter()
            .partition(|(_, handle)| handle.is_finished());
        self.workers = running;
        let mut panics = Vec::new();
        for (ticket, handle) in finished {
            if let Err(payload) = handle.join() {
                panics.push(panic_text(payload.as_ref()).to_owned());
            }
            self.sent
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&ticket);
            if matches!(ticket.kind, WorkKind::PluginAction | WorkKind::Read) {
                self.flags.remove(&ticket.generation);
                let step = self.oneshot.release(ticket.generation);
                self.apply(step);
            }
        }
        let ready: Vec<Key> = self
            .pending
            .keys()
            .copied()
            .filter(|key| self.alive(*key) < ALIVE)
            .collect();
        for key in ready {
            if let Some(start) = self.pending.remove(&key) {
                start(self);
            }
        }
        panics
    }

    /// A received `Done` precedes thread exit; wait until that particular worker has actually been reaped.
    #[cfg(test)]
    pub(crate) fn join_received(&mut self, ticket: Ticket) {
        while self.workers.iter().any(|(held, _)| *held == ticket) {
            assert!(self.join().is_empty(), "worker panicked");
            thread::yield_now();
        }
    }

    /// Cancels every one-shot child, then waits for every worker, superseded ones included, and answers the text of
    /// each panic, in the order the workers started. A start still held never runs.
    pub(crate) fn finish(mut self) -> Vec<String> {
        let step = self.oneshot.shut();
        self.apply(step);
        self.workers
            .into_iter()
            .filter_map(|(_, handle)| handle.join().err())
            .map(|payload| panic_text(payload.as_ref()).to_owned())
            .collect()
    }

    /// Starts a deliberate action, which has a slot of its own however many reads run. Answers false, starting
    /// nothing, when an action already holds it. The ticket is of `SESSION`, so its `Done` is accepted after the
    /// screen that asked has popped.
    pub(crate) fn start_action(
        &mut self,
        root: &'static str,
        task: impl FnOnce(&WorkerPorts<'_>, &mut Diagnostics<'_>) -> Outcome + Send + 'scope,
    ) -> bool {
        let job = self.oneshot.reserve();
        if !self.oneshot.take_action(job) {
            return false;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.flags.insert(job, Arc::clone(&cancel));
        let key = (SESSION, WorkKind::PluginAction);
        self.latest.insert(key, (job, Arc::clone(&cancel)));
        let ticket = Ticket {
            screen: SESSION,
            kind: WorkKind::PluginAction,
            generation: job,
        };
        self.launch(ticket, cancel, root, task);
        true
    }

    /// Replace series: submits `key`'s next read chunk, dropping the series' pending chunks and cancelling its
    /// in-flight one; no other key is touched.
    pub(crate) fn replace_series(
        &mut self,
        key: ReadKey,
        root: &'static str,
        task: impl FnOnce(&WorkerPorts<'_>, &mut Diagnostics<'_>) -> Outcome + Send + 'scope,
    ) {
        let (job, held) = self.read_chunk(key, root, task);
        let step = self.oneshot.replace_series(key, job, held);
        self.apply(step);
    }

    /// Continue series: submits `key`'s next read chunk at the back, after its slot is released; it supersedes
    /// nothing.
    pub(crate) fn continue_series(
        &mut self,
        key: ReadKey,
        root: &'static str,
        task: impl FnOnce(&WorkerPorts<'_>, &mut Diagnostics<'_>) -> Outcome + Send + 'scope,
    ) {
        let (job, held) = self.read_chunk(key, root, task);
        let step = self.oneshot.continue_series(key, job, held);
        self.apply(step);
    }

    /// Revoke series: cancels `key`'s in-flight chunk and drops its waiting ones, submitting nothing.
    pub(crate) fn revoke_series(&mut self, key: ReadKey) {
        let step = self.oneshot.revoke(key);
        self.apply(step);
    }

    /// Forgets the read `ticket` once its `Done` has been judged.
    pub(crate) fn consumed(&mut self, ticket: &Ticket) {
        if ticket.kind == WorkKind::Read {
            self.oneshot.consume(ticket.generation);
        }
    }

    /// A read chunk's job id, with its cancel flag recorded, and the start the policy holds until it admits it.
    fn read_chunk(
        &mut self,
        key: ReadKey,
        root: &'static str,
        task: impl FnOnce(&WorkerPorts<'_>, &mut Diagnostics<'_>) -> Outcome + Send + 'scope,
    ) -> (JobId, Held<'scope, 'env>) {
        let job = self.oneshot.reserve();
        let cancel = Arc::new(AtomicBool::new(false));
        self.flags.insert(job, Arc::clone(&cancel));
        let ticket = Ticket {
            screen: key.screen,
            kind: WorkKind::Read,
            generation: job,
        };
        (
            job,
            Box::new(move |work| work.launch(ticket, cancel, root, task)),
        )
    }

    /// Carries out what the policy decided: cancels, forgets what never started, and starts what was admitted.
    fn apply(&mut self, step: Step<Held<'scope, 'env>>) {
        for job in step.cancel {
            if let Some(flag) = self.flags.get(&job) {
                flag.store(true, Ordering::SeqCst);
            }
        }
        for job in step.dropped {
            self.flags.remove(&job);
        }
        for (_, start) in step.start {
            start(self);
        }
    }

    /// Takes the next generation of `key`, cancelling the one it supersedes.
    fn supersede(&mut self, key: Key) -> (u64, Arc<AtomicBool>) {
        let cancel = Arc::new(AtomicBool::new(false));
        let generation = match self.latest.insert(key, (0, Arc::clone(&cancel))) {
            Some((previous, flag)) => {
                flag.store(true, Ordering::SeqCst);
                previous + 1
            }
            None => 1,
        };
        self.latest.insert(key, (generation, Arc::clone(&cancel)));
        (generation, cancel)
    }

    /// The workers of `key` not yet joined.
    fn alive(&self, key: Key) -> usize {
        self.workers
            .iter()
            .filter(|(ticket, _)| (ticket.screen, ticket.kind) == key)
            .count()
    }

    fn launch(
        &mut self,
        ticket: Ticket,
        cancel: Arc<AtomicBool>,
        root: &'static str,
        task: impl FnOnce(&WorkerPorts<'_>, &mut Diagnostics<'_>) -> Outcome + Send + 'scope,
    ) {
        let run = Run {
            shared: self.ports,
            stop: self.stop,
            cancel,
            ticket,
            root,
            sent: Arc::clone(&self.sent),
            done: self.done.clone(),
        };
        let handle = self.scope.spawn(move || run.run(task));
        self.workers.push((ticket, handle));
    }
}

/// What a worker thread holds besides its task.
struct Run<'env> {
    shared: SharedPorts<'env>,
    stop: &'env AtomicBool,
    cancel: Arc<AtomicBool>,
    ticket: Ticket,
    root: &'static str,
    sent: Arc<Mutex<HashSet<Ticket>>>,
    done: mpsc::Sender<Done>,
}

impl Run<'_> {
    /// The body of a worker thread: the root span, the task over its ports, the root ended, the ticket marked
    /// sent, then the `Done` sent.
    fn run(self, task: impl FnOnce(&WorkerPorts<'_>, &mut Diagnostics<'_>) -> Outcome) {
        let shared = self.shared;
        let span = open_root(shared.tracer, self.root);
        let mut diagnostics = Vec::new();
        let outcome = {
            let cancelled =
                || self.stop.load(Ordering::SeqCst) || self.cancel.load(Ordering::SeqCst);
            let ports = WorkerPorts {
                files: shared.files,
                programs: shared.programs,
                tracer: span.tracer(),
                host: shared.host,
                cancelled: &cancelled,
                start: shared.start,
                env: shared.env,
                log: shared.log,
            };
            let mut writer = Diagnostics {
                err: &mut diagnostics,
                log: shared.log,
            };
            task(&ports, &mut writer)
        };
        drop(span);
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(self.ticket);
        // A closed receiver is a dashboard that has quit: nothing is left to tell.
        let _ = self.done.send(Done {
            ticket: self.ticket,
            outcome,
            diagnostics,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use ratatui_core::terminal::Frame;

    use super::*;
    use crate::dashboard::keys::ActionId;
    use crate::dashboard::terminal::Key;
    use crate::dashboard::{ScreenKind, Transition};
    use crate::files::MemoryFiles;
    use crate::logging::Level;
    use crate::programs::{Call, Finished};
    use crate::services::host::MemoryHost;
    use crate::trace::{NoTrace, OperationSpan, RootSpan, TraceLog, roots};

    struct TestScreen(u64);

    impl Screen for TestScreen {
        fn id(&self) -> u64 {
            self.0
        }
        fn kind(&self) -> ScreenKind {
            ScreenKind::Workspace
        }
        fn render(&mut self, _: &mut Frame<'_>, _: &Session<'_>) {}
        fn on_action(
            &mut self,
            _: ActionId,
            _: &mut Session<'_>,
            _: &mut Work<'_, '_>,
        ) -> Transition {
            Transition::Stay
        }
        fn on_key(
            &mut self,
            _: Key,
            _: &mut Session<'_>,
            _: &mut Work<'_, '_>,
        ) -> Option<Transition> {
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
        fn on_tick(
            &mut self,
            _: Duration,
            _: &mut Session<'_>,
            _: &mut Work<'_, '_>,
        ) -> Transition {
            Transition::Stay
        }
        fn own_footer(&self) -> Vec<(Key, String, &'static str)> {
            Vec::new()
        }
    }

    struct NoPrograms;

    impl RunPrograms for NoPrograms {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            Err(io::Error::other("no programs"))
        }
    }

    struct Fixture<T: CommandTracer> {
        files: MemoryFiles,
        programs: NoPrograms,
        host: MemoryHost,
        env: ProcessEnv,
        tracer: T,
    }

    impl<T: CommandTracer> Fixture<T> {
        fn over(tracer: T) -> Self {
            Self {
                files: MemoryFiles::default(),
                programs: NoPrograms,
                host: MemoryHost::default(),
                env: ProcessEnv::from_vars([]),
                tracer,
            }
        }

        fn shared(&self) -> SharedPorts<'_> {
            SharedPorts {
                files: &self.files,
                programs: &self.programs,
                tracer: &self.tracer,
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

    type Gate = mpsc::Sender<()>;

    /// A task that waits for its gate (or the gate's drop), then answers `Test(n * 10 + 1)` when it was cancelled
    /// by then, `Test(n * 10)` otherwise.
    fn gated(
        n: u32,
    ) -> (
        Gate,
        impl FnOnce(&WorkerPorts<'_>, &mut Diagnostics<'_>) -> Outcome + Send + use<>,
    ) {
        let (open, wait) = mpsc::channel::<()>();
        (open, move |ports, _| {
            let _ = wait.recv();
            Outcome::Test(n * 10 + u32::from((ports.cancelled)()))
        })
    }

    fn value(done: &Done) -> u32 {
        match done.outcome {
            Outcome::Test(n) => n,
            Outcome::Init(_)
            | Outcome::Overview(_)
            | Outcome::Environment(..)
            | Outcome::RepoDetail { .. }
            | Outcome::Standalone(_)
            | Outcome::Matrix(_)
            | Outcome::Repository(_)
            | Outcome::PluginAction(_)
            | Outcome::Observed(_)
            | Outcome::Services(_) => 0,
        }
    }

    fn stack_of(ids: &[u64]) -> Vec<Box<dyn Screen>> {
        ids.iter()
            .map(|id| Box::new(TestScreen(*id)) as Box<dyn Screen>)
            .collect()
    }

    /// Joins until nothing is left to join, yielding while a finished thread is not yet seen as finished.
    fn join_all(work: &mut Work<'_, '_>) -> Vec<String> {
        let mut panics = Vec::new();
        while !work.workers.is_empty() {
            panics.extend(work.join());
            thread::yield_now();
        }
        panics
    }

    fn ticket(screen: u64, kind: WorkKind, generation: u64) -> Ticket {
        Ticket {
            screen,
            kind,
            generation,
        }
    }

    /// Submits a first chunk of `key` and reaps its worker before its `Done` is received.
    fn reaped_chunk(work: &mut Work<'_, '_>, done: &mpsc::Receiver<Done>, key: ReadKey) -> Done {
        work.replace_series(key, roots::PLUGIN_OBSERVATION, |_, _| Outcome::Test(1));
        assert!(join_all(work).is_empty());
        done.recv().expect("the done")
    }

    #[test]
    fn a_reaped_chunk_is_accepted_and_continues_unless_its_series_was_revoked() {
        let fixture = Fixture::over(NoTrace);
        let stop = AtomicBool::new(false);
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (sender, done) = mpsc::channel();
            let mut work = Work::new(scope, &writer, &NO_HOMES, sender, &stop, fixture.shared());
            let stack = stack_of(&[7]);
            let key = ReadKey {
                screen: 7,
                owner: 0,
                observer: 0,
            };

            let first = reaped_chunk(&mut work, &done, key);
            assert!(work.accepts(&first.ticket, &stack));
            work.consumed(&first.ticket);
            work.continue_series(key, roots::PLUGIN_OBSERVATION, |_, _| Outcome::Test(2));
            assert_eq!(value(&done.recv().expect("the continuation")), 2);
            assert!(join_all(&mut work).is_empty());

            let revoked = reaped_chunk(&mut work, &done, key);
            work.revoke_series(key);
            assert!(!work.accepts(&revoked.ticket, &stack));
        });
    }

    #[test]
    fn a_newer_start_cancels_the_older_and_accepts_drops_the_older_done() {
        let fixture = Fixture::over(NoTrace);
        let stop = AtomicBool::new(false);
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (sender, done) = mpsc::channel();
            let mut work = Work::new(scope, &writer, &NO_HOMES, sender, &stop, fixture.shared());
            let stack = stack_of(&[7]);
            let (first_gate, first) = gated(1);
            let (second_gate, second) = gated(2);
            work.start(7, WorkKind::Refresh, roots::REFRESH_WORKSPACE, first);
            work.start(7, WorkKind::Refresh, roots::REFRESH_WORKSPACE, second);
            first_gate.send(()).expect("the first task waits");
            second_gate.send(()).expect("the second task waits");
            let mut dones: Vec<Done> = (0..2).map(|_| done.recv().expect("a done")).collect();
            dones.sort_by_key(|done| done.ticket.generation);
            assert_eq!(value(&dones[0]), 11, "the first saw its cancel flag set");
            assert_eq!(value(&dones[1]), 20, "the second was never cancelled");
            assert!(!work.accepts(&dones[0].ticket, &stack));
            assert!(work.accepts(&dones[1].ticket, &stack));
            assert!(join_all(&mut work).is_empty());
        });
    }

    #[test]
    fn accepts_refuses_a_screen_off_the_stack_and_takes_the_session() {
        let fixture = Fixture::over(NoTrace);
        let stop = AtomicBool::new(false);
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (sender, done) = mpsc::channel();
            let mut work = Work::new(scope, &writer, &NO_HOMES, sender, &stop, fixture.shared());
            let stack = stack_of(&[3, 7]);
            for (screen, kind) in [
                (9, WorkKind::Refresh),
                (SESSION, WorkKind::Init),
                (7, WorkKind::Detail),
            ] {
                let (gate, task) = gated(0);
                work.start(screen, kind, roots::SETUP, task);
                gate.send(()).expect("the task waits");
            }
            let tickets: Vec<Ticket> = (0..3)
                .map(|_| done.recv().expect("a done").ticket)
                .collect();
            for ticket in tickets {
                assert_eq!(
                    work.accepts(&ticket, &stack),
                    ticket.screen != 9,
                    "{ticket:?}"
                );
            }
            assert!(join_all(&mut work).is_empty());
        });
    }

    #[test]
    fn running_holds_from_the_start_until_the_latest_done_is_sent() {
        let fixture = Fixture::over(NoTrace);
        let stop = AtomicBool::new(false);
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (sender, done) = mpsc::channel();
            let mut work = Work::new(scope, &writer, &NO_HOMES, sender, &stop, fixture.shared());
            assert!(!work.running(7, WorkKind::Refresh));
            let (gate, task) = gated(0);
            work.start(7, WorkKind::Refresh, roots::REFRESH_WORKSPACE, task);
            assert!(work.running(7, WorkKind::Refresh));
            assert!(!work.running(7, WorkKind::Detail));
            assert!(!work.running(8, WorkKind::Refresh));
            gate.send(()).expect("the task waits");
            done.recv().expect("a done");
            assert!(!work.running(7, WorkKind::Refresh));
            assert!(join_all(&mut work).is_empty());
        });
    }

    #[test]
    fn a_third_start_is_held_a_fourth_replaces_it_and_the_join_runs_it() {
        let fixture = Fixture::over(NoTrace);
        let stop = AtomicBool::new(false);
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (sender, done) = mpsc::channel();
            let mut work = Work::new(scope, &writer, &NO_HOMES, sender, &stop, fixture.shared());
            let stack = stack_of(&[7]);
            let (ran, ran_ids) = mpsc::channel::<u32>();
            let key = (7, WorkKind::Refresh);
            let (first_gate, first) = gated(1);
            let (second_gate, second) = gated(2);
            work.start(7, WorkKind::Refresh, roots::REFRESH_WORKSPACE, first);
            work.start(7, WorkKind::Refresh, roots::REFRESH_WORKSPACE, second);
            assert_eq!(work.workers.len(), 2);

            for id in [3, 4] {
                let ran = ran.clone();
                work.start(
                    7,
                    WorkKind::Refresh,
                    roots::REFRESH_WORKSPACE,
                    move |_, _| {
                        ran.send(id).expect("the test listens");
                        Outcome::Test(id)
                    },
                );
                assert_eq!(work.workers.len(), 2, "no third worker starts");
                assert_eq!(work.pending.len(), 1, "one start is held");
                assert!(work.running(7, WorkKind::Refresh));
            }
            assert_eq!(work.latest[&key].0, 4);
            assert!(!work.accepts(&ticket(7, WorkKind::Refresh, 3), &stack));
            assert!(work.accepts(&ticket(7, WorkKind::Refresh, 4), &stack));
            assert!(ran_ids.try_recv().is_err(), "the held start has not run");

            first_gate.send(()).expect("the first task waits");
            let drained = done.recv().expect("the draining done");
            assert_eq!(drained.ticket.generation, 1);
            while !work.pending.is_empty() {
                assert!(work.join().is_empty());
                thread::yield_now();
            }
            assert_eq!(work.workers.len(), 2, "the second and the held start");
            assert_eq!(ran_ids.recv().expect("the fourth ran"), 4);

            second_gate.send(()).expect("the second task waits");
            let mut finished: Vec<u32> = (0..2)
                .map(|_| value(&done.recv().expect("a done")))
                .collect();
            finished.sort_unstable();
            assert_eq!(finished, [4, 21], "the second saw the cancel of the third");
            assert!(ran_ids.try_recv().is_err(), "the replaced start never ran");
            assert!(join_all(&mut work).is_empty());
            assert!(!work.running(7, WorkKind::Refresh));
        });
    }

    #[test]
    fn a_panic_is_found_at_the_join_with_its_text_superseded_or_not() {
        let fixture = Fixture::over(NoTrace);
        let stop = AtomicBool::new(false);
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (sender, done) = mpsc::channel();
            let mut work = Work::new(scope, &writer, &NO_HOMES, sender, &stop, fixture.shared());
            let (first_gate, first) = {
                let (open, wait) = mpsc::channel::<()>();
                (
                    open,
                    move |_: &WorkerPorts<'_>, _: &mut Diagnostics<'_>| -> Outcome {
                        let _ = wait.recv();
                        panic!("the superseded one broke")
                    },
                )
            };
            let (second_gate, second) = {
                let (open, wait) = mpsc::channel::<()>();
                (
                    open,
                    move |_: &WorkerPorts<'_>, _: &mut Diagnostics<'_>| -> Outcome {
                        let _ = wait.recv();
                        panic!("{} broke", "the latest one")
                    },
                )
            };
            let (calm_gate, calm) = gated(5);
            work.start(7, WorkKind::Refresh, roots::REFRESH_WORKSPACE, first);
            work.start(7, WorkKind::Refresh, roots::REFRESH_WORKSPACE, second);
            work.start(8, WorkKind::Refresh, roots::REFRESH_WORKSPACE, calm);
            first_gate.send(()).expect("the first task waits");
            second_gate.send(()).expect("the second task waits");
            calm_gate.send(()).expect("the calm task waits");
            let mut panics = join_all(&mut work);
            panics.sort();
            assert_eq!(panics, ["the latest one broke", "the superseded one broke"]);
            assert_eq!(value(&done.recv().expect("the calm done")), 50);
            assert!(done.try_recv().is_err(), "a panicking task sends no done");
            assert!(!work.running(7, WorkKind::Refresh));
        });
    }

    #[test]
    fn stop_turns_every_workers_cancelled_true() {
        let fixture = Fixture::over(NoTrace);
        let stop = AtomicBool::new(false);
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (sender, done) = mpsc::channel();
            let mut work = Work::new(scope, &writer, &NO_HOMES, sender, &stop, fixture.shared());
            let (first_gate, first) = gated(1);
            let (second_gate, second) = gated(2);
            work.start(7, WorkKind::Refresh, roots::REFRESH_WORKSPACE, first);
            work.start(8, WorkKind::Detail, roots::LOAD_REPO_DETAIL, second);
            stop.store(true, Ordering::SeqCst);
            first_gate.send(()).expect("the first task waits");
            second_gate.send(()).expect("the second task waits");
            let mut finished: Vec<u32> = (0..2)
                .map(|_| value(&done.recv().expect("a done")))
                .collect();
            finished.sort_unstable();
            assert_eq!(finished, [11, 21]);
            assert!(join_all(&mut work).is_empty());
        });
    }

    #[test]
    fn a_worker_writes_its_diagnostics_into_the_done() {
        let fixture = Fixture::over(NoTrace);
        let stop = AtomicBool::new(false);
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (sender, done) = mpsc::channel();
            let mut work = Work::new(scope, &writer, &NO_HOMES, sender, &stop, fixture.shared());
            work.start(
                7,
                WorkKind::Refresh,
                roots::REFRESH_WORKSPACE,
                |_, diagnostics| {
                    diagnostics.err.write_all(b"noted\n").expect("a buffer");
                    Outcome::Test(0)
                },
            );
            assert_eq!(done.recv().expect("a done").diagnostics, b"noted\n");
            assert!(join_all(&mut work).is_empty());
        });
    }

    /// A tracer that records, with the thread each happened on, the root it opened, what the task did through the
    /// root's tracer, and the root's end.
    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);

    impl Recorder {
        fn note(&self, what: &str) {
            let line = format!("{what} on {:?}", thread::current().id());
            self.0.lock().expect("the events").push(line);
        }
    }

    struct RecordedRoot<'r>(&'r Recorder);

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
        fn set_command_attribute(&self, key: &'static str, value: &str) {
            self.0.set_command_attribute(key, value);
        }
        fn operation(
            &self,
            name: &'static str,
            attributes: &[(&'static str, &str)],
        ) -> Box<dyn OperationSpan + '_> {
            self.0.note(name);
            self.0.operation(name, attributes)
        }
    }

    impl Drop for RecordedRoot<'_> {
        fn drop(&mut self) {
            self.0.note("ended");
        }
    }

    impl CommandTracer for Recorder {
        fn command_started(&self, _: &[String], _: TraceLog) {}

        fn set_command_attribute(&self, key: &'static str, value: &str) {
            self.note(&format!("attribute {key}={value}"));
        }

        fn root(&self, name: &'static str) -> Option<Box<dyn RootSpan + '_>> {
            self.note(&format!("opened {name}"));
            Some(Box::new(RecordedRoot(self)))
        }
    }

    #[test]
    fn the_task_runs_under_the_root_opened_on_the_workers_thread_and_ended_before_the_done() {
        let fixture = Fixture::over(Recorder::default());
        let stop = AtomicBool::new(false);
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (sender, done) = mpsc::channel();
            let mut work = Work::new(scope, &writer, &NO_HOMES, sender, &stop, fixture.shared());
            work.start(
                7,
                WorkKind::Refresh,
                roots::REFRESH_WORKSPACE,
                |ports, _| {
                    ports.tracer.set_command_attribute("key", "value");
                    Outcome::Test(0)
                },
            );
            done.recv().expect("a done");
            let events = fixture.tracer.0.lock().expect("the events").clone();
            let ours = format!("{:?}", thread::current().id());
            let worker = events[0]
                .rsplit_once(" on ")
                .expect("a thread")
                .1
                .to_owned();
            assert_ne!(worker, ours, "the root opened on the worker's thread");
            assert_eq!(
                events,
                [
                    format!("opened {} on {worker}", roots::REFRESH_WORKSPACE),
                    format!("attribute key=value on {worker}"),
                    format!("ended on {worker}"),
                ],
                "the root ended before the done arrived"
            );
            assert!(join_all(&mut work).is_empty());
        });
    }

    #[test]
    fn mutating_workers_receive_session_authority_and_return_rooted_results_in_sequence() {
        let fixture = Fixture::over(Recorder::default());
        let stop = AtomicBool::new(false);
        let writer = crate::files::MemoryTree::default();
        let homes = Homes {
            own: Some("/home/test".into()),
            user: |_| None,
        };
        thread::scope(|scope| {
            let (sender, done) = mpsc::channel();
            let mut work = Work::new(scope, &writer, &homes, sender, &stop, fixture.shared());
            for generation in 1..=2 {
                work.start_mutating(
                    SESSION,
                    WorkKind::Init,
                    "test root",
                    |ports, diagnostics| {
                        assert!(std::ptr::eq(ports.homes, &homes));
                        assert!(std::ptr::addr_eq(ports.writer, &writer));
                        let _span = ports.read.tracer.operation("nested", &[]);
                        crate::diagnostics::notice(diagnostics.err, "worker notice");
                        Outcome::Init(crate::dashboard::agents::init::InitEnd::Complete)
                    },
                );
                let result = done
                    .recv_timeout(Duration::from_secs(5))
                    .expect("mutating done");
                assert_eq!(result.ticket, ticket(SESSION, WorkKind::Init, generation));
                assert!(matches!(
                    result.outcome,
                    Outcome::Init(crate::dashboard::agents::init::InitEnd::Complete)
                ));
                assert_eq!(result.diagnostics, b"worker notice\n");
                let mut events = fixture.tracer.0.lock().unwrap();
                assert_eq!(
                    events
                        .iter()
                        .map(|event| event.split_once(" on ").unwrap().0)
                        .collect::<Vec<_>>(),
                    ["opened test root", "nested", "ended"]
                );
                events.clear();
            }
            assert!(join_all(&mut work).is_empty());
        });
    }

    fn read_key(observer: u64) -> ReadKey {
        ReadKey {
            screen: 7,
            owner: 1,
            observer,
        }
    }

    /// Joins until `done` has been reaped by the policy, so a freed slot has started what was waiting.
    fn reap(work: &mut Work<'_, '_>, ticket: Ticket) {
        work.join_received(ticket);
    }

    #[test]
    fn a_deliberate_action_starts_while_every_read_slot_is_taken() {
        let fixture = Fixture::over(NoTrace);
        let stop = AtomicBool::new(false);
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (sender, done) = mpsc::channel();
            let mut work = Work::new(scope, &writer, &NO_HOMES, sender, &stop, fixture.shared());
            let mut gates = Vec::new();
            for observer in 1..=4 {
                let (gate, task) = gated(observer as u32);
                gates.push(gate);
                work.replace_series(read_key(observer), roots::REFRESH_WORKSPACE, task);
            }
            assert_eq!(work.workers.len(), 3, "the fourth read waits");
            let (action_gate, action) = gated(9);
            assert!(work.start_action(roots::SETUP, action));
            assert_eq!(work.workers.len(), 4);
            assert!(work.mutation_running(), "an action counts as a mutation");
            let (_, second) = gated(8);
            assert!(
                !work.start_action(roots::SETUP, second),
                "one action holds the slot"
            );
            action_gate.send(()).expect("the action waits");
            let finished = done.recv().expect("the action finished first");
            assert_eq!(value(&finished), 90);
            assert!(work.accepts(&finished.ticket, &stack_of(&[])));
            reap(&mut work, finished.ticket);
            assert!(!work.mutation_running());
            for gate in gates {
                let _ = gate.send(());
            }
            assert!(join_all(&mut work).is_empty());
        });
    }

    #[test]
    fn a_continuation_waits_for_its_series_slot_and_never_cancels_the_chunk_before_it() {
        let fixture = Fixture::over(NoTrace);
        let stop = AtomicBool::new(false);
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (sender, done) = mpsc::channel();
            let mut work = Work::new(scope, &writer, &NO_HOMES, sender, &stop, fixture.shared());
            let stack = stack_of(&[7]);
            let (first_gate, first) = gated(1);
            work.replace_series(read_key(1), roots::REFRESH_WORKSPACE, first);
            let (second_gate, second) = gated(2);
            work.continue_series(read_key(1), roots::REFRESH_WORKSPACE, second);
            assert_eq!(work.workers.len(), 1, "the continuation waits");
            first_gate.send(()).expect("the first waits");
            let first_done = done.recv().expect("the first done");
            assert_eq!(value(&first_done), 10, "the continuation did not cancel it");
            assert!(work.accepts(&first_done.ticket, &stack));
            assert_eq!(work.workers.len(), 1, "the slot is held until the reap");
            reap(&mut work, first_done.ticket);
            assert_eq!(work.workers.len(), 1, "the continuation started");
            second_gate.send(()).expect("the second waits");
            let second_done = done.recv().expect("the second done");
            assert_eq!(value(&second_done), 20);
            assert!(work.accepts(&second_done.ticket, &stack));
            assert!(join_all(&mut work).is_empty());
        });
    }

    #[test]
    fn a_newer_series_replaces_only_its_own_keys_pending_and_in_flight_work() {
        let fixture = Fixture::over(NoTrace);
        let stop = AtomicBool::new(false);
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (sender, done) = mpsc::channel();
            let mut work = Work::new(scope, &writer, &NO_HOMES, sender, &stop, fixture.shared());
            let stack = stack_of(&[7]);
            let (old_gate, old) = gated(1);
            let (other_gate, other) = gated(2);
            work.replace_series(read_key(1), roots::REFRESH_WORKSPACE, old);
            work.replace_series(read_key(2), roots::REFRESH_WORKSPACE, other);
            let (ran, ran_ids) = mpsc::channel::<u32>();
            let pending = ran.clone();
            work.continue_series(read_key(1), roots::REFRESH_WORKSPACE, move |_, _| {
                pending.send(3).expect("the test listens");
                Outcome::Test(3)
            });
            let (new_gate, new) = gated(4);
            work.replace_series(read_key(1), roots::REFRESH_WORKSPACE, new);
            old_gate.send(()).expect("the old waits");
            let old_done = done.recv().expect("the old done");
            assert_eq!(value(&old_done), 11, "its in-flight chunk was cancelled");
            assert!(
                !work.accepts(&old_done.ticket, &stack),
                "and is not accepted"
            );
            reap(&mut work, old_done.ticket);
            other_gate.send(()).expect("the other waits");
            let other_done = done.recv().expect("the other done");
            assert_eq!(value(&other_done), 20, "the other key was never cancelled");
            assert!(work.accepts(&other_done.ticket, &stack));
            new_gate.send(()).expect("the new waits");
            let new_done = done.recv().expect("the new done");
            assert_eq!(value(&new_done), 40);
            assert!(work.accepts(&new_done.ticket, &stack));
            assert!(join_all(&mut work).is_empty());
            assert!(
                ran_ids.try_recv().is_err(),
                "the replaced pending chunk never ran"
            );
        });
    }

    #[test]
    fn finish_cancels_and_joins_every_one_shot_worker_and_never_starts_a_waiting_one() {
        let fixture = Fixture::over(NoTrace);
        let stop = AtomicBool::new(false);
        let writer = crate::files::MemoryTree::default();
        let ended = std::sync::atomic::AtomicUsize::new(0);
        let started = std::sync::atomic::AtomicUsize::new(0);
        thread::scope(|scope| {
            let (sender, _done) = mpsc::channel();
            let mut work = Work::new(scope, &writer, &NO_HOMES, sender, &stop, fixture.shared());
            let spin = |ports: &WorkerPorts<'_>, _: &mut Diagnostics<'_>| {
                started.fetch_add(1, Ordering::SeqCst);
                while !(ports.cancelled)() {
                    thread::yield_now();
                }
                ended.fetch_add(1, Ordering::SeqCst);
                Outcome::Test(0)
            };
            for observer in 1..=4 {
                work.replace_series(read_key(observer), roots::REFRESH_WORKSPACE, spin);
            }
            assert!(work.start_action(roots::SETUP, spin));
            work.start(7, WorkKind::Refresh, roots::REFRESH_WORKSPACE, spin);
            while started.load(Ordering::SeqCst) < 5 {
                thread::yield_now();
            }
            // Quit sets the stop flag; finish cancels the one-shot groups itself.
            stop.store(true, Ordering::SeqCst);
            let panics = work.finish();
            assert!(panics.is_empty());
            assert_eq!(
                ended.load(Ordering::SeqCst),
                started.load(Ordering::SeqCst),
                "every started worker was joined"
            );
            assert_eq!(
                started.load(Ordering::SeqCst),
                5,
                "the waiting read never started"
            );
        });
    }
}
