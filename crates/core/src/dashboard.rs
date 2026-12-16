//! The dashboard: the session that runs its screens over the terminal port, and what every screen shares for the
//! session.

use std::backtrace::Backtrace;
use std::ffi::OsString;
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
use crate::programs::Outcome as Exchange;
use crate::services::host::ProviderHost;
use crate::termination::{CommandError, DashboardError, InternalError, Termination};

use history::History;
use keymap::Keymap;
use keymap::plugin_keys::{PluginActions, PluginBindings};
use keys::{ActionId, Fed, Focus, KeyDispatch, Native, PluginHandle};
use tabs::Tab;
use terminal::{Key, KeyCode, Modifiers, OpenError, PortBackend, Terminal, TerminalEvent};
use text::safe;
use widgets::wrapped_height;
use work::{Done, SESSION, SharedPorts, Work, WorkKind};
use workspace::WorkspaceScreen;

mod action;
pub(crate) mod agents;
pub(crate) mod collect;
mod decorate;
pub(crate) mod detail;
pub(crate) mod history;
pub(crate) mod keymap;
pub(crate) mod keys;
mod observation;
mod observers;
pub(crate) mod plugin_manifest;
pub(crate) mod plugins;
mod programs;
pub(crate) mod selection;
mod services;
mod tabs;
pub(crate) mod terminal;
pub(crate) mod text;
mod widgets;
mod winter;
pub(crate) mod work;
pub(crate) mod workspace;

