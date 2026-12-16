//! What detail shows of its observers: the Contributions column of the worktree table, and the panel section holding
//! the selected row's observations in full.

use ratatui_core::layout::{Constraint, Layout, Rect};
use ratatui_core::style::Style;
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_widgets::paragraph::Paragraph;
use ratatui_widgets::table::Table;

use super::panels;
use crate::dashboard::collect::Read;
use crate::dashboard::decorate;
use crate::dashboard::observers::Observers;
use crate::dashboard::widgets::{clip, columns_table};
use crate::status::Probed;

const TITLE: &str = "Contributions";
/// The widths a column is narrowed or widened between.
const REPOSITORY: (u16, u16) = (14, 42);
const BRANCH: (u16, u16) = (8, 22);
const STATUS: u16 = 22;
const CONTRIBUTIONS: (u16, u16) = (15, 40);
const LATEST: u16 = 32;

/// The table of `rows`, each its four native cells and its observations. Repositories and Branch narrow to what
/// they hold, so that Status and Contributions are on screen beside them.
pub(super) fn table(
    area: Rect,
    start: &mut usize,
    focused: bool,
    rows: Vec<([Line<'static>; 4], Line<'static>)>,
) -> (Table<'static>, usize) {
    let labels = ["Repositories", "Branch", "Status", TITLE, "Latest Commit"];
    let widest = |label: &str, line: fn(&([Line<'static>; 4], Line<'static>)) -> usize| {
        let widest = rows.iter().map(line).max().unwrap_or(0).max(label.len());
        u16::try_from(widest).unwrap_or(u16::MAX).saturating_add(2)
    };
    let mut repository =
        widest(labels[0], |(native, _)| native[0].width()).clamp(REPOSITORY.0, REPOSITORY.1);
    let mut branch = widest(labels[1], |(native, _)| native[1].width()).clamp(BRANCH.0, BRANCH.1);
    let wanted = widest(TITLE, |(_, marks)| marks.width()).clamp(CONTRIBUTIONS.0, CONTRIBUTIONS.1);
    let mut excess = (repository + branch + STATUS + CONTRIBUTIONS.0).saturating_sub(area.width);
    for (width, floor) in [(&mut repository, REPOSITORY.0), (&mut branch, BRANCH.0)] {
        let taken = excess.min(*width - floor);
        *width -= taken;
        excess -= taken;
    }
    let room = area.width.saturating_sub(repository + branch + STATUS);
    let contributions = wanted.min(room.max(CONTRIBUTIONS.0));
    let rows = rows
        .into_iter()
        .map(|([name, branch, status, latest], marks)| vec![name, branch, status, marks, latest]);
    columns_table(
        area,
        start,
        focused,
        &labels,
        vec![repository, branch, STATUS, contributions, LATEST],
        Some(3),
        rows,
    )
}

/// One row of the worktree table: a repository and what was read of its worktree.
type Row = (String, Read<Probed>);

/// The repository of `row` whose worktree's observations are shown: an absent worktree has none.
fn observed((repository, read): &Row) -> Option<&str> {
    (*read != Read::Absent).then_some(repository.as_str())
}

/// The cell of `row`: each observer's mark of its worktree, or nothing.
pub(super) fn cell(observers: &Observers, environment: &str, row: &Row) -> Line<'static> {
    let mut line = Line::default();
    let Some(repository) = observed(row) else {
        return line;
    };
    if decorate::append(&mut line, observers.segments(environment, Some(repository))) {
        // The separator from the native text a mark usually follows.
        line.spans.remove(0);
    }
    line
}

/// One paragraph per observation that shows something: those of the worktree of the `selected` row, then the
/// environment's own. A failure carries the reason its observer gave.
pub(super) fn paragraphs(
    observers: &Observers,
    environment: &str,
    selected: Option<&Row>,
) -> Vec<Line<'static>> {
    let worktree = selected
        .and_then(observed)
        .into_iter()
        .flat_map(|repository| observers.segments(environment, Some(repository)))
        .map(|mark| (None, mark));
    let header = observers
        .segments(environment, None)
        .map(|mark| (Some("environment "), mark));
    worktree
        .chain(header)
        .map(|(label, (segment, reason))| {
            let mut spans: Vec<Span<'static>> = label
                .map(|label| Span::styled(label, decorate::muted()))
                .into_iter()
                .collect();
            spans.extend(segment);
            if let Some(reason) = reason {
                spans.push(Span::raw(format!(" {reason}")));
            }
            Line::from(spans)
        })
        .collect()
}

