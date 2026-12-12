//! The dashboard: the session that runs its screens over the terminal port, and what every screen shares for the
//! session.

use std::backtrace::Backtrace;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use ratatui_core::layout::Rect;
use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::terminal::{Frame, Terminal as Ratatui};
use ratatui_core::text::{Line, Span};
use ratatui_core::widgets::Widget;
use ratatui_widgets::block::{Block, Padding};
use ratatui_widgets::borders::Borders;
use ratatui_widgets::clear::Clear;
use ratatui_widgets::paragraph::{Paragraph, Wrap};
use time::{OffsetDateTime, UtcOffset};

use crate::config_load;
use crate::config_model::Workspace;
use crate::context::Context;
use crate::diagnostics;
use crate::process::Interrupts;
use crate::services::host::ProviderHost;
use crate::termination::{CommandError, DashboardError, InternalError, Termination};

use history::History;
use keymap::Keymap;
use keys::{ActionId, Fed, KeyDispatch, Native};
use terminal::{Key, KeyCode, Modifiers, OpenError, PortBackend, Terminal, TerminalEvent};
use text::safe;
use work::{Done, SESSION, SharedPorts, Work, WorkKind};
use workspace::{WorkspaceScreen, wrapped_height};

pub(crate) mod agents;
pub(crate) mod collect;
pub(crate) mod detail;
pub(crate) mod history;
pub(crate) mod keymap;
pub(crate) mod keys;
pub(crate) mod terminal;
pub(crate) mod text;
pub(crate) mod work;
pub(crate) mod workspace;

#[cfg(test)]
mod session_tests;
#[cfg(test)]
mod workspace_identity_tests;
#[cfg(test)]
mod workspace_recovery_tests;
#[cfg(test)]
mod workspace_supersession_tests;
#[cfg(test)]
mod workspace_tests;
#[cfg(test)]
mod workspace_trace_tests;

/// The longest the loop waits for a terminal event: the spinner's frame time.
pub(crate) const TICK: Duration = Duration::from_millis(100);

const TITLE: &str = "Winter Dashboard";

/// The widest a notification is drawn.
const NOTICE_WIDTH: u16 = 60;

/// Runs the dashboard on the invocation's terminal until it is quit, and answers how the invocation ends.
///
/// The interrupt is deferred for the whole session, and nothing is written to the stdout or stderr handle before
/// the terminal is restored and every worker is joined.
pub(crate) fn run(cx: &mut Context<'_>) -> Termination {
    run_screens(cx, None, |session| Box::new(WorkspaceScreen::new(session)))
}

