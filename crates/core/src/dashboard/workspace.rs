//! The marks every screen draws for a read repository or environment, and the refresh status beside them.

use std::sync::Arc;
use std::time::Duration;

use ratatui_core::buffer::Buffer;
use ratatui_core::layout::{Alignment, Constraint, Layout, Margin, Rect};
use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span, Text};
use ratatui_core::widgets::StatefulWidget;
use ratatui_widgets::paragraph::{Paragraph, Wrap};
use ratatui_widgets::scrollbar::{ScrollbarOrientation, ScrollbarState};

use super::widgets::{
    clip, content_rail, draw_scrollbar, heading, paint_columns, reserve_scrollbar, scrollbar,
    wrapped_height,
};
use ratatui_widgets::table::{Cell, Row, Table, TableState};

use super::collect::{self, EnvState, Environment, Following, Overview, Project, Read};
use super::decorate;
use super::detail::{StandaloneDetail, WorktreeDetail};
use super::history::{Cause, Failure, capture};
use super::keys::ActionId;
use super::observers::{Observers, State};
use super::plugin_manifest::Scope;
use super::plugins::PluginRegistry;
use super::selection::{FocusIdentity, Snapshot};
use super::terminal::{Key, KeyCode, Modifiers};
use super::text::safe;
use super::work::{Done, Outcome, Work, WorkKind};
use super::{Screen, ScreenKind, Session, Transition, next_screen_id};
use crate::config_model::{DashboardLayout, Workspace};
use crate::status::Probed;
use crate::trace::roots;
use time::OffsetDateTime;

pub(super) mod operations;
mod snow;
pub(super) use snow::Snow;

/// How often the workspace screen refreshes on its own.
pub(crate) const POLL: Duration = Duration::from_secs(30);

/// One frame per 100 ms of a running refresh.
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const SPINNER_STEP: Duration = Duration::from_millis(100);

/// A text-style pushpin; an unpinned name is padded with three spaces.
pub(crate) const PIN: &str = "\u{1F4CC}\u{FE0E} ";

/// The dark orange of an upstream not pushed yet.
const ORANGE: Color = Color::Indexed(208);

#[cfg(test)]
#[path = "workspace_observation_tests.rs"]
mod observation_tests;
#[cfg(test)]
#[path = "workspace_regression_tests.rs"]
mod regression_tests;

/// When the refresh status last changed, as durations on the dashboard's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Poll {
    /// Whether the first tick has come: it anchors the schedule and starts a refresh if none runs.
    pub begun: bool,
    pub next: Duration,
    pub running_since: Option<Duration>,
    pub finished_at: Duration,
}

impl Poll {
    /// A poll whose first tick has not come.
    pub(crate) fn new() -> Self {
        Self {
            begun: false,
            next: Duration::ZERO,
            running_since: None,
            finished_at: Duration::ZERO,
        }
    }

    /// Whether the tick at `now` starts a refresh: the first tick anchors the schedule, then every [`POLL`]
    /// from that tick, never while a refresh of the screen runs (`running`).
    pub(crate) fn due(&mut self, now: Duration, running: bool) -> bool {
        if !self.begun {
            self.begun = true;
            self.next = now + POLL;
            return !running;
        }
        if running || now < self.next {
            return false;
        }
        self.advance(now);
        true
    }

    /// Consume all deadlines through `now`, retaining the original interval anchor.
    fn advance(&mut self, now: Duration) {
        if now >= self.next {
            let missed = (now - self.next).as_nanos() / POLL.as_nanos() + 1;
            self.next += POLL * u32::try_from(missed).unwrap_or(u32::MAX);
        }
    }

    /// A refresh started at `now`, by the schedule or by a key.
    pub(crate) fn started(&mut self, now: Duration) {
        self.running_since = Some(now);
    }

    /// The refresh ended at `now`.
    pub(crate) fn finished(&mut self, now: Duration) {
        self.running_since = None;
        self.finished_at = now;
    }
}

fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

fn magenta_unknown() -> Span<'static> {
    Span::styled("?", Style::new().fg(Color::Magenta))
}

fn files(count: u64) -> String {
    if count == 1 {
        "1 file".to_owned()
    } else {
        format!("{count} files")
    }
}

/// The ahead, behind, and uncommitted parts of a cell, each only when non-zero.
fn parts(ahead: u64, behind: u64, dirty: u64) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    if ahead > 0 {
        out.push(Span::styled(
            format!("+{ahead}"),
            Style::new().fg(Color::Green),
        ));
    }
    if behind > 0 {
        out.push(Span::styled(
            format!("-{behind}"),
            Style::new().fg(Color::Yellow),
        ));
    }
    if dirty > 0 {
        out.push(Span::styled(files(dirty), Style::new().fg(Color::Red)));
    }
    out
}

fn joined(spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for span in spans {
        if !out.is_empty() {
            out.push(Span::raw(" "));
        }
        out.push(span);
    }
    out
}

/// The one rule for every worktree cell, source-checkout mark, and detail status cell.
pub(crate) fn cell(read: &Read<Probed>) -> Line<'static> {
    match read {
        Read::Absent => Line::from("-"),
        Read::Unreadable => Line::from(magenta_unknown()),
        Read::Ok(probed) => {
            let row = &probed.row;
            let main_ref =
                (!row.main_branch.is_empty()).then(|| format!("origin/{}", row.main_branch));
            let differs = row
                .upstream
                .as_ref()
                .is_some_and(|u| Some(u) != main_ref.as_ref());
            let divergence = differs && (row.tracking_ahead > 0 || row.tracking_behind > 0);
            let unpushed = differs && !row.tracking_ref_present && row.ahead > 0;
            let mut spans = joined(parts(row.ahead, row.behind, row.dirty));
            if spans.is_empty() && !divergence && !unpushed {
                return Line::from(Span::styled("·", dim()));
            }
            let lead = if spans.is_empty() { "" } else { " " };
            if divergence {
                let mut terms = Vec::new();
                if row.tracking_ahead > 0 {
                    terms.push(format!("+{}", row.tracking_ahead));
                }
                if row.tracking_behind > 0 {
                    terms.push(format!("-{}", row.tracking_behind));
                }
                spans.push(Span::styled(
                    format!("{lead}[{}]", terms.join(", ")),
                    Style::new().fg(Color::Cyan),
                ));
            } else if unpushed {
                spans.push(Span::styled(format!("{lead}[+]"), Style::new().fg(ORANGE)));
            }
            Line::from(spans)
        }
    }
}

/// The mark after a project's name: its source checkout's cell when it differs from its main branch or has
/// uncommitted work, `?` when it cannot be read, otherwise nothing.
pub(crate) fn source_mark(project: &Project) -> Vec<Span<'static>> {
    match &project.source {
        Read::Unreadable => vec![Span::raw(" "), magenta_unknown()],
        Read::Ok(p) if p.row.ahead > 0 || p.row.behind > 0 || p.row.dirty > 0 => {
            let mut out = vec![Span::raw(" ")];
            out.extend(cell(&project.source).spans);
            out
        }
        _ => Vec::new(),
    }
}