#[cfg(test)]
mod observation_fixtures;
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
    let plugins = plugins::resolve_plugins(cx.files, cx.homes, &launch);
    let actions = PluginActions::from_registry(&plugins);
    let mut keymap = match Keymap::build_with(&launch.config.keybindings, &actions) {
        Ok(map) => map,
        Err(error) => return Termination::Config(Box::new(error)).into(),
    };
    let plugin_bindings = PluginBindings::new(actions, keymap.plugin_keys());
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
    let mut session = Session {
        badges: Default::default(),
        init: Default::default(),
        title,
        launch,
        history: History::default(),
        notices: Notices::default(),
        plugins,
        plugin_bindings,
        clock: Clock::new(cx.host, cx.local_offset),
    };
    if session.launch.config.debug_logger_test {
        session.history.seed_demo(session.clock.now_local());
    }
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
            active: 0,
            session,
            keys: keys.unwrap_or(&mut keymap),
            work: Work::new(scope, cx.file_writer, cx.homes, sender, &stop, ports),
            done,
            buffered,
            panics: Vec::new(),
            quit: false,
        };
        // Also stop persistent observers if the UI unwinds before normal shutdown.
        struct StopOnDrop<'a>(&'a AtomicBool);
        impl Drop for StopOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let stop_guard = StopOnDrop(&stop);
        let first = first(&dashboard.session);
        let ran = dashboard.run(&mut *terminal, first, interrupts);
        drop(stop_guard);
        drop(terminal);
        let mut panics = dashboard.panics;
        panics.extend(dashboard.work.finish());
        // A repository operation can finish after the final UI tick.
        for done in dashboard.done.try_iter() {
            if done.ticket.kind == WorkKind::Repository {
                dashboard.buffered.extend_from_slice(&done.diagnostics);
            }
        }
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
    /// All live screens remain eligible for worker results, even on inactive tabs.
    stack: Vec<Box<dyn Screen>>,
    active: usize,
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
        let winter_frame =
            Duration::from_secs(1) / u32::from(self.session.launch.config.winter_fps);
        let mut next_frame = Duration::ZERO;
        let mut dirty = true;
        let mut last_refresh = None;
        let mut last_draw = Duration::ZERO;
        self.apply(Transition::Push(first));
        if self.stack[self.active].kind() == ScreenKind::Workspace {
            // The inventory owns one observation stream shared with repository badges.
            self.stack.push(Box::new(services::Services::new()));
        }
        while !self.quit {
            let notices = self.session.notices.held.len();
            let history = self.session.history.entries().len();
            let active = self.stack[self.active].id();
            dirty |= self.hand_over(&mut ui, interrupts)?;
            dirty |= self.receive();
            self.reap();
            dirty |= self.fire_due();
            self.tick();
            if self.quit {
                break;
            }
            let top = &mut self.stack[self.active];
            let kind = top.kind();
            let winter = kind == ScreenKind::Winter;
            let start = self.session.clock.monotonic();
            dirty |= active != top.id();
            // Retire expired overlays even while Winter hides them.
            dirty |= !winter
                && self.session.notices.held[notices..]
                    .iter()
                    .any(|(expiry, notice)| start <= *expiry && notice.hidden_on != Some(kind));
            self.session.notices.held.retain(|(expiry, notice)| {
                let open = start <= *expiry;
                dirty |= !winter && !open && notice.hidden_on != Some(kind);
                open
            });
            if winter {
                if dirty || start >= next_frame {
                    ui.draw(|frame| self.draw(frame, None))?;
                    next_frame = start + winter_frame;
                }
            } else {
                dirty |=
                    kind == ScreenKind::History && history != self.session.history.entries().len();
                dirty |= top.needs_redraw(last_draw, start);
                let refresh = self.refresh(start);
                if dirty || refresh != last_refresh {
                    let mut visible = Default::default();
                    let previous = ui.get_frame().area();
                    ui.draw(|frame| {
                        if let Some(observers) = self.stack[self.active].observers() {
                            // Ratatui can detect a resize before the event arrives.
                            if frame.area() != previous {
                                observers.presented(&Default::default());
                            }
                            observers.begin_frame();
                        }
                        self.draw(frame, refresh.clone());
                        if let Some(observers) = self.stack[self.active].observers() {
                            visible = observers.finish_frame(frame.buffer_mut());
                        }
                    })?;
                    if let Some(observers) = self.stack[self.active].observers() {
                        observers.presented(&visible);
                    }
                    last_refresh = refresh;
                    last_draw = start;
                }
                next_frame = Duration::ZERO;
            }
            dirty = false;
            let now = self.session.clock.monotonic();
            // Keep background ticks at low frame rates and yield after an over-budget draw.
            let wait = if winter {
                next_frame
                    .saturating_sub(now)
                    .clamp(Duration::from_millis(1), TICK)
            } else {
                TICK
            };
            let timeout = self
                .keys
                .deadline()
                .map_or(wait, |deadline| deadline.saturating_sub(now).min(wait));
            match ui.backend_mut().next_event(timeout)? {
                Some(TerminalEvent::Key(key)) => {
                    self.press(key);
                    dirty = true;
                }
                Some(TerminalEvent::Resize) => {
                    if let Some(observers) = self.stack[self.active].observers() {
                        observers.presented(&Default::default());
                    }
                    dirty = true;
                }
                None => {}
            }
            if interrupts.pending() {
                self.quit = true;
            }
        }
        Ok(())
    }

    /// Authorizes linked actions at the live viewport and releases background workers.
    /// Runs each terminal-mode program a worker has handed over, on the terminal lent to it. The terminal is taken
    /// back, a held key sequence dropped and the next frame drawn in full before anything else is read; a program
    /// handed over after the loop is quitting is dropped, and its worker told nothing. An error is the terminal's
    /// failure to be taken back, which ends the session.
    fn hand_over(
        &mut self,
        ui: &mut Ratatui<PortBackend<'_>>,
        interrupts: &Interrupts,
    ) -> io::Result<bool> {
        let mut handed = false;
        while let Some(mut handoff) = self.work.take_handoff() {
            if self.quit {
                continue;
            }
            if let Some(permission) = handoff.permission.take() {
                // Handoffs drain before events. A resize may already have changed
                // the live terminal without its event reaching the loop yet.
                if ui.size()? != ui.get_frame().area().as_size()
                    || !ui.backend_mut().viewport_current()?
                {
                    if let Some(observers) = self.stack[self.active].observers() {
                        observers.presented(&Default::default());
                    }
                    handed = true;
                    handoff.answer(work::Decision::Revoked);
                    continue;
                }
                if !permission.consume() {
                    handoff.answer(work::Decision::Revoked);
                    continue;
                }
            }
            let Some(launch) = &handoff.terminal else {
                handoff.answer(work::Decision::Background);
                continue;
            };
            handed = true;
            let outcome = match ui.backend_mut().lend(&launch.request) {
                Err(error) => Exchange::LaunchError(error.kind()),
                Ok(loan) => {
                    let env: Vec<_> = launch
                        .env
                        .iter()
                        .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
                        .collect();
                    let remove: Vec<_> = launch.remove.iter().map(OsString::as_os_str).collect();
                    let outcome = programs::terminal(
                        self.work.programs(),
                        &launch.args,
                        &launch.cwd,
                        &env,
                        &remove,
                        &loan,
                        interrupts,
                    );
                    drop(loan);
                    let back = ui.backend_mut().reclaim();
                    if let Err(error) = back {
                        handoff.answer(work::Decision::Terminal(outcome));
                        return Err(error);
                    }
                    outcome
                }
            };
            self.keys.clear_held();
            // Resizing to the size the terminal has now clears it and forgets the frame ratatui last drew.
            let size = ui.size()?;
            ui.resize(size.into())?;
            handoff.answer(work::Decision::Terminal(outcome));
            if interrupts.pending() {
                self.quit = true;
            }
        }
        Ok(handed)
    }

    /// Takes every finished piece of work that has arrived, without waiting.
    fn receive(&mut self) -> bool {
        let mut dirty = false;
        while !self.quit
            && let Ok(done) = self.done.try_recv()
        {
            if !matches!(done.ticket.kind, WorkKind::Init) {
                self.buffered.extend_from_slice(&done.diagnostics);
            }
            let accepted = self.work.accepts(&done.ticket, &self.stack);
            if !accepted {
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
            // Observer mailboxes are consumed on tick; completion alone changes no cells.
            let top = &self.stack[self.active];
            dirty |= id == top.id()
                && !matches!(
                    &done.outcome,
                    work::Outcome::Services(services::Update::ObserverEnded)
                );
            let badges = matches!(
                &done.outcome,
                work::Outcome::Services(services::Update::Status(_))
            )
            .then(|| std::mem::take(&mut self.session.badges));
            let transition = if id == SESSION && done.ticket.kind == WorkKind::Init {
                if let work::Outcome::Init(end) = done.outcome {
                    agents::init::finish(end, &mut self.session);
                }
                Transition::Stay
            } else if action::is_action(&done.ticket) {
                if let work::Outcome::PluginAction(report) = done.outcome {
                    action::finish(*report, &mut self.session);
                }
                dirty = true;
                Transition::Stay
            } else if let Some(screen) = self.stack.iter_mut().find(|screen| screen.id() == id) {
                screen.on_done(done, &mut self.session, &mut self.work)
            } else {
                Transition::Stay
            };
            if let Some(previous) = badges {
                dirty |= self.stack[self.active].badges_changed(&previous, &self.session.badges);
            }
            self.apply(transition);
            #[cfg(test)]
            session_tests::processed(ticket);
        }
        dirty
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
    fn fire_due(&mut self) -> bool {
        let Some(top) = self.stack.get(self.active) else {
            return false;
        };
        let focus = Focus::of(top.as_ref());
        self.keys.focus(&focus);
        let fired = self
            .keys
            .fire_due(focus.kind, self.session.clock.monotonic());
        let any = !fired.is_empty();
        let mut moved = false;
        for item in fired {
            let Some(top) = self.stack.get_mut(self.active) else {
                break;
            };
            let transition = match item {
                _ if moved => continue,
                Fed::Action(action) => top.on_action(action, &mut self.session, &mut self.work),
                Fed::Plugin(handle) => {
                    action::start(
                        &mut self.session,
                        &mut self.work,
                        handle,
                        &focus,
                        top.as_mut(),
                    );
                    Transition::Stay
                }
                Fed::Restart | Fed::Key { .. } => Transition::Stay,
            };
            moved |= !matches!(transition, Transition::Stay);
            self.apply(transition);
        }
        any
    }

    /// Keep polling the dashboard and its drilldown while another tab is visible.
    fn tick(&mut self) {
        let now = self.session.clock.monotonic();
        agents::init::tick(now, &mut self.session);
        for index in 0..self.stack.len() {
            let Some(screen) = self.stack.get_mut(index) else {
                return;
            };
            if index == self.active {
                screen.shown(now, &mut self.work);
            } else {
                screen.hidden(now, &mut self.work);
                if screen.kind() == ScreenKind::Services {
                    continue;
                }
            }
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
        let Some(top) = self.stack.get_mut(self.active) else {
            return;
        };
        let focus = Focus::of(top.as_ref());
        self.keys.focus(&focus);
        if self.keys.deadline().is_none()
            && let Some(observers) = top.observers()
        {
            observers.begin_key();
        }
        let fed = self
            .keys
            .feed(top.kind(), key, self.session.clock.monotonic());
        // Whether an earlier item of this key opened or closed a screen.
        let mut moved = false;
        for item in fed {
            if self.quit {
                return;
            }
            let Some(top) = self.stack.get_mut(self.active) else {
                return;
            };
            let transition = match item {
                Fed::Restart => {
                    if let Some(observers) = top.observers() {
                        observers.begin_key();
                    }
                    continue;
                }
                Fed::Action(_) | Fed::Plugin(_) if moved => continue,
                Fed::Action(action) => top.on_action(action, &mut self.session, &mut self.work),
                Fed::Plugin(handle) => {
                    // A plugin action follows no cursor: it resolves against the focus the key was fed in.
                    if Focus::of(top.as_ref()) == focus {
                        action::start(
                            &mut self.session,
                            &mut self.work,
                            handle,
                            &focus,
                            top.as_mut(),
                        );
                    }
                    Transition::Stay
                }
                Fed::Key { key, native } => {
                    // The dispatch resolved `native` for the screen that was on top then.
                    let native = if moved {
                        self.keys.native(top.kind(), key)
                    } else {
                        native
                    };
                    match top.on_key(key, &mut self.session, &mut self.work) {
                        Some(transition) => transition,
                        None => match native {
                            Some(action) => {
                                top.on_action(action, &mut self.session, &mut self.work)
                            }
                            None => Tab::shortcut(key).map_or(Transition::Stay, Transition::Select),
                        },
                    }
                }
            };
            moved |= !matches!(transition, Transition::Stay);
            self.apply(transition);
        }
    }

    /// Only dashboard drilldowns have a parent. Sibling tabs are created once, on demand.
    fn apply(&mut self, transition: Transition) {
        match transition {
            Transition::Stay => {}
            Transition::Push(screen) => {
                let now = self.session.clock.monotonic();
                self.keys
                    .opened(screen.kind(), now, &mut self.session.notices);
                self.active = self.stack.len();
                self.stack.push(screen);
            }
            Transition::Select(tab) => self.select(tab),
            Transition::Pop
                if self.stack.get(self.active).is_some_and(|screen| {
                    matches!(screen.kind(), ScreenKind::Standalone | ScreenKind::Worktree)
                }) =>
            {
                // A closed screen cancels its reads as a hidden one does.
                let now = self.session.clock.monotonic();
                self.stack.remove(self.active).hidden(now, &mut self.work);
                self.select(Tab::Dashboard);
            }
            Transition::Pop | Transition::Quit => self.quit = true,
        }
        self.sync_visibility();
    }

    /// Tells every screen whether it is the active one, so that a screen just hidden has cancelled its work before
    /// any result of it is handled.
    fn sync_visibility(&mut self) {
        let now = self.session.clock.monotonic();
        for (index, screen) in self.stack.iter_mut().enumerate() {
            if index == self.active {
                screen.shown(now, &mut self.work);
            } else {
                screen.hidden(now, &mut self.work);
            }
        }
    }

    fn select(&mut self, tab: Tab) {
        // The last Dashboard screen is its open detail, if any, otherwise the workspace.
        if let Some(index) = self.stack.iter().rposition(|s| Tab::of(s.kind()) == tab) {
            if index != self.active && tab == Tab::Agents {
                let screen = &mut self.stack[index];
                if !self.work.running(screen.id(), WorkKind::Matrix) {
                    screen.on_action(
                        ActionId("agent_matrix.refresh"),
                        &mut self.session,
                        &mut self.work,
                    );
                }
            }
            self.active = index;
            return;
        }
        let screen = match tab {
            Tab::Dashboard => return,
            Tab::Services => Box::new(services::Services::new()),
            Tab::Agents => agents::AgentView::open(&self.session, &mut self.work),
            Tab::Diagnostics => {
                Box::new(history::HistoryScreen::new(next_screen_id(), &self.session))
            }
            Tab::Winter => Box::new(winter::Winter(next_screen_id())),
        };
        self.apply(Transition::Push(screen));
    }

    /// The top screen, then the open notifications over it and the footer on the last row.
    fn draw(&mut self, frame: &mut Frame<'_>, refresh: Option<(Line<'static>, &'static str)>) {
        let Some(top) = self.stack.get_mut(self.active) else {
            return;
        };
        top.render(frame, &self.session);
        if top.kind() == ScreenKind::Winter {
            draw_footer(frame, &owned(footer(top.as_ref(), &[])), None);
            return;
        }
        let mut entries = owned(footer(top.as_ref(), &self.keys.natives(top.kind())));
        entries.extend(
            self.keys
                .plugin_footer(top.kind())
                .into_iter()
                .filter_map(|(text, handle)| Some((text, self.session.plugin_label(handle)?))),
        );
        let now = self.session.clock.monotonic();
        let open = self.session.notices.open(now);
        draw_notices(
            frame,
            open.filter(|notice| notice.hidden_on != Some(top.kind())),
        );
        draw_footer(frame, &entries, refresh);
    }

    fn refresh(&self, now: Duration) -> Option<(Line<'static>, &'static str)> {
        let top = &self.stack[self.active];
        top.refresh_countdown(now).map(|countdown| {
            // The overview supplies its own operation status, even during an earlier refresh.
            let status = if (top.kind() != ScreenKind::Workspace
                && self.work.running(top.id(), WorkKind::Refresh))
                || self.work.running(top.id(), WorkKind::Detail)
                || countdown.width() == 0
            {
                Line::styled(
                    workspace::spinner_frame(Duration::ZERO, now).to_string(),
                    PALETTE.accent(),
                )
            } else {
                countdown
            };
            let icon = if top.kind() == ScreenKind::Services {
                "\u{f233}"
            } else {
                "\u{e702}"
            };
            (status, icon)
        })
    }
}

struct Palette {
    primary: Color,
    secondary: Color,
    tertiary: Color,
    selection: Color,
    inactive_selection: Color,
}

const PALETTE: Palette = Palette::from_primary(56, 176, 245);

impl Palette {
    const fn from_primary(r: u8, g: u8, b: u8) -> Self {
        const fn lighter(channel: u8) -> u8 {
            channel.midpoint(u8::MAX)
        }

        let primary = Color::Rgb(r, g, b);
        const fn tint(channel: u8) -> u8 {
            channel + (u8::MAX - channel) / 6
        }

        let (sr, sg, sb) = (r / 3, g / 2, b - b / 5);
        let (r, g, b) = (lighter(r), lighter(g), lighter(b));
        Self {
            primary,
            selection: Color::Rgb(sr, sg, sb),
            inactive_selection: Color::Rgb(tint(sr), tint(sg), tint(sb)),
            secondary: Color::Rgb(r, g, b),
            tertiary: Color::Rgb(lighter(r), lighter(g), lighter(b)),
        }
    }

    fn accent(&self) -> Style {
        Style::new().fg(self.primary).add_modifier(Modifier::BOLD)
    }

    fn section(&self) -> Style {
        Style::new().fg(self.secondary).add_modifier(Modifier::BOLD)
    }

    fn columns(&self) -> Style {
        Style::new().fg(self.tertiary).add_modifier(Modifier::BOLD)
    }

    fn selected(&self) -> Style {
        self.selection_style(true)
    }

    fn selection_style(&self, focused: bool) -> Style {
        Style::new().bg(if focused {
            self.selection
        } else {
            self.inactive_selection
        })
    }
}

/// Footer entries with owned labels.
fn owned(entries: Vec<(String, &'static str)>) -> Vec<(String, String)> {
    entries
        .into_iter()
        .map(|(key, label)| (key, label.to_owned()))
        .collect()
}

fn draw_footer(
    frame: &mut Frame<'_>,
    entries: &[(String, String)],
    refresh: Option<(Line<'_>, &'static str)>,
) {
    let area = frame.area();
    if area.height == 0 {
        return;
    }
    let mut spans = Vec::new();
    for (key, label) in entries {
        if !spans.is_empty() {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(key.clone(), PALETTE.accent()));
        spans.push(Span::raw(format!(" {label}")));
    }
    let mut row = Rect::new(area.x, area.bottom() - 1, area.width, 1);
    Clear.render(row, frame.buffer_mut());
    if let Some((status, glyph)) = refresh.filter(|_| row.width >= 6) {
        let width = status.width().clamp(3, usize::from(row.width - 3)) as u16;
        let slot = Rect::new(row.right() - width - 3, row.y, width, 1);
        frame.render_widget(status.right_aligned(), slot);
        let icon = Rect::new(row.right() - 2, row.y, 2, 1);
        frame.render_widget(Line::styled(glyph, PALETTE.accent()), icon);
        row.width = row.width.saturating_sub(width).saturating_sub(4);
    }
    Paragraph::new(Line::from(spans)).render(row, frame.buffer_mut());
}

/// Draws the notices open at `now` over the bottom-right corner, above the footer's row, the newest lowest. One
/// that does not fit is cut at the top of the frame.
fn draw_notices<'a>(frame: &mut Frame<'_>, open: impl DoubleEndedIterator<Item = &'a Notice>) {
    let area = frame.area();
    let mut bottom = area.bottom().saturating_sub(1);
    for notice in open.rev() {
        let room = bottom.saturating_sub(area.y.saturating_add(2));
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
        let batch_text = notice
            .batch
            .as_ref()
            .map(|batch| batch.text(area.width.min(NOTICE_WIDTH).saturating_sub(2), room));
        let text = safe(batch_text.as_deref().unwrap_or(&notice.text));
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

    /// What the focused area of the screen names, from the snapshot the screen shows; none while it has none.
    fn focus_identity(&self) -> selection::FocusIdentity {
        selection::FocusIdentity::None
    }

    /// The scopes the focused area applies to, most specific first.
    fn focus_scopes(&self) -> Vec<plugin_manifest::Scope> {
        self.focus_identity().scopes(true)
    }

    /// The observations owned by this screen instance.
    fn observers(&mut self) -> Option<&mut observers::Observers> {
        None
    }

    /// The accepted snapshot the focus was read from, or none while the screen shows none.
    fn snapshot(&self) -> Option<selection::Snapshot<'_>> {
        None
    }

    /// The generation of the snapshot the focus was read from; it changes whenever the screen accepts a new one.
    fn focus_generation(&self) -> u64 {
        0
    }

    /// Changes in the visible body independent of input, completions and the footer.
    fn needs_redraw(&mut self, _last: Duration, _now: Duration) -> bool {
        false
    }

    fn badges_changed(
        &self,
        _old: &services::badges::Badges,
        _new: &services::badges::Badges,
    ) -> bool {
        false
    }

    /// An empty line reserves the countdown slot for the active refresh spinner.
    fn refresh_countdown(&self, _: Duration) -> Option<Line<'static>> {
        None
    }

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

    /// Called while another screen is the active one: after each transition, and each loop turn before `on_tick`.
    fn hidden(&mut self, _now: Duration, _work: &mut Work<'_, '_>) {}

    /// Called while this screen is the active one: after each transition, and each loop turn before `on_tick`.
    fn shown(&mut self, _now: Duration, _work: &mut Work<'_, '_>) {}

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

impl Focus {
    /// The focused area of `screen` now.
    fn of(screen: &dyn Screen) -> Self {
        Self {
            screen: screen.id(),
            kind: screen.kind(),
            identity: screen.focus_identity(),
            scopes: screen.focus_scopes(),
            generation: screen.focus_generation(),
        }
    }
}

/// Which screen a [`Screen`] is, for the keymap's per-screen bindings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ScreenKind {
    Workspace,
    Worktree,
    Standalone,
    History,
    Services,
    Agents,
    Winter,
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
    Select(Tab),
    Push(Box<dyn Screen>),
    Pop,
    Quit,
}

impl Session<'_> {
    /// The footer label of a plugin binding: its owner and title, as the host supplies them.
    fn plugin_label(&self, handle: PluginHandle) -> Option<String> {
        let entry = self.plugin_bindings.actions.get(handle)?;
        Some(safe(&format!("{}: {}", entry.plugin, entry.title)).replace('\n', " "))
    }

    /// Whether a workspace operation, agent setup, a service action, or a plugin action holds the session's one
    /// mutation slot, through the reap of its worker. Every admission of a mutation asks this one question.
    pub(crate) fn busy(&self, work: &Work<'_, '_>) -> bool {
        self.init.is_running() || work.mutation_running()
    }

    fn header(&self) -> Line<'_> {
        Line::styled(safe(&self.title).replace('\n', " "), PALETTE.accent()).centered()
    }
}

