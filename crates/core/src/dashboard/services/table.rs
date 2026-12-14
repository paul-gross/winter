//! A section retains its own selection and viewport across observations and focus changes.

use std::collections::HashSet;

use ratatui_core::layout::{Constraint, Layout, Margin, Rect};
use ratatui_core::style::{Color, Style};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_widgets::paragraph::Paragraph;

use super::{HEADERS, KeyCode, PALETTE, Row, State, WORKSPACE_SCOPE, clean};
use crate::dashboard::workspace::{content_rail, draw_scrollbar, heading, reserve_scrollbar};
use crate::services::provider::Backend;

struct Item {
    index: usize,
    scope: String,
    service: Option<(Backend, String, Option<String>)>,
    toggle: bool,
    cells: [Span<'static>; 8],
}

pub(super) struct Section {
    workspace: bool,
    items: Vec<Item>,
    expanded: HashSet<String>,
    counts: [usize; 4],
    widths: [usize; 8],
    cursor: usize,
    offset: usize,
    page: usize,
    scroll: u16,
}

impl Section {
    pub fn new(workspace: bool) -> Self {
        Self {
            workspace,
            items: Vec::new(),
            expanded: HashSet::new(),
            counts: [0; 4],
            widths: HEADERS.map(str::len),
            cursor: 0,
            offset: 0,
            page: 1,
            scroll: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn height(&self) -> u16 {
        u16::try_from(self.items.len())
            .unwrap_or(u16::MAX)
            .saturating_add(1)
    }

    pub fn selected<'a>(&self, rows: &'a [Row]) -> Option<&'a Row> {
        let item = self.items.get(self.cursor)?;
        item.service.as_ref()?;
        rows.get(item.index)
    }

    pub fn toggle_label(&self) -> Option<&'static str> {
        let item = self.items.get(self.cursor)?;
        item.toggle.then_some(if item.service.is_some() {
            "Collapse"
        } else {
            "Expand"
        })
    }

    pub fn toggle(&mut self, rows: &[Row]) {
        if let Some(item) = self.items.get(self.cursor).filter(|item| item.toggle) {
            if !self.expanded.remove(&item.scope) {
                self.expanded.insert(item.scope.clone());
            }
            self.rebuild(rows);
        }
    }

    pub fn rebuild(&mut self, rows: &[Row]) {
        let previous = std::mem::take(&mut self.items);
        self.counts = [0; 4];
        self.widths = HEADERS.map(str::len);
        let mut index = 0;
        for group in rows.chunk_by(|a, b| a.scope == b.scope) {
            let start = index;
            index += group.len();
            if (group[0].scope == WORKSPACE_SCOPE) != self.workspace {
                continue;
            }
            for row in group {
                self.counts[row.category()] += 1;
            }
            let toggle = !self.workspace
                && group.iter().all(|row| {
                    row.status.state == State::Stopped && row.unavailable.is_none() && !row.foreign
                });
            let folded = toggle && !self.expanded.contains(&group[0].scope);
            for (i, row) in group.iter().enumerate() {
                let mut cells = row.cells();
                if folded {
                    let n = group.len();
                    cells[0] = Span::styled(format!("▸ {}", clean(&row.scope)), PALETTE.section());
                    cells[1] = Span::raw(format!("{n} service{}", if n == 1 { "" } else { "s" }));
                    cells[2] = Span::default();
                    cells[3] = Span::styled("Off", Style::new().fg(Color::Yellow));
                    cells[4..].fill(Span::default());
                } else if toggle {
                    cells[0] = Span::styled(format!("▾ {}", clean(&row.scope)), PALETTE.section());
                }
                for (width, cell) in self.widths.iter_mut().zip(&cells) {
                    *width = (*width).max(cell.width());
                }
                self.items.push(Item {
                    index: start + i,
                    scope: row.scope.clone(),
                    service: (!folded).then(|| {
                        (
                            row.backend,
                            row.status.name.clone(),
                            row.status.handle.clone(),
                        )
                    }),
                    toggle,
                    cells,
                });
                if folded {
                    break;
                }
            }
        }
        if let Some(old) = previous.get(self.cursor) {
            // Prefer the same replica, then its service, then the environment's summary.
            self.cursor = self
                .items
                .iter()
                .enumerate()
                .filter(|(_, item)| item.scope == old.scope)
                .min_by_key(|(_, item)| match (&item.service, &old.service) {
                    (a, b) if a == b => 0,
                    (Some((a, x, _)), Some((b, y, _))) if a == b && x == y => 1,
                    _ => 2,
                })
                .map_or(self.cursor, |(i, _)| i);
        }
        self.cursor = self.cursor.min(self.items.len().saturating_sub(1));
    }

