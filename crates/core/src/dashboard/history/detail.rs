//! The selected diagnostic stays open as newer entries arrive in the list.

use ratatui_core::layout::Rect;
use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};

use super::{Entry, KeyCode, PALETTE, draw_scrollbar, iso, reserve_scrollbar, safe};

/// Cache the wrapped rows for the lifetime of this item, rather than reflowing stderr every tick.
#[derive(Default)]
pub(super) struct Item {
    lines: Vec<Line<'static>>,
    width: u16,
    page: usize,
    offset: usize,
}

impl Item {
    pub(super) fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, entry: &Entry) {
        self.draw_with(frame, area, |width| format_entry(entry, width));
    }

    /// Draws the cached rows, building them with `build` when the width changed.
    pub(super) fn draw_with(
        &mut self,
        frame: &mut Frame<'_>,
        mut area: Rect,
        build: impl FnOnce(usize) -> Vec<Line<'static>>,
    ) {
        if area.is_empty() {
            return;
        }
        // Leave one inset on each side; a scrollbar can occupy the right inset.
        let width = area.width.saturating_sub(2).max(1);
        if width != self.width {
            self.width = width;
            self.lines = build(usize::from(width));
        }
        self.page = usize::from(area.height);
        self.offset = self.offset.min(self.lines.len().saturating_sub(self.page));
        let bar = reserve_scrollbar(&mut area, 0, self.lines.len(), self.page);
        draw_scrollbar(frame, bar, self.offset);
        let left = area.x + u16::from(area.width > width);
        for (i, line) in self
            .lines
            .iter()
            .skip(self.offset)
            .take(self.page)
            .enumerate()
        {
            frame.render_widget(line, Rect::new(left, area.y + i as u16, width, 1));
        }
    }

    pub(super) fn navigate(&mut self, key: KeyCode) {
        let end = self.lines.len().saturating_sub(self.page);
        self.offset = match key {
            KeyCode::Up | KeyCode::Char('k') => self.offset.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => (self.offset + 1).min(end),
            KeyCode::PageUp => self.offset.saturating_sub(self.page),
            KeyCode::PageDown => (self.offset + self.page).min(end),
            KeyCode::Home => 0,
            KeyCode::End => end,
            _ => self.offset,
        };
    }
}

fn format_entry(entry: &Entry, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let bold = Style::new().add_modifier(Modifier::BOLD);
    wrap(&mut lines, &entry.message, width, bold);
    lines.push(Line::default());
    let mut field = |label: &str, value: &str, style: Style| {
        let indent = if width >= 30 { 13 } else { 0 };
        let first = lines.len();
        if indent == 0 {
            wrap(&mut lines, label, width, PALETTE.section());
        }
        wrap(&mut lines, value, width - indent, style);
        if indent > 0 {
            for (index, line) in lines[first..].iter_mut().enumerate() {
                let key = if index == 0 { label } else { "" };
                line.spans
                    .insert(0, Span::styled(format!("{key:<13}"), PALETTE.section()));
            }
        }
    };
    field("Timestamp", &iso(&entry.time), Style::new());
    field("Location", &entry.location, Style::new());
    if let Some(repo) = &entry.repository {
        field("Repository", repo, PALETTE.columns());
    }
    let command = entry
        .program
        .iter()
        .chain(&entry.subcommand)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    if !command.is_empty() {
        field("Command", &command, PALETTE.columns());
    }
    if !entry.args.is_empty() {
        let arguments = entry
            .args
            .iter()
            .map(|arg| {
                if arg.is_empty() || arg.contains(char::is_whitespace) || arg.contains('\'') {
                    format!("'{}'", arg.replace('\'', "'\\''"))
                } else {
                    arg.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        field("Arguments", &arguments, Style::new());
    }
    if let Some(cwd) = &entry.cwd {
        field("Directory", &cwd.display().to_string(), Style::new());
    }
    if let Some(exit) = entry.exit {
        field(
            "Exit code",
            &exit.to_string(),
            Style::new().fg(Color::Yellow),
        );
    }
    if let Some(stderr) = &entry.stderr {
        lines.push(Line::default());
        lines.push(Line::styled("Standard error", PALETTE.section()));
        wrap(&mut lines, stderr, width, Style::new());
    }
    lines
}

/// Preserve explicit line breaks and indentation. Split long paths only at grapheme boundaries.
pub(super) fn wrap(lines: &mut Vec<Line<'static>>, text: &str, width: usize, style: Style) {
    for source in safe(text).split('\n') {
        let mut row = String::new();
        let mut used = 0;
        for word in source.split_inclusive(' ') {
            let word = Span::raw(word);
            let size = word.width();
            if used > 0 && used + size > width && size <= width {
                lines.push(Line::from(Span::styled(std::mem::take(&mut row), style)));
                used = 0;
            }
            for grapheme in word.styled_graphemes(style) {
                let cells = Span::raw(grapheme.symbol).width();
                if used > 0 && used + cells > width {
                    lines.push(Line::from(Span::styled(std::mem::take(&mut row), style)));
                    used = 0;
                }
                row.push_str(grapheme.symbol);
                used += cells;
            }
        }
        lines.push(Line::from(Span::styled(row, style)));
    }
}
