//! The repository detail both detail screens show below their header: the read of one checkout's branch, upstream,
//! changed paths, and commit graph, and the drawing of it.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ratatui_core::buffer::Buffer;
use ratatui_core::layout::{Alignment, Constraint, Layout, Rect};
use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_core::widgets::StatefulWidget;
use ratatui_widgets::paragraph::Paragraph;
use ratatui_widgets::table::{Cell, Row, Table, TableState};

use super::collect::{
    self, EnvState, Environment, Read, TargetFailure, TmuxSetup, TmuxState, cause, environment,
};
use super::history::{self, Cause, Failure, HistoryScreen, capture};
use super::keys::ActionId;
use super::terminal::{Key, KeyCode, Modifiers};
use super::text::safe;
use super::work::{Done, Outcome, Work, WorkKind, WorkerPorts};
use super::workspace::{Poll, branch_label, cell, env_title, refresh_status};
use super::{Screen, ScreenKind, Session, Transition, next_screen_id};
use crate::config_model::Workspace;
use crate::git::{self, GitFailure};
use crate::locations;
use crate::status::{Probed, against_main};
use crate::targets;
use crate::trace::roots;

/// The changed paths the detail lists before it counts the rest.
pub(crate) const MODIFIED_SHOWN: usize = 15;
/// The commits of the graph drawn from `HEAD`.
pub(crate) const HEAD_GRAPH: usize = 30;

/// Detail of a repository in the workspace table, using the launch configuration.
pub(crate) struct StandaloneDetail {
    id: u64,
    name: String,
    target: TableTarget,
    launch: Arc<Workspace>,
    detail: Option<RepoDetail>,
    scroll: usize,
    page: usize,
    poll: Poll,
}

#[derive(Clone, Copy)]
pub(crate) enum TableTarget {
    Root,
    Implicit,
    Standalone,
}

impl StandaloneDetail {
    pub(crate) fn for_target(name: String, launch: Arc<Workspace>, target: TableTarget) -> Self {
        Self {
            id: next_screen_id(),
            name,
            target,
            launch,
            detail: None,
            scroll: 0,
            page: 1,
            poll: Poll::new(),
        }
    }

    fn refresh(&mut self, now: Duration, work: &mut Work<'_, '_>) {
        self.poll.started(now);
        let name = self.name.clone();
        let launch = Arc::clone(&self.launch);
        let kind = self.target;
        work.start(
            self.id,
            WorkKind::Refresh,
            roots::REFRESH_STANDALONE,
            move |ports, _| {
                let targets = collect::table_targets(ports.files, &launch);
                let standalone_start = targets
                    .len()
                    .saturating_sub(launch.config.standalone_repositories.len());
                let target = targets.into_iter().enumerate().find_map(|(index, target)| {
                    let matches_kind = match kind {
                        TableTarget::Root => index == 0,
                        TableTarget::Implicit => index > 0 && index < standalone_start,
                        TableTarget::Standalone => index >= standalone_start,
                    };
                    (matches_kind && target.0 == name).then_some(target)
                });
                Outcome::Standalone(target.map(|(_, path, main)| {
                    read_detail(ports, &name, &path, &main, GraphFrom::Head)
                }))
            },
        );
    }

    fn max_scroll(&self) -> usize {
        self.detail
            .as_ref()
            .map_or(0, |d| d.graph.len().saturating_sub(self.page))
    }
}

fn standalone_takes(key: Key) -> bool {
    let plain = key.modifiers == Modifiers::default();
    let ctrl = key.modifiers
        == (Modifiers {
            ctrl: true,
            ..Modifiers::default()
        });
    (plain
        && matches!(
            key.code,
            KeyCode::Up
                | KeyCode::Down
                | KeyCode::PageUp
                | KeyCode::PageDown
                | KeyCode::Home
                | KeyCode::End
                | KeyCode::Left
                | KeyCode::Right
                | KeyCode::Tab
                | KeyCode::BackTab
        ))
        || (ctrl && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown))
}

impl Screen for StandaloneDetail {
    fn id(&self) -> u64 {
        self.id
    }
    fn kind(&self) -> ScreenKind {
        ScreenKind::Standalone
    }

    fn render(&mut self, frame: &mut Frame<'_>, session: &Session<'_>) {
        let [header, title, body, _footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        frame.render_widget(
            Paragraph::new(styled(
                &session.title,
                Style::new().add_modifier(Modifier::BOLD),
            )),
            header,
        );
        if let Some(detail) = &self.detail {
            let line = Line::from(vec![
                Span::raw("  "),
                styled(&self.name, Style::new().add_modifier(Modifier::BOLD)),
                Span::raw("  "),
                plain(detail.branch.as_deref().unwrap_or("detached")),
                Span::raw("  "),
                styled(
                    &format!("→ {}", detail.upstream.as_deref().unwrap_or("no upstream")),
                    Style::new().add_modifier(Modifier::DIM),
                ),
            ]);
            frame.render_widget(Paragraph::new(line), title);
        }
        let status = refresh_status(&self.poll, session.clock.monotonic());
        let width = u16::try_from(status.width())
            .unwrap_or(u16::MAX)
            .min(title.width);
        let status_area = Rect::new(
            title.right().saturating_sub(width),
            title.y,
            width,
            title.height,
        );
        frame.render_widget(Paragraph::new(status), status_area);
        self.page = self.detail.as_ref().map_or(1, |d| {
            usize::from(body.height)
                .saturating_sub(info(d).len())
                .max(1)
        });
        draw(frame, body, self.detail.as_ref(), &mut self.scroll);
    }

    fn on_action(
        &mut self,
        action: ActionId,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition {
        match action.0 {
            "standalone.refresh" => self.refresh(session.clock.monotonic(), work),
            "standalone.open_log" => {
                return Transition::Push(Box::new(HistoryScreen::new(next_screen_id(), session)));
            }
            "standalone.back" => return Transition::Pop,
            _ => {}
        }
        Transition::Stay
    }

    fn on_key(
        &mut self,
        key: Key,
        _: &mut Session<'_>,
        _: &mut Work<'_, '_>,
    ) -> Option<Transition> {
        if !standalone_takes(key) {
            return None;
        }
        if !key.modifiers.ctrl {
            self.scroll = match key.code {
                KeyCode::Up => self.scroll.saturating_sub(1),
                KeyCode::Down => self.scroll.saturating_add(1).min(self.max_scroll()),
                KeyCode::PageUp => self.scroll.saturating_sub(self.page),
                KeyCode::PageDown => self.scroll.saturating_add(self.page).min(self.max_scroll()),
                KeyCode::Home => 0,
                KeyCode::End => self.max_scroll(),
                _ => self.scroll,
            };
        }
        Some(Transition::Stay)
    }
    fn takes(&self, key: Key) -> bool {
        standalone_takes(key)
    }
    fn handles(&self, action: ActionId) -> bool {
        matches!(
            action.0,
            "standalone.refresh" | "standalone.open_log" | "standalone.back"
        )
    }
    fn on_done(
        &mut self,
        done: Done,
        session: &mut Session<'_>,
        _: &mut Work<'_, '_>,
    ) -> Transition {
        if let Outcome::Standalone(read) = done.outcome {
            match read {
                Some(Ok(detail)) => {
                    self.detail = Some(detail);
                    self.scroll = self.scroll.min(self.max_scroll());
                }
                Some(Err(cause)) => history::capture(
                    session,
                    Failure {
                        location: format!("StandaloneDetailScreen({}).refresh", self.name),
                        repository: Some(self.name.clone()),
                        cause,
                        title: "git error",
                    },
                ),
                None => {}
            }
            self.poll.finished(session.clock.monotonic());
        }
        Transition::Stay
    }
    fn on_tick(
        &mut self,
        now: Duration,
        _: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition {
        if self.poll.due(now, work.running(self.id, WorkKind::Refresh)) {
            self.refresh(now, work);
        }
        Transition::Stay
    }
    fn own_footer(&self) -> Vec<(Key, String, &'static str)> {
        Vec::new()
    }
}

/// What the repository detail shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoDetail {
    pub name: String,
    pub branch: Option<String>,
    pub upstream: Option<String>,
    /// The commits ahead of and behind the upstream; `None` when git did not count them.
    pub tracking: Option<(u64, u64)>,
    pub main_branch: String,
    /// The commits ahead of and behind `origin/<main_branch>`.
    pub ahead: u64,
    pub behind: u64,
    /// The changed paths.
    pub paths: Vec<String>,
    /// The lines of the commit graph.
    pub graph: Vec<String>,
}

/// The revision the commit graph is drawn from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GraphFrom {
    /// The commits `HEAD` holds beyond `origin/<main_branch>`, with the boundary commit.
    BeyondMain,
    /// The last commits of `HEAD`.
    Head,
}

impl RepoDetail {
    /// The read of a location that does not exist or is no repository: no branch, upstream, path, or graph line.
    pub(crate) fn empty(name: &str, main_branch: &str) -> Self {
        Self {
            name: name.to_owned(),
            branch: None,
            upstream: None,
            tracking: None,
            main_branch: main_branch.to_owned(),
            ahead: 0,
            behind: 0,
            paths: Vec::new(),
            graph: Vec::new(),
        }
    }
}

/// The detail of the checkout at `path`, under one `git status` operation span of `name`.
///
/// A location absent or no repository is [`RepoDetail::empty`], with nothing run. Once `cancelled` is true no
/// further git call starts, and what has been read is returned: the caller drops it.
pub(crate) fn read_detail(
    ports: &WorkerPorts<'_>,
    name: &str,
    path: &Path,
    main_branch: &str,
    from: GraphFrom,
) -> Result<RepoDetail, Cause> {
    let mut detail = RepoDetail::empty(name, main_branch);
    if targets::absence(ports.files, path).is_some() {
        return Ok(detail);
    }
    let mut span = ports
        .tracer
        .operation(git::STATUS_SPAN, &[(git::REPO_ATTRIBUTE, name)]);
    let read = read_into(&mut detail, ports, path, from);
    if matches!(read, Err(GitFailure::Repo(_))) {
        span.failed(git::REPO_ERROR_TYPE);
    }
    read.map(|()| detail).map_err(cause)
}

fn read_into(
    detail: &mut RepoDetail,
    ports: &WorkerPorts<'_>,
    path: &Path,
    from: GraphFrom,
) -> Result<(), GitFailure> {
    if (ports.cancelled)() {
        return Ok(());
    }
    let status = locations::status(ports.programs, path, &detail.name)?;
    detail.branch = status.branch;
    detail.upstream = status.upstream;
    detail.tracking = status.tracking;
    detail.paths = status.paths;

    if (ports.cancelled)() {
        return Ok(());
    }
    let (behind, ahead) = against_main(
        ports.programs,
        &detail.name,
        path,
        &detail.main_branch,
        status.unborn,
    )?;
    detail.behind = behind;
    detail.ahead = ahead;

    if (ports.cancelled)() {
        return Ok(());
    }
    detail.graph = read_graph(ports, &detail.name, path, &detail.main_branch, from)?;
    Ok(())
}

fn read_graph(
    ports: &WorkerPorts<'_>,
    name: &str,
    path: &Path,
    main_branch: &str,
    from: GraphFrom,
) -> Result<Vec<String>, GitFailure> {
    if from == GraphFrom::BeyondMain && !main_branch.is_empty() {
        let main_ref = format!("origin/{main_branch}");
        let range = format!("{main_ref}..HEAD");
        match git::graph(ports.programs, path, name, &range, true, None)? {
            Ok(lines) => return Ok(lines),
            Err(error) => {
                let present = git::quiet_verified(
                    ports.programs,
                    ports.tracer,
                    name,
                    path,
                    main_ref.as_ref(),
                )?;
                if present.is_some() {
                    return Err(GitFailure::Repo(error));
                }
            }
        }
    }
    // A graph that cannot be read, as of a branch with no commit yet, is no lines.
    Ok(
        git::graph(ports.programs, path, name, "HEAD", false, Some(HEAD_GRAPH))?
            .unwrap_or_default(),
    )
}

const UPSTREAM_PENDING: Color = Color::Indexed(208);
const HASH: Color = Color::Yellow;

fn plain(text: &str) -> Span<'static> {
    Span::raw(one_line(text))
}

