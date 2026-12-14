//! Service inventory. Only an explicit key can request a single-service lifecycle operation.

mod actions;
pub(super) mod badges;
mod collect;
mod metrics;
mod table;

use std::path::PathBuf;
use std::time::Duration;

use ratatui_core::layout::{Constraint, Layout, Margin};
use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};

use super::work::{Done, Outcome, Work, WorkKind};
use super::{
    ActionId, Key, KeyCode, Modifiers, PALETTE, Screen, ScreenKind, Session, Transition,
    next_screen_id, safe,
};
use crate::scope_env::WORKSPACE_SCOPE;
use crate::services::provider::{Backend, Health, ServiceStatus, State};
use table::Section;

const INTERVAL: Duration = Duration::from_secs(5);
const HEADERS: [&str; 8] = [
    "Environment",
    "Service",
    "Provider",
    "State",
    "Health",
    "Ports",
    "CPU",
    "RAM",
];
const STATES: [(&str, &str, Color); 4] = [
    ("running", "run", Color::Green),
    ("stopped", "off", Color::Yellow),
    ("unknown", "?", Color::LightMagenta),
    ("unavailable", "n/a", Color::LightRed),
];

pub(crate) enum Update {
    Status(Snapshot),
    Metrics(Vec<(usize, metrics::Usage)>),
    Action(actions::Completion),
}

#[derive(Default)]
pub(crate) struct Snapshot {
    root: PathBuf,
    rows: Vec<Row>,
    problems: Vec<Problem>,
    warning: Option<String>,
}

#[derive(PartialEq, Eq)]
struct Problem {
    message: String,
    project: Option<String>,
}

impl Problem {
    fn summary(&self, label: &str, more: usize, width: u16) -> Line<'static> {
        let count = if more == 0 {
            String::new()
        } else {
            format!(" +{more}")
        };
        let (summary, short, compact) = match &self.project {
            Some(project) => (
                format!("Docker: {} uses a different Compose file", clean(project)),
                "Docker: Compose mismatch".to_owned(),
                "Compose mismatch",
            ),
            None => {
                let message = clean(&self.message);
                let source = message
                    .split_once(": ")
                    .map_or("Service error", |(source, _)| source);
                (message.clone(), source.to_owned(), "Service error")
            }
        };
        let choices = [
            format!(" {label} · {summary}{count} · 4 Diagnostics"),
            format!(" {label} · {short}{count} · 4 Diagnostics"),
            format!(" {label} · {short}{count} · 4 Diag"),
            format!("{label} · {compact}{count} · 4 Diag"),
            format!(" {label}{count} · 4 Diagnostics"),
            format!("{label} · 4 Diag"),
            "4 Diag".to_owned(),
        ];
        choices
            .into_iter()
            .map(Line::from)
            .find(|line| line.width() <= usize::from(width))
            .unwrap_or_else(|| Line::from("4"))
            .style(Style::new().fg(Color::Yellow))
    }
}

struct Row {
    scope: String,
    backend: Backend,
    declared: bool,
    foreign: bool,
    utility: bool,
    status: ServiceStatus,
    unavailable: Option<String>,
    session: Option<String>,
    sample: bool,
    usage: Option<metrics::Usage>,
}

fn clean(text: &str) -> String {
    safe(text).replace('\n', " ")
}

impl Row {
    fn category(&self) -> usize {
        if self.unavailable.is_some() {
            return 3;
        }
        match self.status.state {
            State::Running => 0,
            State::Stopped => 1,
            State::Unknown => 2,
        }
    }

    fn context(&self) -> String {
        if let Some(reason) = &self.unavailable {
            return clean(reason);
        }
        if self.foreign {
            return "tmux session belongs to another workspace".to_owned();
        }
        let mut parts = Vec::new();
        let handle = self.status.handle.as_deref();
        match (self.backend, self.status.state, handle) {
            (Backend::Tmux, State::Unknown, _) => {
                // The tmux provider reports unknown for an unmarked session.
                parts.push("tmux ownership unverified".to_owned());
                if let Some(session) = &self.session {
                    parts.push(clean(session));
                }
            }
            (Backend::Tmux, State::Stopped, None) => parts.push("No owned tmux pane".to_owned()),
            (Backend::Tmux, _, Some(pane)) => {
                parts.push(format!("Pane {}", clean(pane)));
                if self.status.state == State::Stopped {
                    parts.push("no child process".to_owned());
                }
            }
            (Backend::ProcessCompose, _, Some(pid)) => parts.push(format!("PID {}", clean(pid))),
            (Backend::Docker, _, Some(name)) => parts.push(format!("Container {}", clean(name))),
            (Backend::Docker, State::Stopped, None) => parts.push("No container".to_owned()),
            (_, State::Stopped, _) => parts.push("Inactive".to_owned()),
            _ => parts.push("No process handle reported".to_owned()),
        }
        if self.utility {
            parts.push("interactive pane".to_owned());
        }
        if let Some(since) = &self.status.since {
            parts.push(format!("since {}", clean(since)));
        }
        if let Some(path) = &self.status.log_path {
            parts.push(format!("log {}", clean(path)));
        }
        parts.join(" · ")
    }

