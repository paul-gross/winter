//! Agent matrix screen and its explicit reconciliation action.

pub(crate) mod init;

#[cfg(test)]
#[path = "agents_drawing_tests.rs"]
mod drawing_tests;

use std::time::Duration;

use ratatui_core::layout::Rect;
use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};

use super::history::{self, Cause, Failure};
use super::keys::ActionId;
use super::terminal::{Key, KeyCode, Modifiers};
use super::text::safe;
use super::work::{Done, Outcome, Work, WorkKind, WorkerPorts};
use super::workspace::{content_rail, draw_scrollbar, heading, reserve_scrollbar};
use super::{Screen, ScreenKind, Session, Transition, next_screen_id};
use crate::agent_cells::{self, CellStyle, Row, Tables};
use crate::agent_models::matrix;
use crate::diagnostics::Diagnostics;
use crate::termination::ConfigError;
use crate::trace::roots;

const MIN_TABLE_WIDTH: u16 = 100;

pub(crate) struct AgentView {
    seen_runs: u64,
    id: u64,
    tables: Option<Tables>,
    error: Option<String>,
    lines: Vec<PageLine>,
    top: usize,
    offset: u16,
    width: u16,
    height: u16,
}

enum PageLine {
    Text(Line<'static>),
    Table(Line<'static>),
}

pub(crate) fn failure(error: ConfigError) -> Failure {
    Failure {
        location: "AgentMatrixScreen.open".into(),
        repository: None,
        cause: Cause::Config(Box::new(error)),
        title: "config error",
    }
}

impl AgentView {
    pub(crate) fn open(session: &Session<'_>, work: &mut Work<'_, '_>) -> Box<dyn Screen> {
        let view = Self {
            seen_runs: session.init.finished(),
            id: next_screen_id(),
            tables: None,
            error: None,
            lines: Vec::new(),
            offset: 0,
            top: 0,
            width: 0,
            height: 0,
        };
        view.load(work);
        Box::new(view)
    }

    fn load(&self, work: &mut Work<'_, '_>) {
        work.start(
            self.id,
            WorkKind::Matrix,
            roots::LOAD_AGENT_MATRIX,
            load_matrix,
        );
    }

    fn max_top(&self) -> usize {
        self.lines.len().saturating_sub(usize::from(self.height))
    }

    fn max_offset(&self) -> u16 {
        if self.tables.is_some() {
            MIN_TABLE_WIDTH.saturating_sub(self.width)
        } else {
            0
        }
    }

    fn layout(&mut self) {
        self.lines.clear();
        let width = usize::from(self.width.max(2));
        if let Some(error) = &self.error {
            for text in format!("config error: {}", safe(error)).lines() {
                message(&mut self.lines, text, CellStyle::Red, width);
            }
        }
        let Some(tables) = &self.tables else {
            if self.error.is_none() {
                message(
                    &mut self.lines,
                    "Loading agent matrix…",
                    CellStyle::Dim,
                    width,
                );
            }
            return;
        };
        let tiers = &["tier", "claude", "codex", "opencode"][..];
        let agents = &["agent", "extension", "claude", "codex", "opencode"][..];
        for (title, labels, rows, empty) in [
            (
                "Code defaults",
                tiers,
                &tables.code_defaults,
                "No built-in model tiers.",
            ),
            (
                "Global overrides",
                tiers,
                &tables.global_overrides,
                "No global model tiers.",
            ),
            (
                "Effective matrix",
                agents,
                &tables.effective,
                "No agents discovered. Check extension adoption, manifests and agent definitions.",
            ),
        ] {
            if self.height >= 22 {
                self.lines.push(PageLine::Text(Line::default()));
            }
            self.lines.push(PageLine::Text(heading(title, None, false)));
            if self.height >= 22 {
                self.lines.push(PageLine::Text(Line::default()));
            }
            table(
                &mut self.lines,
                labels,
                rows,
                width.max(usize::from(MIN_TABLE_WIDTH)),
            );
            if rows.is_empty() {
                message(&mut self.lines, empty, CellStyle::Dim, width);
            }
        }
        if !tables.unmatched.is_empty() {
            let names = safe(&tables.unmatched.join(", ")).replace('\n', " ");
            message(
                &mut self.lines,
                &format!("Overrides matching no installed agent: {names}"),
                CellStyle::Yellow,
                width,
            );
        }
    }
}

pub(super) fn load_matrix(ports: &WorkerPorts<'_>, diagnostics: &mut Diagnostics<'_>) -> Outcome {
    if (ports.cancelled)() {
        return Outcome::Matrix(None);
    }
    Outcome::Matrix(Some(
        matrix::build_for_dashboard(ports.files, ports.start, diagnostics).map(|matrix| {
            let disk = agent_cells::on_disk(ports.files, &matrix);
            agent_cells::tables(&matrix, &disk)
        }),
    ))
}

fn style(style: CellStyle) -> Style {
    match style {
        CellStyle::Dim => Style::default().add_modifier(Modifier::DIM),
        CellStyle::White => Style::default().fg(Color::Gray),
        CellStyle::Cyan => Style::default().fg(Color::Cyan),
        CellStyle::Green => Style::default().fg(Color::Green),
        CellStyle::Yellow => Style::default().fg(Color::Yellow),
        CellStyle::Red => Style::default().fg(Color::Red),
    }
}

// Keep long model IDs, effort and copy markers in their column, including their styles.
fn wrap(parts: Vec<Span<'static>>, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut line = Line::default();
    let mut used = 0;
    for part in parts {
        let mut text = String::new();
        for grapheme in part.styled_graphemes(Style::default()) {
            let w = Span::raw(grapheme.symbol).width();
            if used + w > width {
                line.push_span(Span::styled(std::mem::take(&mut text), part.style));
                out.push(std::mem::take(&mut line));
                used = 0;
            }
            used += w;
            text.push_str(grapheme.symbol);
        }
        line.push_span(Span::styled(text, part.style));
    }
    out.push(line);
    out
}

fn message(lines: &mut Vec<PageLine>, text: &str, color: CellStyle, width: usize) {
    let parts = vec![Span::styled(text.to_owned(), style(color))];
    lines.extend(wrap(parts, width).into_iter().map(PageLine::Text));
}

fn cell(text: &str) -> Vec<Span<'static>> {
    vec![Span::raw(safe(text).replace('\n', " "))]
}

fn table(lines: &mut Vec<PageLine>, labels: &[&str], rows: &[Row], width: usize) {
    let effective = labels.len() == 5;
    let widths = if effective {
        let unit = width / 5;
        vec![unit - 2, unit + 2, unit, unit, width - 4 * unit]
    } else {
        // Leave more space for provider-qualified model names and override sources.
        let unit = width / 4;
        vec![unit / 2, unit, unit, width - 2 * unit - unit / 2]
    };
    let mut add = |columns: Vec<Vec<Span<'static>>>, style: Style| {
        let mut wrapped = Vec::<Line<'static>>::new();
        for (column, &size) in columns.into_iter().zip(&widths) {
            let mut parts = wrap(column, size - 2).into_iter();
            let start = wrapped.first().map_or(0, Line::width);
            if parts.len() > wrapped.len() {
                wrapped.resize_with(parts.len(), || Line::from(" ".repeat(start)));
            }
            for line in &mut wrapped {
                let part = parts.next().unwrap_or_default();
                let padding = size.saturating_sub(part.width() + 1);
                line.push_span(" ");
                line.spans.extend(part.spans);
                line.push_span(" ".repeat(padding));
            }
        }
        lines.extend(
            wrapped
                .into_iter()
                .map(|line| PageLine::Table(line.style(style))),
        );
    };
    add(
        labels.iter().map(|s| cell(s)).collect(),
        super::PALETTE.columns(),
    );
    for row in rows {
        let mut columns = vec![cell(&row.first)];
        if effective {
            columns.push(cell(&row.middle));
        }
        columns.extend(row.harnesses.iter().map(|parts| {
            parts
                .iter()
                .map(|s| Span::styled(safe(&s.text).replace('\n', " "), style(s.style)))
                .collect()
        }));
        add(columns, Style::default());
    }
}