/// A project's name as the grid draws it: the pin, the name, then its source-checkout mark.
pub(crate) fn project_label(project: &Project) -> Line<'static> {
    let pin = if project.pinned { PIN } else { "" };
    let mut spans = vec![Span::raw(format!("{pin}{}", one_line(&project.name)))];
    spans.extend(source_mark(project));
    Line::from(spans)
}

/// An environment's title, separate from its independently refreshed service badge.
pub(crate) fn env_title(environment: &Environment) -> String {
    let name = one_line(&environment.name);
    let mut chars = name.chars();
    chars
        .next()
        .map(|first| {
            first
                .to_uppercase()
                .chain(chars.flat_map(char::to_lowercase))
                .collect()
        })
        .unwrap_or_default()
}

/// The branch an environment follows, with the count of other branches its worktrees follow.
pub(crate) fn branch_label(following: Option<&Following>) -> String {
    match following {
        None => "?".to_owned(),
        Some(Following { branch: None, .. }) => "—".to_owned(),
        Some(Following {
            branch: Some(branch),
            others,
        }) => {
            if *others > 0 {
                format!("{}+{others}", one_line(branch))
            } else {
                one_line(branch)
            }
        }
    }
}

/// The spinner frame of a refresh that has run since `since`.
pub(crate) fn spinner_frame(since: Duration, now: Duration) -> char {
    let elapsed = now.saturating_sub(since);
    let step = (elapsed.as_millis() / SPINNER_STEP.as_millis()) as usize;
    SPINNER[step % SPINNER.len()]
}

/// The idle countdown. Active Git work is shown in the session footer.
pub(crate) fn refresh_status(poll: &Poll, now: Duration) -> Line<'static> {
    match poll.running_since {
        Some(_) => Line::default(),
        None => {
            let left = POLL.saturating_sub(now.saturating_sub(poll.finished_at));
            Line::from(Span::styled(format!("{}s", left.as_secs()), dim()))
        }
    }
}

/// The session's overview, refreshed independently of the launch snapshot used by details.
pub(crate) struct WorkspaceScreen {
    id: u64,
    launch: Arc<Workspace>,
    last_good: Arc<Workspace>,
    chosen: DashboardLayout,
    view: View,
    focus: Focus,
    table_cursor: usize,
    grid_cursor: (usize, usize),
    table_scroll: usize,
    table_scroll_max: usize,
    table_offset: usize,
    grid_offset: usize,
    grid_start: usize,
    table_page: usize,
    grid_page: usize,
    poll: Poll,
    operation: Option<operations::Running>,
    /// Counts the snapshots shown.
    generation: u64,
    observers: Observers,
    /// Whether another screen is the active one, so that nothing is observed.
    hidden: bool,
}

enum View {
    Loading,
    Shown {
        overview: Overview,
        stale: Option<OffsetDateTime>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Table,
    Grid,
}

impl WorkspaceScreen {
    pub(crate) fn new(session: &Session<'_>) -> Self {
        let launch = Arc::new(session.launch.clone());
        let id = next_screen_id();
        Self {
            id,
            observers: Observers::new(id, &session.plugins),
            hidden: false,
            chosen: launch.config.dashboard_layout,
            last_good: Arc::clone(&launch),
            launch,
            view: View::Loading,
            focus: Focus::Table,
            table_cursor: 0,
            grid_cursor: (0, 0),
            table_scroll: 0,
            table_scroll_max: 0,
            table_offset: 0,
            grid_offset: 0,
            grid_start: 0,
            table_page: 1,
            grid_page: 1,
            poll: Poll::new(),
            operation: None,
            generation: 0,
        }
    }

    /// Takes the snapshot shown as the one observed, and observes it unless the screen is hidden.
    fn observe(&mut self, work: &mut Work<'_, '_>) {
        let View::Shown { overview, .. } = &self.view else {
            return;
        };
        let snapshot = Snapshot {
            workspace: &overview.workspace,
            environments: &overview.environments,
        };
        self.observers
            .observe_snapshot(&snapshot, !self.hidden, work);
    }

    fn refresh(&mut self, now: Duration, work: &mut Work<'_, '_>) {
        self.observers.withdraw(work);
        work.request_service_refresh();
        let last_good = Arc::clone(&self.last_good);
        work.start(
            self.id,
            WorkKind::Refresh,
            roots::REFRESH_WORKSPACE,
            move |ports, _| {
                let delay = if cfg!(debug_assertions) {
                    Duration::from_millis(u64::from(last_good.config.debug_git_delay_ms))
                } else {
                    Duration::ZERO
                };
                let start = (!delay.is_zero()).then(|| ports.host.monotonic());
                let result = collect::overview(ports, last_good);
                if let Some(start) = start {
                    while !(ports.cancelled)() {
                        let elapsed = ports.host.monotonic().saturating_sub(start);
                        let remaining = delay.saturating_sub(elapsed);
                        if remaining.is_zero() {
                            break;
                        }
                        ports.host.sleep(remaining.min(Duration::from_millis(50)));
                    }
                }
                Outcome::Overview(result)
            },
        );
        self.poll.started(now);
    }

    fn overview(&self) -> Option<&Overview> {
        match &self.view {
            View::Loading => None,
            View::Shown { overview, .. } => Some(overview),
        }
    }

    fn layout(&self, overview: &Overview) -> DashboardLayout {
        if self.chosen == DashboardLayout::Auto {
            overview.auto
        } else {
            self.chosen
        }
    }

    fn dimensions(&self, overview: &Overview) -> (usize, usize) {
        if overview.environments.is_empty() {
            return (0, 0);
        }
        match self.layout(overview) {
            DashboardLayout::ReposAsRows => {
                (overview.projects.len(), overview.environments.len() + 1)
            }
            DashboardLayout::ReposAsColumns => {
                (overview.environments.len(), overview.projects.len() + 1)
            }
            DashboardLayout::List => (overview.environments.len() * overview.projects.len(), 5),
            DashboardLayout::Auto => (0, 0),
        }
    }

    fn clamp(&mut self) {
        if let Some(o) = self.overview() {
            let table = o.table.len();
            let (rows, cols) = self.dimensions(o);
            self.table_cursor = self.table_cursor.min(table.saturating_sub(1));
            self.grid_cursor.0 = self.grid_cursor.0.min(rows.saturating_sub(1));
            self.grid_cursor.1 = self.grid_cursor.1.min(cols.saturating_sub(1));
        }
    }