    fn key(&self) -> (bool, &str, &str, Backend, Option<&str>) {
        (
            self.scope != WORKSPACE_SCOPE,
            &self.scope,
            &self.status.name,
            self.backend,
            self.status.handle.as_deref(),
        )
    }

    fn cells(&self) -> [Span<'static>; 8] {
        let provider = match self.backend {
            Backend::Docker => "Docker",
            Backend::Tmux => "tmux",
            Backend::ProcessCompose => "Process Compose",
        };
        let muted = Style::new().add_modifier(Modifier::DIM);
        let good = Style::new().fg(Color::Green);
        let (label, _, color) = STATES[self.category()];
        let state = Span::styled(label, Style::new().fg(color));
        let health = match (self.status.state, self.status.health) {
            (State::Running, Health::Healthy) => Span::styled("healthy", good),
            (State::Running, Health::Unhealthy) => {
                Span::styled("unhealthy", Style::new().fg(Color::LightRed))
            }
            _ => Span::styled("—", muted),
        };
        let ports = if self.status.ports.is_empty() {
            Span::styled("—", muted)
        } else {
            Span::raw(
                self.status
                    .ports
                    .iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        };
        let (cpu, ram) = match &self.usage {
            Some(usage) => (Span::raw(usage.cpu.clone()), Span::raw(usage.ram.clone())),
            None => (Span::styled("—", muted), Span::styled("—", muted)),
        };
        [
            Span::styled(clean(&self.scope), PALETTE.section()),
            Span::raw(clean(&self.status.name)),
            Span::raw(provider),
            state,
            health,
            ports,
            cpu,
            ram,
        ]
    }
}

enum Phase {
    Idle,
    Reading,
    Pending(metrics::Batch),
    Sampling,
    Acting(String),
}

pub(super) struct Services {
    id: u64,
    data: Snapshot,
    sections: [Section; 2],
    focus: usize,
    phase: Phase,
    due: Duration,
    stale: bool,
    feedback: Option<(Duration, Line<'static>)>,
}

impl Services {
    pub(super) fn new() -> Self {
        Self {
            id: next_screen_id(),
            data: Snapshot::default(),
            sections: [Section::new(true), Section::new(false)],
            focus: 0,
            phase: Phase::Idle,
            due: Duration::ZERO,
            stale: false,
            feedback: None,
        }
    }

    fn replace(&mut self, mut data: Snapshot, session: &mut Session<'_>) {
        for problem in data.problems.iter().rev() {
            if !self.data.problems.contains(problem) {
                super::history::service_problem(session, &problem.message);
            }
        }
        self.stale =
            !data.problems.is_empty() && data.rows.is_empty() && !self.data.rows.is_empty();
        if self.stale {
            self.data.problems = data.problems;
            return;
        }
        let previous = &self.data.rows;
        // Keep the last sample visible until its replacement arrives, only for the same instance.
        for row in &mut data.rows {
            if row.status.state == State::Running
                && row.sample
                && let Ok(i) = previous.binary_search_by(|old| old.key().cmp(&row.key()))
                && previous[i].status.since == row.status.since
            {
                row.usage = previous[i].usage.clone();
            }
        }
        if let Some(batch) = metrics::Batch::new(&data) {
            self.phase = Phase::Pending(batch);
        }
        self.data = data;
    }

    fn switch(&mut self) {
        if !self.sections[1 - self.focus].is_empty() {
            self.focus = 1 - self.focus;
        }
    }

    fn selected(&self) -> Option<&Row> {
        self.sections[self.focus].selected(&self.data.rows)
    }

    fn action(&self) -> Option<actions::Action> {
        if self.stale || !matches!(self.phase, Phase::Idle) || self.due.is_zero() {
            return None;
        }
        actions::Action::available(&self.data, self.selected()?)
    }
}

impl Screen for Services {
    fn id(&self) -> u64 {
        self.id
    }
    fn kind(&self) -> ScreenKind {
        ScreenKind::Services
    }