/// [`run`] with an optional dispatch override, opening on the screen `first` builds.
fn run_screens(
    cx: &mut Context<'_>,
    keys: Option<&mut dyn KeyDispatch>,
    first: impl FnOnce(&Session<'_>) -> Box<dyn Screen>,
) -> Termination {
    cx.interrupts.defer();
    cx.tracer.session_started();
    let mut buffered = Vec::new();
    let ended = open_session(cx, keys, first, &mut buffered);
    cx.panics.release();
    diagnostics::replay(cx.err, &buffered);
    cx.interrupts.release();
    match ended.panic {
        Some(message) => Termination::Internal(Box::new(InternalError::Panic {
            message,
            backtrace: Backtrace::disabled(),
        })),
        None if cx.interrupts.pending() => Termination::Interrupted,
        None => ended.ending,
    }
}

/// How the part of a session that the panic hold covers ended.
struct Ended {
    /// The text of the first worker panic found.
    panic: Option<String>,
    /// The ending when no worker panicked and no interrupt is pending.
    ending: Termination,
}

impl From<Termination> for Ended {
    fn from(ending: Termination) -> Self {
        Self {
            panic: None,
            ending,
        }
    }
}

fn failed(error: DashboardError) -> Termination {
    Termination::Command(Box::new(CommandError::Dashboard(error)))
}

/// Loads the configuration, takes the panic hold, opens the terminal, and runs the loop. On return the terminal is
/// restored and every worker is joined; the diagnostics of the accepted and dropped work are in `buffered`.
fn open_session(
    cx: &Context<'_>,
    keys: Option<&mut dyn KeyDispatch>,
    first: impl FnOnce(&Session<'_>) -> Box<dyn Screen>,
    buffered: &mut Vec<u8>,
) -> Ended {
    let launch = match config_load::load(cx.files, cx.cwd) {
        Ok(launch) => launch,
        Err(error) => return Termination::Config(Box::new(error)).into(),
    };
    let mut keymap = match Keymap::build(&launch.config.keybindings) {
        Ok(map) => map,
        Err(error) => return Termination::Config(Box::new(error)).into(),
    };
    cx.panics.hold();
    let terminal = match cx.terminal.open() {
        Ok(terminal) => terminal,
        Err(OpenError::NoTerminal) => return failed(DashboardError::NoTerminal).into(),
        Err(OpenError::Io(error)) => return failed(DashboardError::Terminal(error)).into(),
    };
    let title = match &cx.root.source_override {
        Some(source) => format!("{TITLE} — {source}"),
        None => TITLE.to_owned(),
    };
    let session = Session {
        title,
        launch,
        history: History::default(),
        notices: Notices::default(),
        clock: Clock::new(cx.host, cx.local_offset),
    };
    let ports = SharedPorts {
        files: cx.files,
        programs: cx.programs,
        tracer: cx.tracer,
        host: cx.host,
        start: cx.cwd,
        env: cx.env,
        log: cx.log,
    };
    let interrupts = cx.interrupts;
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let mut terminal = terminal;
        let (sender, done) = mpsc::channel();
        let mut dashboard = Dashboard {
            stack: Vec::new(),
            session,
            keys: keys.unwrap_or(&mut keymap),
            work: Work::new(scope, sender, &stop, ports),
            done,
            buffered,
            panics: Vec::new(),
            quit: false,
        };
        let first = first(&dashboard.session);
        let ran = dashboard.run(&mut *terminal, first, interrupts);
        stop.store(true, Ordering::SeqCst);
        drop(terminal);
        let mut panics = dashboard.panics;
        panics.extend(dashboard.work.finish());
        Ended {
            panic: panics.into_iter().next(),
            ending: match ran {
                Ok(()) => Termination::Success,
                Err(error) => failed(DashboardError::Terminal(error)),
            },
        }
    })
}

/// The loop's state: the screen stack and what its screens are handed.
struct Dashboard<'scope, 'env, 'a> {
    /// The open screens, the one drawn last.
    stack: Vec<Box<dyn Screen>>,
    session: Session<'a>,
    keys: &'a mut dyn KeyDispatch,
    work: Work<'scope, 'env>,
    done: mpsc::Receiver<Done>,
    buffered: &'a mut Vec<u8>,
    /// The text of each worker panic found while the loop ran.
    panics: Vec<String>,
    quit: bool,
}

