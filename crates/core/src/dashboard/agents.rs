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
use ratatui_widgets::paragraph::Paragraph;

use super::history::{self, Cause, Failure};
use super::keys::ActionId;
use super::terminal::{Key, KeyCode, Modifiers};
use super::text::safe;
use super::work::{Done, Outcome, Work, WorkKind, WorkerPorts};
use super::{Screen, ScreenKind, Session, Transition, next_screen_id};
use crate::agent_cells::{self, CellStyle, Row, Tables};
use crate::agent_models::matrix;
use crate::diagnostics::Diagnostics;
use crate::termination::ConfigError;
use crate::trace::roots;

pub(crate) struct AgentView {
    seen_runs: u64,
    id: u64,
    tables: Option<Tables>,
    error: Option<String>,
    focus: Focus,
    rows: [usize; 3],
    offset: [u16; 3],
    scroll: [u16; 3],
    top: u16,
    width: u16,
    height: u16,
    reveal: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TableId {
    CodeDefaults,
    GlobalOverrides,
    Effective,
}

impl TableId {
    const ALL: [Self; 3] = [Self::CodeDefaults, Self::GlobalOverrides, Self::Effective];
    fn index(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Body,
    Table(TableId),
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
            focus: Focus::Body,
            rows: [0; 3],
            offset: [0; 3],
            scroll: [0; 3],
            top: 0,
            width: 0,
            height: 0,
            reveal: false,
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

    fn entries(&self, table: usize) -> &[Row] {
        self.tables.as_ref().map_or(&[], |t| match table {
            0 => &t.code_defaults,
            1 => &t.global_overrides,
            _ => &t.effective,
        })
    }

    fn table_height(&self, t: usize) -> u16 {
        if self.tables.is_none() {
            0
        } else {
            u16::try_from(self.entries(t).len().saturating_add(1))
                .unwrap_or(u16::MAX)
                .min(self.height)
        }
    }

    fn table_start(&self, t: usize) -> u16 {
        let errors = self.error.as_ref().map_or(0, |e| safe(e).lines().count());
        let mut start = u16::try_from(errors).unwrap_or(u16::MAX);
        for i in 0..t {
            start = start.saturating_add(1).saturating_add(self.table_height(i));
        }
        start.saturating_add(1)
    }

    fn content_height(&self) -> u16 {
        self.table_start(2)
            .saturating_add(self.table_height(2))
            .saturating_add(u16::from(
                self.tables
                    .as_ref()
                    .is_some_and(|t| !t.unmatched.is_empty()),
            ))
    }

    fn reveal_table(&mut self, t: usize) {
        let start = self.table_start(t);
        let end = start.saturating_add(self.table_height(t));
        if start < self.top || self.table_height(t) >= self.height {
            self.top = start;
        } else if end > self.top.saturating_add(self.height) {
            self.top = end.saturating_sub(self.height);
        }
        self.top = self
            .top
            .min(self.content_height().saturating_sub(self.height));
    }

    fn reveal_row(&mut self, t: usize) {
        let visible = self.table_height(t).saturating_sub(1);
        let row = u16::try_from(self.rows[t]).unwrap_or(u16::MAX);
        if row < self.scroll[t] {
            self.scroll[t] = row;
        } else if visible > 0 && row >= self.scroll[t].saturating_add(visible) {
            self.scroll[t] = row.saturating_add(1).saturating_sub(visible);
        }
    }

    fn after_load(&mut self) {
        self.offset = [0; 3];
        self.scroll = [0; 3];
        let focused = match self.focus {
            Focus::Body => TableId::ALL
                .into_iter()
                .find(|t| !self.entries(t.index()).is_empty()),
            Focus::Table(t) => Some(t),
        };
        let old = if self.focus == Focus::Body {
            [0; 3]
        } else {
            self.rows
        };
        self.rows = [0; 3];
        if let Some(t) = focused {
            let i = t.index();
            self.rows[i] = old[i].min(self.entries(i).len().saturating_sub(1));
            self.focus = Focus::Table(t);
            self.reveal = true;
        }
    }
}

pub(super) fn load_matrix(ports: &WorkerPorts<'_>, diagnostics: &mut Diagnostics<'_>) -> Outcome {
    if (ports.cancelled)() {
        return Outcome::Matrix(None);
    }
    Outcome::Matrix(Some(
        matrix::build(ports.files, ports.start, diagnostics).map(|matrix| {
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

// Fit by terminal columns, retaining the style of every surviving segment.
fn fit(parts: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let total: usize = parts
        .iter()
        .flat_map(|part| part.styled_graphemes(Style::default()))
        .map(|grapheme| Span::raw(grapheme.symbol).width())
        .sum();
    let limit = if total > width {
        width.saturating_sub(1)
    } else {
        width
    };
    let mut out = Vec::new();
    let mut used = 0;
    let mut stopped = false;
    for part in parts {
        let mut text = String::new();
        for grapheme in part.styled_graphemes(Style::default()) {
            let w = Span::raw(grapheme.symbol).width();
            if used + w > limit {
                stopped = true;
                break;
            }
            used += w;
            text.push_str(grapheme.symbol);
        }
        out.push(Span::styled(text, part.style));
        if stopped {
            break;
        }
    }
    if total > width && width > 0 {
        out.push(Span::raw("…"));
        used += 1;
    }
    out.push(Span::raw(" ".repeat(width.saturating_sub(used))));
    out
}

fn cell(text: &str) -> Vec<Span<'static>> {
    vec![Span::raw(safe(text).replace('\n', " "))]
}

fn table_line(columns: [Vec<Span<'static>>; 5]) -> Line<'static> {
    let mut spans = Vec::new();
    for (column, width) in columns.into_iter().zip([25, 21, 48, 48, 48]) {
        spans.push(Span::raw(" "));
        spans.extend(fit(column, width));
        spans.push(Span::raw(" "));
    }
    Line::from(spans)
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
            } else {
                if remaining > 0 {
                    text.push_str(&" ".repeat(width - remaining));
                    remaining = 0;
                } else {
                    text.push_str(grapheme.symbol);
                }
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
        let area = frame.area();
        let height = area.height.saturating_sub(3);
        let resized = self.width != area.width || self.height != height;
        self.width = area.width;
        self.height = height;
        for offset in &mut self.offset {
            *offset = (*offset).min(200u16.saturating_sub(area.width));
        }
        for t in 0..3 {
            self.reveal_row(t);
        }
        self.top = self.top.min(self.content_height().saturating_sub(height));
        if self.reveal || resized {
            if let Focus::Table(t) = self.focus {
                self.reveal_row(t.index());
                self.reveal_table(t.index());
            }
            self.reveal = false;
        }
        frame.render_widget(
            Paragraph::new(safe(&session.title).into_owned())
                .style(Style::default().add_modifier(Modifier::BOLD)),
            Rect::new(area.x, area.y, area.width, area.height.min(1)),
        );
        let mut lines: Vec<(Line<'static>, u16)> = Vec::new();
        if let Some(error) = &self.error {
            for (i, line) in safe(error).lines().enumerate() {
                lines.push((
                    Line::styled(
                        format!("{}{line}", if i == 0 { "config error: " } else { "" }),
                        style(CellStyle::Red),
                    ),
                    0,
                ));
            }
        }
        for (t, title) in ["Code defaults", "Global overrides", "Effective matrix"]
            .into_iter()
            .enumerate()
        {
            lines.push((
                Line::styled(title, Style::default().add_modifier(Modifier::BOLD)),
                0,
            ));
            let table_height = self.table_height(t);
            if self.tables.is_some() && table_height > 0 {
                let labels = if t == 2 {
                    ["agent", "extension", "claude", "codex", "opencode"]
                } else {
                    ["tier", "", "claude", "codex", "opencode"]
                };
                lines.push((table_line(labels.map(cell)), self.offset[t]));
                for (index, row) in self
                    .entries(t)
                    .iter()
                    .enumerate()
                    .skip(self.scroll[t] as usize)
                    .take(table_height.saturating_sub(1) as usize)
                {
                    let columns = [
                        cell(&row.first),
                        cell(&row.middle),
                        row.harnesses[0]
                            .iter()
                            .map(|s| Span::styled(safe(&s.text).replace('\n', " "), style(s.style)))
                            .collect(),
                        row.harnesses[1]
                            .iter()
                            .map(|s| Span::styled(safe(&s.text).replace('\n', " "), style(s.style)))
                            .collect(),
                        row.harnesses[2]
                            .iter()
                            .map(|s| Span::styled(safe(&s.text).replace('\n', " "), style(s.style)))
                            .collect(),
                    ];
                    let mut line = table_line(columns);
                    if self.focus == Focus::Table(TableId::ALL[t]) && self.rows[t] == index {
                        line = line.style(Style::default().add_modifier(Modifier::REVERSED));
                    }
                    lines.push((line, self.offset[t]));
                }
            }
        }
        if let Some(tables) = &self.tables
            && !tables.unmatched.is_empty()
        {
            lines.push((
                Line::styled(
                    format!(
                        "Overrides matching no installed agent: {}",
                        safe(&tables.unmatched.join(", ")).replace('\n', " ")
                    ),
                    style(CellStyle::Yellow),
                ),
                0,
            ));
        }
        for (y, (line, offset)) in lines
            .into_iter()
            .skip(self.top as usize)
            .take(height as usize)
            .enumerate()
        {
            frame.render_widget(
                Paragraph::new(scroll_line(line, offset)),
                Rect::new(area.x, area.y + 1 + y as u16, area.width, 1),
            );
        }
        if area.height >= 2 {
            let mut spans = Vec::new();
            for (i, (label, color)) in agent_cells::LEGEND.into_iter().enumerate() {
                if i > 0 {
                    spans.push(Span::raw("  "));
                }
                spans.push(Span::styled(label, style(color)));
            }
            frame.render_widget(
                Paragraph::new(Line::from(spans)),
                Rect::new(area.x, area.y + area.height - 2, area.width, 1),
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
        if plain
            && matches!(
                key.code,
                KeyCode::Char('q') | KeyCode::Tab | KeyCode::BackTab
            )
        {
            return true;
        }
        match self.focus {
            Focus::Body => {
                plain
                    && self.content_height() > self.height
                    && matches!(
                        key.code,
                        KeyCode::Up
                            | KeyCode::Down
                            | KeyCode::PageUp
                            | KeyCode::PageDown
                            | KeyCode::Home
                            | KeyCode::End
                    )
            }
            Focus::Table(_) => {
                (plain
                    && matches!(
                        key.code,
                        KeyCode::Char('j' | 'k')
                            | KeyCode::Down
                            | KeyCode::Up
                            | KeyCode::PageDown
                            | KeyCode::PageUp
                            | KeyCode::Home
                            | KeyCode::End
                            | KeyCode::Enter
                    ))
                    || (ctrl && matches!(key.code, KeyCode::Home | KeyCode::End))
                    || (self.width < 200
                        && ((plain
                            && matches!(
                                key.code,
                                KeyCode::Char('h' | 'l') | KeyCode::Left | KeyCode::Right
                            ))
                            || (ctrl && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown))))
            }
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
        if key.code == KeyCode::Char('q') {
            return Some(Transition::Pop);
        }
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            let current = match self.focus {
                Focus::Body => 0,
                Focus::Table(t) => t.index() + 1,
            };
            let next = if key.code == KeyCode::Tab {
                (current + 1) % 4
            } else {
                (current + 3) % 4
            };
            self.focus = if next == 0 {
                Focus::Body
            } else {
                Focus::Table(TableId::ALL[next - 1])
            };
            if let Focus::Table(t) = self.focus {
                self.reveal_table(t.index());
            }
            return Some(Transition::Stay);
        }
        match self.focus {
            Focus::Body => {
                let max = self.content_height().saturating_sub(self.height);
                self.top = match key.code {
                    KeyCode::Up => self.top.saturating_sub(1),
                    KeyCode::Down => self.top.saturating_add(1).min(max),
                    KeyCode::PageUp => self.top.saturating_sub(self.height),
                    KeyCode::PageDown => self.top.saturating_add(self.height).min(max),
                    KeyCode::Home => 0,
                    KeyCode::End => max,
                    _ => self.top,
                };
            }
            Focus::Table(t) => {
                let i = t.index();
                let len = self.entries(i).len();
                let last = len.saturating_sub(1);
                let visible = self.table_height(i).saturating_sub(1) as usize;
                let max_offset = 200u16.saturating_sub(self.width);
                match (key.modifiers.ctrl, key.code) {
                    (false, KeyCode::Char('j') | KeyCode::Down) => {
                        if len > 0 && self.rows[i] < last {
                            self.rows[i] += 1;
                        } else if let Some(next) = TableId::ALL
                            .into_iter()
                            .skip(i + 1)
                            .find(|t| !self.entries(t.index()).is_empty())
                        {
                            self.focus = Focus::Table(next);
                            self.rows[next.index()] = 0;
                            self.reveal_row(next.index());
                            self.reveal_table(next.index());
                        }
                    }
                    (false, KeyCode::Char('k') | KeyCode::Up) => {
                        if self.rows[i] > 0 {
                            self.rows[i] -= 1;
                        } else if let Some(next) = TableId::ALL
                            .into_iter()
                            .take(i)
                            .rev()
                            .find(|t| !self.entries(t.index()).is_empty())
                        {
                            self.focus = Focus::Table(next);
                            self.rows[next.index()] = self.entries(next.index()).len() - 1;
                            self.reveal_row(next.index());
                            self.reveal_table(next.index());
                        }
                    }
                    (false, KeyCode::PageDown) => {
                        self.rows[i] = self.rows[i].saturating_add(visible).min(last)
                    }
                    (false, KeyCode::PageUp) => self.rows[i] = self.rows[i].saturating_sub(visible),
                    (true, KeyCode::Home) => self.rows[i] = 0,
                    (true, KeyCode::End) => self.rows[i] = last,
                    (false, KeyCode::Home) => self.offset[i] = 0,
                    (false, KeyCode::End) => self.offset[i] = max_offset,
                    (false, KeyCode::Char('h') | KeyCode::Left) => {
                        self.offset[i] = self.offset[i].saturating_sub(1)
                    }
                    (false, KeyCode::Char('l') | KeyCode::Right) => {
                        self.offset[i] = self.offset[i].saturating_add(1).min(max_offset)
                    }
                    (true, KeyCode::PageUp) => {
                        self.offset[i] = self.offset[i].saturating_sub(self.width)
                    }
                    (true, KeyCode::PageDown) => {
                        self.offset[i] = self.offset[i].saturating_add(self.width).min(max_offset)
                    }
                    _ => {}
                }
                self.reveal_row(i);
            }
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
                self.after_load();
            }
            Outcome::Matrix(Some(Err(error))) => {
                self.error = Some(error.to_string());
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
        vec![(
            Key {
                code: KeyCode::Char('q'),
                modifiers: Modifiers::default(),
            },
            "q".into(),
            "Back",
        )]
    }
}
