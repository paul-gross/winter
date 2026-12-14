//! A section retains its own selection and viewport across observations and focus changes.

use ratatui_core::layout::{Constraint, Layout, Margin, Rect};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_widgets::paragraph::Paragraph;

use super::{HEADERS, KeyCode, PALETTE, Row, WORKSPACE_SCOPE};
use crate::dashboard::widgets::{content_rail, draw_scrollbar, heading, reserve_scrollbar};
use crate::services::provider::Backend;

type ServiceKey = (Backend, String, Option<String>);

const SERVICE: usize = 1;
const PORTS: usize = 5;

fn column_widths(available: u16) -> [usize; 8] {
    // At 100 cells the percentages are also the minimum padded widths.
    // Round cumulative boundaries so the final column ends exactly at the edge.
    let total = usize::from(available).max(100);
    let mut percent = 0;
    let mut left = 0;
    [0, 30, 14, 13, 12, 11, 8, 12].map(|share| {
        percent += share;
        let right = (total * percent + 50) / 100;
        let width = right - left;
        left = right;
        width
    })
}

fn fit(cell: &Span<'static>, limit: usize, suffix: &str) -> Span<'static> {
    if cell.width() <= limit {
        return cell.clone();
    }
    let mut remaining = limit.saturating_sub(Span::raw(suffix).width());
    let mut text = String::new();
    for grapheme in cell.styled_graphemes(ratatui_core::style::Style::default()) {
        let width = Span::raw(grapheme.symbol).width();
        if width > remaining {
            break;
        }
        text.push_str(grapheme.symbol);
        remaining -= width;
    }
    text.push_str(suffix);
    Span::styled(text, cell.style)
}

fn fit_ports(cell: &Span<'static>, limit: usize) -> Span<'static> {
    if cell.width() <= limit {
        return cell.clone();
    }
    let mut ports = cell.content.split(", ");
    let first = ports.next().unwrap_or_default();
    let summary = format!("{first}+{}", ports.count());
    if summary.len() <= limit {
        Span::styled(summary, cell.style)
    } else {
        Span::styled(format!("{first}…"), cell.style)
    }
}

struct Item {
    index: usize,
    scope: String,
    service: ServiceKey,
    cells: [Span<'static>; 8],
}

pub(super) struct Section {
    workspace: bool,
    items: Vec<Item>,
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
        rows.get(item.index)
    }

    pub fn rebuild(&mut self, rows: &[Row]) {
        let previous = std::mem::take(&mut self.items);
        for (index, row) in rows.iter().enumerate() {
            if (row.scope == WORKSPACE_SCOPE) != self.workspace {
                continue;
            }
            self.items.push(Item {
                index,
                scope: row.scope.clone(),
                service: (
                    row.backend,
                    row.status.name.clone(),
                    row.status.handle.clone(),
                ),
                cells: row.cells(),
            });
        }
        if let Some(old) = previous.get(self.cursor) {
            self.restore_selection(&old.scope, &old.service);
        }
        self.cursor = self.cursor.min(self.items.len().saturating_sub(1));
    }

    fn restore_selection(&mut self, scope: &str, service: &ServiceKey) {
        // Prefer the same replica, then its service, then another row in the same scope.
        self.cursor = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.scope == scope)
            .min_by_key(|(_, item)| match (&item.service, service) {
                (a, b) if a == b => 0,
                ((a, x, _), (b, y, _)) if a == b && x == y => 1,
                _ => 2,
            })
            .map_or(self.cursor, |(i, _)| i);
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

    fn title(&self, focused: bool) -> Line<'static> {
        let title = if self.workspace {
            "Workspace Services"
        } else {
            "Feature Environment Services"
        };
        heading(title, None, focused)
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, focused: bool, height: u16) {
        let [label, body] =
            Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(area);
        frame.render_widget(self.title(focused), label.inner(Margin::new(0, height / 2)));
        let area = content_rail(frame, body, focused);
        if area.is_empty() {
            return;
        }
        if self.items.is_empty() {
            return;
        }
        let header = u16::from(area.height > 1);
        self.page = usize::from(area.height - header);
        let rows = self.items.len();
        // Use the right margin for the track so both tables retain the same width.
        let mut track_area = area;
        track_area.width += u16::from(area.right() < frame.area().right());
        let bar = reserve_scrollbar(&mut track_area, header, rows, self.page);
        self.offset = self
            .offset
            .min(rows.saturating_sub(self.page))
            .clamp((self.cursor + 1).saturating_sub(self.page), self.cursor);
        draw_scrollbar(frame, bar, self.offset);
        let widths = column_widths(area.width);
        let total = widths.iter().sum::<usize>();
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
            for (column, (cell, width)) in cells.iter().zip(widths).enumerate().skip(SERVICE) {
                if column == SERVICE {
                    let room = width - 2;
                    let prefix = fit(&cells[0], room - cell.width().min(room / 2), "…/");
                    let name = fit(cell, room - prefix.width(), "…");
                    let padding = width - 1 - prefix.width() - name.width();
                    line.push_span(" ");
                    line.push_span(prefix.style(name.style));
                    line.push_span(name);
                    line.push_span(" ".repeat(padding));
                    continue;
                }
                let cell = if column == PORTS {
                    fit_ports(cell, width - 2)
                } else {
                    fit(cell, width - 1 - usize::from(column < PORTS), "…")
                };
                let pad = " ".repeat(width - 1 - cell.width());
                let (left, right) = if column >= PORTS {
                    (pad, " ".into())
                } else {
                    (" ".into(), pad)
                };
                line.push_span(left);
                line.push_span(cell);
                line.push_span(right);
            }
            frame.render_widget(Paragraph::new(line).scroll((0, self.scroll)), rect);
        }
    }
}