impl Dashboard<'_, '_, '_> {
    /// Turns the loop until a screen, a key, a worker's panic, or an interrupt quits it. An error is the
    /// terminal's.
    fn run(
        &mut self,
        terminal: &mut dyn Terminal,
        first: Box<dyn Screen>,
        interrupts: &Interrupts,
    ) -> io::Result<()> {
        let mut ui = Ratatui::new(PortBackend::new(terminal))?;
        self.apply(Transition::Push(first));
        while !self.quit {
            self.receive();
            self.reap();
            self.fire_due();
            self.tick();
            if self.quit {
                break;
            }
            ui.draw(|frame| self.draw(frame))?;
            let now = self.session.clock.monotonic();
            let timeout = self
                .keys
                .deadline()
                .map_or(TICK, |deadline| deadline.saturating_sub(now).min(TICK));
            match ui.backend_mut().next_event(timeout)? {
                Some(TerminalEvent::Key(key)) => self.press(key),
                // The next draw takes the new size.
                Some(TerminalEvent::Resize) | None => {}
            }
            if interrupts.pending() {
                self.quit = true;
            }
        }
        Ok(())
    }

    /// Takes every finished piece of work that has arrived, without waiting.
    fn receive(&mut self) {
        while !self.quit
            && let Ok(done) = self.done.try_recv()
        {
            if !matches!(done.ticket.kind, WorkKind::Init) {
                self.buffered.extend_from_slice(&done.diagnostics);
            }
            if !self.work.accepts(&done.ticket, &self.stack) {
                #[cfg(test)]
                let ticket = done.ticket;
                done.outcome.dropped(&mut self.session);
                #[cfg(test)]
                session_tests::processed(ticket);
                continue;
            }
            #[cfg(test)]
            let ticket = done.ticket;
            let id = done.ticket.screen;
            let transition = match self.stack.iter_mut().find(|screen| screen.id() == id) {
                Some(screen) => screen.on_done(done, &mut self.session, &mut self.work),
                None => Transition::Stay,
            };
            self.apply(transition);
            #[cfg(test)]
            session_tests::processed(ticket);
        }
    }

    /// Joins the finished workers; one that panicked quits.
    fn reap(&mut self) {
        let panics = self.work.join();
        if !panics.is_empty() {
            self.panics.extend(panics);
            self.quit = true;
        }
    }

    /// Performs the actions of a held key sequence that is due.
    fn fire_due(&mut self) {
        let Some(top) = self.stack.last() else {
            return;
        };
        let actions = self
            .keys
            .fire_due(top.kind(), self.session.clock.monotonic());
        for action in actions {
            let Some(top) = self.stack.last_mut() else {
                return;
            };
            let transition = top.on_action(action, &mut self.session, &mut self.work);
            self.apply(transition);
        }
    }

    /// Ticks every screen of the stack, the top one last.
    fn tick(&mut self) {
        let now = self.session.clock.monotonic();
        for index in 0..self.stack.len() {
            let Some(screen) = self.stack.get_mut(index) else {
                return;
            };
            let transition = screen.on_tick(now, &mut self.session, &mut self.work);
            self.apply(transition);
        }
    }

    /// Hands one key of the terminal to the key dispatch and the top screen. Ctrl+C and Ctrl+Q quit whatever is
    /// bound.
    fn press(&mut self, key: Key) {
        if quits(key) {
            self.quit = true;
            return;
        }
        let Some(top) = self.stack.last() else {
            return;
        };
        let fed = self
            .keys
            .feed(top.kind(), key, self.session.clock.monotonic());
        // Whether an earlier item of this key opened or closed a screen.
        let mut moved = false;
        for item in fed {
            if self.quit {
                return;
            }
            let Some(top) = self.stack.last_mut() else {
                return;
            };
            let transition = match item {
                Fed::Action(_) if moved => continue,
                Fed::Action(action) => top.on_action(action, &mut self.session, &mut self.work),
                Fed::Key { key, native } => {
                    // The dispatch resolved `native` for the screen that was on top then.
                    let native = if moved {
                        self.keys.native(top.kind(), key)
                    } else {
                        native
                    };
                    match top.on_key(key, &mut self.session, &mut self.work) {
                        Some(transition) => transition,
                        None => native.map_or(Transition::Stay, |action| {
                            top.on_action(action, &mut self.session, &mut self.work)
                        }),
                    }
                }
            };
            moved |= !matches!(transition, Transition::Stay);
            self.apply(transition);
        }
    }

    /// Changes the stack as `transition` asks; closing the last screen quits.
    fn apply(&mut self, transition: Transition) {
        match transition {
            Transition::Stay => {}
            Transition::Push(screen) => {
                let now = self.session.clock.monotonic();
                self.keys
                    .opened(screen.kind(), now, &mut self.session.notices);
                self.stack.push(screen);
            }
            Transition::Pop if self.stack.len() > 1 => {
                self.stack.pop();
            }
            Transition::Pop | Transition::Quit => self.quit = true,
        }
    }

    /// The top screen, then the open notifications over it and the footer on the last row.
    fn draw(&mut self, frame: &mut Frame<'_>) {
        let Some(top) = self.stack.last_mut() else {
            return;
        };
        top.render(frame, &self.session);
        let entries = footer(top.as_ref(), &self.keys.natives(top.kind()));
        let open = self.session.notices.open(self.session.clock.monotonic());
        draw_notices(
            frame,
            open.filter(|notice| notice.hidden_on != Some(top.kind())),
        );
        draw_footer(frame, &entries);
    }
}