    pub fn navigate(&mut self, key: KeyCode) -> bool {
        let last = self.items.len().saturating_sub(1);
        match key {
            KeyCode::Char('j') | KeyCode::Down if self.workspace && self.cursor == last => {
                return true;
            }
            KeyCode::Char('k') | KeyCode::Up if !self.workspace && self.cursor == 0 => return true,
            KeyCode::Char('j') | KeyCode::Down => self.cursor = (self.cursor + 1).min(last),
            KeyCode::Char('k') | KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::PageDown => self.cursor = (self.cursor + self.page).min(last),
            KeyCode::PageUp => self.cursor = self.cursor.saturating_sub(self.page),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = last,
            KeyCode::Left => self.scroll = self.scroll.saturating_sub(6),
            KeyCode::Right => self.scroll = self.scroll.saturating_add(6),
            _ => {}
        }
        false
    }

    fn title(&self, width: u16, focused: bool) -> Line<'static> {
        let title = if self.workspace {
            "Workspace Services"
        } else {
            "Feature Environment Services"
        };
        let base = heading(title, None, focused);
        if self.items.is_empty() {
            return base;
        }
        for compact in [false, true] {
            let mut line = base.clone();
            for (i, count) in self.counts.into_iter().enumerate() {
                if count == 0 && i > 1 {
                    continue;
                }
                let (name, short, color) = super::STATES[i];
                let label = if compact { short } else { name };
                line.push_span(Span::styled(
                    format!("{count} {label}  "),
                    Style::new().fg(color),
                ));
            }
            if line.width() <= usize::from(width) {
                return line;
            }
        }
        base
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, focused: bool, height: u16) {
        let [label, body] =
            Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(area);
        frame.render_widget(
            self.title(area.width, focused),
            label.inner(Margin::new(0, height / 2)),
        );
        let mut area = content_rail(frame, body, focused);
        if area.is_empty() {
            return;
        }
        if self.items.is_empty() {
            frame.render_widget(Line::from(" No services in this section"), area);
            return;
        }
        let header = u16::from(area.height > 1);
        self.page = usize::from(area.height - header);
        let bar = reserve_scrollbar(&mut area, header, self.items.len(), self.page);
        self.offset = self
            .offset
            .min(self.items.len().saturating_sub(self.page))
            .clamp((self.cursor + 1).saturating_sub(self.page), self.cursor);
        draw_scrollbar(frame, bar, self.offset);
        let mut widths = self.widths;
        let first = usize::from(self.workspace);
        let total = widths[first..].iter().sum::<usize>() + 2 * (widths.len() - first);
        let extra = usize::from(area.width).saturating_sub(total).min(24);
        widths[1] += extra / 2;
        widths[2] += extra / 3;
        widths[5] += extra / 6;
        self.scroll = self.scroll.min(
            u16::try_from(total)
                .unwrap_or(u16::MAX)
                .saturating_sub(area.width),
        );
        let headings = HEADERS.map(|s| Span::styled(s, PALETTE.columns()));
        for y in 0..area.height {
            let rect = Rect::new(area.x, area.y + y, area.width, 1);
            let cells = if y < header {
                &headings
            } else {
                let index = self.offset + usize::from(y - header);
                let Some(item) = self.items.get(index) else {
                    break;
                };
                if index == self.cursor {
                    frame
                        .buffer_mut()
                        .set_style(rect, PALETTE.selection_style(focused));
                }
                &item.cells
            };
            let mut line = Line::default();
            for (column, (cell, width)) in cells.iter().zip(widths).enumerate().skip(first) {
                let pad = " ".repeat(width - cell.width() + 1);
                let (left, right) = if column >= 6 {
                    (pad, " ".into())
                } else {
                    (" ".into(), pad)
                };
                line.push_span(left);
                line.push_span(cell.clone());
                line.push_span(right);
            }
            frame.render_widget(Paragraph::new(line).scroll((0, self.scroll)), rect);
        }
    }
}
