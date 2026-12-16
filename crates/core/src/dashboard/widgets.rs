//! Shared dashboard presentation primitives. Screen models own their selection and viewport state.

use ratatui_core::buffer::Buffer;
use ratatui_core::layout::{Constraint, Rect};
use ratatui_core::style::{Modifier, Style};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span, Text};
use ratatui_widgets::block::Block;
use ratatui_widgets::borders::{BorderType, Borders};
use ratatui_widgets::paragraph::{Paragraph, Wrap};
use ratatui_widgets::scrollbar::{Scrollbar, ScrollbarOrientation, ScrollbarState};
use ratatui_widgets::table::{Cell, Row, Table};

pub(super) fn content_rail(frame: &mut Frame<'_>, area: Rect, focused: bool) -> Rect {
    let rail = Block::new()
        .borders(Borders::LEFT)
        .border_type(if focused {
            BorderType::Thick
        } else {
            BorderType::Plain
        })
        .border_style(Style::new().fg(super::PALETTE.primary));
    let inner = rail.inner(area);
    frame.render_widget(rail, area);
    inner
}

pub(super) fn heading<'a>(
    title: &'a str,
    suffix: impl IntoIterator<Item = Span<'a>>,
    focused: bool,
) -> Line<'a> {
    let (marker, style) = if focused {
        ("› ", super::PALETTE.accent())
    } else {
        ("  ", super::PALETTE.section())
    };
    let mut line = Line::from(vec![Span::raw(marker), Span::raw(title)]).style(style);
    for (index, span) in suffix.into_iter().enumerate() {
        if index == 0 {
            line.push_span("  ");
        }
        line.push_span(span);
    }
    line.push_span("  ");
    line.centered()
}

/// Reserve the track before sizing columns, then use the table's final row offset.
pub(super) fn reserve_scrollbar(
    area: &mut Rect,
    header: u16,
    total: usize,
    visible: usize,
) -> Option<(Rect, ScrollbarState)> {
    if visible == 0 || total <= visible || area.width < 2 {
        return None;
    }
    area.width -= 1;
    let track = Rect::new(
        area.right(),
        area.y.saturating_add(header),
        1,
        area.height.saturating_sub(header),
    );
    // Ratatui takes the number of possible viewport starts, including the last.
    let state = ScrollbarState::new(total - visible + 1).viewport_content_length(visible);
    Some((track, state))
}

pub(super) fn scrollbar(orientation: ScrollbarOrientation) -> Scrollbar<'static> {
    let (track, thumb) = match orientation {
        ScrollbarOrientation::HorizontalBottom => ("─", "━"),
        _ => ("│", "┃"),
    };
    Scrollbar::new(orientation)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(Some(track))
        .track_style(
            Style::new()
                .add_modifier(Modifier::DIM)
                .fg(super::PALETTE.secondary),
        )
        .thumb_symbol(thumb)
        .thumb_style(super::PALETTE.accent())
}

pub(super) fn draw_scrollbar(
    frame: &mut Frame<'_>,
    bar: Option<(Rect, ScrollbarState)>,
    offset: usize,
) {
    if let Some((track, state)) = bar {
        frame.render_stateful_widget(
            scrollbar(ScrollbarOrientation::VerticalRight),
            track,
            &mut state.position(offset),
        );
    }
}

/// Cuts a line wider than `width` columns, ending it in `…`. No glyph is drawn in part.
pub(super) fn clip(line: &mut Line<'_>, width: usize) {
    if line.width() <= width {
        return;
    }
    let mut remaining = width.saturating_sub(1);
    let mut spans = Vec::new();
    for grapheme in line.styled_graphemes(Style::new()) {
        let size = Span::raw(grapheme.symbol).width();
        if size > remaining {
            break;
        }
        remaining -= size;
        spans.push(Span::styled(grapheme.symbol.to_owned(), grapheme.style));
    }
    if width > 0 {
        spans.push(Span::styled("…", Style::new().add_modifier(Modifier::DIM)));
    }
    line.spans = spans;
}