/// Draws `entries` on the last row of the frame: each key in bold, then its label.
fn draw_footer(frame: &mut Frame<'_>, entries: &[(String, &'static str)]) {
    let area = frame.area();
    if area.height == 0 {
        return;
    }
    let mut spans = Vec::new();
    for (key, label) in entries {
        if !spans.is_empty() {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(
            key.clone(),
            Style::new().add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::raw(format!(" {label}")));
    }
    let row = Rect::new(area.x, area.bottom() - 1, area.width, 1);
    Clear.render(row, frame.buffer_mut());
    Paragraph::new(Line::from(spans)).render(row, frame.buffer_mut());
}

/// Draws the notices open at `now` over the bottom-right corner, above the footer's row, the newest lowest. One
/// that does not fit is cut at the top of the frame.
fn draw_notices<'a>(frame: &mut Frame<'_>, open: impl DoubleEndedIterator<Item = &'a Notice>) {
    let area = frame.area();
    let mut bottom = area.bottom().saturating_sub(1);
    for notice in open.rev() {
        let room = bottom.saturating_sub(area.y);
        if room == 0 {
            return;
        }
        let color = match notice.severity {
            Severity::Information => Color::Green,
            Severity::Warning => Color::Yellow,
            Severity::Error => Color::Red,
        };
        let title = notice.title.as_deref().map(|title| {
            Line::from(Span::styled(
                safe(title).replace('\n', " "),
                Style::new().fg(color).add_modifier(Modifier::BOLD),
            ))
        });
        let text = safe(&notice.text);
        let lines: Vec<Line<'static>> = title
            .into_iter()
            .chain(text.split('\n').map(|line| Line::from(line.to_owned())))
            .collect();
        // The bar at the left and the space after it.
        let longest = lines.iter().map(Line::width).max().unwrap_or(0);
        let width = u16::try_from(longest.saturating_add(2))
            .unwrap_or(u16::MAX)
            .min(NOTICE_WIDTH)
            .min(area.width);
        let height = lines
            .iter()
            .map(|line| wrapped_height(line, width.saturating_sub(2), room))
            .fold(0u16, u16::saturating_add)
            .min(room);
        let place = Rect::new(area.right() - width, bottom - height, width, height);
        Clear.render(place, frame.buffer_mut());
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(
                Block::new()
                    .borders(Borders::LEFT)
                    .border_style(Style::new().fg(color))
                    .padding(Padding::left(1)),
            )
            .render(place, frame.buffer_mut());
        // A blank row parts one notice from the next.
        bottom = place.y.saturating_sub(1);
    }
}

/// What every screen of the dashboard implements.
pub(crate) trait Screen {
    /// The instance id drawn when the screen was built (`Work`, `Ticket`); never `SESSION`.
    fn id(&self) -> u64;

    fn kind(&self) -> ScreenKind;

    /// Draws the screen on every row of the frame but the last, which it leaves empty: the loop draws the footer
    /// over that row afterwards, and whatever a screen put there is lost.
    fn render(&mut self, frame: &mut Frame<'_>, session: &Session<'_>);