fn styled(text: &str, style: Style) -> Span<'static> {
    Span::styled(one_line(text), style)
}

/// `text` as one drawn line: through `safe`, with the line feed it keeps escaped too.
fn one_line(text: &str) -> String {
    safe(text).replace('\n', "^J")
}

/// The lines of the info block, top to bottom.
fn info(detail: &RepoDetail) -> Vec<Line<'static>> {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let mut lines = vec![
        Line::from(styled(&detail.name, bold)),
        Line::from(vec![
            Span::raw("Branch:   "),
            plain(detail.branch.as_deref().unwrap_or("—")),
        ]),
    ];
    lines.push(match (&detail.upstream, detail.tracking) {
        (None, _) => Line::from(vec![Span::raw("Upstream: "), styled("none", dim)]),
        (Some(upstream), None) => Line::from(vec![
            Span::raw("Upstream: "),
            styled(
                &format!("{upstream} configured, not yet pushed/fetched"),
                Style::new().fg(UPSTREAM_PENDING),
            ),
        ]),
        (Some(upstream), Some((ahead, behind))) => Line::from(plain(&format!(
            "Upstream: tracking {upstream} — ahead {ahead}, behind {behind}"
        ))),
    });
    if !detail.main_branch.is_empty() {
        lines.push(Line::from(vec![
            styled(&format!("vs origin/{}:", detail.main_branch), dim),
            Span::raw(format!(" ahead {}, behind {}", detail.ahead, detail.behind)),
        ]));
    }
    if !detail.paths.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(styled(
            &format!("Modified ({}):", detail.paths.len()),
            bold,
        )));
        for path in detail.paths.iter().take(MODIFIED_SHOWN) {
            lines.push(Line::from(plain(&format!("  {path}"))));
        }
        if detail.paths.len() > MODIFIED_SHOWN {
            lines.push(Line::from(Span::raw(format!(
                "  ... and {} more",
                detail.paths.len() - MODIFIED_SHOWN
            ))));
        }
    }
    lines
}

/// One graph line, each run of 7 to 40 characters of `[0-9a-f]` between word boundaries yellow.
fn graph_line(line: &str) -> Line<'static> {
    let text = one_line(line);
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut spans = Vec::new();
    let mut plain_from = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        if !is_word(c) {
            continue;
        }
        let mut end = start + c.len_utf8();
        while let Some(&(at, next)) = chars.peek() {
            if !is_word(next) {
                break;
            }
            end = at + next.len_utf8();
            chars.next();
        }
        let word = &text[start..end];
        let hash = (7..=40).contains(&word.len())
            && word.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if hash {
            if plain_from < start {
                spans.push(Span::raw(text[plain_from..start].to_owned()));
            }
            spans.push(Span::styled(word.to_owned(), Style::new().fg(HASH)));
            plain_from = end;
        }
    }
    if plain_from < text.len() {
        spans.push(Span::raw(text[plain_from..].to_owned()));
    }
    Line::from(spans)
}

/// Draws the repository detail of `detail` at `area`: the info block sized to its content, then the commit graph
/// in the height that remains, from line `*scroll`. `*scroll` is clamped so the graph's last line stays in view
/// with no blank row past it, and written back clamped. Before the first accepted load (`None`) the body is
/// empty and `*scroll` is left as it is.
pub(crate) fn draw(
    frame: &mut Frame<'_>,
    area: Rect,
    detail: Option<&RepoDetail>,
    scroll: &mut usize,
) {
    let Some(detail) = detail else {
        return;
    };
    let info = info(detail);
    let info_height = u16::try_from(info.len()).unwrap_or(u16::MAX);
    let [info_area, graph_area] =
        Layout::vertical([Constraint::Length(info_height), Constraint::Min(0)]).areas(area);
    frame.render_widget(Paragraph::new(info), info_area);

    if detail.graph.is_empty() {
        let message = if detail.main_branch.is_empty() {
            "No commit history.".to_owned()
        } else {
            format!("No commits beyond origin/{}.", detail.main_branch)
        };
        let dim = Style::new().add_modifier(Modifier::DIM);
        *scroll = 0;
        frame.render_widget(
            Paragraph::new(Line::from(styled(&message, dim))),
            graph_area,
        );
        return;
    }
    *scroll = (*scroll).min(
        detail
            .graph
            .len()
            .saturating_sub(usize::from(graph_area.height)),
    );
    let shown: Vec<Line<'static>> = detail
        .graph
        .iter()
        .skip(*scroll)
        .take(usize::from(graph_area.height))
        .map(|line| graph_line(line))
        .collect();
    frame.render_widget(Paragraph::new(shown), graph_area);
}

/// The gap between the worktree table's columns.
const COLUMN_GAP: usize = 2;
const HEADINGS: [&str; 3] = ["Repo", "Branch", "Status"];

/// Which pane the movement keys of the worktree detail move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    Table,
    Graph,
}

/// The detail of one environment: its worktrees as a table, and the detail of the one under the cursor.
///
/// Every read uses `launch` and `tmux`: the screen never reloads the configuration or the tmux declarations.
pub(crate) struct WorktreeDetail {
    id: u64,
    env: String,
    launch: Arc<Workspace>,
    tmux: Option<TmuxSetup>,
    /// One per launch project entry, in project order.
    rows: Vec<(String, Read<Probed>)>,
    /// `None` before the first accepted refresh.
    header: Option<Environment>,
    /// The repository the detail is of.
    focused: Option<String>,
    cursor: usize,
    pane: Pane,
    detail: Option<RepoDetail>,
    /// The first graph line shown, kept across loads and clamped to the graph.
    scroll: usize,
    poll: Poll,
    /// What the last draw measured: the table's columns scrolled off to the left, its width and visible rows, the
    /// first row shown, and the graph's height.
    table_scroll: usize,
    table_view: usize,
    table_page: usize,
    table_offset: usize,
    graph_page: usize,
}

fn plain_key(code: KeyCode) -> Key {
    Key {
        code,
        modifiers: Modifiers::default(),
    }
}