fn scroll_line(line: Line<'static>, offset: u16) -> Line<'static> {
    let mut remaining = usize::from(offset);
    let mut spans = Vec::new();
    for span in line.spans {
        let mut text = String::new();
        for grapheme in span.styled_graphemes(Style::default()) {
            let width = Span::raw(grapheme.symbol).width();
            if remaining >= width {
                remaining -= width;
            } else if remaining > 0 {
                text.push_str(&" ".repeat(width - remaining));
                remaining = 0;
            } else {
                text.push_str(grapheme.symbol);
            }
        }
        spans.push(Span::styled(text, span.style));
    }
    Line::from(spans).style(line.style)
}

impl Screen for AgentView {
    fn id(&self) -> u64 {
        self.id
    }
    fn kind(&self) -> ScreenKind {
        ScreenKind::Agents
    }

    fn render(&mut self, frame: &mut Frame<'_>, session: &Session<'_>) {
        let area = session.content(frame, self.kind());
        let mut legend = Vec::new();
        let mut line = Line::default();
        for (label, color) in agent_cells::LEGEND {
            if line.width() > 0 {
                if line.width() + 2 + label.len() > usize::from(area.width) {
                    legend.push(std::mem::take(&mut line));
                } else {
                    line.push_span("  ");
                }
            }
            line.push_span(Span::styled(label, style(color)));
        }
        legend.push(line);
        let legend_height = (legend.len() as u16).min(area.height.saturating_sub(1));
        let height = area.height - legend_height;
        let width = area.width.saturating_sub(3).min(160);
        let left = area.x + area.width.saturating_sub(width + 1) / 2;
        if self.lines.is_empty() || self.width != width || self.height != height {
            self.width = width;
            self.height = height;
            self.layout();
            self.top = self.top.min(self.max_top());
            self.offset = self.offset.min(self.max_offset());
        }
        let mut body = Rect { height, ..area };
        let bar = reserve_scrollbar(&mut body, 0, self.lines.len(), usize::from(height));
        for (y, line) in self
            .lines
            .iter()
            .skip(self.top)
            .take(usize::from(height))
            .enumerate()
        {
            let row = Rect::new(left, area.y + y as u16, (width + 1).min(body.width), 1);
            match line {
                PageLine::Text(text) => frame.render_widget(text, row),
                PageLine::Table(text) => {
                    let inner = content_rail(frame, row, false);
                    if self.offset == 0 {
                        frame.render_widget(text, inner);
                    } else {
                        frame.render_widget(scroll_line(text.clone(), self.offset), inner);
                    }
                }
            }
        }
        draw_scrollbar(frame, bar, self.top);
        for (y, line) in legend
            .into_iter()
            .take(usize::from(legend_height))
            .enumerate()
        {
            frame.render_widget(
                line.centered(),
                Rect::new(area.x, body.bottom() + y as u16, area.width, 1),
            );
        }
    }

    fn on_action(
        &mut self,
        action: ActionId,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition {
        if action.0 == "agent_matrix.ws_init" {
            init::start(session, work);
        } else if action.0 == "agent_matrix.refresh" {
            self.load(work);
        }
        Transition::Stay
    }
    fn handles(&self, action: ActionId) -> bool {
        matches!(action.0, "agent_matrix.refresh" | "agent_matrix.ws_init")
    }
    fn takes(&self, key: Key) -> bool {
        let key = super::keymap::spec::normalize(key);
        let plain = key.modifiers == Modifiers::default();
        let ctrl = key.modifiers
            == (Modifiers {
                ctrl: true,
                ..Modifiers::default()
            });
        match key.code {
            KeyCode::Char('q' | 'j' | 'k') | KeyCode::Up | KeyCode::Down => plain,
            KeyCode::Home | KeyCode::End => plain || ctrl,
            KeyCode::PageUp | KeyCode::PageDown => plain || (ctrl && self.max_offset() > 0),
            KeyCode::Char('h' | 'l') | KeyCode::Left | KeyCode::Right => {
                plain && self.max_offset() > 0
            }
            _ => false,
        }
    }
    fn on_key(
        &mut self,
        key: Key,
        _: &mut Session<'_>,
        _: &mut Work<'_, '_>,
    ) -> Option<Transition> {
        let key = super::keymap::spec::normalize(key);
        if !self.takes(key) {
            return None;
        }
        let page = usize::from(self.height);
        match key.code {
            KeyCode::Char('q') => return Some(Transition::Quit),
            KeyCode::Char('k') | KeyCode::Up => self.top = self.top.saturating_sub(1),
            KeyCode::Char('j') | KeyCode::Down => self.top = (self.top + 1).min(self.max_top()),
            KeyCode::Home => self.top = 0,
            KeyCode::End => self.top = self.max_top(),
            KeyCode::PageUp if key.modifiers.ctrl => {
                self.offset = self.offset.saturating_sub(self.width)
            }
            KeyCode::PageDown if key.modifiers.ctrl => {
                self.offset = (self.offset + self.width).min(self.max_offset())
            }
            KeyCode::PageUp => self.top = self.top.saturating_sub(page),
            KeyCode::PageDown => self.top = (self.top + page).min(self.max_top()),
            KeyCode::Char('h') | KeyCode::Left => self.offset = self.offset.saturating_sub(1),
            KeyCode::Char('l') | KeyCode::Right => {
                self.offset = (self.offset + 1).min(self.max_offset())
            }
            _ => return None,
        }
        Some(Transition::Stay)
    }
    fn on_done(
        &mut self,
        done: Done,
        session: &mut Session<'_>,
        _: &mut Work<'_, '_>,
    ) -> Transition {
        match done.outcome {
            Outcome::Matrix(Some(Ok(tables))) => {
                self.tables = Some(tables);
                self.error = None;
                self.lines.clear();
            }
            Outcome::Matrix(Some(Err(error))) => {
                self.error = Some(error.to_string());
                self.lines.clear();
                history::capture(session, failure(error));
            }
            Outcome::Matrix(None) => {}
            other => other.dropped(session),
        }
        Transition::Stay
    }
    fn on_tick(
        &mut self,
        _: Duration,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition {
        if self.seen_runs != session.init.finished() {
            self.seen_runs = session.init.finished();
            self.load(work);
        }
        Transition::Stay
    }
    fn own_footer(&self) -> Vec<(Key, String, &'static str)> {
        let mut hints = vec![(
            Key {
                code: KeyCode::Char('q'),
                modifiers: Modifiers::default(),
            },
            "q".into(),
            "Quit",
        )];
        if self.max_offset() > 0 {
            hints.push((
                Key {
                    code: KeyCode::Right,
                    modifiers: Modifiers::default(),
                },
                "←/→".into(),
                "Pan",
            ));
        }
        hints
    }
}