    fn on_action(
        &mut self,
        action: ActionId,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition;

    /// A key no binding consumed: the screen's own keys (its navigation and fixed keys). `None` when the screen
    /// does not take it, so the dispatch's native binding of that key, if any, runs instead.
    fn on_key(
        &mut self,
        key: Key,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Option<Transition>;

    /// Whether `on_key` takes `key` in the screen's present focus, without taking it: the footer hides a native
    /// whose key the screen takes.
    fn takes(&self, key: Key) -> bool;

    /// Whether `on_action` does something with `action` on this screen; the footer shows no native of an action it
    /// does not handle, so an action whose screen or work has not landed yet is neither run nor shown.
    fn handles(&self, action: ActionId) -> bool;

    /// A finished piece of work this screen started; stale generations never arrive here.
    fn on_done(
        &mut self,
        done: Done,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition;

    /// Called once per loop turn with the session clock, for polls, countdowns, and spinners.
    fn on_tick(
        &mut self,
        now: Duration,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition;

    /// The screen's own fixed keys for the footer, as (key, key text, label), in footer order; the keymap's natives
    /// follow them.
    fn own_footer(&self) -> Vec<(Key, String, &'static str)>;
}

/// The footer of `screen`: its own keys, then each native whose key no own key repeats, that the screen does not
/// take, whose action the screen handles, and that is not Ctrl+C or Ctrl+Q; as (key text, label).
pub(crate) fn footer(screen: &dyn Screen, natives: &[Native]) -> Vec<(String, &'static str)> {
    let own = screen.own_footer();
    let mut entries: Vec<(String, &'static str)> = own
        .iter()
        .map(|(_, text, label)| (text.clone(), *label))
        .collect();
    entries.extend(
        natives
            .iter()
            .filter(|n| {
                !own.iter().any(|(key, _, _)| *key == n.key)
                    && !screen.takes(n.key)
                    && screen.handles(n.action)
                    && !quits(n.key)
            })
            .map(|n| (n.text.clone(), n.label)),
    );
    entries
}

/// Whether `key` is Ctrl+C or Ctrl+Q, which quit on every screen.
fn quits(key: Key) -> bool {
    key.modifiers
        == Modifiers {
            ctrl: true,
            ..Modifiers::default()
        }
        && matches!(key.code, KeyCode::Char('c' | 'q'))
}

/// Which screen a [`Screen`] is, for the keymap's per-screen bindings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ScreenKind {
    Workspace,
    Worktree,
    Standalone,
    History,
    Agents,
}

static SCREEN_IDS: AtomicU64 = AtomicU64::new(SESSION + 1);

/// A fresh screen instance id: distinct from every other drawn in the process and never `SESSION`. A screen
/// that opens another draws the other's id here, and derives none from its own.
pub(crate) fn next_screen_id() -> u64 {
    SCREEN_IDS.fetch_add(1, Ordering::Relaxed)
}

/// What a screen asks the loop to do with the stack after it handled an action, key, completion, or tick.
pub(crate) enum Transition {
    Stay,
    Push(Box<dyn Screen>),
    Pop,
    Quit,
}

/// What every screen shares for the session.
pub(crate) struct Session<'h> {
    /// "Winter Dashboard", then " — <source override>" when the root option is set.
    pub title: String,
    /// The configuration loaded at launch: the overview's first last-good.
    pub launch: Workspace,
    pub history: History,
    pub notices: Notices,
    pub clock: Clock<'h>,
}

/// Notifications: each is kept, oldest first, until `now` passes its expiry; a key never dismisses one.
#[derive(Debug, Default)]
pub(crate) struct Notices {
    /// Each notice with the monotonic time it expires at.
    held: Vec<(Duration, Notice)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Notice {
    /// Suppress the overlay on this screen without changing its expiry.
    pub hidden_on: Option<ScreenKind>,
    pub severity: Severity,
    pub title: Option<String>,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Severity {
    #[allow(
        dead_code,
        reason = "epic:workspace-dashboard/agent-view or epic:workspace-dashboard/keymap raises it or removes it"
    )]
    Information,
    #[allow(
        dead_code,
        reason = "epic:workspace-dashboard/agent-view or epic:workspace-dashboard/keymap raises it or removes it"
    )]
    Warning,
    Error,
}

impl Notices {
    /// Keeps `notice` for `lasts` from `now`.
    pub(crate) fn notify(&mut self, now: Duration, notice: Notice, lasts: Duration) {
        self.held.push((now + lasts, notice));
    }

    /// The notices still open at `now`, oldest first: one is open until `now` has passed its expiry.
    pub(crate) fn open(&self, now: Duration) -> impl DoubleEndedIterator<Item = &Notice> {
        self.held
            .iter()
            .filter(move |(expiry, _)| now <= *expiry)
            .map(|(_, notice)| notice)
    }
}

/// `monotonic` of the host, and `now_local`, the host's `now` at the offset the binary read; nothing else in the
/// dashboard reads time.
pub(crate) struct Clock<'h> {
    host: &'h dyn ProviderHost,
    offset: UtcOffset,
}

impl<'h> Clock<'h> {
    pub(crate) fn new(host: &'h dyn ProviderHost, offset: UtcOffset) -> Self {
        Self { host, offset }
    }