    fn cycle_layout(&mut self) {
        let selection = self.overview().map(|o| {
            let (row, col) = self.grid_cursor;
            match self.layout(o) {
                DashboardLayout::ReposAsRows => (col.checked_sub(1), Some(row)),
                DashboardLayout::ReposAsColumns => (Some(row), col.checked_sub(1)),
                DashboardLayout::List if !o.projects.is_empty() => {
                    (Some(row / o.projects.len()), Some(row % o.projects.len()))
                }
                _ => (None, None),
            }
        });
        self.chosen = match self.chosen {
            DashboardLayout::Auto => DashboardLayout::ReposAsColumns,
            DashboardLayout::ReposAsColumns => DashboardLayout::ReposAsRows,
            DashboardLayout::ReposAsRows => DashboardLayout::List,
            DashboardLayout::List => DashboardLayout::Auto,
        };
        if let (Some((env, project)), Some(o)) = (selection, self.overview()) {
            let env = env.filter(|&i| i < o.environments.len()).unwrap_or(0);
            let project = project.filter(|&i| i < o.projects.len()).unwrap_or(0);
            self.grid_cursor = if o.environments.is_empty() || o.projects.is_empty() {
                (0, 0)
            } else {
                match self.layout(o) {
                    DashboardLayout::ReposAsRows => (project, env + 1),
                    DashboardLayout::ReposAsColumns => (env, project + 1),
                    DashboardLayout::List => (env * o.projects.len() + project, 3),
                    DashboardLayout::Auto => (0, 0),
                }
            };
        }
    }

    /// Shows `o` as the current snapshot. Its generation advances only when it differs from the one shown, so an
    /// idle refresh keeps a held key sequence.
    fn show(&mut self, o: Overview) {
        if self
            .overview()
            .is_none_or(|shown| !same_snapshot(shown, &o))
        {
            self.generation += 1;
        }
        self.view = View::Shown {
            overview: o,
            stale: None,
        };
    }

    /// What the cursor names, from the snapshot shown: logical identities only, never the row or column offsets
    /// they were found at.
    fn focused(&self) -> FocusIdentity {
        let Some(o) = self.overview() else {
            return FocusIdentity::None;
        };
        if self.focus == Focus::Table {
            return o
                .table
                .get(self.table_cursor)
                .map_or(FocusIdentity::None, |row| FocusIdentity::Table {
                    name: row.name.clone(),
                    kind: row.kind,
                });
        }
        let (row, col) = self.grid_cursor;
        let (env, project) = match self.layout(o) {
            DashboardLayout::ReposAsRows => (
                col.checked_sub(1).and_then(|i| o.environments.get(i)),
                o.projects.get(row),
            ),
            DashboardLayout::ReposAsColumns => (
                o.environments.get(row),
                col.checked_sub(1).and_then(|i| o.projects.get(i)),
            ),
            DashboardLayout::List if !o.projects.is_empty() => (
                o.environments.get(row / o.projects.len()),
                o.projects.get(row % o.projects.len()),
            ),
            _ => (None, None),
        };
        match (env, project) {
            (Some(env), Some(project)) => FocusIdentity::Worktree {
                environment: env.name.clone(),
                repository: project.name.clone(),
            },
            (Some(env), None) => FocusIdentity::Environment {
                environment: env.name.clone(),
            },
            (None, Some(_)) => FocusIdentity::Workspace,
            (None, None) => FocusIdentity::None,
        }
    }

    fn open(&self, plugins: &PluginRegistry) -> Transition {
        match self.focused() {
            FocusIdentity::Table { name, kind } => Transition::Push(Box::new(
                StandaloneDetail::for_target(name, Arc::clone(&self.launch), kind),
            )),
            FocusIdentity::Worktree {
                environment,
                repository,
            } => Transition::Push(Box::new(WorktreeDetail::new(
                next_screen_id(),
                &environment,
                &repository,
                Arc::clone(&self.launch),
                plugins,
            ))),
            FocusIdentity::Environment { environment } => {
                Transition::Push(Box::new(WorktreeDetail::new(
                    next_screen_id(),
                    &environment,
                    "",
                    Arc::clone(&self.launch),
                    plugins,
                )))
            }
            FocusIdentity::Workspace | FocusIdentity::None => Transition::Stay,
        }
    }
}

fn layout_name(layout: DashboardLayout) -> &'static str {
    match layout {
        DashboardLayout::Auto => "auto",
        DashboardLayout::ReposAsRows => "repos-as-rows",
        DashboardLayout::ReposAsColumns => "repos-as-columns",
        DashboardLayout::List => "list",
    }
}

fn one_line(value: &str) -> String {
    safe(value).replace('\n', "^J")
}

fn workspace_refresh_status(poll: &Poll, now: Duration) -> Line<'static> {
    if poll.running_since.is_some() {
        return Line::default();
    }
    let elapsed = now.saturating_sub(poll.finished_at).as_secs();
    Line::from(Span::styled(
        format!("{}s", POLL.as_secs().saturating_sub(elapsed)),
        dim(),
    ))
}

/// Whether two snapshots name and show the same targets.
fn same_snapshot(a: &Overview, b: &Overview) -> bool {
    *a.workspace == *b.workspace
        && a.table == b.table
        && a.projects == b.projects
        && a.environments == b.environments
        && a.auto == b.auto
}

fn env_cell(env: &Environment, index: usize) -> &Read<Probed> {
    match &env.state {
        EnvState::Unreadable => &Read::Unreadable,
        EnvState::Read { cells, .. } => cells.get(index).unwrap_or(&Read::Absent),
    }
}

fn env_branch(env: &Environment) -> String {
    match &env.state {
        EnvState::Unreadable => branch_label(None),
        EnvState::Read { following, .. } => branch_label(Some(following)),
    }
}

fn table_status(read: &collect::CheckoutRead) -> Line<'static> {
    let spans = joined(parts(read.ahead, read.behind, read.dirty));
    if spans.is_empty() {
        Line::from(Span::styled("·", dim()))
    } else {
        Line::from(spans)
    }
}

// Reserve the final space even when the text would otherwise fill the cell.
fn padded(content: impl Into<Text<'static>>, width: u16) -> Cell<'static> {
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

/// The width observation marks may widen a column to.
const MARKED_CAP: u16 = 40;

/// A cell that may carry observation marks, after the native text of its first line.
struct Content {
    lines: Vec<Line<'static>>,
    marked: bool,
}

impl Content {
    fn plain(line: Line<'static>) -> Self {
        Self {
            lines: vec![line],
            marked: false,
        }
    }

    fn observed<'a>(
        mut line: Line<'static>,
        marks: impl Iterator<Item = (&'a str, &'a State)>,
    ) -> Self {
        let marked = decorate::append(&mut line, marks);
        Self {
            lines: vec![line],
            marked,
        }
    }

    fn into_cell(mut self, width: u16) -> Cell<'static> {
        if let Some(first) = self.lines.first_mut().filter(|_| self.marked) {
            clip(first, usize::from(width.saturating_sub(2)));
        }
        padded(self.lines, width)
    }
}