    fn refresh_countdown(&self, now: Duration) -> Option<Line<'static>> {
        if !matches!(self.phase, Phase::Idle) || now >= self.due {
            return Some(Line::default());
        }
        let seconds = self.due.saturating_sub(now).as_secs_f64().ceil() as u64;
        Some(Line::styled(
            format!("{seconds}s"),
            Style::new().add_modifier(Modifier::DIM),
        ))
    }

    fn render(&mut self, frame: &mut Frame<'_>, session: &Session<'_>) {
        let area = session.content(frame, self.kind()).inner(Margin::new(1, 0));
        if area.is_empty() {
            return;
        }
        let rows = &self.data.rows;
        let now = session.clock.monotonic();
        let message = if let Some(problem) = self.data.problems.first() {
            let label = if self.stale {
                "Last snapshot"
            } else if rows.iter().all(|row| row.unavailable.is_some()) {
                "Unavailable"
            } else {
                "Partial"
            };
            problem.summary(label, self.data.problems.len() - 1, area.width)
        } else if let Some(warning) = &self.data.warning {
            Line::styled(
                format!(" {}", clean(warning)),
                Style::new().fg(Color::Yellow),
            )
        } else if rows.is_empty() {
            let text = if matches!(self.phase, Phase::Reading) {
                "Reading service status…"
            } else {
                "No services configured"
            };
            Line::styled(text, PALETTE.columns()).centered()
        } else {
            Line::styled(
                " Docker: sample  ·  Local trees: ps %CPU, summed RSS  ·  — unavailable",
                Style::new().add_modifier(Modifier::DIM),
            )
        };
        if rows.is_empty() {
            let height = if area.height >= 5 {
                3
            } else {
                u16::from(area.height > 1)
            };
            let [label, body] =
                Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(area);
            frame.render_widget(
                super::workspace::heading("Services", None, true),
                label.inner(Margin::new(0, height / 2)),
            );
            let inner = super::workspace::content_rail(frame, body, true);
            frame.render_widget(message, inner);
            return;
        }
        let notes = if area.height >= 8 {
            2
        } else {
            u16::from(area.height >= 5)
        };
        let [body, info] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(notes)]).areas(area);
        let height = if body.height >= 13 {
            3
        } else {
            u16::from(body.height >= 4)
        };
        let top = self.sections[0]
            .height()
            .saturating_add(height)
            .min(body.height.saturating_sub(height + 2).max(body.height / 2));
        let [workspace, features] =
            Layout::vertical([Constraint::Length(top), Constraint::Min(0)]).areas(body);
        self.sections[0].draw(frame, workspace, self.focus == 0, height);
        self.sections[1].draw(frame, features, self.focus == 1, height);

