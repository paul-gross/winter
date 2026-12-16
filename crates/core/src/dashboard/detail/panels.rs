//! Shared repository panels for the workspace and feature environment views.

use ratatui_core::layout::{Constraint, Layout, Margin, Rect};
use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_widgets::paragraph::Paragraph;

use super::super::PALETTE;
use super::super::widgets::{content_rail, heading};
use super::{Pane, RepoDetail, UPSTREAM_PENDING, one_line, plain, styled};

const SIDE_BY_SIDE: u16 = 76;

fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

/// A row probe can supply the overview and count before the detail worker returns.
#[derive(Clone, Copy)]
pub(super) struct Partial {
    pub dirty: Option<usize>,
    pub spinner: Option<char>,
}

impl Partial {
    fn status(self) -> Span<'static> {
        match self.spinner {
            Some(glyph) => Span::styled(glyph.to_string(), PALETTE.accent()),
            None => Span::styled("Unavailable", dim()),
        }
    }
}

pub(super) fn heading_height(height: u16, content: u16) -> u16 {
    if height >= content + 3 {
        3
    } else {
        u16::from(height > 1)
    }
}

/// Fit already sanitized text without splitting a terminal grapheme.
pub(super) fn fit(text: &str, width: usize) -> String {
    let span = Span::raw(text);
    if span.width() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut result = String::new();
    let mut remaining = width - 1;
    for glyph in span.styled_graphemes(Style::new()) {
        let size = Span::raw(glyph.symbol).width();
        if size > remaining {
            break;
        }
        result.push_str(glyph.symbol);
        remaining -= size;
    }
    result.push('…');
    result
}

pub(super) fn section<'a>(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &'a str,
    suffix: impl IntoIterator<Item = Span<'a>>,
    focused: bool,
    header: u16,
) -> Rect {
    let [label, content] =
        Layout::vertical([Constraint::Length(header), Constraint::Min(0)]).areas(area);
    if label.height > 0 {
        let row = label.inner(Margin::new(0, label.height / 2));
        frame.render_widget(heading(title, suffix, focused), row);
    }
    content_rail(frame, content, focused)
}

// Table cells supply their own padding; plain text needs one space after the rail.
pub(super) fn inset(area: Rect) -> Rect {
    Rect {
        x: area.x.saturating_add(1),
        width: area.width.saturating_sub(1),
        ..area
    }
}

fn comparison(label: &'static str, reference: &str, ahead: u64, behind: u64) -> Line<'static> {
    let mut line = Line::from(vec![Span::styled(label, dim()), plain(reference)]);
    if ahead == 0 && behind == 0 {
        line.push_span(Span::styled("  in sync", dim()));
    } else {
        if ahead > 0 {
            line.push_span(Span::styled(
                format!("  +{ahead}"),
                Style::new().fg(Color::Green),
            ));
        }
        if behind > 0 {
            line.push_span(Span::styled(
                format!("  -{behind}"),
                Style::new().fg(Color::Yellow),
            ));
        }
    }
    line
}

fn overview(detail: &RepoDetail) -> Vec<Line<'static>> {
    let branch = Line::from(vec![
        Span::styled("Branch    ", dim()),
        styled(
            detail.branch.as_deref().unwrap_or("detached"),
            PALETTE.columns(),
        ),
    ]);
    let upstream = match (&detail.upstream, detail.tracking) {
        (Some(name), Some((ahead, behind))) => comparison("Upstream  ", name, ahead, behind),
        (Some(name), None) => Line::from(vec![
            Span::styled("Upstream  ", dim()),
            plain(name),
            Span::styled("  not pushed/fetched", Style::new().fg(UPSTREAM_PENDING)),
        ]),
        (None, _) => Line::styled("Upstream  none", dim()),
    };
    let mut rows = vec![branch, upstream];
    if !detail.main_branch.is_empty() {
        rows.push(comparison(
            "vs main   ",
            &format!("origin/{}", detail.main_branch),
            detail.ahead,
            detail.behind,
        ));
    }
    rows
}

fn tree_status(count: usize) -> Span<'static> {
    match count {
        0 => Span::styled("clean", Style::new().fg(Color::Green)),
        1 => Span::styled("1 file", Style::new().fg(Color::Red)),
        n => Span::styled(format!("{n} files"), Style::new().fg(Color::Red)),
    }
}

fn tree_count(detail: &RepoDetail, partial: Option<Partial>) -> Option<usize> {
    if let Some(state) = partial {
        return state.dirty;
    }
    // An absent checkout also yields empty paths, but has no branch or graph.
    (detail.branch.is_some() || !detail.graph.is_empty() || !detail.paths.is_empty())
        .then_some(detail.paths.len())
}