    pub(crate) fn monotonic(&self) -> Duration {
        self.host.monotonic()
    }

    pub(crate) fn now_local(&self) -> OffsetDateTime {
        self.host.now().to_offset(self.offset)
    }
}

#[cfg(test)]
fn default_test_keymap() -> Keymap {
    let files = crate::files::MemoryFiles::default()
        .with("/ws/.winter/config.toml", b"main_branch = 'main'\n");
    let launch = config_load::load(&files, std::path::Path::new("/ws")).unwrap();
    Keymap::build(&launch.config.keybindings).unwrap()
}

#[cfg(test)]
mod tests {
    use super::keys::KeyDispatch;
    use super::*;
    use crate::services::host::MemoryHost;

    fn notice(text: &str) -> Notice {
        Notice {
            hidden_on: None,
            severity: Severity::Information,
            title: None,
            text: text.to_owned(),
        }
    }

    fn open_texts(notices: &Notices, at: Duration) -> Vec<&str> {
        notices.open(at).map(|n| n.text.as_str()).collect()
    }

    #[test]
    fn a_notice_stays_open_for_its_own_duration() {
        let mut notices = Notices::default();
        notices.notify(Duration::ZERO, notice("five"), Duration::from_secs(5));
        notices.notify(Duration::ZERO, notice("six"), Duration::from_secs(6));
        assert_eq!(
            open_texts(&notices, Duration::from_secs(4)),
            ["five", "six"]
        );
        assert_eq!(open_texts(&notices, Duration::from_millis(5500)), ["six"]);
        assert!(open_texts(&notices, Duration::from_secs(7)).is_empty());
    }

    #[test]
    fn a_notice_is_open_through_its_expiry_instant() {
        let mut notices = Notices::default();
        notices.notify(Duration::from_secs(2), notice("n"), Duration::from_secs(5));
        assert_eq!(open_texts(&notices, Duration::from_secs(7)), ["n"]);
        assert!(open_texts(&notices, Duration::from_millis(7001)).is_empty());
    }

    #[test]
    fn the_clock_answers_the_hosts_monotonic_and_its_now_at_the_stored_offset() {
        let host = MemoryHost::default();
        host.sleep(Duration::from_secs(90));
        let offset = UtcOffset::from_hms(5, 30, 0).expect("an offset");
        let clock = Clock::new(&host, offset);
        assert_eq!(clock.monotonic(), Duration::from_secs(90));
        let local = clock.now_local();
        assert_eq!(local, host.now());
        assert_eq!(local.offset(), offset);
        assert_eq!((local.hour(), local.minute(), local.second()), (5, 31, 30));
    }

    struct FooterScreen {
        kind: ScreenKind,
        own: Vec<(Key, String, &'static str)>,
        taken: Vec<Key>,
        unhandled: Vec<&'static str>,
    }

    impl Screen for FooterScreen {
        fn id(&self) -> u64 {
            1
        }
        fn kind(&self) -> ScreenKind {
            self.kind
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
        fn takes(&self, key: Key) -> bool {
            self.taken.contains(&key)
        }
        fn handles(&self, action: ActionId) -> bool {
            !self.unhandled.contains(&action.0)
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
            self.own.clone()
        }
    }

    fn key(c: char) -> Key {
        Key {
            code: KeyCode::Char(c),
            modifiers: Modifiers::default(),
        }
    }

    fn screen() -> FooterScreen {
        FooterScreen {
            kind: ScreenKind::Workspace,
            own: Vec::new(),
            taken: Vec::new(),
            unhandled: Vec::new(),
        }
    }