        let feedback = match &self.phase {
            Phase::Acting(text) => Some(Line::styled(text.clone(), PALETTE.accent())),
            _ => self
                .feedback
                .as_ref()
                .filter(|(until, _)| now < *until)
                .map(|(_, line)| line.clone()),
        };
        let context = match self.selected() {
            Some(row) if row.unavailable.is_some() && self.data.problems.len() == 1 => {
                format!("{} · provider status unavailable", clean(&row.status.name))
            }
            Some(row) => row.context(),
            None => "All services stopped · Enter to expand".to_owned(),
        };
        let context = Line::styled(format!(" {context}"), PALETTE.columns());
        let lines = if notes == 2 {
            vec![feedback.unwrap_or(context), message]
        } else {
            vec![feedback.unwrap_or({
                if self.data.problems.is_empty() {
                    context
                } else {
                    message
                }
            })]
        };
        frame.render_widget(ratatui_widgets::paragraph::Paragraph::new(lines), info);
    }

    fn on_done(
        &mut self,
        done: Done,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition {
        self.phase = Phase::Idle;
        self.due = session.clock.monotonic() + INTERVAL;
        match done.outcome {
            Outcome::Services(Update::Status(data)) => {
                session.badges = badges::Badges::from_snapshot(&data);
                self.replace(data, session);
            }
            Outcome::Services(Update::Action(result)) => {
                self.feedback =
                    Some((session.clock.monotonic() + INTERVAL, result.report(session)));
                self.due = Duration::ZERO;
                work.observe_services = true;
            }
            Outcome::Services(Update::Metrics(samples)) => {
                for row in &mut self.data.rows {
                    row.usage = None;
                }
                for (index, usage) in samples {
                    self.data.rows[index].usage = Some(usage);
                }
            }
            other => other.dropped(session),
        }
        for section in &mut self.sections {
            section.rebuild(&self.data.rows);
        }
        if self.sections[self.focus].is_empty() {
            self.switch();
        }
        Transition::Stay
    }

    fn on_tick(
        &mut self,
        now: Duration,
        _: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition {
        work.observe_services = false;
        if matches!(self.phase, Phase::Idle | Phase::Pending(_)) && now >= self.due {
            self.phase = Phase::Reading;
            work.start(
                self.id,
                WorkKind::Refresh,
                "dashboard service status",
                collect::status,
            );
        } else if matches!(self.phase, Phase::Pending(_))
            && let Phase::Pending(batch) = std::mem::replace(&mut self.phase, Phase::Sampling)
        {
            let root = self.data.root.clone();
            work.start(
                self.id,
                WorkKind::Refresh,
                "dashboard service metrics",
                move |ports, _| batch.sample(ports, &root),
            );
        }
        Transition::Stay
    }

    fn on_action(
        &mut self,
        action: ActionId,
        _: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition {
        if action.0 == "services.observe" && matches!(self.phase, Phase::Idle | Phase::Pending(_)) {
            self.phase = Phase::Reading;
            work.start(
                self.id,
                WorkKind::Refresh,
                "dashboard service status",
                collect::status,
            );
        }
        Transition::Stay
    }

    fn handles(&self, _: ActionId) -> bool {
        false
    }

    fn takes(&self, key: Key) -> bool {
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        (key.modifiers == ctrl && matches!(key.code, KeyCode::Char('j' | 'k')))
            || (key.modifiers == shift && matches!(key.code, KeyCode::Char('R') | KeyCode::BackTab))
            || key.modifiers == Modifiers::default()
                && matches!(
                    key.code,
                    KeyCode::Char('q' | 'r' | 'j' | 'k' | 's' | 'R')
                        | KeyCode::Up
                        | KeyCode::Down
                        | KeyCode::Tab
                        | KeyCode::BackTab
                        | KeyCode::Enter
                        | KeyCode::PageUp
                        | KeyCode::PageDown
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::Left
                        | KeyCode::Right
                )
    }

    fn on_key(
        &mut self,
        key: Key,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Option<Transition> {
        if !self.takes(key) {
            return None;
        }
        match key.code {
            KeyCode::Char('q') => return Some(Transition::Quit),
            KeyCode::Char('r') => self.due = Duration::ZERO,
            KeyCode::Tab | KeyCode::BackTab => self.switch(),
            KeyCode::Char('j' | 'k') if key.modifiers.ctrl => self.switch(),
            KeyCode::Enter => self.sections[self.focus].toggle(&self.data.rows),
            KeyCode::Char(key @ ('s' | 'R')) => {
                let now = session.clock.monotonic();
                if let Some(action) = self.action()
                    && action.key() == key
                    && now < self.due
                    && !session.init.is_running()
                    && let Some(row) = self.selected()
                {
                    self.phase = Phase::Acting(action.start(self.id, &self.data, row, work));
                } else if !matches!(self.phase, Phase::Acting(_)) {
                    self.feedback = Some((
                        now + Duration::from_secs(2),
                        Line::styled(
                            " Action unavailable · select a current individual service",
                            Style::new().fg(Color::Yellow),
                        ),
                    ));
                }
            }
            code => {
                if self.sections[self.focus].navigate(code) {
                    self.switch();
                }
            }
        }
        Some(Transition::Stay)
    }

    fn own_footer(&self) -> Vec<(Key, String, &'static str)> {
        let plain = |code| Key {
            code,
            modifiers: Modifiers::default(),
        };
        let mut entries = vec![
            (plain(KeyCode::Tab), "Tab".into(), "Focus"),
            (plain(KeyCode::Char('j')), "j/k".into(), "Select"),
        ];
        if let Some(label) = self.sections[self.focus].toggle_label() {
            entries.push((plain(KeyCode::Enter), "Enter".into(), label));
        }
        if let Some(action) = self.action() {
            entries.push((
                plain(KeyCode::Char(action.key())),
                action.key().to_string(),
                action.label(),
            ));
        }
        entries.extend([
            (plain(KeyCode::Char('r')), "r".into(), "Refresh"),
            (plain(KeyCode::Char('q')), "q".into(), "Quit"),
        ]);
        entries
    }
}