/// Measure using the same word wrapping and cell widths as the paragraph that will be drawn.
pub(super) fn wrapped_height(line: &Line<'_>, width: u16, limit: u16) -> u16 {
    if width == 0 || limit == 0 {
        return 0;
    }
    let height = u16::try_from(line.width().saturating_add(1))
        .unwrap_or(u16::MAX)
        .min(limit);
    let area = ratatui_core::layout::Rect::new(0, 0, width, height);
    let mut buffer = Buffer::empty(area);
    ratatui_core::widgets::Widget::render(
        Paragraph::new(line.clone()).wrap(Wrap { trim: false }),
        area,
        &mut buffer,
    );
    (0..height)
        .rev()
        .find(|&y| (0..width).any(|x| buffer[(x, y)].symbol() != " "))
        .map_or(1, |y| y + 1)
}

/// Paint a horizontal window of an off-screen table without drawing partial wide glyphs.
/// Preserve the background so a clipped selection remains visible.
pub(super) fn paint_columns(frame: &mut Frame<'_>, area: Rect, source: &Buffer, offset: u16) {
    let width = area.width.min(source.area.width.saturating_sub(offset));
    for y in 0..area.height.min(source.area.height) {
        for x in 0..width {
            let from = x + offset;
            let mut cell = source[(from, y)].clone();
            let cuts_left =
                x == 0 && from > 0 && Span::raw(source[(from - 1, y)].symbol()).width() > 1;
            let cuts_right = Span::raw(cell.symbol()).width() > usize::from(width - x);
            if cuts_left || cuts_right {
                cell.set_symbol(" ");
            }
            frame.buffer_mut()[(area.x + x, area.y + y)] = cell;
        }
    }
}

// Reserve the final space even when the text would otherwise fill the cell.
pub(super) fn padded(content: impl Into<Text<'static>>, width: u16) -> Cell<'static> {
    let mut text = content.into();
    let limit = usize::from(width.saturating_sub(2));
    for line in &mut text.lines {
        if line.width() > limit {
            let mut remaining = limit;
            let mut spans = Vec::new();
            for grapheme in line.styled_graphemes(Style::new()) {
                let size = Span::raw(grapheme.symbol).width();
                if size > remaining {
                    break;
                }
                remaining -= size;
                spans.push(Span::styled(grapheme.symbol.to_owned(), grapheme.style));
            }
            line.spans = spans;
        }
        line.spans.insert(0, Span::raw(" "));
    }
    Cell::from(text)
}

/// A table of the columns given that scrolls by whole columns, the last width a scroll threshold and not a cap. A line
/// of the `clipped` column too wide for it ends in `…`.
pub(super) fn columns_table(
    area: Rect,
    start: &mut usize,
    focused: bool,
    labels: &[&'static str],
    mut widths: Vec<u16>,
    clipped: Option<usize>,
    rows: impl Iterator<Item = Vec<Line<'static>>>,
) -> (Table<'static>, usize) {
    let last = widths.len() - 1;
    let max = (0..widths.len())
        .find(|&i| widths[i..].iter().sum::<u16>() <= area.width)
        .unwrap_or(last);
    *start = (*start).min(max);
    let first = *start;
    let mut remaining = area.width;
    for width in &mut widths[first..last] {
        *width = (*width).min(remaining);
        remaining -= *width;
    }
    widths[last] = remaining;
    let row = |lines: Vec<Line<'static>>| {
        Row::new(lines.into_iter().zip(&widths).enumerate().skip(first).map(
            |(column, (mut line, &width))| {
                if Some(column) == clipped {
                    clip(&mut line, usize::from(width.saturating_sub(2)));
                }
                padded(line, width)
            },
        ))
    };
    let mut table = Table::new(
        rows.map(row),
        widths.iter().skip(first).copied().map(Constraint::Length),
    )
    .column_spacing(0)
    .row_highlight_style(super::PALETTE.selection_style(focused));
    if area.height > 1 {
        let labels = labels.iter().map(|&label| Line::from(label)).collect();
        table = table.header(row(labels).style(super::PALETTE.columns()));
    }
    (table, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clipped(text: &str, width: usize) -> String {
        let mut line = Line::from(text.to_owned());
        clip(&mut line, width);
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn a_wide_line_ends_in_an_ellipsis_within_its_width_and_draws_no_half_glyph() {
        assert_eq!(clipped("abcd", 4), "abcd");
        assert_eq!(clipped("abcde", 4), "abc…");
        assert_eq!(clipped("ab漢d", 4), "ab…");
        assert_eq!(clipped("ab", 0), "");
    }
}