    #[test]
    fn the_agents_own_q_hides_the_rebound_refresh() {
        let files = crate::files::MemoryFiles::default().with(
            "/ws/.winter/config.toml",
            b"main_branch = 'main'\n[keybindings.bindings]\n'agent_matrix.refresh' = 'q'",
        );
        let launch = config_load::load(&files, std::path::Path::new("/ws")).unwrap();
        let map = Keymap::build(&launch.config.keybindings).unwrap();
        let agents = FooterScreen {
            kind: ScreenKind::Agents,
            own: vec![(key('q'), "q".into(), "Back")],
            ..screen()
        };
        let natives = map.natives(agents.kind());
        assert!(
            natives
                .iter()
                .any(|n| n.key == key('q') && n.label == "Refresh")
        );
        assert_eq!(
            footer(&agents, &natives),
            [("q".into(), "Back"), ("i".into(), "ws init")]
        );
    }

    fn texts(screen: &FooterScreen, kind: ScreenKind) -> Vec<String> {
        footer(screen, &default_test_keymap().natives(kind))
            .into_iter()
            .map(|(t, _)| t)
            .collect()
    }

    macro_rules! default_footer {
        ($name:ident, $kind:ident, $screen:expr, $expected:expr) => {
            #[test]
            fn $name() {
                assert_eq!(
                    footer(&$screen, &default_test_keymap().natives(ScreenKind::$kind)),
                    $expected
                        .into_iter()
                        .map(|(key, label): (&str, &'static str)| (key.to_owned(), label))
                        .collect::<Vec<_>>()
                );
            }
        };
    }
    default_footer!(
        workspace_default_footer,
        Workspace,
        screen(),
        [
            ("r", "Refresh"),
            ("L", "Log"),
            ("t", "Cycle layout"),
            ("M", "Agent matrix"),
            ("q", "Quit")
        ]
    );
    default_footer!(
        worktree_default_footer,
        Worktree,
        screen(),
        [("r", "Refresh"), ("L", "Log"), ("q", "Back")]
    );
    default_footer!(
        standalone_default_footer,
        Standalone,
        screen(),
        [("r", "Refresh"), ("L", "Log"), ("q", "Back")]
    );
    default_footer!(
        history_default_footer,
        History,
        FooterScreen {
            own: vec![
                (key('q'), "q".into(), "Back"),
                (key('c'), "c".into(), "Clear"),
                (key('r'), "r".into(), "Refresh")
            ],
            ..screen()
        },
        [("q", "Back"), ("c", "Clear"), ("r", "Refresh")]
    );
    default_footer!(
        agents_default_footer,
        Agents,
        FooterScreen {
            own: vec![(key('q'), "q".into(), "Back")],
            unhandled: vec!["agent_matrix.ws_init"],
            ..screen()
        },
        [("q", "Back"), ("r", "Refresh")]
    );

    #[test]
    fn a_taken_key_an_own_key_or_an_unhandled_action_hides_its_native() {
        let mut s = screen();
        s.taken = vec![key('r')];
        assert_eq!(texts(&s, ScreenKind::Workspace), ["L", "t", "M", "q"]);
        let mut s = screen();
        s.own = vec![(key('r'), "r".to_owned(), "Own")];
        assert_eq!(texts(&s, ScreenKind::Workspace), ["r", "L", "t", "M", "q"]);
        assert_eq!(
            footer(&s, &default_test_keymap().natives(ScreenKind::Workspace))[0].1,
            "Own"
        );
        let mut s = screen();
        s.unhandled = vec!["workspace.open_agent_matrix"];
        assert_eq!(texts(&s, ScreenKind::Workspace), ["r", "L", "t", "q"]);
    }

    #[test]
    fn ctrl_c_and_ctrl_q_never_show() {
        let ctrl = |c| Key {
            code: KeyCode::Char(c),
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        };
        let natives = [ctrl('c'), ctrl('q'), key('q')].map(|k| Native {
            action: ActionId("x"),
            key: k,
            text: "t".to_owned(),
            label: "l",
        });
        assert_eq!(footer(&screen(), &natives).len(), 1);
    }

    #[test]
    fn screen_ids_are_distinct_and_never_the_sessions() {
        let ids: Vec<u64> = (0..50).map(|_| next_screen_id()).collect();
        let distinct: std::collections::HashSet<u64> = ids.iter().copied().collect();
        assert_eq!(distinct.len(), ids.len());
        assert!(ids.iter().all(|id| *id != SESSION));
    }
}