/// The width of a column that is `today` wide without marks: enough for its widest marked line, up to
/// [`MARKED_CAP`], or `today` when that is wider.
fn fitted<'a>(today: u16, column: impl IntoIterator<Item = &'a Content>) -> u16 {
    let widest = column
        .into_iter()
        .filter(|content| content.marked)
        .filter_map(|content| content.lines.first())
        .map(|line| u16::try_from(line.width()).unwrap_or(u16::MAX))
        .map(|width| width.saturating_add(2))
        .max()
        .unwrap_or(0);
    widest.clamp(today, today.max(MARKED_CAP))
}

/// Both repository lists scroll by whole columns. The last width is a scroll threshold, not a cap.
pub(super) fn repo_table(
    area: Rect,
    start: &mut usize,
    focused: bool,
    rows: impl Iterator<Item = [Line<'static>; 4]>,
) -> (Table<'static>, usize) {
    columns_table(
        area,
        start,
        focused,
        &["Repositories", "Branch", "Status", "Latest Commit"],
        vec![42, 22, 22, 32],
        None,
        rows.map(Vec::from),
    )
}

/// The table of [`repo_table`] with the columns given. A line of the `clipped` column too wide for it ends in `…`.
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

fn section_title(frame: &mut Frame<'_>, area: Rect, title: &str, focused: bool) {
    let row = area.inner(Margin {
        vertical: 1,
        horizontal: 0,
    });
    frame.render_widget(heading(title, None, focused), row);
}

fn grid_data(
    o: &Overview,
    layout: DashboardLayout,
    badges: &super::services::badges::Badges,
    observers: &Observers,
) -> (Vec<Cell<'static>>, Vec<Row<'static>>, Vec<u16>) {
    if o.environments.is_empty() {
        return (vec![], vec![], vec![]);
    }
    let project_width = |p: &Project| {
        u16::try_from(project_label(p).width())
            .unwrap_or(u16::MAX)
            .saturating_add(2)
    };
    let widest = || o.projects.iter().map(project_width).max().unwrap_or(0);
    let environment = |e: &Environment| {
        let mut branch = Line::from(env_branch(e));
        if layout == DashboardLayout::ReposAsColumns {
            branch.spans.insert(0, Span::raw("  "));
        }
        let title = Line::from(vec![
            badges.get(&e.name).span(),
            Span::raw(format!(" {}", env_title(e))),
        ]);
        let mut header = Content::observed(title, observers.marks(&e.name, None));
        header.lines.push(branch);
        header
    };
    let worktree = |e: &Environment, index: usize| {
        let read = env_cell(e, index);
        let native = cell(read);
        if *read == Read::Absent {
            Content::plain(native)
        } else {
            Content::observed(
                native,
                observers.marks(&e.name, Some(&o.projects[index].name)),
            )
        }
    };
    match layout {
        DashboardLayout::ReposAsRows => {
            let label_width = widest().max(42);
            let headers: Vec<Content> = o.environments.iter().map(environment).collect();
            let cells: Vec<Vec<Content>> = (0..o.projects.len())
                .map(|i| o.environments.iter().map(|e| worktree(e, i)).collect())
                .collect();
            let mut widths = vec![label_width];
            widths.extend(headers.iter().enumerate().map(|(column, header)| {
                fitted(
                    22,
                    std::iter::once(header).chain(cells.iter().map(|row| &row[column])),
                )
            }));
            let mut header = vec![padded("Repositories", label_width)];
            header.extend(
                headers
                    .into_iter()
                    .zip(&widths[1..])
                    .map(|(content, &width)| content.into_cell(width)),
            );
            let rows = o
                .projects
                .iter()
                .zip(cells)
                .map(|(p, row)| {
                    let mut cells = vec![padded(project_label(p), label_width)];
                    cells.extend(
                        row.into_iter()
                            .zip(&widths[1..])
                            .map(|(content, &width)| content.into_cell(width)),
                    );
                    Row::new(cells)
                })
                .collect();
            (header, rows, widths)
        }
        DashboardLayout::ReposAsColumns => {
            let headers: Vec<Content> = o.environments.iter().map(environment).collect();
            let cells: Vec<Vec<Content>> = o
                .environments
                .iter()
                .map(|e| (0..o.projects.len()).map(|i| worktree(e, i)).collect())
                .collect();
            let mut widths = vec![fitted(22, &headers)];
            widths.extend(
                o.projects.iter().enumerate().map(|(i, p)| {
                    fitted(project_width(p).max(22), cells.iter().map(|row| &row[i]))
                }),
            );
            let mut header = vec![padded("Environment", widths[0])];
            header.extend(
                o.projects
                    .iter()
                    .zip(&widths[1..])
                    .map(|(p, &w)| padded(project_label(p), w)),
            );
            let rows = headers
                .into_iter()
                .zip(cells)
                .map(|(environment, row)| {
                    let mut cells = vec![environment.into_cell(widths[0])];
                    cells.extend(
                        row.into_iter()
                            .zip(&widths[1..])
                            .map(|(content, &width)| content.into_cell(width)),
                    );
                    Row::new(cells).height(2)
                })
                .collect();
            (header, rows, widths)
        }
        DashboardLayout::List => {
            let mut fields = Vec::new();
            for e in &o.environments {
                for i in 0..o.projects.len() {
                    let name = if i == 0 {
                        Content::observed(Line::from(env_title(e)), observers.marks(&e.name, None))
                    } else {
                        Content::plain(Line::default())
                    };
                    fields.push((e, i, name, worktree(e, i)));
                }
            }
            let widths = [
                fitted(14, fields.iter().map(|(_, _, name, _)| name)),
                widest().max(22),
                32,
                fitted(22, fields.iter().map(|(_, _, _, status)| status)),
                22,
            ];
            let rows = fields
                .into_iter()
                .map(|(e, i, name, status)| {
                    let remote = match env_cell(e, i) {
                        Read::Ok(p) => {
                            Line::from(one_line(p.row.upstream.as_deref().unwrap_or("—")))
                        }
                        Read::Absent => Line::from("—"),
                        Read::Unreadable => Line::from(magenta_unknown()),
                    };
                    let services = if i == 0 {
                        badges.get(&e.name).span()
                    } else {
                        Span::default()
                    };
                    Row::new(vec![
                        name.into_cell(widths[0]),
                        padded(project_label(&o.projects[i]), widths[1]),
                        padded(remote, widths[2]),
                        status.into_cell(widths[3]),
                        padded(services, widths[4]),
                    ])
                })
                .collect();
            (
                ["Env", "Project", "Remote", "Git status", "Services"]
                    .into_iter()
                    .zip(widths)
                    .map(|(heading, width)| padded(heading, width))
                    .collect(),
                rows,
                widths.to_vec(),
            )
        }
        DashboardLayout::Auto => (vec![], vec![], vec![]),
    }
}

/// The legend; `observing` adds the marks of observations.
fn legend(observing: bool) -> Line<'static> {
    let mut spans = Vec::new();
    for (mark, explanation, style) in [
        ("+N", " ahead of main  ", Style::new().fg(Color::Green)),
        ("-N", " behind main  ", Style::new().fg(Color::Yellow)),
        ("N files", " uncommitted  ", Style::new().fg(Color::Red)),
        (
            "[+N, -N]",
            " ahead/behind tracking  ",
            Style::new().fg(Color::Cyan),
        ),
        ("[+]", " upstream not pushed yet  ", Style::new().fg(ORANGE)),
        ("·", " clean  ", dim()),
        ("-", " not held  ", Style::new()),
        ("?", " cannot be read", Style::new().fg(Color::Magenta)),
    ] {
        spans.push(Span::styled(mark, style));
        spans.push(Span::styled(explanation, dim()));
    }
    if observing {
        spans.push(Span::raw("  "));
        spans.extend(decorate::legend());
    }
    Line::from(spans)
}

