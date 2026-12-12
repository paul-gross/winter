//! Read-only agent matrix screen.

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
    id: u64,
    tables: Option<Tables>,
    error: Option<String>,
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
    pub(crate) fn open(work: &mut Work<'_, '_>) -> Box<dyn Screen> {
        let view = Self {
            id: next_screen_id(),
            tables: None,
            error: None,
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
            let count = self.entries(t).len();
            let table_height = if self.tables.is_some() {
                u16::try_from(count.saturating_add(1))
                    .unwrap_or(u16::MAX)
                    .min(height)
            } else {
                0
            };
            if self.tables.is_some() && table_height > 0 {
                let labels = if t == 2 {
                    ["agent", "extension", "claude", "codex", "opencode"]
                } else {
                    ["tier", "", "claude", "codex", "opencode"]
                };
                lines.push((table_line(labels.map(cell)), 0));
                for row in self
                    .entries(t)
                    .iter()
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
                    lines.push((table_line(columns), 0));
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
        for (y, (line, offset)) in lines.into_iter().take(height as usize).enumerate() {
            frame.render_widget(
                Paragraph::new(line).scroll((0, offset)),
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
        _: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition {
        if action.0 == "agent_matrix.refresh" {
            self.load(work);
        }
        Transition::Stay
    }
    fn handles(&self, action: ActionId) -> bool {
        action.0 == "agent_matrix.refresh"
    }
    fn takes(&self, key: Key) -> bool {
        key.modifiers == Modifiers::default() && key.code == KeyCode::Char('q')
    }
    fn on_key(
        &mut self,
        key: Key,
        _: &mut Session<'_>,
        _: &mut Work<'_, '_>,
    ) -> Option<Transition> {
        self.takes(key).then_some(Transition::Pop)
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
    fn on_tick(&mut self, _: Duration, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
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