fn working_tree(frame: &mut Frame<'_>, area: Rect, detail: &RepoDetail, partial: Option<Partial>) {
    let header = heading_height(area.height, 3);
    let visible = usize::from(area.height.saturating_sub(header));
    let total = tree_count(detail, partial);
    let count = match total {
        Some(0) | None => None,
        Some(n) if n > visible && partial.is_none() => Some(Span::styled(
            format!("{visible} of {n} files"),
            Style::new().fg(Color::Red),
        )),
        Some(n) => Some(tree_status(n)),
    };
    let content = section(frame, area, "Working Tree", count, false, header);
    if total == Some(0) {
        let center = content.inner(Margin::new(0, content.height.saturating_sub(1) / 2));
        frame.render_widget(Line::from(tree_status(0)).centered(), center);
        return;
    }
    let inner = inset(content);
    if let Some(state) = partial {
        frame.render_widget(Line::from(state.status()), inner);
        return;
    }
    if total.is_none() {
        frame.render_widget(Line::styled("Unavailable", dim()), inner);
        return;
    }
    let rows: Vec<_> = detail
        .paths
        .iter()
        .take(visible)
        .map(|p| Line::from(plain(p)))
        .collect();
    frame.render_widget(Paragraph::new(rows), inner);
}

/// Reserve at least one graph row. On short terminals combine the summary sections.
fn summary(
    frame: &mut Frame<'_>,
    area: Rect,
    detail: &RepoDetail,
    partial: Option<Partial>,
) -> Rect {
    let mut rows = match partial {
        Some(state) if state.dirty.is_none() => vec![Line::from(state.status())],
        _ => overview(detail),
    };
    // Worktree geometry depends only on terminal size, not the selected row or load state.
    let wide = area.width >= SIDE_BY_SIDE;
    let full = area.height >= if wide { 10 } else { 16 };
    let overview_height = if area.height >= if wide { 8 } else { 10 } {
        6
    } else {
        area.height
            .saturating_sub(if wide { 2 } else { 4 })
            .clamp(2, 4)
    };
    let minimum = overview_height + if wide { 0 } else { 2 };
    if area.height < minimum + 2 {
        let height = area.height.saturating_sub(1).min(overview_height - 1);
        let [top, history] =
            Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(area);
        rows.truncate(usize::from(height.saturating_sub(1).max(1)));
        let status = tree_count(detail, partial).map_or_else(
            || partial.map_or_else(|| Span::styled("—", dim()), |state| state.status()),
            tree_status,
        );
        rows.push(Line::from(vec![Span::styled("Tree      ", dim()), status]));
        let inner = inset(content_rail(frame, top, false));
        frame.render_widget(Paragraph::new(rows), inner);
        return history;
    }

    let tree_height = if full { 6 } else { 4 };
    let desired = if wide {
        overview_height.max(tree_height)
    } else {
        overview_height + tree_height
    };
    let height = desired.min(
        area.height
            .saturating_sub(if full { 4 } else { 2 })
            .max(minimum),
    );
    let [top, history] =
        Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(area);
    let [info, tree] = if wide {
        Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
            .spacing(1)
            .areas(top)
    } else {
        Layout::vertical([Constraint::Length(overview_height), Constraint::Min(0)]).areas(top)
    };
    let available = usize::from(info.width).saturating_sub(4);
    let title = if available >= 15 { "Overview" } else { "" };
    let room = available.saturating_sub(title.len() + 2);
    let name = (!detail.name.is_empty() && room > 0)
        .then(|| Span::styled(fit(&one_line(&detail.name), room), PALETTE.accent()));
    let header = heading_height(info.height, 3);
    let inner = inset(section(frame, info, title, name, false, header));
    frame.render_widget(Paragraph::new(rows), inner);
    working_tree(frame, tree, detail, partial);
    history
}

/// Budget for the summary, the history heading and four graph lines on a typical terminal.
pub(super) fn table_height(body: Rect, count: usize) -> u16 {
    let reserve = if body.width.saturating_sub(2) >= SIDE_BY_SIDE {
        11
    } else {
        16
    };
    let rows = u16::try_from(count).unwrap_or(u16::MAX);
    let limit = if body.height >= 12 {
        body.height.saturating_sub(reserve).max(5)
    } else {
        (body.height / 3).max(1)
    };
    let overhead = if limit >= 5 { 4 } else { 2 };
    rows.saturating_add(overhead).min(limit).min(body.height)
}

pub(super) fn draw(
    frame: &mut Frame<'_>,
    area: Rect,
    detail: &RepoDetail,
    scroll: &mut usize,
    pane: Option<Pane>,
    partial: Option<Partial>,
) -> usize {
    let below = upper(frame, area, detail, partial);
    history(frame, below, detail, scroll, pane, partial)
}

/// Draws the summary panels at the top of `area` and answers the rows left below them for Commit History.
pub(super) fn upper(
    frame: &mut Frame<'_>,
    area: Rect,
    detail: &RepoDetail,
    partial: Option<Partial>,
) -> Rect {
    summary(frame, area.inner(Margin::new(1, 0)), detail, partial)
}

/// Draws Commit History over `history`, and answers the height of its graph.
pub(super) fn history(
    frame: &mut Frame<'_>,
    history: Rect,
    detail: &RepoDetail,
    scroll: &mut usize,
    pane: Option<Pane>,
    partial: Option<Partial>,
) -> usize {
    let viewport = inset(section(
        frame,
        history,
        "Commit History",
        None,
        pane == Some(Pane::Graph),
        heading_height(history.height, 1),
    ));
    if let Some(state) = partial {
        frame.render_widget(Line::from(state.status()), viewport);
    } else if pane.is_none() && detail.graph.is_empty() {
        *scroll = 0;
        frame.render_widget(Line::styled("No commit history.", dim()), viewport);
    } else {
        super::draw(frame, viewport, Some(detail), scroll);
    }
    usize::from(viewport.height).max(1)
}