fn ctrl_key(code: KeyCode) -> Key {
    Key {
        code,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
    }
}

/// The keys `on_key` takes in `pane`: the one list `takes` answers from.
fn taken(pane: Pane, key: Key) -> bool {
    let both = [plain_key(KeyCode::Tab), plain_key(KeyCode::BackTab)];
    let vertical = [
        plain_key(KeyCode::Up),
        plain_key(KeyCode::Down),
        plain_key(KeyCode::PageUp),
        plain_key(KeyCode::PageDown),
        plain_key(KeyCode::Home),
        plain_key(KeyCode::End),
    ];
    let sideways = [plain_key(KeyCode::Left), plain_key(KeyCode::Right)];
    both.contains(&key)
        || vertical.contains(&key)
        || sideways.contains(&key)
        || match pane {
            Pane::Table => [
                ctrl_key(KeyCode::Home),
                ctrl_key(KeyCode::End),
                plain_key(KeyCode::Enter),
            ]
            .contains(&key),
            Pane::Graph => [ctrl_key(KeyCode::PageUp), ctrl_key(KeyCode::PageDown)].contains(&key),
        }
}

impl WorktreeDetail {
    pub(crate) fn new(
        id: u64,
        env: &str,
        repo: &str,
        launch: Arc<Workspace>,
        tmux: Option<TmuxSetup>,
    ) -> Self {
        Self {
            id,
            env: env.to_owned(),
            launch,
            tmux,
            rows: Vec::new(),
            header: None,
            focused: Some(repo.to_owned()),
            cursor: 0,
            pane: Pane::Table,
            detail: None,
            scroll: 0,
            poll: Poll::new(),
            table_scroll: 0,
            table_view: 0,
            table_page: 1,
            table_offset: 0,
            graph_page: 1,
        }
    }

    /// Starts a refresh, superseding one that runs.
    fn start_refresh(&mut self, work: &mut Work<'_, '_>, now: Duration) {
        let launch = Arc::clone(&self.launch);
        let tmux = self.tmux.clone();
        let env = self.env.clone();
        work.start(
            self.id,
            WorkKind::Refresh,
            roots::REFRESH_WORKTREE,
            move |ports, _| {
                let (state, tmux, failures) = environment(ports, &launch, &env, tmux.as_ref());
                Outcome::Environment(state, tmux, failures)
            },
        );
        self.poll.started(now);
    }

    /// Starts the detail load of the focused repository, superseding one that runs.
    fn load_detail(&mut self, work: &mut Work<'_, '_>) {
        let Some(repo) = self.focused.clone() else {
            return;
        };
        let path = self.launch.root.join(&self.env).join(&repo);
        let main_branch = self
            .launch
            .config
            .project_repositories
            .iter()
            .find(|entry| entry.common.name == repo)
            .map(|entry| entry.common.main_branch.clone())
            .unwrap_or_default();
        work.start(
            self.id,
            WorkKind::Detail,
            roots::LOAD_REPO_DETAIL,
            move |ports, _| {
                let read = read_detail(ports, &repo, &path, &main_branch, GraphFrom::BeyondMain);
                Outcome::RepoDetail { repo, read }
            },
        );
    }

    fn refreshed(
        &mut self,
        (state, tmux, failures): (EnvState, Option<TmuxState>, Vec<TargetFailure>),
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) {
        for failure in failures {
            capture(
                session,
                Failure {
                    location: format!(
                        "WorktreeDetailScreen({}).refresh({})",
                        self.env, failure.target
                    ),
                    repository: failure.repository,
                    title: failure.cause.title(),
                    cause: failure.cause,
                },
            );
        }
        let load = match &state {
            EnvState::Read { cells, .. } => self.read_rows(cells),
            EnvState::Unreadable => false,
        };
        self.header = Some(Environment {
            name: self.env.clone(),
            state,
            tmux,
        });
        self.poll.finished(session.clock.monotonic());
        if load {
            self.load_detail(work);
        }
    }

    /// Takes the rows of `cells`; whether a detail load follows.
    fn read_rows(&mut self, cells: &[Read<Probed>]) -> bool {
        let rows: Vec<(String, Read<Probed>)> = self
            .launch
            .config
            .project_repositories
            .iter()
            .map(|entry| entry.common.name.clone())
            .zip(cells.iter().cloned())
            .collect();
        let changed = rows
            .iter()
            .map(|(name, _)| name)
            .ne(self.rows.iter().map(|(name, _)| name));
        self.rows = rows;
        let named = self
            .focused
            .as_ref()
            .filter(|focused| self.rows.iter().any(|(name, _)| name == *focused))
            .cloned();
        self.focused = named.or_else(|| self.rows.first().map(|(name, _)| name.clone()));
        if changed && let Some(focused) = &self.focused {
            self.cursor = self
                .rows
                .iter()
                .position(|(name, _)| name == focused)
                .unwrap_or(0);
        }
        self.focused.is_some()
    }

    /// Moves the cursor to row `to`, clamped; a move to another row loads that row's detail.
    fn move_to(&mut self, to: usize, work: &mut Work<'_, '_>) {
        let Some(last) = self.rows.len().checked_sub(1) else {
            return;
        };
        let to = to.min(last);
        if to == self.cursor {
            return;
        }
        self.cursor = to;
        self.focused = Some(self.rows[to].0.clone());
        self.load_detail(work);
    }

    fn scroll_table_to(&mut self, to: usize) {
        self.table_scroll = to.min(self.max_table_scroll());
    }

    fn scroll_graph_to(&mut self, to: usize) {
        self.scroll = to.min(self.max_graph_scroll());
    }

    fn table_width(&self) -> usize {
        self.widths().iter().map(|w| usize::from(*w)).sum::<usize>() + COLUMN_GAP * 2
    }

    fn max_table_scroll(&self) -> usize {
        self.table_width().saturating_sub(self.table_view)
    }

    fn max_graph_scroll(&self) -> usize {
        self.detail
            .as_ref()
            .map_or(0, |detail| detail.graph.len())
            .saturating_sub(self.graph_page)
    }

    fn texts(repo: &str, read: &Read<Probed>) -> [Line<'static>; 3] {
        let branch = match read {
            Read::Ok(probed) => Line::from(
                probed
                    .row
                    .branch
                    .as_deref()
                    .map_or_else(|| "—".to_owned(), one_line),
            ),
            Read::Absent => Line::from("—"),
            Read::Unreadable => Line::from(Span::styled("?", Style::new().fg(Color::Magenta))),
        };
        [Line::from(one_line(repo)), branch, cell(read)]
    }

    fn widths(&self) -> [u16; 3] {
        let mut widths = HEADINGS.map(|heading| heading.chars().count());
        for (repo, read) in &self.rows {
            for (width, line) in widths.iter_mut().zip(Self::texts(repo, read)) {
                *width = (*width).max(line.width());
            }
        }
        widths.map(|width| u16::try_from(width).unwrap_or(u16::MAX))
    }

    /// Draws the table at `area`: the whole table into a buffer of its own width, then the part from the scroll on
    /// into the frame.
    fn draw_table(&mut self, frame: &mut Frame<'_>, area: Rect) {
        self.table_page = usize::from(area.height).saturating_sub(1).max(1);
        self.table_view = usize::from(area.width);
        self.table_scroll = self.table_scroll.min(self.max_table_scroll());
        if self.cursor < self.table_offset {
            self.table_offset = self.cursor;
        } else if self.cursor >= self.table_offset + self.table_page {
            self.table_offset = self.cursor + 1 - self.table_page;
        }
        let widths = self.widths();
        let heading =
            Row::new(HEADINGS.map(Cell::from)).style(Style::new().add_modifier(Modifier::BOLD));
        let body: Vec<Row<'static>> = self
            .rows
            .iter()
            .map(|(repo, read)| Row::new(Self::texts(repo, read).map(Cell::from)))
            .collect();
        let widget = Table::new(body, widths.map(Constraint::Length))
            .header(heading)
            .column_spacing(COLUMN_GAP as u16)
            .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED));
        let mut state = TableState::default().with_offset(self.table_offset);
        if !self.rows.is_empty() {
            state.select(Some(self.cursor));
        }
        let whole = Rect::new(
            0,
            0,
            u16::try_from(self.table_width()).unwrap_or(u16::MAX),
            area.height,
        );
        let mut buffer = Buffer::empty(whole);
        StatefulWidget::render(widget, whole, &mut buffer, &mut state);
        let target = frame.buffer_mut();
        for y in 0..area.height {
            for x in 0..area.width {
                let Ok(from) = u16::try_from(usize::from(x) + self.table_scroll) else {
                    break;
                };
                if from >= whole.width {
                    break;
                }
                let mut shown = buffer[(from, y)].clone();
                // A wide glyph cut by the left edge leaves its trailing half: blank it.
                if x == 0
                    && self.table_scroll > 0
                    && Line::from(buffer[(from - 1, y)].symbol()).width() > 1
                {
                    shown.set_symbol(" ");
                }
                if x + 1 == area.width && Line::from(shown.symbol()).width() > 1 {
                    shown.set_symbol(" ");
                }
                target[(area.x + x, area.y + y)] = shown;
            }
        }
    }

    /// The title bar's left side: empty before the first refresh ends.
    fn title(&self) -> Line<'static> {
        let Some(header) = &self.header else {
            return Line::default();
        };
        let label = match &header.state {
            EnvState::Unreadable => branch_label(None),
            EnvState::Read { following, .. } if following.branch.is_none() => {
                "disconnected".to_owned()
            }
            EnvState::Read { following, .. } => branch_label(Some(following)),
        };
        Line::from(vec![
            Span::raw("  "),
            Span::styled(
                env_title(header, true),
                Style::new().add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::raw(label),
        ])
    }
}