/// What every screen shares for the session.
pub(crate) struct Session<'h> {
    badges: services::badges::Badges,
    /// "Winter Dashboard", then " — <source override>" when the root option is set.
    pub title: String,
    /// The configuration loaded at launch: the overview's first last-good.
    pub launch: Workspace,
    pub init: agents::init::InitRun,
    pub history: History,
    pub notices: Notices,
    /// The plugin sources found at launch. Nothing rebuilds it.
    pub plugins: plugins::PluginRegistry,
    /// The enabled plugin actions the keymap's handles name, and their compiled bindings.
    pub plugin_bindings: PluginBindings,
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
    pub batch: Option<BatchNotice>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BatchNotice {
    pub status: String,
    pub rows: Vec<String>,
    pub processed: usize,
}

impl BatchNotice {
    fn text(&self, width: u16, room: u16) -> String {
        let footer = |shown: usize| {
            let remaining = self.rows.len().saturating_sub(shown);
            if remaining == 0 {
                format!("{} processed", self.processed)
            } else {
                format!(
                    "{} processed · {remaining} additional exceptions",
                    self.processed
                )
            }
        };
        let height = |text: &str| wrapped_height(&Line::from(text), width, u16::MAX);
        let full_footer = footer(0);
        if height(&full_footer) >= room {
            if height(&full_footer) <= room {
                return full_footer;
            }
            let compact = if self.rows.is_empty() {
                format!("{} processed", self.processed)
            } else {
                format!("{} processed · +{}", self.processed, self.rows.len())
            };
            if height(&compact) <= room {
                return compact;
            }
            return format!("{}+{}", self.processed, self.rows.len());
        }
        let status_height = height(&self.status);
        let shown = (0..=self.rows.len().min(10))
            .rev()
            .find(|&shown| {
                status_height
                    .saturating_add(shown as u16)
                    .saturating_add(height(&footer(shown)))
                    <= room
            })
            .unwrap_or(0);
        if status_height.saturating_add(height(&footer(shown))) > room {
            return footer(shown);
        }
        let spare = room - status_height - shown as u16 - height(&footer(shown));
        let separators = if shown == 0 { 1 } else { 2 };
        let separated = spare >= separators;
        let mut lines = vec![self.status.clone()];
        if separated {
            lines.push(String::new());
        }
        for row in self.rows.iter().take(shown) {
            let mut clipped = String::new();
            let mut used = 0;
            for c in safe(row).chars() {
                let char_width = Line::from(c.to_string()).width();
                if used + char_width > usize::from(width) {
                    break;
                }
                used += char_width;
                clipped.push(c);
            }
            lines.push(clipped);
        }
        if separated && shown > 0 {
            lines.push(String::new());
        }
        lines.push(footer(shown));
        lines.join("\n")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Severity {
    Information,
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
    snow: workspace::Snow,
}

impl<'h> Clock<'h> {
    pub(crate) fn new(host: &'h dyn ProviderHost, offset: UtcOffset) -> Self {
        let snow = workspace::Snow::new(host.now().unix_timestamp_nanos() as u64, host.monotonic());
        Self { host, offset, snow }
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
            batch: None,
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
            [("q".into(), "Back"), ("I".into(), "setup")]
        );
    }

    fn texts(screen: &FooterScreen, kind: ScreenKind) -> Vec<String> {
        footer(screen, &default_test_keymap().natives(kind))
            .into_iter()
            .map(|(t, _)| t)
            .collect()
    }

    #[test]
    fn a_taken_key_an_own_key_or_an_unhandled_action_hides_its_native() {
        let mut s = screen();
        s.taken = vec![key('r')];
        assert_eq!(
            texts(&s, ScreenKind::Workspace),
            ["F", "I", "P", "M", "t", "q"]
        );
        let mut s = screen();
        s.own = vec![(key('r'), "r".to_owned(), "Own")];
        assert_eq!(
            texts(&s, ScreenKind::Workspace),
            ["r", "F", "I", "P", "M", "t", "q"]
        );
        assert_eq!(
            footer(&s, &default_test_keymap().natives(ScreenKind::Workspace))[0].1,
            "Own"
        );
        let mut s = screen();
        s.unhandled = vec!["workspace.merge_all"];
        assert_eq!(
            texts(&s, ScreenKind::Workspace),
            ["r", "F", "I", "P", "t", "q"]
        );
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