impl Screen for WorkspaceScreen {
    fn id(&self) -> u64 {
        self.id
    }
    fn kind(&self) -> ScreenKind {
        ScreenKind::Workspace
    }

    fn focus_identity(&self) -> FocusIdentity {
        self.focused()
    }

    fn focus_scopes(&self) -> Vec<Scope> {
        let identity = self.focused();
        let present = match (&identity, self.overview()) {
            (
                FocusIdentity::Worktree {
                    environment,
                    repository,
                },
                Some(o),
            ) => {
                let env = o.environments.iter().find(|env| env.name == *environment);
                let index = o.projects.iter().position(|p| p.name == *repository);
                match (env, index) {
                    (Some(env), Some(index)) => *env_cell(env, index) != Read::Absent,
                    _ => false,
                }
            }
            _ => true,
        };
        identity.scopes(present)
    }

    fn snapshot(&self) -> Option<Snapshot<'_>> {
        self.overview().map(|o| Snapshot {
            workspace: &o.workspace,
            environments: &o.environments,
        })
    }

    fn focus_generation(&self) -> u64 {
        self.generation
    }

    fn needs_redraw(&mut self, _: Duration, _: Duration) -> bool {
        self.overview().is_none()
    }

    fn badges_changed(
        &self,
        old: &super::services::badges::Badges,
        new: &super::services::badges::Badges,
    ) -> bool {
        self.overview().is_some_and(|overview| {
            overview
                .environments
                .iter()
                .any(|env| old.get(&env.name) != new.get(&env.name))
        })
    }

    fn refresh_countdown(&self, now: Duration) -> Option<Line<'static>> {
        match &self.operation {
            Some(operation) => Some(operation.status(now)),
            None => Some(workspace_refresh_status(&self.poll, now)),
        }
    }

    fn render(&mut self, frame: &mut Frame<'_>, session: &Session<'_>) {
        let body = session.content(frame, self.kind());
        if body.is_empty() {
            return;
        }
        let Some(o) = self.overview() else {
            snow::loading(frame, body, session.clock.monotonic(), &session.clock.snow);
            return;
        };
        let layout = self.layout(o);
        let label = if self.chosen == DashboardLayout::Auto {
            format!("auto→{}", layout_name(layout))
        } else {
            layout_name(layout).to_owned()
        };
        let legend_line = legend(self.observers.declared());
        let stale = match &self.view {
            View::Shown { stale: Some(t), .. } => format!(
                "stale since {:02}:{:02}:{:02} ",
                t.hour(),
                t.minute(),
                t.second()
            ),
            _ => String::new(),
        };
        let status_line = Line::styled(
            stale,
            Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        );
        let status_width = u16::try_from(status_line.width())
            .unwrap_or(u16::MAX)
            .min(body.width);
        let legend_height = wrapped_height(
            &legend_line,
            body.width.saturating_sub(status_width),
            body.height,
        );
        let max_rows = usize::from(self.launch.config.standalone_max_rows);
        let table_height = (o.table.len().min(max_rows) as u16).saturating_add(1);
        let [label1, table_area, label2, grid_area, status] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Length(table_height),
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(legend_height),
        ])
        .areas(body);
        let margin = ratatui_core::layout::Margin {
            horizontal: 1,
            vertical: 0,
        };
        section_title(
            frame,
            label1,
            "Standalone Repositories",
            self.focus == Focus::Table,
        );
        section_title(
            frame,
            label2,
            &format!("Feature Repositories — {label}"),
            self.focus == Focus::Grid,
        );
        let mut table_area =
            content_rail(frame, table_area.inner(margin), self.focus == Focus::Table);
        let mut grid_area = content_rail(frame, grid_area.inner(margin), self.focus == Focus::Grid);
        let table_visible = usize::from(table_area.height.saturating_sub(1));
        let table_bar = reserve_scrollbar(&mut table_area, 1, o.table.len(), table_visible);
        let mut table_scroll = self.table_scroll;
        let rows = o.table.iter().map(|r| {
            let (branch, status, latest) = match &r.state {
                Read::Ok(v) => (
                    Line::from(one_line(v.branch.as_deref().unwrap_or("—"))),
                    table_status(v),
                    Line::from(Span::styled(
                        one_line(v.latest_commit.as_deref().unwrap_or("—")),
                        dim(),
                    )),
                ),
                Read::Absent => (
                    Line::from("—"),
                    Line::from("-"),
                    Line::from(Span::styled("—", dim())),
                ),
                Read::Unreadable => (
                    Line::from(magenta_unknown()),
                    Line::from(magenta_unknown()),
                    Line::from(Span::styled("—", dim())),
                ),
            };
            [Line::from(one_line(&r.name)), branch, status, latest]
        });
        let (table, table_scroll_max) = repo_table(
            table_area,
            &mut table_scroll,
            self.focus == Focus::Table,
            rows,
        );
        let mut state = TableState::default().with_offset(
            self.table_offset
                .min(o.table.len().saturating_sub(table_visible)),
        );
        if self.table_cursor < o.table.len() {
            state.select(Some(self.table_cursor));
        }
        frame.render_stateful_widget(table, table_area, &mut state);
        draw_scrollbar(frame, table_bar, state.offset());
        let (head, rows, column_widths) = grid_data(o, layout, &session.badges, &self.observers);
        let grid_total = rows.len();
        let header_height = if layout == DashboardLayout::ReposAsRows {
            2
        } else {
            1
        };
        let row_height = if layout == DashboardLayout::ReposAsColumns {
            2
        } else {
            1
        };
        let width = column_widths
            .iter()
            .copied()
            .fold(0u16, u16::saturating_add);
        // Only an already necessary vertical track can cause horizontal overflow.
        // Reserving the bottom row may in turn require a vertical track.
        let data_height = grid_area.height.saturating_sub(header_height);
        let needs_vertical = grid_total > usize::from(data_height / row_height);
        let horizontal = grid_area.width > 1
            && data_height > row_height
            && grid_total > 0
            && column_widths.len() > 1
            && width > grid_area.width - u16::from(needs_vertical);
        grid_area.height -= u16::from(horizontal);
        let grid_visible = usize::from(grid_area.height.saturating_sub(header_height) / row_height);
        let grid_bar = reserve_scrollbar(&mut grid_area, header_height, grid_total, grid_visible);
        let mut grid_state = TableState::default().with_offset(
            self.grid_offset
                .min(grid_total.saturating_sub(grid_visible)),
        );
        if self.grid_cursor.0 < rows.len() && self.grid_cursor.1 < column_widths.len() {
            grid_state.select(Some(self.grid_cursor.0));
            grid_state.select_column(Some(self.grid_cursor.1));
        }
        let selected_left: usize = column_widths
            .iter()
            .take(self.grid_cursor.1)
            .map(|n| usize::from(*n))
            .sum();
        let selected_right = selected_left
            + column_widths
                .get(self.grid_cursor.1)
                .copied()
                .map(usize::from)
                .unwrap_or(0);
        let max_grid_start = usize::from(width).saturating_sub(usize::from(grid_area.width));
        let mut grid_start = self.grid_start.min(max_grid_start);
        if self.focus == Focus::Grid {
            if selected_right <= grid_start
                || selected_left >= grid_start + usize::from(grid_area.width)
                || selected_left < grid_start
            {
                grid_start = selected_left;
            } else if selected_right > grid_start + usize::from(grid_area.width) {
                // A column wider than the view shows from its start, where its native status is.
                grid_start = if selected_right - selected_left <= usize::from(grid_area.width) {
                    selected_right.saturating_sub(usize::from(grid_area.width))
                } else {
                    selected_left
                };
            }
        }
        grid_start = grid_start.min(max_grid_start);
        if horizontal {
            let track = Rect::new(grid_area.x, grid_area.bottom(), grid_area.width, 1);
            let mut state = ScrollbarState::new(max_grid_start + 1)
                .viewport_content_length(usize::from(grid_area.width))
                .position(grid_start);
            frame.render_stateful_widget(
                scrollbar(ScrollbarOrientation::HorizontalBottom),
                track,
                &mut state,
            );
        }
        let whole = ratatui_core::layout::Rect::new(0, 0, width, grid_area.height);
        let mut buffer = Buffer::empty(whole);
        StatefulWidget::render(
            Table::new(rows, column_widths.into_iter().map(Constraint::Length))
                .column_spacing(0)
                .header(
                    Row::new(head)
                        .height(header_height)
                        .style(super::PALETTE.columns()),
                )
                .cell_highlight_style(super::PALETTE.selection_style(self.focus == Focus::Grid)),
            whole,
            &mut buffer,
            &mut grid_state,
        );
        draw_scrollbar(frame, grid_bar, grid_state.offset());
        paint_columns(frame, grid_area, &buffer, grid_start as u16);
        let [legend_area, refresh_area] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(status_width)])
                .areas(status);
        frame.render_widget(
            Paragraph::new(legend_line)
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: false }),
            legend_area,
        );
        frame.render_widget(
            Paragraph::new(status_line).alignment(Alignment::Right),
            refresh_area,
        );
        self.table_scroll = table_scroll;
        self.table_scroll_max = table_scroll_max;
        self.table_offset = state.offset();
        self.grid_offset = grid_state.offset();
        self.grid_start = grid_start;
        self.table_page = table_visible.max(1);
        self.grid_page = grid_visible.max(1);
    }

    fn on_action(
        &mut self,
        action: ActionId,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition {
        if let Some(key) = action.focus_key() {
            return self.on_key(key, session, work).unwrap_or(Transition::Stay);
        }
        if let Some(operation) = operations::Operation::from_action(action) {
            self.start_operation(operation, session, work);
            return Transition::Stay;
        }
        match action.0 {
            "workspace.refresh" if self.operation.is_none() => {
                // Keep the first fetch single-flight while the loading view is visible.
                if self.overview().is_some() || !work.running(self.id, WorkKind::Refresh) {
                    self.refresh(session.clock.monotonic(), work);
                }
            }
            "workspace.cycle_layout" => self.cycle_layout(),
            "workspace.open_log" => return Transition::Select(super::Tab::Diagnostics),
            "workspace.open_agent_matrix" => return Transition::Select(super::Tab::Agents),
            "app.quit" => return Transition::Quit,
            "worktree.open_detail" => return self.open(&session.plugins),
            _ => {}
        }
        Transition::Stay
    }

    fn takes(&self, key: Key) -> bool {
        let plain = key.modifiers == Modifiers::default();
        let ctrl = key.modifiers
            == (Modifiers {
                ctrl: true,
                ..Modifiers::default()
            });
        (plain && matches!(key.code, KeyCode::Tab | KeyCode::BackTab))
            || (self.overview().is_some()
                && ((plain
                    && matches!(
                        key.code,
                        KeyCode::Enter
                            | KeyCode::Up
                            | KeyCode::Down
                            | KeyCode::Left
                            | KeyCode::Right
                            | KeyCode::PageUp
                            | KeyCode::PageDown
                            | KeyCode::Home
                            | KeyCode::End
                            | KeyCode::Char('h' | 'j' | 'k' | 'l')
                    ))
                    || (ctrl && matches!(key.code, KeyCode::Home | KeyCode::End))))
    }

    fn on_key(
        &mut self,
        key: Key,
        session: &mut Session<'_>,
        _work: &mut Work<'_, '_>,
    ) -> Option<Transition> {
        if !self.takes(key) {
            return None;
        }
        if self.overview().is_none() {
            return Some(Transition::Stay);
        }
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            self.focus = if self.focus == Focus::Table {
                Focus::Grid
            } else {
                Focus::Table
            };
            return Some(Transition::Stay);
        }
        if key.code == KeyCode::Enter {
            return Some(self.open(&session.plugins));
        }
        let o = self.overview()?;
        let table_last = o.table.len().saturating_sub(1);
        let (rows, cols) = self.dimensions(o);
        let (last, last_col) = (rows.saturating_sub(1), cols.saturating_sub(1));
        let ctrl = key.modifiers.ctrl;
        match (self.focus, ctrl, key.code) {
            (Focus::Table, false, KeyCode::Up | KeyCode::Char('k')) => {
                self.table_cursor = self.table_cursor.saturating_sub(1)
            }
            (Focus::Table, false, KeyCode::Down | KeyCode::Char('j')) => {
                if self.table_cursor >= table_last {
                    self.focus = Focus::Grid
                } else {
                    self.table_cursor += 1
                }
            }
            (Focus::Table, false, KeyCode::PageUp) => {
                self.table_cursor = self.table_cursor.saturating_sub(self.table_page)
            }
            (Focus::Table, false, KeyCode::PageDown) => {
                self.table_cursor = self
                    .table_cursor
                    .saturating_add(self.table_page)
                    .min(table_last)
            }
            (Focus::Table, true, KeyCode::Home) => self.table_cursor = 0,
            (Focus::Table, true, KeyCode::End) => self.table_cursor = table_last,
            (Focus::Table, false, KeyCode::Left | KeyCode::Char('h')) => {
                self.table_scroll = self.table_scroll.saturating_sub(1)
            }
            (Focus::Table, false, KeyCode::Right | KeyCode::Char('l')) => {
                self.table_scroll = (self.table_scroll + 1).min(self.table_scroll_max)
            }
            (Focus::Table, false, KeyCode::Home) => self.table_scroll = 0,
            (Focus::Table, false, KeyCode::End) => self.table_scroll = self.table_scroll_max,
            (Focus::Grid, false, KeyCode::Up | KeyCode::Char('k')) => {
                if self.grid_cursor.0 == 0 {
                    self.focus = Focus::Table
                } else {
                    self.grid_cursor.0 -= 1
                }
            }
            (Focus::Grid, false, KeyCode::Down | KeyCode::Char('j')) => {
                self.grid_cursor.0 = (self.grid_cursor.0 + 1).min(last)
            }
            (Focus::Grid, false, KeyCode::Left | KeyCode::Char('h')) => {
                self.grid_cursor.1 = self.grid_cursor.1.saturating_sub(1)
            }
            (Focus::Grid, false, KeyCode::Right | KeyCode::Char('l')) => {
                self.grid_cursor.1 = (self.grid_cursor.1 + 1).min(last_col)
            }
            (Focus::Grid, false, KeyCode::PageUp) => {
                self.grid_cursor.0 = self.grid_cursor.0.saturating_sub(self.grid_page)
            }
            (Focus::Grid, false, KeyCode::PageDown) => {
                self.grid_cursor.0 = self.grid_cursor.0.saturating_add(self.grid_page).min(last)
            }
            (Focus::Grid, true, KeyCode::Home) => self.grid_cursor.0 = 0,
            (Focus::Grid, true, KeyCode::End) => self.grid_cursor.0 = last,
            (Focus::Grid, false, KeyCode::Home) => self.grid_cursor.1 = 0,
            (Focus::Grid, false, KeyCode::End) => self.grid_cursor.1 = last_col,
            _ => {}
        }
        Some(Transition::Stay)
    }

    fn handles(&self, action: ActionId) -> bool {
        if operations::Operation::from_action(action).is_some() {
            return true;
        }
        matches!(
            action.0,
            "workspace.refresh"
                | "workspace.open_log"
                | "workspace.open_agent_matrix"
                | "workspace.cycle_layout"
                | "app.quit"
                | "worktree.open_detail"
                | "workspace.jump_prev"
                | "workspace.jump_next"
        )
    }

    fn on_done(
        &mut self,
        done: Done,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition {
        let result = match done.outcome {
            Outcome::Overview(result) => result,
            Outcome::Repository(report) => {
                self.finish_operation(report, session, work);
                return Transition::Stay;
            }
            Outcome::Observed(observed) => {
                self.observers.apply_result(*observed, session, work);
                return Transition::Stay;
            }
            other => {
                other.dropped(session);
                return Transition::Stay;
            }
        };
        let (config, result) = match result {
            Ok(mut o) => (o.config_failure.take(), Ok(o)),
            Err(mut e) => (e.config_failure.take(), Err(e.cause)),
        };
        if let Some(error) = config {
            capture(
                session,
                Failure {
                    location: "WorkspaceScreen.refresh(config)".into(),
                    repository: None,
                    cause: Cause::Config(error),
                    title: "config error",
                },
            );
        }
        match result {
            Ok(mut o) => {
                for f in o.failures.drain(..) {
                    capture(
                        session,
                        Failure {
                            location: format!("WorkspaceScreen.refresh({})", f.target),
                            repository: f.repository,
                            title: f.cause.title(),
                            cause: f.cause,
                        },
                    );
                }
                self.last_good = Arc::clone(&o.workspace);
                if matches!(self.view, View::Loading) {
                    self.focus = Focus::Table;
                }
                self.show(o);
                self.observe(work);
            }
            Err(cause) => {
                capture(
                    session,
                    Failure {
                        location: "WorkspaceScreen.refresh".into(),
                        repository: None,
                        title: cause.title(),
                        cause,
                    },
                );
                let now = session.clock.now_local();
                match &mut self.view {
                    View::Shown { stale, .. } => *stale = Some(now),
                    View::Loading => {
                        self.generation += 1;
                        self.view = View::Shown {
                            overview: Overview {
                                workspace: Arc::clone(&self.last_good),
                                config_failure: None,
                                table: vec![],
                                projects: vec![],
                                environments: vec![],
                                auto: DashboardLayout::ReposAsColumns,
                                failures: vec![],
                            },
                            stale: Some(now),
                        }
                    }
                }
            }
        }
        self.clamp();
        self.poll.finished(session.clock.monotonic());
        Transition::Stay
    }
    fn hidden(&mut self, _: Duration, work: &mut Work<'_, '_>) {
        if !std::mem::replace(&mut self.hidden, true) {
            self.observers.withdraw(work);
        }
    }

    fn shown(&mut self, _: Duration, work: &mut Work<'_, '_>) {
        if !std::mem::replace(&mut self.hidden, false) {
            return;
        }
        // A running refresh observes when it is accepted, and a stale snapshot is not observed again.
        let fresh = matches!(self.view, View::Shown { stale: None, .. });
        if fresh && self.poll.running_since.is_none() {
            self.observe(work);
        }
    }

    fn on_tick(
        &mut self,
        now: Duration,
        _: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition {
        if self.operation.is_some() {
            return Transition::Stay;
        }
        // Workspace polls skip deadlines reached while busy; details retain their existing Poll policy.
        let running = work.running(self.id, WorkKind::Refresh);
        if running && self.poll.begun && now >= self.poll.next {
            self.poll.advance(now);
        }
        if self.poll.due(now, running) {
            self.refresh(now, work);
        }
        Transition::Stay
    }

    fn own_footer(&self) -> Vec<(Key, String, &'static str)> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::WorktreeRow;

    fn row() -> WorktreeRow {
        WorktreeRow {
            repo: "r".into(),
            branch: Some("feature".into()),
            upstream: Some("origin/master".into()),
            ahead: 0,
            behind: 0,
            tracking_ahead: 0,
            tracking_behind: 0,
            tracking_ref_present: true,
            staged: 0,
            unstaged: 0,
            untracked: 0,
            dirty: 0,
            last_commit_subject: None,
            pinned: false,
            main_branch: "master".into(),
            nested: None,
        }
    }

    fn probed(edit: impl FnOnce(&mut WorktreeRow)) -> Read<Probed> {
        let mut r = row();
        edit(&mut r);
        Read::Ok(Probed {
            row: r,
            unborn: false,
            identity: crate::status::HeadIdentity::default(),
        })
    }

    fn text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn fg(span: &Span<'_>) -> Option<Color> {
        span.style.fg
    }

    #[test]
    fn ahead_behind_and_dirty_are_coloured_parts_one_space_apart() {
        let line = cell(&probed(|r| {
            r.ahead = 2;
            r.behind = 1;
            r.dirty = 3;
        }));
        assert_eq!(text(&line), "+2 -1 3 files");
        let coloured: Vec<_> = line
            .spans
            .iter()
            .filter(|s| s.content.trim() != "")
            .map(fg)
            .collect();
        assert_eq!(
            coloured,
            [Some(Color::Green), Some(Color::Yellow), Some(Color::Red)]
        );
    }

    #[test]
    fn one_dirty_file_is_singular() {
        assert_eq!(text(&cell(&probed(|r| r.dirty = 1))), "1 file");
    }

    #[test]
    fn nothing_to_show_is_a_dim_dot() {
        let line = cell(&probed(|_| {}));
        assert_eq!(text(&line), "·");
        assert!(line.spans[0].style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn tracking_divergence_is_a_cyan_bracket_of_the_non_zero_terms() {
        let line = cell(&probed(|r| {
            r.upstream = Some("origin/feature".into());
            r.tracking_ahead = 1;
        }));
        assert_eq!(text(&line), "[+1]");
        assert_eq!(fg(&line.spans[0]), Some(Color::Cyan));
        let both = cell(&probed(|r| {
            r.upstream = Some("origin/feature".into());
            r.ahead = 1;
            r.tracking_ahead = 1;
            r.tracking_behind = 2;
        }));
        assert_eq!(text(&both), "+1 [+1, -2]");
    }

    #[test]
    fn an_unpushed_upstream_is_an_orange_plus() {
        let line = cell(&probed(|r| {
            r.upstream = Some("origin/feature".into());
            r.tracking_ref_present = false;
            r.ahead = 2;
        }));
        assert_eq!(text(&line), "+2 [+]");
        assert_eq!(fg(line.spans.last().unwrap()), Some(Color::Indexed(208)));
        let bare = cell(&probed(|r| {
            r.upstream = Some("origin/feature".into());
            r.tracking_ref_present = false;
            r.ahead = 2;
            r.behind = 0;
        }));
        assert!(text(&bare).ends_with("[+]"));
    }

    #[test]
    fn an_upstream_equal_to_the_main_ref_adds_nothing() {
        let line = cell(&probed(|r| {
            r.tracking_ahead = 1;
            r.tracking_ref_present = false;
            r.ahead = 2;
        }));
        assert_eq!(text(&line), "+2");
    }

    #[test]
    fn absent_and_unreadable_cells() {
        assert_eq!(text(&cell(&Read::Absent)), "-");
        let line = cell(&Read::Unreadable);
        assert_eq!(text(&line), "?");
        assert_eq!(fg(&line.spans[0]), Some(Color::Magenta));
    }

    fn project(source: Read<Probed>) -> Project {
        Project {
            name: "p".into(),
            pinned: false,
            source,
        }
    }

    #[test]
    fn a_clean_up_to_date_or_absent_checkout_has_no_mark() {
        assert!(source_mark(&project(probed(|_| {}))).is_empty());
        assert!(source_mark(&project(Read::Absent)).is_empty());
    }

    #[test]
    fn a_dirty_checkout_has_a_space_and_its_cell() {
        let mark = source_mark(&project(probed(|r| r.dirty = 2)));
        let rendered: String = mark.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(rendered, " 2 files");
    }

    #[test]
    fn an_unreadable_checkout_is_a_magenta_question_mark() {
        let mark = source_mark(&project(Read::Unreadable));
        assert_eq!(mark[0].content, " ");
        assert_eq!(mark[1].content, "?");
        assert_eq!(fg(&mark[1]), Some(Color::Magenta));
    }

    #[test]
    fn a_project_label_marks_only_pinned_repositories() {
        let mut p = project(Read::Absent);
        assert_eq!(text(&project_label(&p)), "p");
        p.pinned = true;
        assert_eq!(text(&project_label(&p)), format!("{PIN}p"));
    }

    #[test]
    fn the_env_title_is_capitalised() {
        let env = Environment {
            name: "ALPHA".into(),
            state: super::super::collect::EnvState::Unreadable,
        };
        assert_eq!(env_title(&env), "Alpha");
    }

    #[test]
    fn the_branch_label_names_the_following_branch() {
        let following = |branch: Option<&str>, others| Following {
            branch: branch.map(Into::into),
            others,
        };
        assert_eq!(
            branch_label(Some(&following(Some("feature/x"), 2))),
            "feature/x+2"
        );
        assert_eq!(
            branch_label(Some(&following(Some("feature/x"), 0))),
            "feature/x"
        );
        assert_eq!(branch_label(Some(&following(None, 0))), "—");
        assert_eq!(branch_label(None), "?");
    }

    #[test]
    fn a_running_refresh_reserves_the_footer_spinner_slot() {
        let poll = Poll {
            begun: true,
            next: Duration::ZERO,
            running_since: Some(Duration::from_secs(10)),
            finished_at: Duration::ZERO,
        };
        assert_eq!(
            refresh_status(&poll, Duration::from_millis(10_250)),
            Line::default()
        );
    }

    #[test]
    fn a_finished_refresh_counts_down_to_the_next_poll() {
        let poll = Poll {
            begun: true,
            next: Duration::ZERO,
            running_since: None,
            finished_at: Duration::from_secs(100),
        };
        assert_eq!(
            text(&refresh_status(&poll, Duration::from_secs(112))),
            "18s"
        );
        assert_eq!(text(&refresh_status(&poll, Duration::from_secs(140))), "0s");
    }

    #[test]
    fn the_first_tick_starts_a_refresh_and_the_schedule_runs_every_poll_from_it() {
        let secs = Duration::from_secs;
        let mut poll = Poll::new();
        assert!(poll.due(secs(5), false), "the first tick starts");
        assert!(!poll.due(secs(6), false));
        assert!(!poll.due(secs(34), false));
        assert!(poll.due(secs(35), false), "30 s after the first tick");
        assert!(!poll.due(secs(36), false));
        assert!(poll.due(secs(65), false), "60 s after the first tick");
    }

    #[test]
    fn a_poll_never_starts_while_a_refresh_runs_and_the_next_tick_after_it_does() {
        let secs = Duration::from_secs;
        let mut poll = Poll::new();
        assert!(poll.due(secs(0), false));
        assert!(!poll.due(secs(30), true), "a refresh runs");
        assert!(!poll.due(secs(31), true));
        assert!(poll.due(secs(32), false), "due, and none runs now");
        assert!(!poll.due(secs(33), false), "the schedule moved past it");
        assert!(!poll.due(secs(59), false));
        assert!(poll.due(secs(60), false), "anchored at the start");
    }

    #[test]
    fn a_started_refresh_shows_running_and_a_finished_one_stamps_its_end() {
        let mut poll = Poll::new();
        poll.started(Duration::from_secs(3));
        assert_eq!(poll.running_since, Some(Duration::from_secs(3)));
        poll.finished(Duration::from_secs(9));
        assert_eq!(poll.running_since, None);
        assert_eq!(poll.finished_at, Duration::from_secs(9));
    }
}