/// `line` broken into rows of `width`, at a space where one is in reach.
fn wrap(
    line: &Line<'static>,
    width: usize,
    mut separator: impl FnMut(Style),
) -> Vec<Line<'static>> {
    let glyphs: Vec<(&str, Style)> = line
        .styled_graphemes(Style::new())
        .map(|glyph| (glyph.symbol, glyph.style))
        .collect();
    let mut rows = Vec::new();
    let mut from = 0;
    while from < glyphs.len() {
        let mut end = from;
        let mut used = 0;
        while let Some((symbol, _)) = glyphs.get(end) {
            used += Span::raw(*symbol).width();
            if used > width && end > from {
                break;
            }
            end += 1;
        }
        let space = (end < glyphs.len())
            .then(|| glyphs[from + 1..=end].iter().rposition(|(s, _)| *s == " "))
            .flatten();
        let (cut, next) = match space {
            Some(at) if from + 2 + at < glyphs.len() => {
                let cut = from + 1 + at;
                separator(glyphs[cut].1);
                (cut, cut + 1)
            }
            _ => (end, end),
        };
        let mut spans: Vec<Span<'static>> = Vec::new();
        for &(symbol, style) in &glyphs[from..cut] {
            match spans.last_mut() {
                Some(span) if span.style == style => span.content.to_mut().push_str(symbol),
                _ => spans.push(Span::styled(symbol.to_owned(), style)),
            }
        }
        rows.push(Line::from(spans));
        from = next;
    }
    rows
}

/// Draws the section at the top of `area`, the rows of Commit History, and answers what is left of them. History
/// keeps its heading and one line; text that does not fit the rest ends in `…`.
pub(super) fn draw(
    frame: &mut Frame<'_>,
    area: Rect,
    paragraphs: &[Line<'static>],
    observers: &Observers,
) -> Rect {
    let spare = area.height.saturating_sub(2);
    if paragraphs.is_empty() || spare == 0 {
        return area;
    }
    // The rail and the space after it.
    let width = usize::from(area.width.saturating_sub(2));
    let mut rows: Vec<_> = paragraphs
        .iter()
        .flat_map(|paragraph| {
            wrap(paragraph, width, |style| {
                observers.wrapped_separator(style.underline_color)
            })
        })
        .collect();
    let header = u16::from(spare > 1);
    let shown = usize::from(spare - header);
    if rows.len() > shown {
        rows.truncate(shown);
        if let Some(last) = rows.last_mut() {
            clip(last, width.saturating_sub(1));
            if !last.spans.last().is_some_and(|s| s.content.ends_with('…')) {
                last.push_span("…");
            }
        }
    }
    let height = header + u16::try_from(rows.len()).unwrap_or(spare - header);
    let [top, rest] =
        Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(area);
    let inner = panels::inset(panels::section(frame, top, TITLE, None, false, header));
    frame.render_widget(Paragraph::new(rows), inner);
    rest
}

#[cfg(test)]
mod tests {
    use ratatui_core::style::Color;

    use super::*;

    fn wrapped(text: &str, width: usize) -> Vec<String> {
        wrap(&Line::from(text.to_owned()), width, |_| {})
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn a_line_breaks_at_the_last_space_in_reach_which_is_dropped() {
        assert_eq!(wrapped("aaa bbb ccc", 9), ["aaa bbb", "ccc"]);
        assert_eq!(wrapped("aaa bbb ccc", 7), ["aaa bbb", "ccc"]);
        assert_eq!(wrapped("aaa bbb", 6), ["aaa", "bbb"]);
    }

    #[test]
    fn a_word_longer_than_the_width_is_cut_and_a_wide_glyph_is_never_split() {
        assert_eq!(wrapped("abcdefgh", 3), ["abc", "def", "gh"]);
        assert_eq!(wrapped("ab cdefgh", 4), ["ab", "cdef", "gh"]);
        assert_eq!(wrapped("漢字漢字", 5), ["漢字", "漢字"]);
        assert_eq!(wrapped("漢字", 1), ["漢", "字"]);
    }

    #[test]
    fn each_row_keeps_the_styles_of_its_text() {
        let red = Style::new().fg(Color::Red);
        let line = Line::from(vec![Span::raw("ab "), Span::styled("cd ef", red)]);

        let rows = wrap(&line, 5, |_| {});

        assert_eq!(
            rows,
            [
                Line::from(vec![Span::raw("ab "), Span::styled("cd", red)]),
                Line::from(Span::styled("ef", red)),
            ]
        );
    }
}
