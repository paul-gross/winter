use std::sync::{Arc, PoisonError};

use ratatui_core::layout::{Constraint, Layout, Rect};
use ratatui_core::style::{Color, Style};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_widgets::paragraph::Paragraph;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::{Backend, Detail, Row, Snapshot, State, Tail, clean};
use crate::dashboard::services::metrics;
use crate::dashboard::widgets::{content_rail, draw_scrollbar, heading, reserve_scrollbar};
use crate::dashboard::{PALETTE, Session};

fn label(text: &'static str) -> Span<'static> {
    Span::styled(text, PALETTE.columns())
}

fn uptime(row: &Row, session: &Session<'_>) -> Option<String> {
    if row.status.state != State::Running {
        return None;
    }
    let start = OffsetDateTime::parse(row.status.since.as_deref()?, &Rfc3339).ok()?;
    let seconds = (session.clock.now_local() - start).whole_seconds();
    match seconds {
        ..0 => None,
        0..60 => Some(format!("{seconds}s")),
        60..3600 => Some(format!("{}m {}s", seconds / 60, seconds % 60)),
        3600..86400 => Some(format!("{}h {}m", seconds / 3600, seconds / 60 % 60)),
        _ => Some(format!("{}d {}h", seconds / 86400, seconds / 3600 % 24)),
    }
}

fn overview(row: &Row, session: &Session<'_>) -> [Line<'static>; 2] {
    let [_, _, provider, state, health, ports, _, _] = row.cells();
    let mut summary = Line::from(vec![
        Span::raw(" "),
        state,
        Span::raw("  "),
        health,
        Span::raw("  "),
        provider,
        label("   Ports "),
        ports,
    ]);
    if let Some(elapsed) = uptime(row, session) {
        summary.push_span(label("   Uptime "));
        summary.push_span(elapsed);
    }
    let handle = row.status.handle.as_deref().unwrap_or("—");
    let identity = match row.backend {
        Backend::Tmux => {
            let session = row.session.as_deref().unwrap_or("—");
            let pane = handle
                .strip_prefix(session)
                .and_then(|h| h.strip_prefix(':'))
                .unwrap_or(handle);
            let pid = row
                .pid
                .map_or_else(|| "—".to_owned(), |pid| pid.to_string());
            Line::from(vec![
                label(" Session "),
                Span::raw(clean(session)),
                label("   Pane "),
                Span::raw(clean(pane)),
                label("   Pane PID "),
                Span::raw(pid),
            ])
        }
        Backend::Docker => Line::from(vec![label(" Container "), Span::raw(clean(handle))]),
        Backend::ProcessCompose => Line::from(vec![label(" PID "), Span::raw(clean(handle))]),
    };
    [summary, identity]
}

impl Detail {
    pub(in crate::dashboard::services) fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        session: &Session<'_>,
        data: Option<&Snapshot>,
        metrics: &metrics::Observers,
        feedback: Option<Line<'static>>,
    ) {
        let title = clean(&self.selection.address.pattern());
        let [header, body] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
        frame.render_widget(heading(&title, None, true), header);
        let Some(row) = data.and_then(|snapshot| self.row(snapshot)) else {
            let message = if data.is_none() {
                "Status unavailable"
            } else {
                "Service missing or ambiguous"
            };
            frame.render_widget(
                Paragraph::new(vec![
                    Line::styled(format!("{message} · Esc to return"), PALETTE.columns())
                        .centered(),
                    feedback.unwrap_or_default(),
                ]),
                body,
            );
            return;
        };
        let mut lines = Vec::new();
        let [summary, identity] = overview(row, session);
        if body.height >= 3 {
            lines.push(summary);
        }
        if body.height >= 7 {
            lines.push(identity);
        }
        let overview = lines.len();
        if body.height >= 12
            && let Some(config) = &row.config
        {
            let mut directory = Line::from(vec![
                label(" Directory "),
                Span::raw(config.directory.clone()),
            ]);
            let command = Line::from(vec![label(" Command "), Span::raw(config.command.clone())]);
            let probe = Line::from(vec![label(" Health check "), Span::raw(config.check)]);
            if directory.width() + command.width() + probe.width() + 4 <= usize::from(body.width) {
                for field in [command, probe] {
                    directory.push_span("  ");
                    directory.spans.extend(field.spans);
                }
                lines.push(directory);
            } else {
                lines.extend([directory, command, probe]);
            }
        }
        if let Some(note) = feedback {
            lines.push(note);
        }
        // Reserve the log heading and at least five log lines before expanding.
        let budget = body.height.saturating_sub(lines.len() as u16 + 6);
        let chart_height = if body.width >= 68 && budget >= 6 {
            budget.min(10)
        } else if body.height >= 9 {
            2
        } else {
            0
        };
        let config = lines.split_off(overview);
        let [metadata, charts, configuration, logs] = Layout::vertical([
            Constraint::Length(overview as u16),
            Constraint::Length(chart_height),
            Constraint::Length(config.len() as u16),
            Constraint::Min(0),
        ])
        .areas(body);
        frame.render_widget(Paragraph::new(lines), metadata);
        let empty = metrics::History::default();
        metrics
            .history(row)
            .unwrap_or(&empty)
            .draw(frame, charts, session.clock.monotonic(), row);
        frame.render_widget(Paragraph::new(config), configuration);
        let unavailable = !self.can_stream(row);
        self.tail.draw(frame, logs, unavailable);
    }
}

impl Tail {
    fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, unavailable: bool) {
        if area.is_empty() {
            return;
        }
        let [header, body] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
        let ended = self.started && Arc::strong_count(&self.output) == 1;
        let (mode, color) = if unavailable {
            ("unavailable", Color::Yellow)
        } else if self.paused.is_some() {
            ("paused · f to follow", Color::Yellow)
        } else if ended {
            ("stream ended", Color::Yellow)
        } else if !self.started {
            ("waiting", Color::Yellow)
        } else {
            ("● following", Color::Green)
        };
        let status = Span::styled(mode, Style::new().fg(color));
        frame.render_widget(heading("Logs", Some(status), true), header);
        let mut body = content_rail(frame, body, true);
        self.page = usize::from(body.height);
        if unavailable || body.is_empty() {
            return;
        }
        let live = self.output.lock().unwrap_or_else(PoisonError::into_inner);
        let lines = self.paused.as_ref().unwrap_or(&live);
        let total = lines.len();
        let last = total.saturating_sub(self.page);
        self.top = if self.paused.is_some() {
            self.top.min(last)
        } else {
            last
        };
        let visible: Vec<_> = lines
            .iter()
            .skip(self.top)
            .take(self.page)
            .cloned()
            .collect();
        drop(live);
        if total == 0 {
            let message = if ended {
                " No log output"
            } else {
                " Waiting for log output…"
            };
            frame.render_widget(Line::styled(message, PALETTE.columns()), body);
            return;
        }
        let bar = reserve_scrollbar(&mut body, 0, total, self.page);
        let lines: Vec<_> = visible.iter().map(|line| Line::raw(clean(line))).collect();
        frame.render_widget(Paragraph::new(lines).scroll((0, self.horizontal)), body);
        draw_scrollbar(frame, bar, self.top);
    }
}