impl Screen for WorktreeDetail {
    fn id(&self) -> u64 {
        self.id
    }

    fn kind(&self) -> ScreenKind {
        ScreenKind::Worktree
    }

    fn render(&mut self, frame: &mut Frame<'_>, session: &Session<'_>) {
        let [header, bar, table, detail, _footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Percentage(50),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas::<5>(frame.area());
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                safe(&session.title).into_owned(),
                Style::new().add_modifier(Modifier::BOLD),
            ))),
            header,
        );
        frame.render_widget(Paragraph::new(self.title()), bar);
        frame.render_widget(
            Paragraph::new(refresh_status(&self.poll, session.clock.monotonic()))
                .alignment(Alignment::Right),
            bar,
        );
        self.draw_table(frame, table);
        let info_height = self.detail.as_ref().map_or(0, |detail| info(detail).len());
        self.graph_page = usize::from(detail.height)
            .saturating_sub(info_height)
            .max(1);
        draw(frame, detail, self.detail.as_ref(), &mut self.scroll);
    }

    fn on_action(
        &mut self,
        action: ActionId,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition {
        match action.0 {
            "worktree.refresh" => self.start_refresh(work, session.clock.monotonic()),
            "worktree.open_log" => {
                return Transition::Push(Box::new(HistoryScreen::new(next_screen_id(), session)));
            }
            "worktree.back" => return Transition::Pop,
            "worktree.cursor_down" => self.move_to(self.cursor + 1, work),
            "worktree.cursor_up" => self.move_to(self.cursor.saturating_sub(1), work),
            "worktree.cursor_left" => self.scroll_table_to(self.table_scroll.saturating_sub(1)),
            "worktree.cursor_right" => self.scroll_table_to(self.table_scroll + 1),
            _ => {}
        }
        Transition::Stay
    }

    fn on_key(
        &mut self,
        key: Key,
        _: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Option<Transition> {
        if !taken(self.pane, key) {
            return None;
        }
        let ctrl = key.modifiers.ctrl;
        match (self.pane, ctrl, key.code) {
            (_, false, KeyCode::Tab | KeyCode::BackTab) => {
                self.pane = match self.pane {
                    Pane::Table => Pane::Graph,
                    Pane::Graph => Pane::Table,
                };
            }
            (Pane::Table, false, KeyCode::Up) => {
                self.move_to(self.cursor.saturating_sub(1), work);
            }
            (Pane::Table, false, KeyCode::Down) => self.move_to(self.cursor + 1, work),
            (Pane::Table, false, KeyCode::PageUp) => {
                self.move_to(self.cursor.saturating_sub(self.table_page), work);
            }
            (Pane::Table, false, KeyCode::PageDown) => {
                self.move_to(self.cursor + self.table_page, work);
            }
            (Pane::Table, true, KeyCode::Home) => self.move_to(0, work),
            (Pane::Table, true, KeyCode::End) => {
                self.move_to(self.rows.len().saturating_sub(1), work);
            }
            (Pane::Table, false, KeyCode::Left) => {
                self.scroll_table_to(self.table_scroll.saturating_sub(1));
            }
            (Pane::Table, false, KeyCode::Right) => self.scroll_table_to(self.table_scroll + 1),
            (Pane::Table, false, KeyCode::Home) => self.scroll_table_to(0),
            (Pane::Table, false, KeyCode::End) => self.scroll_table_to(usize::MAX),
            (Pane::Graph, false, KeyCode::Up) => {
                self.scroll_graph_to(self.scroll.saturating_sub(1));
            }
            (Pane::Graph, false, KeyCode::Down) => self.scroll_graph_to(self.scroll + 1),
            (Pane::Graph, false, KeyCode::PageUp) => {
                self.scroll_graph_to(self.scroll.saturating_sub(self.graph_page));
            }
            (Pane::Graph, false, KeyCode::PageDown) => {
                self.scroll_graph_to(self.scroll + self.graph_page);
            }
            (Pane::Graph, false, KeyCode::Home) => self.scroll_graph_to(0),
            (Pane::Graph, false, KeyCode::End) => self.scroll_graph_to(usize::MAX),
            _ => {}
        }
        Some(Transition::Stay)
    }

    fn takes(&self, key: Key) -> bool {
        taken(self.pane, key)
    }

    fn handles(&self, action: ActionId) -> bool {
        [
            "worktree.refresh",
            "worktree.open_log",
            "worktree.back",
            "worktree.cursor_down",
            "worktree.cursor_up",
            "worktree.cursor_left",
            "worktree.cursor_right",
        ]
        .contains(&action.0)
    }

    fn on_done(
        &mut self,
        done: Done,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition {
        match done.outcome {
            Outcome::Environment(state, tmux, failures) => {
                self.refreshed((state, tmux, failures), session, work);
            }
            Outcome::RepoDetail {
                read: Ok(detail), ..
            } => self.detail = Some(detail),
            Outcome::RepoDetail {
                repo,
                read: Err(cause),
            } => capture(
                session,
                Failure {
                    location: format!(
                        "WorktreeDetailScreen({}).load_repo_detail({repo})",
                        self.env
                    ),
                    repository: Some(repo),
                    cause,
                    title: "git error",
                },
            ),
            other => other.dropped(session),
        }
        Transition::Stay
    }

    fn on_tick(
        &mut self,
        now: Duration,
        _: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition {
        let running = work.running(self.id, WorkKind::Refresh);
        if self.poll.due(now, running) {
            self.start_refresh(work, now);
        }
        Transition::Stay
    }

    fn own_footer(&self) -> Vec<(Key, String, &'static str)> {
        Vec::new()
    }
}

#[cfg(test)]
mod worktree_tests;

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use ratatui_core::backend::TestBackend;
    use ratatui_core::terminal::Terminal;

    use super::*;
    use crate::dashboard::workspace::POLL;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::ProcessEnv;
    use crate::programs::{Call, Exit, Finished, RunPrograms};
    use crate::services::host::MemoryHost;
    use crate::trace::NoTrace;

    #[test]
    fn a_standalone_graph_taller_than_the_screen_leaves_the_footer_row_empty() {
        use crate::config_load;
        use crate::dashboard::history::History;
        use crate::dashboard::{Clock, Notices};
        use time::UtcOffset;

        let files = MemoryFiles::default().with("/ws/.winter/config.toml", b"");
        let launch = config_load::load(&files, Path::new("/ws")).unwrap();
        let host = MemoryHost::default();
        let session = Session {
            init: Default::default(),
            title: "Dashboard".into(),
            launch: launch.clone(),
            history: History::default(),
            notices: Notices::default(),
            clock: Clock::new(&host, UtcOffset::UTC),
        };
        let mut screen =
            StandaloneDetail::for_target("product".into(), Arc::new(launch), TableTarget::Implicit);
        screen.detail = Some(numbered(40));
        let mut terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).expect("a terminal");

        terminal
            .draw(|frame| screen.render(frame, &session))
            .expect("a draw");

        let buffer = terminal.backend().buffer();
        assert!(row(buffer, HEIGHT - 2).starts_with("line "));
        assert_eq!(row(buffer, HEIGHT - 1), "");
    }

    #[test]
    fn standalone_manual_refresh_before_first_tick_is_not_superseded() {
        use crate::config_load;
        use crate::dashboard::history::History;
        use crate::dashboard::work::SharedPorts;
        use crate::dashboard::{Clock, Notices};
        use crate::services::host::ProviderHost;
        use std::sync::mpsc;
        use std::thread;
        use time::UtcOffset;

        let files = MemoryFiles::default()
            .with("/ws/.winter/config.toml", b"")
            .with("/ws/product/.git", b"gitdir: /elsewhere\n");
        let launch = config_load::load(&files, Path::new("/ws")).unwrap();
        let host = MemoryHost::default();
        let env = ProcessEnv::from_vars([]);
        let stop = AtomicBool::new(false);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let programs = Script::new(move |args| {
            if args[0] == "status" {
                entered_tx.send(()).unwrap();
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10));
            }
            None
        });
        let mut session = Session {
            init: Default::default(),
            title: "Dashboard".into(),
            launch: launch.clone(),
            history: History::default(),
            notices: Notices::default(),
            clock: Clock::new(&host, UtcOffset::UTC),
        };
        let mut stack: Vec<Box<dyn Screen>> = vec![Box::new(StandaloneDetail::for_target(
            "product".into(),
            Arc::new(launch),
            TableTarget::Implicit,
        ))];
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            let mut work = Work::new(
                scope,
                &writer,
                &crate::dashboard::work::NO_HOMES,
                tx,
                &stop,
                SharedPorts {
                    files: &files,
                    programs: &programs,
                    tracer: &NoTrace,
                    host: &host,
                    start: Path::new("/ws"),
                    env: &env,
                    log: Log::DEFAULT,
                },
            );
            stack[0].on_action(ActionId("standalone.refresh"), &mut session, &mut work);
            entered_rx.recv().unwrap();
            stack[0].on_tick(host.monotonic(), &mut session, &mut work);
            release_tx.send(()).unwrap();
            let first = rx.recv().unwrap();
            assert_eq!(first.ticket.generation, 1);
            assert!(
                work.accepts(&first.ticket, &stack),
                "first tick must not supersede manual refresh"
            );
            stack[0].on_done(first, &mut session, &mut work);
            host.sleep(POLL);
            stack[0].on_tick(host.monotonic(), &mut session, &mut work);
            entered_rx.recv().unwrap();
            release_tx.send(()).unwrap();
            let next = rx.recv().unwrap();
            assert_eq!(next.ticket.generation, 2);
            assert!(work.accepts(&next.ticket, &stack));
        });
    }

    #[test]
    fn standalone_poll_waits_for_running_refresh_and_manual_refresh_supersedes_it() {
        use crate::config_load;
        use crate::dashboard::history::History;
        use crate::dashboard::work::SharedPorts;
        use crate::dashboard::{Clock, Notices};
        use crate::services::host::ProviderHost;
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;
        use std::thread;
        use time::UtcOffset;

        let files = MemoryFiles::default()
            .with("/ws/.winter/config.toml", b"")
            .with("/ws/product/.git", b"gitdir: /elsewhere\n");
        let launch = config_load::load(&files, Path::new("/ws")).unwrap();
        let host = MemoryHost::default();
        let env = ProcessEnv::from_vars([]);
        let stop = AtomicBool::new(false);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let count = AtomicUsize::new(0);
        let programs = Script::new(move |args| {
            if args[0] == "status" && count.fetch_add(1, Ordering::SeqCst) == 0 {
                entered_tx.send(()).unwrap();
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10));
            }
            None
        });
        let mut session = Session {
            init: Default::default(),
            title: "Dashboard".into(),
            launch: launch.clone(),
            history: History::default(),
            notices: Notices::default(),
            clock: Clock::new(&host, UtcOffset::UTC),
        };
        let mut stack: Vec<Box<dyn Screen>> = vec![Box::new(StandaloneDetail::for_target(
            "product".into(),
            Arc::new(launch),
            TableTarget::Implicit,
        ))];
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            let mut work = Work::new(
                scope,
                &writer,
                &crate::dashboard::work::NO_HOMES,
                tx,
                &stop,
                SharedPorts {
                    files: &files,
                    programs: &programs,
                    tracer: &NoTrace,
                    host: &host,
                    start: Path::new("/ws"),
                    env: &env,
                    log: Log::DEFAULT,
                },
            );
            stack[0].on_tick(Duration::ZERO, &mut session, &mut work);
            entered_rx.recv().unwrap();
            assert!(work.running(stack[0].id(), WorkKind::Refresh));
            host.sleep(POLL);
            stack[0].on_tick(host.monotonic(), &mut session, &mut work);
            stack[0].on_action(ActionId("standalone.refresh"), &mut session, &mut work);
            let newest = rx.recv().unwrap();
            assert_eq!(
                newest.ticket.generation, 2,
                "the poll did not start a worker"
            );
            assert!(work.accepts(&newest.ticket, &stack));
            stack[0].on_done(newest, &mut session, &mut work);
            release_tx.send(()).unwrap();
            let stale = rx.recv().unwrap();
            assert_eq!(stale.ticket.generation, 1);
            assert!(!work.accepts(&stale.ticket, &stack));
            let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
            terminal
                .draw(|frame| stack[0].render(frame, &session))
                .unwrap();
            let row: String = (0..80)
                .map(|x| terminal.backend().buffer()[(x, 1)].symbol())
                .collect();
            assert!(row.contains("product  topic"));
            assert!(session.history.entries().is_empty());
        });
    }

    #[test]
    fn standalone_graph_keys_move_and_refresh_keeps_then_clamps_scroll() {
        use crate::config_load;
        use crate::dashboard::history::History;
        use crate::dashboard::work::SharedPorts;
        use crate::dashboard::{Clock, Notices};
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;
        use std::thread;
        use time::UtcOffset;

        let files = MemoryFiles::default()
            .with("/ws/.winter/config.toml", b"")
            .with("/ws/product/.git", b"gitdir: /elsewhere\n");
        let launch = config_load::load(&files, Path::new("/ws")).unwrap();
        let host = MemoryHost::default();
        let env = ProcessEnv::from_vars([]);
        let stop = AtomicBool::new(false);
        let reads = AtomicUsize::new(0);
        let programs = Script::new(move |args| {
            (args[0] == "log").then(|| {
                let count = match reads.fetch_add(1, Ordering::SeqCst) {
                    0 | 1 => 30,
                    _ => 8,
                };
                Ok(finished(
                    &(0..count)
                        .map(|n| format!("line {n}\n"))
                        .collect::<String>(),
                ))
            })
        });
        let mut session = Session {
            init: Default::default(),
            title: "Dashboard".into(),
            launch: launch.clone(),
            history: History::default(),
            notices: Notices::default(),
            clock: Clock::new(&host, UtcOffset::UTC),
        };
        let mut screen =
            StandaloneDetail::for_target("product".into(), Arc::new(launch), TableTarget::Implicit);
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            let mut work = Work::new(
                scope,
                &writer,
                &crate::dashboard::work::NO_HOMES,
                tx,
                &stop,
                SharedPorts {
                    files: &files,
                    programs: &programs,
                    tracer: &NoTrace,
                    host: &host,
                    start: Path::new("/ws"),
                    env: &env,
                    log: Log::DEFAULT,
                },
            );
            screen.on_tick(Duration::ZERO, &mut session, &mut work);
            screen.on_done(rx.recv().unwrap(), &mut session, &mut work);
            let mut terminal = Terminal::new(TestBackend::new(80, 13)).unwrap();
            terminal
                .draw(|frame| screen.render(frame, &session))
                .unwrap();
            assert_eq!(screen.page, 7);
            for (code, expected) in [
                (KeyCode::Down, 1),
                (KeyCode::PageDown, 8),
                (KeyCode::Up, 7),
                (KeyCode::PageUp, 0),
                (KeyCode::End, 23),
                (KeyCode::Home, 0),
                (KeyCode::PageDown, 7),
            ] {
                let key = Key {
                    code,
                    modifiers: Modifiers::default(),
                };
                assert!(screen.takes(key));
                assert!(matches!(
                    screen.on_key(key, &mut session, &mut work),
                    Some(Transition::Stay)
                ));
                assert_eq!(screen.scroll, expected, "{code:?}");
            }
            for key in [
                Key {
                    code: KeyCode::Left,
                    modifiers: Modifiers::default(),
                },
                Key {
                    code: KeyCode::Right,
                    modifiers: Modifiers::default(),
                },
                Key {
                    code: KeyCode::Tab,
                    modifiers: Modifiers::default(),
                },
                Key {
                    code: KeyCode::BackTab,
                    modifiers: Modifiers::default(),
                },
                Key {
                    code: KeyCode::PageUp,
                    modifiers: Modifiers {
                        ctrl: true,
                        ..Modifiers::default()
                    },
                },
                Key {
                    code: KeyCode::PageDown,
                    modifiers: Modifiers {
                        ctrl: true,
                        ..Modifiers::default()
                    },
                },
            ] {
                assert!(screen.takes(key));
                assert!(matches!(
                    screen.on_key(key, &mut session, &mut work),
                    Some(Transition::Stay)
                ));
                assert_eq!(screen.scroll, 7);
            }
            for key in [
                Key {
                    code: KeyCode::Char('x'),
                    modifiers: Modifiers::default(),
                },
                Key {
                    code: KeyCode::Home,
                    modifiers: Modifiers {
                        ctrl: true,
                        ..Modifiers::default()
                    },
                },
            ] {
                assert!(!screen.takes(key));
                assert!(screen.on_key(key, &mut session, &mut work).is_none());
            }
            screen.on_action(ActionId("standalone.refresh"), &mut session, &mut work);
            screen.on_done(rx.recv().unwrap(), &mut session, &mut work);
            assert_eq!(screen.scroll, 7);
            screen.on_action(ActionId("standalone.refresh"), &mut session, &mut work);
            let done = loop {
                assert!(work.join().is_empty());
                if let Ok(done) = rx.try_recv() {
                    break done;
                }
                thread::yield_now();
            };
            screen.on_done(done, &mut session, &mut work);
            assert_eq!(screen.scroll, 1);
            terminal
                .draw(|frame| screen.render(frame, &session))
                .unwrap();
            let row: String = (0..80)
                .map(|x| terminal.backend().buffer()[(x, 5)].symbol())
                .collect();
            assert!(row.contains("line 1"), "{row}");
        });
    }

    #[test]
    fn standalone_screen_reads_renders_and_handles_actions() {
        use crate::config_load;
        use crate::dashboard::history::History;
        use crate::dashboard::work::SharedPorts;
        use crate::dashboard::{Clock, Notices};
        use std::sync::mpsc;
        use std::thread;
        use time::UtcOffset;

        let files = MemoryFiles::default()
            .with(
                "/ws/.winter/config.toml",
                b"main_branch = \"main\"\n[[standalone_repository]]\nname = \"lib\"\n",
            )
            .with("/ws/lib/.git", b"gitdir: /elsewhere\n");
        let launch = config_load::load(&files, Path::new("/ws")).unwrap();
        let host = MemoryHost::default();
        let programs = Script::new(|_| None);
        let env = ProcessEnv::from_vars([]);
        let stop = AtomicBool::new(false);
        let mut session = Session {
            init: Default::default(),
            title: "Winter Dashboard".into(),
            launch: launch.clone(),
            history: History::default(),
            notices: Notices::default(),
            clock: Clock::new(&host, UtcOffset::UTC),
        };
        let mut screen =
            StandaloneDetail::for_target("lib".into(), Arc::new(launch), TableTarget::Standalone);
        {
            use crate::dashboard::keys::KeyDispatch;
            let map = crate::dashboard::default_test_keymap();
            assert_eq!(
                crate::dashboard::footer(&screen, &map.natives(screen.kind())),
                [
                    ("r".into(), "Refresh"),
                    ("L".into(), "Log"),
                    ("q".into(), "Back")
                ]
            );
        }

        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            let mut work = Work::new(
                scope,
                &writer,
                &crate::dashboard::work::NO_HOMES,
                tx,
                &stop,
                SharedPorts {
                    files: &files,
                    programs: &programs,
                    tracer: &NoTrace,
                    host: &host,
                    start: Path::new("/ws"),
                    env: &env,
                    log: Log::DEFAULT,
                },
            );
            screen.on_tick(Duration::ZERO, &mut session, &mut work);
            let done = rx.recv().unwrap();
            screen.on_done(done, &mut session, &mut work);
            let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
            terminal
                .draw(|frame| screen.render(frame, &session))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let row = |y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>();
            assert!(row(1).contains("lib  topic  → origin/topic"));
            assert!(row(5).contains("vs origin/main:"));
            assert!(
                programs
                    .calls()
                    .iter()
                    .any(|a| a.contains(&"--max-count=30".into()) && a.contains(&"HEAD".into()))
            );
            assert!(matches!(
                screen.on_action(ActionId("standalone.open_log"), &mut session, &mut work),
                Transition::Push(_)
            ));
            assert!(matches!(
                screen.on_action(ActionId("standalone.back"), &mut session, &mut work),
                Transition::Pop
            ));
            for code in [
                KeyCode::Up,
                KeyCode::Down,
                KeyCode::PageUp,
                KeyCode::PageDown,
                KeyCode::Home,
                KeyCode::End,
                KeyCode::Left,
                KeyCode::Right,
                KeyCode::Tab,
                KeyCode::BackTab,
            ] {
                let key = Key {
                    code,
                    modifiers: Modifiers::default(),
                };
                assert!(screen.takes(key));
                assert!(screen.on_key(key, &mut session, &mut work).is_some());
            }
            let key = Key {
                code: KeyCode::Char('x'),
                modifiers: Modifiers::default(),
            };
            assert!(!screen.takes(key));
            assert!(screen.on_key(key, &mut session, &mut work).is_none());
            assert!(session.history.entries().is_empty());
        });
    }

    #[test]
    fn standalone_missing_unknown_implicit_and_failed_refreshes() {
        use crate::config_load;
        use crate::dashboard::history::History;
        use crate::dashboard::work::SharedPorts;
        use crate::dashboard::{Clock, Notices};
        use std::sync::mpsc;
        use std::thread;
        use time::UtcOffset;

        let files = MemoryFiles::default()
            .with(
                "/ws/.winter/config.toml",
                b"main_branch = \"main\"\n[[standalone_repository]]\nname = \"lib\"\n",
            )
            .with("/ws/product/.git", b"gitdir: /elsewhere\n")
            .with("/ws/.git", b"gitdir: /elsewhere\n");
        let launch = config_load::load(&files, Path::new("/ws")).unwrap();
        let host = MemoryHost::default();
        let env = ProcessEnv::from_vars([]);
        let stop = AtomicBool::new(false);
        for name in ["lib", "unknown", "product", "ws"] {
            let programs = Script::new(|_| None);
            let mut session = Session {
                init: Default::default(),
                title: "Winter Dashboard".into(),
                launch: launch.clone(),
                history: History::default(),
                notices: Notices::default(),
                clock: Clock::new(&host, UtcOffset::UTC),
            };
            let kind = match name {
                "product" => TableTarget::Implicit,
                "ws" => TableTarget::Root,
                _ => TableTarget::Standalone,
            };
            let mut screen =
                StandaloneDetail::for_target(name.into(), Arc::new(launch.clone()), kind);
            let writer = crate::files::MemoryTree::default();
            thread::scope(|scope| {
                let (tx, rx) = mpsc::channel();
                let mut work = Work::new(
                    scope,
                    &writer,
                    &crate::dashboard::work::NO_HOMES,
                    tx,
                    &stop,
                    SharedPorts {
                        files: &files,
                        programs: &programs,
                        tracer: &NoTrace,
                        host: &host,
                        start: Path::new("/ws"),
                        env: &env,
                        log: Log::DEFAULT,
                    },
                );
                screen.on_tick(Duration::ZERO, &mut session, &mut work);
                screen.on_done(rx.recv().unwrap(), &mut session, &mut work);
                match name {
                    "unknown" => assert!(screen.detail.is_none()),
                    "lib" => {
                        assert_eq!(
                            screen.detail.as_ref().unwrap(),
                            &RepoDetail::empty("lib", "main")
                        );
                        assert!(programs.calls().is_empty());
                    }
                    _ => {
                        assert_eq!(screen.detail.as_ref().unwrap().main_branch, "");
                        assert!(
                            programs
                                .calls()
                                .iter()
                                .any(|a| a.contains(&"--max-count=30".into()))
                        );
                    }
                }
                assert!(session.history.entries().is_empty());
            });
        }
        for cannot_start in [false, true] {
            let programs = Script::new(move |args| {
                (args[0] == "status").then(|| {
                    if cannot_start {
                        Err(io::Error::other("no git"))
                    } else {
                        Ok(exited(128, "", "bad"))
                    }
                })
            });
            let mut session = Session {
                init: Default::default(),
                title: "Winter Dashboard".into(),
                launch: launch.clone(),
                history: History::default(),
                notices: Notices::default(),
                clock: Clock::new(&host, UtcOffset::UTC),
            };
            let mut screen = StandaloneDetail::for_target(
                "product".into(),
                Arc::new(launch.clone()),
                TableTarget::Implicit,
            );
            screen.detail = Some(RepoDetail::empty("old", ""));
            let writer = crate::files::MemoryTree::default();
            thread::scope(|scope| {
                let (tx, rx) = mpsc::channel();
                let mut work = Work::new(
                    scope,
                    &writer,
                    &crate::dashboard::work::NO_HOMES,
                    tx,
                    &stop,
                    SharedPorts {
                        files: &files,
                        programs: &programs,
                        tracer: &NoTrace,
                        host: &host,
                        start: Path::new("/ws"),
                        env: &env,
                        log: Log::DEFAULT,
                    },
                );
                screen.on_tick(Duration::ZERO, &mut session, &mut work);
                screen.on_done(rx.recv().unwrap(), &mut session, &mut work);
                assert_eq!(screen.detail.as_ref().unwrap().name, "old");
                assert_eq!(
                    session.history.entries()[0].location,
                    "StandaloneDetailScreen(product).refresh"
                );
                assert_eq!(
                    session
                        .notices
                        .open(Duration::ZERO)
                        .next()
                        .unwrap()
                        .title
                        .as_deref(),
                    Some("git error")
                );
            });
        }
    }

    const PATH: &str = "/ws/alpha/api";

    type Rule = dyn Fn(&[String]) -> Option<io::Result<Finished>> + Sync;

    /// A git that records its calls; `rule` answers first, otherwise a clean repository on `topic`.
    struct Script {
        seen: Mutex<Vec<Vec<String>>>,
        rule: Box<Rule>,
        /// Set once this many calls ran.
        cancel_after: Option<(usize, &'static AtomicBool)>,
    }

    impl Script {
        fn new(rule: impl Fn(&[String]) -> Option<io::Result<Finished>> + Sync + 'static) -> Self {
            Self {
                seen: Mutex::default(),
                rule: Box::new(rule),
                cancel_after: None,
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.seen.lock().expect("seen").clone()
        }

        fn subcommands(&self) -> Vec<String> {
            self.calls().iter().map(|args| args[0].clone()).collect()
        }
    }

    impl RunPrograms for Script {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let args: Vec<String> = call
                .args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let count = {
                let mut seen = self.seen.lock().expect("seen");
                seen.push(args.clone());
                seen.len()
            };
            if let Some((after, flag)) = self.cancel_after
                && count >= after
            {
                flag.store(true, Ordering::SeqCst);
            }
            if let Some(answer) = (self.rule)(&args) {
                return answer;
            }
            Ok(match args[0].as_str() {
                "status" => finished(
                    "# branch.oid abc\0# branch.head topic\0# branch.upstream origin/topic\0\
                     # branch.ab +1 -2\0",
                ),
                "rev-list" => finished("3\t4\n"),
                "log" => finished("* abc1234 (HEAD -> topic) one\n"),
                _ => finished(""),
            })
        }
    }

    fn finished(stdout: &str) -> Finished {
        exited(0, stdout, "")
    }

    fn exited(code: i32, stdout: &str, stderr: &str) -> Finished {
        Finished {
            exit: Exit::Code(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    fn files() -> MemoryFiles {
        MemoryFiles::default().with(&format!("{PATH}/.git"), b"gitdir: /elsewhere\n")
    }

    fn read(
        files: &MemoryFiles,
        programs: &dyn RunPrograms,
        cancelled: &AtomicBool,
        main: &str,
        from: GraphFrom,
    ) -> Result<RepoDetail, Cause> {
        let host = MemoryHost::default();
        let env = ProcessEnv::from_vars([]);
        let is_cancelled = || cancelled.load(Ordering::SeqCst);
        read_detail(
            &WorkerPorts {
                files,
                programs,
                tracer: &NoTrace,
                host: &host,
                cancelled: &is_cancelled,
                start: Path::new("/ws"),
                env: &env,
                log: Log::DEFAULT,
            },
            "api",
            Path::new(PATH),
            main,
            from,
        )
    }

    fn healthy(main: &str, from: GraphFrom) -> (Result<RepoDetail, Cause>, Script) {
        let script = Script::new(|_| None);
        let read = read(&files(), &script, &AtomicBool::new(false), main, from);
        (read, script)
    }

    fn repo_error(cause: Cause) -> Box<crate::termination::RepoError> {
        match cause {
            Cause::Repo(error) => error,
            other => panic!("not a repo cause: {other:?}"),
        }
    }

    #[test]
    fn a_read_gives_the_branch_upstream_tracking_and_main_counts() {
        let (read, script) = healthy("main", GraphFrom::BeyondMain);
        let detail = read.expect("a detail");

        assert_eq!(detail.branch.as_deref(), Some("topic"));
        assert_eq!(detail.upstream.as_deref(), Some("origin/topic"));
        assert_eq!(detail.tracking, Some((1, 2)));
        // against_main answers (behind, ahead); the detail carries ahead and behind apart.
        assert_eq!((detail.ahead, detail.behind), (4, 3));
        assert_eq!(detail.graph, ["* abc1234 (HEAD -> topic) one"]);
        assert_eq!(script.subcommands(), ["status", "rev-list", "log"]);
    }

    #[test]
    fn the_paths_are_staged_first_then_unstaged_then_untracked_a_rename_by_its_new_path() {
        let script = Script::new(|args| {
            (args[0] == "status").then(|| {
                Ok(finished(
                    "# branch.head topic\x001 .M N... 1 1 1 a b b.rs\0\
                     1 M. N... 1 1 1 a b a.rs\x002 R. N... 1 1 1 a b R100 new.rs\0old.rs\0\
                     ? u.rs\0",
                ))
            })
        });

        let detail = read(
            &files(),
            &script,
            &AtomicBool::new(false),
            "",
            GraphFrom::Head,
        )
        .expect("a detail");

        assert_eq!(detail.paths, ["a.rs", "new.rs", "b.rs", "u.rs"]);
    }

    #[test]
    fn an_empty_main_branch_counts_nothing_and_runs_no_rev_list() {
        let (read, script) = healthy("", GraphFrom::BeyondMain);
        let detail = read.expect("a detail");

        assert_eq!((detail.ahead, detail.behind), (0, 0));
        assert!(!script.subcommands().contains(&"rev-list".to_owned()));
    }

    #[test]
    fn a_failing_count_with_main_absent_is_zero_and_with_main_present_a_repo_cause() {
        let absent = Script::new(|args| match args[0].as_str() {
            "rev-list" => Some(Ok(exited(128, "", "bad"))),
            "rev-parse" => Some(Ok(exited(1, "", ""))),
            _ => None,
        });
        let detail = read(
            &files(),
            &absent,
            &AtomicBool::new(false),
            "main",
            GraphFrom::Head,
        )
        .expect("a detail");
        assert_eq!((detail.ahead, detail.behind), (0, 0));

        let present = Script::new(|args| match args[0].as_str() {
            "rev-list" => Some(Ok(exited(128, "", "bad"))),
            _ => None,
        });
        let error = repo_error(
            read(
                &files(),
                &present,
                &AtomicBool::new(false),
                "main",
                GraphFrom::Head,
            )
            .expect_err("a cause"),
        );
        assert_eq!(
            error.to_string(),
            "main-branch ahead/behind probe failed for api"
        );
    }

    #[test]
    fn a_failing_status_is_a_repo_cause() {
        let script = Script::new(|args| (args[0] == "status").then(|| Ok(exited(1, "", "no"))));

        let error = repo_error(
            read(
                &files(),
                &script,
                &AtomicBool::new(false),
                "main",
                GraphFrom::Head,
            )
            .expect_err("a cause"),
        );

        assert_eq!(error.to_string(), "status probe failed for api");
        assert_eq!(script.subcommands(), ["status"]);
    }

    #[test]
    fn a_graph_beyond_main_is_one_log_of_the_range_with_the_boundary() {
        let (_, script) = healthy("main", GraphFrom::BeyondMain);

        let log = script.calls().pop().expect("a call");
        assert_eq!(
            log.join(" "),
            "log --graph --decorate --boundary --no-color --no-show-signature \
             --format=%h%d %s origin/main..HEAD --"
        );
    }

    #[test]
    fn a_failed_beyond_main_log_with_main_present_is_that_calls_repo_error() {
        let script = Script::new(|args| match args[0].as_str() {
            "log" => Some(Ok(exited(128, "", "fatal: broken"))),
            _ => None,
        });

        let error = repo_error(
            read(
                &files(),
                &script,
                &AtomicBool::new(false),
                "main",
                GraphFrom::BeyondMain,
            )
            .expect_err("a cause"),
        );

        assert_eq!(error.to_string(), "commit-history probe failed for api");
        assert_eq!(error.subcommand.as_deref(), Some("log"));
        assert!(error.args.contains(&"origin/main..HEAD".to_owned()));
        assert_eq!(error.cwd.as_deref(), Some(Path::new(PATH)));
        assert_eq!(error.exit, Some(128));
        assert_eq!(error.stderr.as_deref(), Some("fatal: broken"));
    }

    #[test]
    fn a_failed_beyond_main_log_with_main_absent_falls_back_to_the_head_graph() {
        let script = Script::new(|args| match args[0].as_str() {
            "log" if args.iter().any(|arg| arg == "--boundary") => {
                Some(Ok(exited(128, "", "unknown revision")))
            }
            "rev-parse" => Some(Ok(exited(1, "", ""))),
            _ => None,
        });

        let detail = read(
            &files(),
            &script,
            &AtomicBool::new(false),
            "main",
            GraphFrom::BeyondMain,
        )
        .expect("a detail");

        assert_eq!(detail.graph, ["* abc1234 (HEAD -> topic) one"]);
        let log = script.calls().pop().expect("a call");
        assert_eq!(
            log.join(" "),
            "log --graph --decorate --max-count=30 --no-color --no-show-signature \
             --format=%h%d %s HEAD --"
        );
    }

    #[test]
    fn head_and_an_empty_main_branch_draw_the_head_graph_and_a_failing_one_is_no_lines() {
        let script = Script::new(|args| (args[0] == "log").then(|| Ok(exited(128, "", "no"))));

        let detail = read(
            &files(),
            &script,
            &AtomicBool::new(false),
            "main",
            GraphFrom::Head,
        )
        .expect("a detail");

        assert!(detail.graph.is_empty());
        let beyond = Script::new(|args| (args[0] == "log").then(|| Ok(exited(128, "", "no"))));
        let detail = read(
            &files(),
            &beyond,
            &AtomicBool::new(false),
            "",
            GraphFrom::BeyondMain,
        )
        .expect("a detail");
        assert!(detail.graph.is_empty());
        assert!(
            beyond
                .calls()
                .iter()
                .all(|args| !args.contains(&"--boundary".to_owned()))
        );
    }

    #[test]
    fn a_missing_path_or_a_non_repository_is_the_empty_detail_and_runs_no_git() {
        for files in [MemoryFiles::default(), MemoryFiles::default().dir(PATH)] {
            let script = Script::new(|_| None);

            let detail = read(
                &files,
                &script,
                &AtomicBool::new(false),
                "main",
                GraphFrom::Head,
            )
            .expect("a detail");

            assert_eq!(detail, RepoDetail::empty("api", "main"));
            assert!(script.calls().is_empty());
        }
    }

    #[test]
    fn a_git_that_cannot_start_is_an_internal_cause() {
        struct Broken;
        impl RunPrograms for Broken {
            fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
                Err(io::Error::other("no git"))
            }
        }

        let cause = read(
            &files(),
            &Broken,
            &AtomicBool::new(false),
            "main",
            GraphFrom::Head,
        )
        .expect_err("a cause");

        assert!(matches!(cause, Cause::Internal(_)), "{cause:?}");
    }

    #[test]
    fn once_cancelled_no_further_git_call_starts() {
        static AFTER_STATUS: AtomicBool = AtomicBool::new(false);
        let mut script = Script::new(|_| None);
        script.cancel_after = Some((1, &AFTER_STATUS));

        let detail = read(
            &files(),
            &script,
            &AFTER_STATUS,
            "main",
            GraphFrom::BeyondMain,
        )
        .expect("what was read");

        assert_eq!(script.subcommands(), ["status"]);
        assert_eq!(detail.branch.as_deref(), Some("topic"));
        assert!(detail.graph.is_empty());

        let before = Script::new(|_| None);
        read(
            &files(),
            &before,
            &AtomicBool::new(true),
            "main",
            GraphFrom::Head,
        )
        .expect("what was read");
        assert!(before.calls().is_empty());
    }

    // -- the drawing --

    const WIDTH: u16 = 60;
    const HEIGHT: u16 = 12;

    fn detail() -> RepoDetail {
        RepoDetail {
            name: "api".to_owned(),
            branch: Some("topic".to_owned()),
            upstream: Some("origin/topic".to_owned()),
            tracking: Some((1, 2)),
            main_branch: "main".to_owned(),
            ahead: 3,
            behind: 4,
            paths: Vec::new(),
            graph: Vec::new(),
        }
    }

    fn drawn(detail: Option<&RepoDetail>, scroll: &mut usize) -> ratatui_core::buffer::Buffer {
        let mut terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).expect("a terminal");
        terminal
            .draw(|frame| draw(frame, frame.area(), detail, scroll))
            .expect("a draw");
        terminal.backend().buffer().clone()
    }

    fn row(buffer: &ratatui_core::buffer::Buffer, y: u16) -> String {
        (0..WIDTH)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    fn rows(buffer: &ratatui_core::buffer::Buffer) -> Vec<String> {
        (0..HEIGHT).map(|y| row(buffer, y)).collect()
    }

    #[test]
    fn before_the_first_load_the_body_is_empty() {
        let mut scroll = 5;
        let buffer = drawn(None, &mut scroll);

        assert!(rows(&buffer).iter().all(String::is_empty));
        assert_eq!(scroll, 5);
    }

    #[test]
    fn the_info_block_names_the_repository_branch_upstream_and_main_counts() {
        let buffer = drawn(Some(&detail()), &mut 0);
        let lines = rows(&buffer);

        assert_eq!(lines[0], "api");
        assert!(buffer[(0, 0)].modifier.contains(Modifier::BOLD));
        assert_eq!(lines[1], "Branch:   topic");
        assert_eq!(
            lines[2],
            "Upstream: tracking origin/topic — ahead 1, behind 2"
        );
        assert_eq!(lines[3], "vs origin/main: ahead 3, behind 4");
        assert!(buffer[(0, 3)].modifier.contains(Modifier::DIM));
        assert!(!buffer[(17, 3)].modifier.contains(Modifier::DIM));
        assert_eq!(lines[4], "No commits beyond origin/main.");
        assert!(buffer[(0, 4)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn the_three_upstream_lines_and_the_second_in_dark_orange() {
        let mut none = detail();
        none.upstream = None;
        none.tracking = None;
        none.branch = None;
        let buffer = drawn(Some(&none), &mut 0);
        assert_eq!(row(&buffer, 1), "Branch:   —");
        assert_eq!(row(&buffer, 2), "Upstream: none");
        assert!(buffer[(10, 2)].modifier.contains(Modifier::DIM));
        assert!(!buffer[(0, 2)].modifier.contains(Modifier::DIM));

        let mut pending = detail();
        pending.tracking = None;
        let buffer = drawn(Some(&pending), &mut 0);
        assert_eq!(
            row(&buffer, 2),
            "Upstream: origin/topic configured, not yet pushed/fetched"
        );
        assert_eq!(buffer[(10, 2)].fg, Color::Indexed(208));
        assert_ne!(buffer[(0, 2)].fg, Color::Indexed(208));
    }

    #[test]
    fn no_main_branch_draws_no_main_line_and_the_history_message() {
        let mut none = detail();
        none.main_branch = String::new();

        let lines = rows(&drawn(Some(&none), &mut 0));

        assert_eq!(lines[3], "No commit history.");
    }

    #[test]
    fn seventeen_paths_show_fifteen_and_the_rest_counted() {
        let mut many = detail();
        many.paths = (1..=17).map(|n| format!("p{n}.rs")).collect();
        let mut terminal = Terminal::new(TestBackend::new(WIDTH, 30)).expect("a terminal");
        terminal
            .draw(|frame| draw(frame, frame.area(), Some(&many), &mut 0))
            .expect("a draw");
        let buffer = terminal.backend().buffer();
        let text = |y: u16| {
            (0..WIDTH)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        };

        assert_eq!(text(4), "");
        assert_eq!(text(5), "Modified (17):");
        assert!(buffer[(0, 5)].modifier.contains(Modifier::BOLD));
        assert_eq!(text(6), "  p1.rs");
        assert_eq!(text(20), "  p15.rs");
        assert_eq!(text(21), "  ... and 2 more");
        assert_eq!(text(22), "No commits beyond origin/main.");
    }

    #[test]
    fn hex_runs_of_seven_to_forty_characters_are_yellow_and_shorter_or_longer_are_not() {
        let mut graphed = detail();
        graphed.graph = vec![
            format!("* {} seven", "a".repeat(7)),
            format!("* {} forty", "b".repeat(40)),
            format!("* {} six", "c".repeat(6)),
            format!("* {} long", "d".repeat(41)),
            "* abcdef1x not-hex".to_owned(),
        ];
        let buffer = drawn(Some(&graphed), &mut 0);

        let first = 4;
        assert_eq!(buffer[(2, first)].fg, Color::Yellow);
        assert_eq!(buffer[(8, first)].fg, Color::Yellow);
        assert_ne!(buffer[(9, first)].fg, Color::Yellow);
        assert_ne!(buffer[(0, first)].fg, Color::Yellow);
        assert_eq!(buffer[(2, first + 1)].fg, Color::Yellow);
        assert_eq!(buffer[(41, first + 1)].fg, Color::Yellow);
        assert_ne!(buffer[(2, first + 2)].fg, Color::Yellow);
        assert_ne!(buffer[(2, first + 3)].fg, Color::Yellow);
        assert_ne!(buffer[(2, first + 4)].fg, Color::Yellow);
    }

    fn numbered(count: usize) -> RepoDetail {
        let mut graphed = detail();
        graphed.graph = (0..count).map(|n| format!("line {n}")).collect();
        graphed
    }

    #[test]
    fn a_scroll_past_the_end_of_a_shorter_graph_is_clamped_to_its_last_line() {
        // 4 info rows, so the graph has 8 rows.
        let mut scroll = 0;
        drawn(Some(&numbered(40)), &mut scroll);
        assert_eq!(scroll, 0);
        scroll = 30;
        let buffer = drawn(Some(&numbered(40)), &mut scroll);
        assert_eq!(scroll, 30);
        assert_eq!(row(&buffer, 4), "line 30");

        let buffer = drawn(Some(&numbered(10)), &mut scroll);
        assert_eq!(scroll, 2);
        assert_eq!(row(&buffer, 4), "line 2");
        assert_eq!(row(&buffer, 11), "line 9");

        drawn(Some(&numbered(3)), &mut scroll);
        assert_eq!(scroll, 0);
    }

    #[test]
    fn a_subject_with_an_escape_sequence_is_drawn_escaped_with_no_control_character() {
        let mut graphed = detail();
        graphed.name = "a\u{1b}b".to_owned();
        graphed.branch = Some("x\u{7}y".to_owned());
        graphed.paths = vec!["p\nq\u{1b}".to_owned()];
        graphed.graph = vec!["* abc1234 \u{1b}]0;x\u{7} subject".to_owned()];
        let mut terminal = Terminal::new(TestBackend::new(WIDTH, 20)).expect("a terminal");
        terminal
            .draw(|frame| draw(frame, frame.area(), Some(&graphed), &mut 0))
            .expect("a draw");
        let buffer = terminal.backend().buffer();

        let mut all = String::new();
        for y in 0..20 {
            for x in 0..WIDTH {
                let symbol = buffer[(x, y)].symbol();
                assert!(
                    !symbol.chars().any(char::is_control),
                    "{symbol:?} at {x},{y}"
                );
                all.push_str(symbol);
            }
        }
        assert!(all.contains("* abc1234 ^[]0;x^G subject"), "{all}");
        assert!(all.contains("a^[b"), "{all}");
        assert!(all.contains("x^Gy"), "{all}");
        assert!(all.contains("p^Jq^["), "{all}");
    }
}
